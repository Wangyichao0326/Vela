//! Integration tests for `[hybrid]` configuration, validation, precedence,
//! `state.toml` role persistence, baseline invalidation, and provider removal.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use vela_bus::{BusHandle, BusRuntime};
use vela_config::{ConfigLoader, ConfigOverrides, MapEnv, spawn_config_module};
use vela_protocol::contracts::config::{
    ConfigEditModels, ConfigGetHybrid, ConfigGetModels, ConfigSection, DelegateRole,
    ModelConfigEdit,
};
use vela_protocol::{Envelope, ThinkingEffort, TraceContext};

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
  { id = "flash-eye", capabilities = { thinking = { supported = true, supported_efforts = ["low", "high"] } } },
  { id = "no-tools", capabilities = { tool_calling = false } },
]

[providers.beta]
default_protocol = "chat_completions"
base_url = "https://beta.example/v1"
api_key_env = "BETA_KEY"
models = ["flash-hand", "sonnet"]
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

#[test]
fn hybrid_role_combinations_work_as_specified() -> TestResult {
    let dir = temp_dir()?;
    write(dir.path(), "providers.toml", base_providers())?;
    let core = write(
        dir.path(),
        "core.toml",
        "[core]\ndefault_model = \"alpha/opus\"\n",
    )?;

    let off = loader(&core, None).load()?;
    assert!(!off.hybrid.is_active() && !off.hybrid.has_hand());

    write(
        dir.path(),
        "core.toml",
        "[hybrid]\neye = \"alpha/flash-eye\"\nhand = \"beta/flash-hand\"\n",
    )?;
    let full = loader(&core, None).load()?;
    assert!(full.hybrid.is_active() && full.hybrid.has_hand() && !full.hybrid.eye_reuses_hand);
    assert_eq!(
        full.hybrid.eye.as_ref().map(|r| r.model_id.as_str()),
        Some("flash-eye:alpha")
    );

    write(
        dir.path(),
        "core.toml",
        "[hybrid]\neye = \"alpha/flash-eye\"\n",
    )?;
    let eye_only = loader(&core, None).load()?;
    assert!(eye_only.hybrid.is_active() && !eye_only.hybrid.has_hand());
    assert!(!eye_only.hybrid.eye_reuses_hand);
    assert!(
        full.diff_sections(&eye_only)
            .contains(&ConfigSection::Hybrid)
    );
    Ok(())
}

#[test]
fn hybrid_hand_only_reuses_hand_and_brain_precedence_matches_spec() -> TestResult {
    let dir = temp_dir()?;
    write(dir.path(), "providers.toml", base_providers())?;
    let core = write(
        dir.path(),
        "core.toml",
        "[core]\ndefault_model = \"beta/sonnet\"\n\n[hybrid]\nbrain = \"alpha/opus\"\nhand = \"beta/flash-hand\"\n",
    )?;
    let state = loader(&core, None).load()?;
    assert!(state.hybrid.is_active() && state.hybrid.has_hand() && state.hybrid.eye_reuses_hand);
    assert_eq!(
        state.hybrid.eye.as_ref().map(|r| r.model_id.as_str()),
        Some("flash-hand:beta")
    );
    assert_eq!(state.resolve_profile(None)?.model_id, "opus:alpha");

    let cli_state = ConfigLoader::new(
        ConfigOverrides {
            user_config_path: Some(core),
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
    assert_eq!(cli_state.resolve_profile(None)?.model_id, "sonnet:beta");
    Ok(())
}

#[test]
fn hybrid_rejects_project_override_and_non_tool_calling_models() -> TestResult {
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
        "[hybrid]\nhand = \"beta/flash-hand\"\n",
    )?;

    let err = loader(&core, Some(&ws))
        .load()
        .err()
        .ok_or("expected project hybrid override to fail")?;
    assert_eq!(err.location, "hybrid");

    write(
        dir.path(),
        "core.toml",
        "[hybrid]\nhand = \"alpha/no-tools\"\n",
    )?;
    let err = loader(&core, None)
        .load()
        .err()
        .ok_or("expected non-tool-calling model to fail")?;
    assert_eq!(err.location, "hybrid.hand");
    Ok(())
}

#[test]
fn project_default_model_outranks_the_user_global_brain_pointer() -> TestResult {
    let dir = temp_dir()?;
    let ws = dir.path().join("ws");
    write(dir.path(), "providers.toml", base_providers())?;
    let core = write(
        dir.path(),
        "core.toml",
        "[core]\ndefault_model = \"beta/sonnet\"\n\n[hybrid]\nbrain = \"alpha/opus\"\neye = \"alpha/flash-eye\"\nhand = \"beta/flash-hand\"\n",
    )?;
    assert_eq!(
        loader(&core, None).load()?.resolve_profile(None)?.model_id,
        "opus:alpha"
    );

    write(
        &ws,
        ".vela/core.toml",
        "[core]\ndefault_model = \"beta/flash-hand\"\n",
    )?;
    let state = loader(&core, Some(&ws)).load()?;
    assert_eq!(state.resolve_profile(None)?.model_id, "flash-hand:beta");
    // The workspace only pins the default model; hybrid delegation stays active.
    assert!(state.hybrid.is_active() && state.hybrid.has_hand());
    Ok(())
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

#[test]
fn set_delegate_role_persists_clears_invalidates_and_rebinds_on_remove() -> TestResult {
    let dir = temp_dir()?;
    write(dir.path(), "providers.toml", base_providers())?;
    let core = write(
        dir.path(),
        "core.toml",
        "[core]\ndefault_model = \"alpha/opus\"\n\n[hybrid]\neye = \"alpha/flash-eye\"\n",
    )?;
    let cfg_loader = loader(&core, None);
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _handle = spawn_config_module(&mut runtime, cfg_loader.clone(), cfg_loader.load()?)?;

    let models = query_models(&bus)?;
    assert_eq!(models.hybrid.eye.as_deref(), Some("alpha/flash-eye"));
    let updated = send_edit(
        &bus,
        models.revision,
        ModelConfigEdit::SetThinking {
            provider: "alpha".to_owned(),
            model: "flash-eye".to_owned(),
            effort: Some(ThinkingEffort::Low),
            make_default: false,
        },
    )?;
    let updated = send_edit(
        &bus,
        updated.revision,
        ModelConfigEdit::SetDelegateRole {
            role: DelegateRole::Hand,
            route: Some(("beta".to_owned(), "flash-hand".to_owned())),
        },
    )?;
    let snap = bus.send_command_wait(
        Envelope::new(TraceContext::new(), ConfigGetHybrid),
        Duration::from_secs(2),
    )??;
    assert_eq!(
        snap.eye.as_ref().and_then(|r| r.thinking_effort),
        Some(ThinkingEffort::Low)
    );
    let cleared = send_edit(
        &bus,
        updated.revision,
        ModelConfigEdit::SetDelegateRole {
            role: DelegateRole::Eye,
            route: None,
        },
    )?;
    assert!(cleared.hybrid.eye_reuses_hand);
    assert_eq!(cleared.hybrid.eye.as_deref(), Some("beta/flash-hand"));
    assert!(cfg_loader.load()?.hybrid.eye_reuses_hand);

    write(
        dir.path(),
        "core.toml",
        "[core]\ndefault_model = \"alpha/opus\"\n\n[hybrid]\neye = \"beta/sonnet\"\n",
    )?;
    let invalidated = cfg_loader.load()?;
    assert_eq!(
        invalidated.hybrid.eye.as_ref().map(|r| r.model_id.as_str()),
        Some("sonnet:beta")
    );
    let removed = send_edit(
        &bus,
        query_models(&bus)?.revision,
        ModelConfigEdit::RemoveProvider {
            provider: "beta".to_owned(),
            replacement: Some(("alpha".to_owned(), "opus".to_owned())),
        },
    )?;
    assert_eq!(removed.hybrid.eye.as_deref(), Some("alpha/opus"));
    assert_eq!(removed.hybrid.hand.as_deref(), Some("alpha/opus"));
    assert!(!removed.hybrid.eye_reuses_hand);
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn assigning_the_configured_baseline_route_writes_no_state_override() -> TestResult {
    let dir = temp_dir()?;
    write(dir.path(), "providers.toml", base_providers())?;
    let core = write(
        dir.path(),
        "core.toml",
        "[core]\ndefault_model = \"alpha/opus\"\n\n[hybrid]\neye = \"alpha/flash-eye\"\n",
    )?;
    let cfg_loader = loader(&core, None);
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _handle = spawn_config_module(&mut runtime, cfg_loader.clone(), cfg_loader.load()?)?;

    let models = query_models(&bus)?;
    let _ = send_edit(
        &bus,
        models.revision,
        ModelConfigEdit::SetDelegateRole {
            role: DelegateRole::Eye,
            route: Some(("alpha".to_owned(), "flash-eye".to_owned())),
        },
    )?;
    let state = std::fs::read_to_string(dir.path().join("state.toml")).unwrap_or_default();
    assert!(
        !state.contains("configured_eye") && !state.contains("[hybrid]"),
        "state.toml should not duplicate the core.toml baseline: {state}"
    );
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}
