//! Integration tests for `[hybrid]` (`manager` + `worker`) configuration, validation,
//! precedence, `state.toml` persistence, atomicity, and provider removal rebinding.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use vela_bus::{BusHandle, BusRuntime};
use vela_config::{ConfigLoader, ConfigOverrides, MapEnv, spawn_config_module};
use vela_protocol::contracts::config::{
    ConfigEditModels, ConfigGetHybrid, ConfigGetModels, ConfigSection, DelegateRoleChange,
    ModelConfigEdit,
};
use vela_protocol::{Envelope, ThinkingCapability, ThinkingEffort, TraceContext};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn temp_dir() -> TestResult<tempfile::TempDir> {
    Ok(tempfile::tempdir()?)
}

fn write(base: &Path, rel: &str, content: &str) -> TestResult<PathBuf> {
    let path = base.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, content)?;
    Ok(path)
}

fn base_providers() -> &'static str {
    r#"
[providers.alpha]
default_protocol = "chat_completions"
base_url = "https://alpha.example/v1"
api_key_env = "ALPHA_KEY"
models = [
  "opus",
  { id = "flash", capabilities = { thinking = { supported = true, supported_efforts = ["low", "high"] } } },
  { id = "no-tools", capabilities = { tool_calling = false } },
]

[providers.beta]
default_protocol = "chat_completions"
base_url = "https://beta.example/v1"
api_key_env = "BETA_KEY"
models = ["worker-b", "sonnet"]
"#
}

fn loader(core_path: &Path, ws: Option<&Path>) -> ConfigLoader {
    ConfigLoader::new(
        ConfigOverrides {
            user_config_path: Some(core_path.to_owned()),
            working_directory: ws.map(Path::to_owned),
            ..Default::default()
        },
        Arc::new(
            MapEnv::new()
                .with_var("ALPHA_KEY", "a-secret")
                .with_var("BETA_KEY", "b-secret"),
        ),
    )
}

fn send_edit(
    bus: &BusHandle,
    revision: u64,
    edit: ModelConfigEdit,
) -> TestResult<vela_protocol::contracts::config::ConfiguredModels> {
    Ok(bus.send_command_wait(
        Envelope::new(TraceContext::new(), ConfigEditModels { revision, edit }),
        Duration::from_secs(2),
    )??)
}

fn query_models(bus: &BusHandle) -> TestResult<vela_protocol::contracts::config::ConfiguredModels> {
    Ok(bus.send_command_wait(
        Envelope::new(TraceContext::new(), ConfigGetModels),
        Duration::from_secs(2),
    )??)
}

fn assign(provider: &str, model: &str) -> DelegateRoleChange {
    DelegateRoleChange::Assign {
        provider: provider.to_owned(),
        model: model.to_owned(),
    }
}

fn file_snapshot(dir: &Path) -> TestResult<Vec<(String, String)>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_file()
            && let Some(name) = path.file_name().and_then(|n| n.to_str())
            && !path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
        {
            entries.push((name.to_owned(), std::fs::read_to_string(&path)?));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

#[test]
fn hybrid_activates_when_worker_is_configured_and_respects_precedence() -> TestResult {
    let dir = temp_dir()?;
    write(dir.path(), "providers.toml", base_providers())?;
    let core = write(
        dir.path(),
        "core.toml",
        "[core]\ndefault_model = \"alpha/opus\"\n",
    )?;
    let off = loader(&core, None).load()?;
    assert!(!off.hybrid.is_active());

    write(
        dir.path(),
        "core.toml",
        "[core]\ndefault_model = \"beta/sonnet\"\n\n[hybrid]\nmanager = \"alpha/opus\"\nworker = \"alpha/flash\"\n",
    )?;
    let active = loader(&core, None).load()?;
    assert!(active.hybrid.is_active());
    assert_eq!(active.resolve_profile(None)?.model_id, "opus:alpha");
    assert_eq!(
        active.hybrid.worker.as_ref().map(|r| r.model_id.as_str()),
        Some("flash:alpha")
    );
    assert!(off.diff_sections(&active).contains(&ConfigSection::Hybrid));

    // CLI override outranks [hybrid].manager while keeping worker active.
    let cli = ConfigLoader::new(
        ConfigOverrides {
            user_config_path: Some(core.clone()),
            default_model: Some("beta/sonnet".to_owned()),
            ..Default::default()
        },
        Arc::new(
            MapEnv::new()
                .with_var("ALPHA_KEY", "a")
                .with_var("BETA_KEY", "b"),
        ),
    )
    .load()?;
    assert_eq!(cli.resolve_profile(None)?.model_id, "sonnet:beta");
    assert!(cli.hybrid.is_active());

    // Project default_model also outranks user-global [hybrid].manager.
    let ws = dir.path().join("ws");
    write(
        &ws,
        ".vela/core.toml",
        "[core]\ndefault_model = \"beta/worker-b\"\n",
    )?;
    let ws_state = loader(&core, Some(&ws)).load()?;
    assert_eq!(ws_state.resolve_profile(None)?.model_id, "worker-b:beta");
    assert!(ws_state.hybrid.is_active());
    Ok(())
}

#[test]
fn hybrid_rejects_project_override_and_non_tool_calling_worker() -> TestResult {
    let dir = temp_dir()?;
    let ws = dir.path().join("ws");
    write(dir.path(), "providers.toml", base_providers())?;
    let core = write(
        dir.path(),
        "core.toml",
        "[core]\ndefault_model = \"alpha/opus\"\n",
    )?;
    write(
        &ws,
        ".vela/core.toml",
        "[hybrid]\nworker = \"beta/worker-b\"\n",
    )?;
    let err = loader(&core, Some(&ws))
        .load()
        .err()
        .ok_or("expected project hybrid override to fail")?;
    assert_eq!(err.location, "hybrid");

    write(
        dir.path(),
        "core.toml",
        "[hybrid]\nworker = \"alpha/no-tools\"\n",
    )?;
    let err = loader(&core, None)
        .load()
        .err()
        .ok_or("expected non-tool-calling worker to fail")?;
    assert_eq!(err.location, "hybrid.worker");
    Ok(())
}

#[test]
fn set_hybrid_roles_persists_clears_rebinds_and_exposes_thinking_capabilities() -> TestResult {
    let dir = temp_dir()?;
    write(dir.path(), "providers.toml", base_providers())?;
    let core = write(
        dir.path(),
        "core.toml",
        "[core]\ndefault_model = \"beta/sonnet\"\n\n[hybrid]\nmanager = \"beta/sonnet\"\nworker = \"alpha/flash\"\n",
    )?;
    let cfg_loader = loader(&core, None);
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _handle = spawn_config_module(&mut runtime, cfg_loader.clone(), cfg_loader.load()?)?;

    let updated = send_edit(
        &bus,
        query_models(&bus)?.revision,
        ModelConfigEdit::SetHybridRoles {
            manager: Some(("alpha".to_owned(), "opus".to_owned())),
            worker: assign("beta", "worker-b"),
        },
    )?;
    assert_eq!(updated.hybrid.worker.as_deref(), Some("beta/worker-b"));

    let cleared = send_edit(
        &bus,
        updated.revision,
        ModelConfigEdit::SetHybridRoles {
            manager: None,
            worker: DelegateRoleChange::Clear,
        },
    )?;
    assert!(cleared.hybrid.worker.is_none());
    let state_toml = std::fs::read_to_string(dir.path().join("state.toml"))?;
    assert!(state_toml.contains("worker = \"\""), "{state_toml}");
    assert!(
        state_toml.contains("configured_worker = \"alpha/flash\""),
        "{state_toml}"
    );

    // Re-assign worker to beta/worker-b, then remove beta -> rebinds to alpha/opus.
    let reassigned = send_edit(
        &bus,
        cleared.revision,
        ModelConfigEdit::SetHybridRoles {
            manager: None,
            worker: assign("beta", "worker-b"),
        },
    )?;
    let removed = send_edit(
        &bus,
        reassigned.revision,
        ModelConfigEdit::RemoveProvider {
            provider: "beta".to_owned(),
            replacement: Some(("alpha".to_owned(), "opus".to_owned())),
        },
    )?;
    assert_eq!(removed.hybrid.worker.as_deref(), Some("alpha/opus"));

    let snap = bus.send_command_wait(
        Envelope::new(TraceContext::new(), ConfigGetHybrid),
        Duration::from_secs(2),
    )??;
    assert_eq!(
        snap.worker.as_ref().map(|r| &r.thinking),
        Some(&ThinkingCapability::default())
    );
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn set_hybrid_roles_failure_leaves_no_partial_write_and_exposes_model_tiers() -> TestResult {
    let dir = temp_dir()?;
    write(dir.path(), "providers.toml", base_providers())?;
    let core = write(
        dir.path(),
        "core.toml",
        "[core]\ndefault_model = \"alpha/opus\"\n\n[hybrid]\nworker = \"alpha/flash\"\n",
    )?;
    write(
        dir.path(),
        "state.toml",
        "[thinking_efforts.alpha]\nflash = \"high\"\n",
    )?;
    let before_files = file_snapshot(dir.path())?;
    let cfg_loader = loader(&core, None);
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _handle = spawn_config_module(&mut runtime, cfg_loader.clone(), cfg_loader.load()?)?;

    for edit in [
        ModelConfigEdit::SetHybridRoles {
            manager: Some(("beta".to_owned(), "sonnet".to_owned())),
            worker: assign("alpha", "no-tools"),
        },
        ModelConfigEdit::SetHybridRoles {
            manager: Some(("alpha".to_owned(), "missing".to_owned())),
            worker: DelegateRoleChange::Clear,
        },
    ] {
        let rev = query_models(&bus)?.revision;
        let res = bus.send_command_wait(
            Envelope::new(
                TraceContext::new(),
                ConfigEditModels {
                    revision: rev,
                    edit,
                },
            ),
            Duration::from_secs(2),
        )?;
        assert!(res.is_err());
        assert_eq!(file_snapshot(dir.path())?, before_files);
    }

    let snap = bus.send_command_wait(
        Envelope::new(TraceContext::new(), ConfigGetHybrid),
        Duration::from_secs(2),
    )??;
    assert_eq!(
        snap.worker
            .as_ref()
            .map(|r| r.thinking.supported_efforts.as_slice()),
        Some([ThinkingEffort::Low, ThinkingEffort::High].as_slice())
    );
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}
