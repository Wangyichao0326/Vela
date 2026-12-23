//! Integration tests for the Bus-mounted `Config` service, hot reload, rollback, and shutdown.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use vela_bus::{BusHandle, BusRuntime, ModuleId, ModuleSpec};
use vela_config::{ConfigHandle, ConfigLoader, ConfigOverrides, MapEnv, spawn_config_module};
use vela_protocol::contracts::config::{
    ConfigGetContextConfig, ConfigGetPolicyRules, ConfigGetProfile, ConfigGetProviders,
    ConfigListProfiles, ConfigReload, ConfigSection, ConfigUpdated,
};
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::{Envelope, ProfileId, SecretString, SystemError, TraceContext};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "vela-config-svc-{prefix}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir)?;
        Ok(Self { path: dir })
    }

    fn write_file(&self, rel: &str, content: &str) -> Result<PathBuf, Box<dyn Error>> {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&full, content)?;
        Ok(full)
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while !cond() {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}

fn sample_toml(prompt: &str, max_steps: u32, deny_extra: &str, cache_cap: usize) -> String {
    format!(
        r#"
[core]
default_profile = "default"

[profiles.default]
model_id = "gpt-4o-mini"
system_prompt = "{prompt}"
policy_mode = "interactive"
max_steps = {max_steps}

[policy]
deny = ["rm -rf"{deny_extra}]

[context]
max_cached_sessions = {cache_cap}
"#
    )
}

struct ServiceHarness {
    bus: BusHandle,
    runtime: BusRuntime,
    config_handle: ConfigHandle,
    updates: Arc<Mutex<Vec<ConfigUpdated>>>,
}

fn start_service_with_subscriber(
    cfg_path: PathBuf,
    ws: PathBuf,
) -> Result<ServiceHarness, Box<dyn Error>> {
    std::fs::write(
        cfg_path.with_file_name("providers.toml"),
        r#"
[providers.openai]
default_protocol = "chat_completions"
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
models = ["gpt-4o-mini"]
"#,
    )?;
    let env = Arc::new(MapEnv::new().with_var("OPENAI_API_KEY", "sk-live-test-key"));
    let loader = ConfigLoader::new(
        ConfigOverrides {
            user_config_path: Some(cfg_path),
            working_directory: Some(ws),
            ..ConfigOverrides::default()
        },
        env,
    );
    let initial = loader.load()?;

    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let config_handle = spawn_config_module(&mut runtime, loader, initial)?;

    let updates: Arc<Mutex<Vec<ConfigUpdated>>> = Arc::new(Mutex::new(Vec::new()));
    let updates_ref = Arc::clone(&updates);
    let sub_id = ModuleId::new("subscriber")?;
    runtime.spawn_module(
        ModuleSpec::new(sub_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table| {
            let op = bus.subscribe_event::<ConfigUpdated>(&sub_id, mailbox.clone());
            table.on_event::<ConfigUpdated>(op, move |_ctx, env| {
                if let Ok(mut guard) = updates_ref.lock() {
                    guard.push(env.payload);
                }
            });
        },
    )?;

    Ok(ServiceHarness {
        bus,
        runtime,
        config_handle,
        updates,
    })
}

#[test]
fn config_service_queries_profiles_providers_and_missing_id() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("queries")?;
    let cfg_path = tmp.write_file("core.toml", &sample_toml("v1 prompt", 10, "", 16))?;
    let mut h = start_service_with_subscriber(cfg_path, tmp.path().to_path_buf())?;
    let timeout = Duration::from_secs(2);

    let snap = h.bus.send_command_wait(
        Envelope::new(TraceContext::new(), ConfigGetProfile { profile_id: None }),
        timeout,
    )??;
    assert_eq!(snap.config_revision, 1);
    assert_eq!(snap.system_prompt, "v1 prompt");

    let missing_err = h
        .bus
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                ConfigGetProfile {
                    profile_id: Some(ProfileId::new("nonexistent")?),
                },
            ),
            timeout,
        )?
        .err()
        .ok_or("expected ProfileNotFound")?;
    assert!(matches!(missing_err, SystemError::ProfileNotFound(_)));

    let providers = h.bus.send_command_wait(
        Envelope::new(TraceContext::new(), ConfigGetProviders),
        timeout,
    )??;
    assert_eq!(providers.revision, 1);
    assert_eq!(
        providers
            .providers
            .get("openai")
            .and_then(|p| p.api_key.as_ref())
            .map(SecretString::expose),
        Some("sk-live-test-key")
    );

    let list = h.bus.send_command_wait(
        Envelope::new(TraceContext::new(), ConfigListProfiles),
        timeout,
    )??;
    assert_eq!(list.len(), 1);
    assert!(list[0].is_default);
    assert_eq!(h.config_handle.metrics().get_profile_requests, 2);

    let report = h
        .runtime
        .shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    assert_eq!(report.passive_stopped.len(), 1);
    Ok(())
}

#[test]
fn policy_command_and_manual_edits_share_the_global_setting() -> Result<(), Box<dyn Error>> {
    use vela_protocol::PolicyMode;
    use vela_protocol::contracts::config::{ConfigGetModels, ConfigSetPolicyMode};

    let tmp = TempDir::new("global-policy")?;
    let path = tmp.write_file("core.toml", "[core]\npolicy_mode = 'interactive'\n")?;
    let h = start_service_with_subscriber(path.clone(), tmp.path().to_owned())?;
    let timeout = Duration::from_secs(2);
    let set = || {
        h.bus.send_command_wait(
            Envelope::new(
                TraceContext::new(),
                ConfigSetPolicyMode {
                    policy_mode: PolicyMode::WorkspaceAuto,
                },
            ),
            timeout,
        )
    };
    let changed = set()??;
    assert_eq!(changed.policy_mode, Some(PolicyMode::WorkspaceAuto));
    assert_eq!(changed.revision, 2);
    assert_eq!(set()??, changed);
    assert_eq!(
        std::fs::read_to_string(&path)?,
        "[core]\npolicy_mode = \"workspace_auto\"\n"
    );
    assert!(!tmp.path().join("state.toml").exists());

    std::fs::write(&path, "[core]\npolicy_mode = 'interactive'\n")?;
    let reload = h
        .bus
        .send_command_wait(Envelope::new(TraceContext::new(), ConfigReload), timeout)??;
    assert_eq!(reload.changed_sections, [ConfigSection::Core]);
    let view = h
        .bus
        .send_command_wait(Envelope::new(TraceContext::new(), ConfigGetModels), timeout)??;
    assert_eq!(view.policy_mode, Some(PolicyMode::Interactive));
    Ok(())
}

#[test]
fn config_service_hot_reload_updates_revision_and_notifies() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("reload")?;
    let cfg_path = tmp.write_file("core.toml", &sample_toml("v1 prompt", 10, "", 16))?;
    let mut h = start_service_with_subscriber(cfg_path.clone(), tmp.path().to_path_buf())?;
    let timeout = Duration::from_secs(2);

    let noop = h
        .bus
        .send_command_wait(Envelope::new(TraceContext::new(), ConfigReload), timeout)??;
    assert_eq!(noop.revision, 1);
    assert_eq!(noop.changed_sections.len(), 0);

    std::fs::write(&cfg_path, sample_toml("v2 prompt", 15, ", \"sudo\"", 32))?;
    let ok_reply = h
        .bus
        .send_command_wait(Envelope::new(TraceContext::new(), ConfigReload), timeout)??;
    assert_eq!(ok_reply.revision, 2);
    assert_eq!(
        ok_reply.changed_sections,
        vec![
            ConfigSection::Profiles,
            ConfigSection::Policy,
            ConfigSection::Context
        ]
    );
    assert!(wait_until(Duration::from_secs(1), || {
        h.updates.lock().is_ok_and(|u| u.len() == 1)
    }));

    let policy = h.bus.send_command_wait(
        Envelope::new(TraceContext::new(), ConfigGetPolicyRules),
        timeout,
    )??;
    assert_eq!(policy.revision, 2);
    assert_eq!(policy.deny, vec!["rm -rf".to_owned(), "sudo".to_owned()]);

    let ctx_cfg = h.bus.send_command_wait(
        Envelope::new(TraceContext::new(), ConfigGetContextConfig),
        timeout,
    )??;
    assert_eq!(ctx_cfg.revision, 2);
    assert_eq!(ctx_cfg.max_cached_sessions, 32);
    assert_eq!(h.config_handle.metrics().revision, 2);
    assert_eq!(h.config_handle.metrics().reload_success_count, 2);

    let report = h
        .runtime
        .shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}

#[test]
fn config_service_reload_error_preserves_previous_snapshot() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("rollback")?;
    let cfg_path = tmp.write_file("core.toml", &sample_toml("v1 prompt", 10, "", 16))?;
    let mut h = start_service_with_subscriber(cfg_path.clone(), tmp.path().to_path_buf())?;
    let timeout = Duration::from_secs(2);

    std::fs::write(&cfg_path, "invalid = [unclosed")?;
    let reload_err = h
        .bus
        .send_command_wait(Envelope::new(TraceContext::new(), ConfigReload), timeout)?
        .err()
        .ok_or("expected reload error")?;
    assert_ne!(reload_err.message, "");

    let snap_v1 = h.bus.send_command_wait(
        Envelope::new(TraceContext::new(), ConfigGetProfile { profile_id: None }),
        timeout,
    )??;
    assert_eq!(snap_v1.config_revision, 1);
    assert_eq!(snap_v1.system_prompt, "v1 prompt");
    assert_eq!(h.config_handle.metrics().reload_failure_count, 1);
    assert!(h.updates.lock().is_ok_and(|u| u.is_empty()));

    let report = h
        .runtime
        .shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}

#[test]
fn concurrent_reload_requests_coalesce_without_losing_latest_edit() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("coalesce")?;
    let cfg_path = tmp.write_file("core.toml", &sample_toml("initial", 10, "", 16))?;
    let mut h = start_service_with_subscriber(cfg_path.clone(), tmp.path().to_path_buf())?;

    std::fs::write(&cfg_path, sample_toml("updated", 10, "", 16))?;

    let bus_a = h.bus.clone();
    let bus_b = h.bus.clone();
    let t1 = std::thread::spawn(move || {
        bus_a.send_command_wait(
            Envelope::new(TraceContext::new(), ConfigReload),
            Duration::from_secs(2),
        )
    });
    let t2 = std::thread::spawn(move || {
        bus_b.send_command_wait(
            Envelope::new(TraceContext::new(), ConfigReload),
            Duration::from_secs(2),
        )
    });

    let r1 = t1.join().map_err(|_| "t1 panicked")???;
    let r2 = t2.join().map_err(|_| "t2 panicked")???;
    assert_eq!(r1.revision, 2);
    assert_eq!(r2.revision, 2);

    let snap = h.bus.send_command_wait(
        Envelope::new(TraceContext::new(), ConfigGetProfile { profile_id: None }),
        Duration::from_secs(2),
    )??;
    assert_eq!(snap.system_prompt, "updated");

    let report = h
        .runtime
        .shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}
