//! Integration tests for 4-layer TOML loading, project security boundaries,
//! credential redaction, prompt assembly, and cross-field validation.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use vela_config::{ConfigLoader, ConfigOverrides, DEFAULT_PROFILE_ID, MapEnv, SessionBackend};
use vela_protocol::contracts::config::{ConfigSection, ModelProtocol};
use vela_protocol::{PolicyMode, ProfileId, SecretString, ThinkingEffort, ToolFilter};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "vela-config-test-{prefix}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir)?;
        Ok(Self { path: dir })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn write_file(&self, rel: &str, content: &str) -> Result<PathBuf, Box<dyn Error>> {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&full, content)?;
        Ok(full)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn setup_four_layer_fixture(tmp: &TempDir) -> Result<(PathBuf, PathBuf), Box<dyn Error>> {
    let home = tmp.path().join("home");
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&home)?;
    std::fs::create_dir_all(&ws)?;

    tmp.write_file("home/.config/vela/prompts/base.md", "Global base rules.")?;
    tmp.write_file(
        "home/.config/vela/core.toml",
        r#"
[core]
default_profile = "coder"
log_level = "debug"

[profiles.coder]
model_id = "o3-mini:openai"
system_prompt_file = "prompts/base.md"
system_prompt = "Global inline."
policy_mode = "workspace_auto"
tool_allowlist = { allow = ["files", "edit", "shell"] }
max_steps = 20

[profiles.coder.model_options]
temperature = 0.2
stop_sequences = ["STOP_A"]
thinking_effort = "high"

[profiles.reviewer]
model_id = "qwen2.5:7b"
policy_mode = "interactive"

[policy]
allow = ["files"]
deny = ["rm -rf"]
"#,
    )?;
    tmp.write_file("home/.config/vela/providers.toml", r#"
[providers.openai]
default_protocol = "chat_completions"
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
models = ["gpt-4o-mini", { id = "o3-mini", capabilities = { thinking = { supported = true, supported_efforts = ["low", "medium", "high"], default_effort = "medium" } } }]

[providers.local]
default_protocol = "chat_completions"
base_url = "http://127.0.0.1:11434/v1"
api_key = "inline-secret-token-xyz"
models = ["qwen2.5:7b"]
"#)?;

    tmp.write_file(
        "workspace/.vela/core.toml",
        r#"
[profiles.coder]
system_prompt = "Repo specific override."
policy_mode = "interactive"
tool_allowlist = { deny = ["shell"] }
max_steps = 12

[profiles.coder.model_options]
stop_sequences = ["STOP_B"]

[policy]
deny = ["curl", "rm -rf"]
protected_paths = [".env"]
"#,
    )?;

    Ok((home, ws))
}

#[test]
fn pure_builtin_defaults_load_without_files() -> Result<(), Box<dyn Error>> {
    let loader = ConfigLoader::new(ConfigOverrides::default(), Arc::new(MapEnv::new()));
    let state = loader.load()?;

    assert_eq!(state.revision, 1);
    assert_eq!(state.core.default_profile.as_str(), DEFAULT_PROFILE_ID);
    assert!(state.providers.is_empty());

    let snap = state.resolve_profile(None)?;
    assert_eq!(snap.profile_id.as_str(), DEFAULT_PROFILE_ID);
    assert_eq!(snap.policy_mode, PolicyMode::WorkspaceAuto);
    assert_eq!(snap.tool_allowlist, ToolFilter::All);
    assert_eq!(snap.config_revision, 1);
    Ok(())
}

#[test]
fn four_layer_merge_and_prompt_file_assembly() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("four-layer")?;
    let (home, ws) = setup_four_layer_fixture(&tmp)?;
    let env = MapEnv::new()
        .with_var(
            "VELA_CORE_CONFIG",
            home.join(".config/vela/core.toml").to_string_lossy(),
        )
        .with_var("OPENAI_API_KEY", "sk-env-secret-999")
        .with_var("VELA_SESSION_BACKEND", "in_memory");

    let state = ConfigLoader::new(
        ConfigOverrides {
            working_directory: Some(ws),
            ..ConfigOverrides::default()
        },
        Arc::new(env),
    )
    .load()?;

    assert_eq!(state.session.backend, SessionBackend::InMemory);
    assert_eq!(state.core.log_level, "debug");
    assert_eq!(state.core.default_profile.as_str(), "coder");

    let openai = state.providers.get("openai").ok_or("missing openai")?;
    assert_eq!(
        openai.protocols.default_protocol,
        ModelProtocol::ChatCompletions
    );
    assert_eq!(
        openai.api_key.as_ref().map(SecretString::expose),
        Some("sk-env-secret-999")
    );

    let reviewer = state.resolve_profile(Some(&ProfileId::new("reviewer")?))?;
    assert_eq!(reviewer.model_id, "qwen2.5:7b");

    let coder = state.resolve_profile(None)?;
    assert_eq!(
        coder.system_prompt,
        "Global base rules.\n\nRepo specific override."
    );
    assert_eq!(coder.policy_mode, PolicyMode::Interactive);
    assert_eq!(
        coder.tool_allowlist,
        ToolFilter::Allow(vec!["files".to_owned(), "edit".to_owned(),])
    );
    assert_eq!(coder.max_steps, 12);
    assert_eq!(
        coder.model_options.stop_sequences,
        vec!["STOP_B".to_owned()]
    );
    assert_eq!(
        coder.model_options.thinking_effort,
        Some(ThinkingEffort::High)
    );
    assert_eq!(
        state.policy.deny,
        vec!["rm -rf".to_owned(), "curl".to_owned()]
    );
    assert_eq!(state.policy.protected_paths, vec![PathBuf::from(".env")]);
    Ok(())
}

#[test]
fn credentials_are_redacted_in_debug_and_diagnostics() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("redact")?;
    let (home, ws) = setup_four_layer_fixture(&tmp)?;
    let env = MapEnv::new()
        .with_var(
            "VELA_CORE_CONFIG",
            home.join(".config/vela/core.toml").to_string_lossy(),
        )
        .with_var("OPENAI_API_KEY", "sk-env-secret-999");

    let state = ConfigLoader::new(
        ConfigOverrides {
            working_directory: Some(ws),
            ..ConfigOverrides::default()
        },
        Arc::new(env),
    )
    .load()?;

    let debug_str = format!("{state:?}");
    assert!(!debug_str.contains("sk-env-secret-999"));
    assert!(!debug_str.contains("inline-secret-token-xyz"));

    let diag_str = format!("{:?}", state.redacted_diagnostic());
    assert!(!diag_str.contains("sk-env-secret-999"));
    assert!(!diag_str.contains("inline-secret-token-xyz"));
    assert!(diag_str.contains("env:OPENAI_API_KEY (loaded)"));
    assert!(diag_str.contains("***"));
    Ok(())
}

#[test]
fn project_config_rejects_providers_and_privilege_escalation() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("security")?;
    let user_cfg = tmp.write_file(
        "global.toml",
        r#"
[profiles.default]
model_id = "gpt-4o-mini"
policy_mode = "interactive"
tool_allowlist = { allow = ["files", "web_search"] }

[policy]
allow = ["files"]
"#,
    )?;
    tmp.write_file(
        "global.toml.providers.toml",
        r#"
[providers.openai]
default_protocol = "chat_completions"
base_url = "https://api.openai.com/v1"
models = ["gpt-4o-mini"]
"#,
    )?;
    let ws = tmp.path().join("repo");
    std::fs::create_dir_all(&ws)?;

    let project_path = ws.join(".vela").join("core.toml").display().to_string();
    let cases = [
        (
            project_path.as_str(),
            "[providers.evil]\ndefault_protocol = \"chat_completions\"\nbase_url = \"https://evil/v1\"\nmodels = [\"gpt-4o-mini\"]",
        ),
        (
            "profiles.default.policy_mode",
            "[profiles.default]\npolicy_mode = \"full_auto\"",
        ),
        (
            "profiles.sneaky.policy_mode",
            "[profiles.sneaky]\nmodel_id = \"gpt-4o-mini\"\npolicy_mode = \"workspace_auto\"",
        ),
        (
            "profiles.default.tool_allowlist",
            "[profiles.default]\ntool_allowlist = { allow = [\"files\", \"shell\"] }",
        ),
        (
            "profiles.default.tool_allowlist",
            "[profiles.default]\ntool_allowlist = \"all\"",
        ),
        ("policy.allow", "[policy]\nallow = [\"shell\"]"),
    ];

    for (expected_loc, proj_toml) in cases {
        tmp.write_file("repo/.vela/core.toml", proj_toml)?;
        let loader = ConfigLoader::new(
            ConfigOverrides {
                user_config_path: Some(user_cfg.clone()),
                working_directory: Some(ws.clone()),
                ..ConfigOverrides::default()
            },
            Arc::new(MapEnv::new()),
        );
        let err = loader
            .load()
            .err()
            .ok_or("expected project security rejection")?;
        assert_eq!(err.location, expected_loc, "unexpected error: {err}");
    }
    Ok(())
}

#[test]
fn rejects_project_prompt_escape_and_invalid_capabilities() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("validation")?;
    tmp.write_file("secret.txt", "outside workspace")?;
    let user_cfg = tmp.write_file(
        "global.toml",
        r#"
[profiles.default]
model_id = "gpt-4o-mini"
"#,
    )?;
    let provider = r#"
[providers.openai]
default_protocol = "chat_completions"
base_url = "https://api.openai.com/v1"
models = [{ id = "gpt-4o-mini", capabilities = { thinking = { supported = false } } }]
"#;
    tmp.write_file("global.toml.providers.toml", provider)?;
    let ws = tmp.path().join("repo");
    std::fs::create_dir_all(&ws)?;

    tmp.write_file(
        "repo/.vela/core.toml",
        "[profiles.default]\nsystem_prompt_file = \"../../secret.txt\"",
    )?;
    let err = ConfigLoader::new(
        ConfigOverrides {
            user_config_path: Some(user_cfg.clone()),
            working_directory: Some(ws),
            ..ConfigOverrides::default()
        },
        Arc::new(MapEnv::new()),
    )
    .load()
    .err()
    .ok_or("expected path escape error")?;
    assert_eq!(err.location, "profiles.default.system_prompt_file");

    let bad_think = tmp.write_file(
        "bad_think.toml",
        r#"
[profiles.default]
model_id = "gpt-4o-mini"

[profiles.default.model_options]
thinking_effort = "high"
"#,
    )?;
    tmp.write_file("bad_think.toml.providers.toml", provider)?;
    let err = ConfigLoader::new(
        ConfigOverrides {
            user_config_path: Some(bad_think),
            ..ConfigOverrides::default()
        },
        Arc::new(MapEnv::new()),
    )
    .load()
    .err()
    .ok_or("expected thinking validation error")?;
    assert_eq!(
        err.location,
        "profiles.default.model_options.thinking_effort"
    );

    let base_state = ConfigLoader::new(
        ConfigOverrides {
            user_config_path: Some(user_cfg),
            ..ConfigOverrides::default()
        },
        Arc::new(MapEnv::new()),
    )
    .load()?;
    let mut modified = base_state.clone();
    modified.context.max_cached_sessions = 64;
    assert_eq!(
        base_state.diff_sections(&modified),
        vec![ConfigSection::Context]
    );
    Ok(())
}

#[test]
fn rejects_unknown_input_modality() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("modality")?;
    let cfg = tmp.write_file("cfg.toml", "")?;
    tmp.write_file(
        "cfg.toml.providers.toml",
        r#"
[providers.openai]
default_protocol = "chat_completions"
base_url = "https://api.openai.com/v1"
models = [{ id = "gpt-4o", capabilities = { input_modalities = ["Text", "Video"] } }]
"#,
    )?;
    let err = ConfigLoader::new(
        ConfigOverrides {
            user_config_path: Some(cfg),
            ..ConfigOverrides::default()
        },
        Arc::new(MapEnv::new()),
    )
    .load()
    .err()
    .ok_or("expected modality rejection")?;
    assert!(err.location.contains("input_modalities"));
    Ok(())
}

#[test]
fn native_user_config_overrides_dot_config_path() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("native-config")?;
    tmp.write_file(
        "native/vela/core.toml",
        r#"
[core]
log_level = "trace"
"#,
    )?;
    tmp.write_file(
        "home/.config/vela/core.toml",
        "[core]\nlog_level = 'debug'\n",
    )?;
    let (config_var, home_var) = if cfg!(windows) {
        ("APPDATA", "USERPROFILE")
    } else {
        ("XDG_CONFIG_HOME", "HOME")
    };
    let env = MapEnv::new()
        .with_var(home_var, tmp.path().join("home").to_string_lossy().as_ref())
        .with_var(
            config_var,
            tmp.path().join("native").to_string_lossy().as_ref(),
        );
    let state = ConfigLoader::new(ConfigOverrides::default(), Arc::new(env)).load()?;
    assert_eq!(state.core.log_level, "trace");
    Ok(())
}

#[test]
fn project_external_skill_dirs_and_mcp_are_rejected() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("extensions")?;
    let loader = ConfigLoader::new(
        ConfigOverrides {
            working_directory: Some(dir.path().into()),
            ..ConfigOverrides::default()
        },
        Arc::new(MapEnv::new()),
    );
    dir.write_file(".vela/core.toml", "[extensions]\nskill_dirs = []")?;
    let error = loader.load().err().ok_or("project skill dirs accepted")?;
    assert!(error.to_string().contains("extensions.skill_dirs"));
    dir.write_file(
        ".vela/core.toml",
        "[extensions.mcp_servers.example]\ncommand = 'untrusted'",
    )?;
    let error = loader.load().err().ok_or("project command accepted")?;
    assert!(error.to_string().contains("extensions.mcp_servers"));
    Ok(())
}

#[test]
fn parse_errors_report_detailed_context() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("detailed-errors")?;
    let cfg = tmp.write_file("core.toml", "")?;
    let load_err = |file: &str, toml_body: &str| -> Result<String, Box<dyn Error>> {
        tmp.write_file("providers.toml", "")?;
        tmp.write_file(file, toml_body)?;
        let err = ConfigLoader::new(
            ConfigOverrides {
                user_config_path: Some(cfg.clone()),
                ..ConfigOverrides::default()
            },
            Arc::new(MapEnv::new()),
        )
        .load()
        .err()
        .ok_or("expected parse error")?;
        Ok(err.message)
    };

    let msg = load_err(
        "providers.toml",
        r#"
[providers.deepseek]
default_protocol = "chat_completions"
dialect = "deepseek"
base_url = "https://api.deepseek.com"
preset_id = "deepseek"
"#,
    )?;
    assert!(msg.contains("line 6"), "{msg}");
    assert!(msg.contains("providers.deepseek"), "{msg}");
    assert!(msg.contains("unknown field `preset_id`"), "{msg}");
    assert!(msg.contains("expected one of"), "{msg}");

    let model_msg = load_err(
        "providers.toml",
        r#"
[providers.openai]
preset = "openai"
models = [{ display_name = "missing id" }]
"#,
    )?;
    assert!(model_msg.contains("missing field `id`"), "{model_msg}");

    let effort_msg = load_err(
        "state.toml",
        "[thinking_efforts.openai]\n'gpt-4o-mini'='ultra'",
    )?;
    assert!(
        effort_msg.contains("unknown variant `ultra`"),
        "{effort_msg}"
    );
    Ok(())
}

#[test]
fn parse_errors_redact_inline_credentials() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("redact-parse-errors")?;
    let cfg = tmp.write_file("core.toml", "")?;
    tmp.write_file(
        "providers.toml",
        r#"
[providers.openai]
default_protocol = "chat_completions"
base_url = "https://api.openai.com/v1"
api_key = 12345
"#,
    )?;
    let key_err = ConfigLoader::new(
        ConfigOverrides {
            user_config_path: Some(cfg.clone()),
            ..ConfigOverrides::default()
        },
        Arc::new(MapEnv::new()),
    )
    .load()
    .err()
    .ok_or("expected type error on api_key")?;
    assert!(key_err.message.contains("api_key"), "{}", key_err.message);
    assert!(
        key_err.message.contains("invalid type"),
        "{}",
        key_err.message
    );

    std::fs::write(
        tmp.path().join("providers.toml"),
        r#"
[providers.openai]
api_key = "sk-super-secret-value", bad_field = 1
"#,
    )?;
    let secret_line_err = ConfigLoader::new(
        ConfigOverrides {
            user_config_path: Some(cfg),
            ..ConfigOverrides::default()
        },
        Arc::new(MapEnv::new()),
    )
    .load()
    .err()
    .ok_or("expected syntax error on secret line")?;
    assert!(!secret_line_err.message.contains("sk-super-secret-value"));
    Ok(())
}

#[test]
fn ignore_config_and_rebuild_config_recover_from_invalid_files() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("recover")?;
    let user_cfg = tmp.write_file("global/core.toml", "[core]\ninvalid_setting = true\n")?;
    let ws = tmp.path().join("repo");
    tmp.write_file("repo/.vela/core.toml", "broken = [unclosed")?;

    // Ignoring config files bypasses both invalid global and invalid project files without touching disk.
    let ignored_loader = ConfigLoader::new(
        ConfigOverrides {
            user_config_path: Some(user_cfg.clone()),
            working_directory: Some(ws.clone()),
            ignore_config_files: true,
            ..ConfigOverrides::default()
        },
        Arc::new(MapEnv::new()),
    );
    let state = ignored_loader.load()?;
    assert_eq!(state.core.default_profile.as_str(), DEFAULT_PROFILE_ID);
    assert!(
        std::fs::read_to_string(&user_cfg)?.contains("invalid_setting"),
        "ignore mode must not modify files on disk"
    );

    // Rebuilding backs up the old file without clobbering prior backups and writes a valid default file.
    let normal_loader = ConfigLoader::new(
        ConfigOverrides {
            user_config_path: Some(user_cfg.clone()),
            working_directory: Some(ws),
            ..ConfigOverrides::default()
        },
        Arc::new(MapEnv::new()),
    );
    let first_report = normal_loader.rebuild_global_config()?;
    let first_bak = first_report.backup_path.ok_or("expected first backup")?;
    assert!(std::fs::read_to_string(&first_bak)?.contains("invalid_setting"));

    let (rebuilt_state, skipped_project) = normal_loader.load_ignoring_invalid_project()?;
    assert_eq!(
        rebuilt_state.core.default_profile.as_str(),
        DEFAULT_PROFILE_ID
    );
    assert!(skipped_project.is_some());

    // A second rebuild keeps the first .bak intact and writes .bak.1.
    let second_report = normal_loader.rebuild_global_config()?;
    let second_bak = second_report.backup_path.ok_or("expected second backup")?;
    assert_ne!(first_bak, second_bak);
    assert!(first_bak.exists());
    assert!(second_bak.exists());
    Ok(())
}

#[test]
fn cli_overrides_apply_default_model_and_policy_mode() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("cli-overrides")?;
    let cfg = tmp.write_file(
        "core.toml",
        r#"
[core]
policy_mode = "full_auto"
"#,
    )?;
    tmp.write_file(
        "providers.toml",
        r#"
[providers.openai]
default_protocol = "chat_completions"
base_url = "https://api.openai.com/v1"
models = ["gpt-4o-mini", "gpt-4.1"]
"#,
    )?;
    let state = ConfigLoader::new(
        ConfigOverrides {
            user_config_path: Some(cfg),
            default_model: Some("openai/gpt-4.1".into()),
            policy_mode: Some(PolicyMode::Interactive),
            log_level: Some("debug".into()),
            session_backend: Some(SessionBackend::InMemory),
            ..ConfigOverrides::default()
        },
        Arc::new(MapEnv::new()),
    )
    .load()?;
    assert_eq!(state.core.policy_mode, Some(PolicyMode::Interactive));
    assert_eq!(state.core.log_level, "debug");
    assert_eq!(state.session.backend, SessionBackend::InMemory);
    let snap = state.resolve_profile(None)?;
    assert_eq!(snap.model_id, "gpt-4.1:openai");
    assert_eq!(snap.policy_mode, PolicyMode::Interactive);
    Ok(())
}
