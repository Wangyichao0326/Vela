//! User-facing configuration, account declarations and program state are independent.
use std::fs;
use std::path::Path;
use std::sync::Arc;

use vela_config::{ConfigLoader, ConfigOverrides, MapEnv};
use vela_protocol::ThinkingEffort;

type Result = std::result::Result<(), Box<dyn std::error::Error>>;

fn loader(path: &Path) -> ConfigLoader {
    ConfigLoader::new(
        ConfigOverrides {
            user_config_path: Some(path.to_owned()),
            ..Default::default()
        },
        Arc::new(MapEnv::new()),
    )
}

#[test]
fn each_file_rejects_unsupported_fields() -> Result {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("core.toml");
    let loader = loader(&path);
    for (name, contents) in [
        ("core.toml", "[providers.work]\npreset='openai'"),
        ("core.toml", "[[models.presets]]\nid='openai'\nhidden=true"),
        ("core.toml", "[context]\ntool_disclosure_threshold=8"),
        ("core.toml", "[profiles.user]\nmanaged_by_vela=true"),
        (
            "providers.toml",
            "[providers.work]\npreset='openai'\nthinking_efforts={}",
        ),
        ("providers.toml", "[core]\npolicy_mode='full_auto'"),
        ("presets.toml", "[models]\nauto_update=false"),
        ("presets.toml", "[providers.x]\napi_key='test-secret'"),
        (
            "state.toml",
            "[policy]\nconfigured='interactive'\nmode='full_auto'",
        ),
        ("state.toml", "[providers.fake]\napi_key='test-secret'"),
    ] {
        fs::write(&path, "")?;
        let file = dir.path().join(name);
        fs::write(&file, contents)?;
        let err = loader.load().err().ok_or("accepted invalid input")?;
        assert_eq!(err.location, file.display().to_string());
        assert!(err.message.contains("unknown field"), "{err}");
        assert!(!err.message.contains("test-secret"));
        assert_eq!(fs::read_to_string(&file)?, contents);
        fs::remove_file(file)?;
    }
    Ok(())
}

#[test]
fn global_files_load_together_without_rewriting_user_settings() -> Result {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("core.toml");
    let main = "[core]\nlog_level='warn'\n[models]\nauto_update=false\n[profiles.editor]\nmodel_id='deepseek-v4-pro:work'\nsystem_prompt='manual'";
    fs::write(&path, main)?;
    fs::write(
        dir.path().join("providers.toml"),
        "[providers.work]\npreset='deepseek'\nmodels=['deepseek-v4-pro']",
    )?;
    fs::write(
        dir.path().join("presets.toml"),
        "[[models.presets]]\nid='openai'\nhidden=true",
    )?;
    let state = dir.path().join("state.toml");
    fs::write(
        &state,
        r#"
[profiles]
"vela-model:work/deepseek-v4-pro" = "deepseek-v4-pro:work"
[selection]
profile = "vela-model:work/deepseek-v4-pro"
[thinking_efforts.work]
deepseek-v4-pro = "high"
"#,
    )?;
    let loader = loader(&path);
    let config = loader.load()?;
    assert_eq!(
        config.core.default_profile.as_str(),
        "vela-model:work/deepseek-v4-pro"
    );
    assert_eq!(
        config.resolve_profile(None)?.model_options.thinking_effort,
        Some(ThinkingEffort::High)
    );
    fs::remove_file(state)?;
    let config = loader.load()?;
    assert_eq!(config.core.default_profile.as_str(), "default");
    assert_eq!(
        config
            .resolve_profile(Some(&vela_protocol::ProfileId::new("editor")?))?
            .system_prompt,
        "manual"
    );
    assert_eq!(fs::read_to_string(path)?, main);
    Ok(())
}

#[test]
fn thinking_off_requires_explicit_support_and_round_trips_separately_from_default() -> Result {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("core.toml");
    let loader = loader(&path);
    fs::write(
        &path,
        "[profiles.default]\nmodel_id='custom:work'\nmodel_options={thinking_effort='off'}",
    )?;
    let accounts = dir.path().join("providers.toml");
    let provider = |efforts: &str| {
        format!(
            "[providers.work]\npreset='opencode-go'\nmodels=[{{id='custom',capabilities={{thinking={{supported=true,supported_efforts={efforts}}}}}}}]"
        )
    };
    for tiers in ["[]", "['low','high']"] {
        fs::write(&accounts, provider(tiers))?;
        let err = loader.load().err().ok_or("unsupported Off accepted")?;
        assert_eq!(
            err.location,
            "profiles.default.model_options.thinking_effort"
        );
    }
    fs::write(&accounts, provider("['off']"))?;
    let effort = || -> std::result::Result<_, Box<dyn std::error::Error>> {
        Ok(loader
            .load()?
            .resolve_profile(None)?
            .model_options
            .thinking_effort)
    };
    assert_eq!(effort()?, Some(ThinkingEffort::Off));
    for (value, expected) in [("default", None), ("off", Some(ThinkingEffort::Off))] {
        fs::write(
            dir.path().join("state.toml"),
            format!("[thinking_efforts.work]\ncustom='{value}'"),
        )?;
        assert_eq!(effort()?, expected);
    }
    Ok(())
}

#[test]
fn companions_are_global_only_and_follow_custom_filenames() -> Result {
    let dir = tempfile::tempdir()?;
    let project = dir.path().join("repo/.vela");
    fs::create_dir_all(&project)?;
    let path = dir.path().join("test.toml");
    fs::write(&path, "[core]\ndefault_model='local/chat'")?;
    fs::write(
        dir.path().join("test.toml.providers.toml"),
        "[providers.local]\npreset='openai'\nmodels=['chat']",
    )?;
    for name in ["providers.toml", "presets.toml", "state.toml"] {
        fs::write(project.join(name), "broken = [")?;
        fs::write(dir.path().join(name), "broken = [")?;
    }
    let overrides = ConfigOverrides {
        working_directory: Some(dir.path().join("repo")),
        ..Default::default()
    };
    let env = Arc::new(MapEnv::new().with_var("VELA_CORE_CONFIG", path.to_string_lossy()));
    let loader = ConfigLoader::new(overrides.clone(), env.clone());
    assert_eq!(loader.load()?.resolve_profile(None)?.model_id, "chat:local");
    fs::write(project.join("core.toml"), "[providers.from_repo]")?;
    assert!(loader.load().is_err());
    fs::write(dir.path().join("test.toml.state.toml"), "invalid =[")?;
    let ignored = ConfigLoader::new(
        ConfigOverrides {
            ignore_config_files: true,
            ..overrides
        },
        env,
    );
    assert!(ignored.load()?.providers.is_empty());
    Ok(())
}

#[test]
fn optional_core_file_and_rebuild_cover_all_user_files() -> Result {
    let dir = tempfile::tempdir()?;
    let config = dir.path().join("vela");
    fs::create_dir(&config)?;
    let env = MapEnv::new()
        .with_var("APPDATA", dir.path().to_string_lossy())
        .with_var("XDG_CONFIG_HOME", dir.path().to_string_lossy());
    let loader = ConfigLoader::new(ConfigOverrides::default(), Arc::new(env));
    fs::write(
        config.join("providers.toml"),
        "[providers.x]\npreset='openai'\nmodels=['a']",
    )?;
    fs::write(config.join("state.toml"), "[selection]\nmodel='x/a'")?;
    let initial = loader.load()?;
    assert_eq!(initial.core.policy_mode, None);
    assert_eq!(initial.resolve_profile(None)?.model_id, "a:x");
    fs::write(config.join("presets.toml"), "invalid = [")?;
    assert!(loader.load().is_err());
    let report = loader.rebuild_global_config()?;
    assert!(report.backup_path.is_none());
    assert_eq!(report.companion_backups.len(), 3);
    assert!(report.companion_backups.iter().all(|path| path.is_file()));
    let clean = loader.load()?;
    assert!(clean.providers.is_empty());
    assert_eq!(clean.core.policy_mode, None);
    Ok(())
}
