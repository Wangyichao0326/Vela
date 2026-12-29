//! Transactional edits to user-global configuration.
//!
//! `storage` validates and saves the files together, `document` applies a single
//! edit, and `routes` checks that affected profiles still resolve to a model.

mod document;
mod routes;
mod storage;

#[cfg(test)]
use std::path::Path;

use vela_protocol::PolicyMode;
use vela_protocol::contracts::config::{
    ConfigReloadError, ModelConfigEdit, OPENROUTER_API_BASE_URL,
};

use crate::loader::ConfigLoader;
use crate::pipeline::reload_err;
use crate::state::ConfigState;

use document::edit_document;
use routes::verify_routes;
use storage::{Documents, apply_transaction};

#[cfg(test)]
pub(crate) fn apply(
    loader: &ConfigLoader,
    edit: &ModelConfigEdit,
) -> Result<ConfigState, ConfigReloadError> {
    apply_with_presets(
        loader,
        edit,
        &vela_protocol::contracts::config::ModelPresets::default(),
    )
}

pub(crate) fn apply_with_presets(
    loader: &ConfigLoader,
    edit: &ModelConfigEdit,
    presets: &vela_protocol::contracts::config::ModelPresets,
) -> Result<ConfigState, ConfigReloadError> {
    apply_transaction(
        loader,
        |doc, before| edit_document(doc, before, edit, presets),
        |before, candidate| verify_routes(before, candidate, edit),
    )
}

pub(crate) fn save_openrouter_api_key(
    loader: &ConfigLoader,
    api_key: &vela_protocol::SecretString,
) -> Result<ConfigState, ConfigReloadError> {
    use toml_edit::{Item, Table, value};

    apply_transaction(
        loader,
        |docs, _| {
            let providers = docs
                .providers
                .entry("providers")
                .or_insert_with(|| {
                    let mut table = Table::new();
                    table.set_implicit(true);
                    Item::Table(table)
                })
                .as_table_like_mut()
                .ok_or_else(|| reload_err("providers", "`providers` must be a TOML table"))?;
            let entry = providers
                .entry("openrouter")
                .or_insert_with(|| Item::Table(Table::new()))
                .as_table_like_mut()
                .ok_or_else(|| {
                    reload_err(
                        "providers.openrouter",
                        "`providers.openrouter` must be a TOML table",
                    )
                })?;
            if let Some(preset) = entry.get("preset").and_then(Item::as_str)
                && preset != "openrouter"
            {
                return Err(reload_err(
                    "providers.openrouter.preset",
                    "refusing to save an OpenRouter API key into a provider using another preset",
                ));
            }
            if !entry.contains_key("preset") && !entry.contains_key("base_url") {
                entry.insert("preset", value("openrouter"));
            }
            entry.remove("api_key_env");
            entry.remove("oauth");
            entry.insert("api_key", value(api_key.expose()));
            Ok(())
        },
        |_, candidate| {
            let provider = candidate.providers.get("openrouter").ok_or_else(|| {
                reload_err(
                    "providers.openrouter",
                    "OpenRouter provider was not created",
                )
            })?;
            if provider.base_url.trim_end_matches('/') != OPENROUTER_API_BASE_URL {
                return Err(reload_err(
                    "providers.openrouter.base_url",
                    "refusing to save an OpenRouter API key for a non-OpenRouter endpoint",
                ));
            }
            Ok(())
        },
    )
}

pub(crate) fn apply_policy_mode(
    loader: &ConfigLoader,
    mode: PolicyMode,
) -> Result<ConfigState, ConfigReloadError> {
    apply_transaction(
        loader,
        |docs, _| document::set_policy_mode(docs, mode),
        |_, _| Ok(()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use crate::{ConfigOverrides, MapEnv};
    use vela_protocol::contracts::config::{
        CustomModel, ModelProtocol, PresetSyncStatus, ProtocolDialect, ProviderCredential,
        ProviderProtocols,
    };
    use vela_protocol::{Modality, ThinkingCapability, ThinkingEffort};

    fn loader(path: &Path) -> ConfigLoader {
        ConfigLoader::new(
            ConfigOverrides {
                user_config_path: Some(path.to_owned()),
                ..Default::default()
            },
            Arc::new(MapEnv::new()),
        )
    }

    fn test_model(id: &str, efforts: &[ThinkingEffort]) -> CustomModel {
        CustomModel {
            id: id.into(),
            protocol: None,
            display_name: None,
            context_window: None,
            image_input: false,
            tool_calling: true,
            thinking: ThinkingCapability {
                supported: !efforts.is_empty(),
                supported_efforts: efforts.to_vec(),
                default_effort: None,
            },
        }
    }

    #[test]
    fn custom_model_protocol_overrides_the_rule_after_reload()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("core.toml");
        std::fs::write(&path, "")?;
        std::fs::write(
            dir.path().join("providers.toml"),
            "[providers.gateway]\npreset='commandcode'",
        )?;
        let loader = loader(&path);
        let mut model = test_model("claude-haiku-5-5", &[ThinkingEffort::Minimal]);
        model.protocol = Some(ModelProtocol::ChatCompletions);
        apply(
            &loader,
            &ModelConfigEdit::AddModels {
                provider: "gateway".into(),
                models: vec![test_model("claude-new", &[ThinkingEffort::Max]), model],
            },
        )?;
        let state = loader.load()?;
        let models = &state.providers["gateway"].models;
        assert_eq!(models[0].protocol, ModelProtocol::Messages);
        assert!(models[0].capabilities.preserve_thinking);
        assert_eq!(models[1].protocol, ModelProtocol::ChatCompletions);
        assert!(!models[1].capabilities.preserve_thinking);
        assert_eq!(
            models[1].capabilities.thinking.supported_efforts,
            [ThinkingEffort::Minimal]
        );
        Ok(())
    }

    #[test]
    fn deepseek_preset_preserves_vision_and_reasoning_after_reload()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("core.toml");
        std::fs::write(&path, "")?;
        let loader = loader(&path);
        apply(
            &loader,
            &ModelConfigEdit::AddProvider {
                name: "deepseek".into(),
                protocols: crate::pipeline::presets::available("deepseek")?
                    .ok_or("missing preset")?
                    .protocols
                    .clone(),
                base_url: "https://example.org".into(),
                credential: ProviderCredential::Environment("DEEPSEEK_API_KEY".into()),
                preset_id: Some("deepseek".into()),
            },
        )?;
        let mut model = test_model(
            "deepseek-flash",
            &[ThinkingEffort::Low, ThinkingEffort::Max],
        );
        model.image_input = true;
        let id = model.id.clone();
        let state = apply(
            &loader,
            &ModelConfigEdit::AddModels {
                provider: "deepseek".into(),
                models: vec![model],
            },
        )?;
        assert_eq!(
            state.providers["deepseek"].protocols.dialect,
            ProtocolDialect::DeepSeek
        );
        assert!(
            state.providers["deepseek"].models[0]
                .capabilities
                .preserve_thinking
        );
        let state = apply(
            &loader,
            &ModelConfigEdit::SetThinking {
                provider: "deepseek".into(),
                model: id.clone(),
                effort: Some(ThinkingEffort::Max),
                make_default: false,
            },
        )?;
        assert!(
            state
                .profiles
                .values()
                .any(|profile| profile.model_id == format!("{id}:deepseek")
                    && profile.model_options.thinking_effort == Some(ThinkingEffort::Max))
        );
        let reloaded = loader.load()?;
        let provider = &reloaded.providers["deepseek"];
        assert_eq!(provider.protocols.dialect, ProtocolDialect::DeepSeek);
        assert_eq!(provider.models[0].id, "deepseek-flash");
        let view = reloaded.configured_models(Arc::default(), PresetSyncStatus::default());
        let summary = &view.providers["deepseek"];
        assert_eq!(
            summary.protocol_for("deepseek-v4-pro", None),
            ModelProtocol::Responses
        );
        assert_eq!(
            summary.protocol_for("deepseek-flash", None),
            ModelProtocol::ChatCompletions
        );
        assert_eq!(
            provider.models[0].capabilities.input_modalities,
            [Modality::Text, Modality::Image]
        );
        Ok(())
    }

    #[test]
    fn native_presets_persist_protocol_and_keep_replay_enabled()
    -> Result<(), Box<dyn std::error::Error>> {
        for (name, protocol) in [
            ("anthropic", ModelProtocol::Messages),
            ("gemini", ModelProtocol::GenerateContent),
        ] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("core.toml");
            std::fs::write(&path, "")?;
            let loader = loader(&path);
            apply(
                &loader,
                &ModelConfigEdit::AddProvider {
                    name: name.into(),
                    protocols: ProviderProtocols::single(protocol),
                    base_url: "https://example.org".into(),
                    credential: ProviderCredential::None,
                    preset_id: Some(name.into()),
                },
            )?;
            apply(
                &loader,
                &ModelConfigEdit::AddModels {
                    provider: name.into(),
                    models: vec![test_model("native", &[])],
                },
            )?;
            let state = loader.load()?;
            let provider = &state.providers[name];
            assert_eq!(provider.protocols.default_protocol, protocol);
            assert!(provider.models[0].capabilities.preserve_thinking);
        }
        Ok(())
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn preset_add_select_effort_remove_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("core.toml");
        std::fs::write(&path, "# user comment\n")?;
        let loader = loader(&path);
        let empty = apply(
            &loader,
            &ModelConfigEdit::AddProvider {
                name: "account".into(),
                protocols: crate::pipeline::presets::available("openai")?
                    .ok_or("missing preset")?
                    .protocols
                    .clone(),
                base_url: "https://example.org/v1".into(),
                credential: ProviderCredential::Environment("MISSING_KEY".into()),
                preset_id: Some("openai".into()),
            },
        )?;
        assert_eq!(empty.providers["account"].models.len(), 0);
        let model = test_model("gpt-5.4-mini", &[ThinkingEffort::Low, ThinkingEffort::High]);
        let id = model.id.clone();
        let after = apply(
            &loader,
            &ModelConfigEdit::AddModels {
                provider: "account".into(),
                models: vec![model],
            },
        )?;
        assert_eq!(after.providers["account"].models.len(), 1);
        assert!(
            after
                .profiles
                .values()
                .any(|profile| profile.model_id == format!("{id}:account"))
        );
        let after = apply(
            &loader,
            &ModelConfigEdit::SetThinking {
                provider: "account".into(),
                model: id.clone(),
                effort: Some(ThinkingEffort::High),
                make_default: false,
            },
        )?;
        assert!(
            after
                .profiles
                .values()
                .filter(|profile| profile.model_id == format!("{id}:account"))
                .all(|profile| profile.model_options.thinking_effort == Some(ThinkingEffort::High))
        );
        assert!(
            loader
                .load()?
                .profiles
                .values()
                .any(|profile| profile.model_options.thinking_effort == Some(ThinkingEffort::High))
        );
        let before_failed_edit = std::fs::read_to_string(&path)?;
        let saved_path = dir.path().join("state.toml");
        let before_state = std::fs::read_to_string(&saved_path)?;
        assert!(
            apply(
                &loader,
                &ModelConfigEdit::SetThinking {
                    provider: "account".into(),
                    model: id,
                    effort: Some(ThinkingEffort::Max),
                    make_default: false,
                }
            )
            .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path)?, before_failed_edit);
        assert_eq!(std::fs::read_to_string(&saved_path)?, before_state);
        let after = apply(
            &loader,
            &ModelConfigEdit::RemoveProvider {
                provider: "account".into(),
                replacement: None,
            },
        )?;
        assert!(after.providers.is_empty());
        assert!(std::fs::read_to_string(&path)?.contains("# user comment"));
        Ok(())
    }

    #[test]
    fn user_profile_prevents_provider_removal_without_replacement()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("core.toml");
        std::fs::write(
            &path,
            r#"
[profiles.user]
model_id = "one"
system_prompt = "keep"
"#,
        )?;
        std::fs::write(
            path.with_file_name("providers.toml"),
            r#"
[providers.old]
default_protocol = "chat_completions"
base_url = "https://example.invalid/v1"
models = ["one", "second"]
"#,
        )?;
        let loader = loader(&path);
        let after = apply(
            &loader,
            &ModelConfigEdit::EnsureProfile {
                provider: "old".into(),
                model: "second".into(),
            },
        )?;
        assert!(
            after
                .profiles
                .values()
                .any(|profile| profile.model_id == "second:old")
        );
        assert!(
            apply(
                &loader,
                &ModelConfigEdit::RemoveProvider {
                    provider: "old".into(),
                    replacement: None
                }
            )
            .is_err()
        );
        assert!(loader.load()?.providers.contains_key("old"));
        Ok(())
    }

    #[test]
    fn empty_user_configuration_can_start_with_provider_without_model()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("vela").join("core.toml");
        let explicit_loader = ConfigLoader::new(
            ConfigOverrides::default(),
            Arc::new(MapEnv::new().with_var("VELA_CORE_CONFIG", path.to_string_lossy())),
        );
        // An explicitly configured path is required to exist, just as at startup.
        assert!(explicit_loader.load().is_err());
        let path = dir.path().join("core.toml");
        std::fs::write(&path, "")?;
        let loader = loader(&path);
        let state = apply(
            &loader,
            &ModelConfigEdit::AddProvider {
                name: "empty".into(),
                protocols: crate::pipeline::presets::available("ollama")?
                    .ok_or("missing preset")?
                    .protocols
                    .clone(),
                base_url: "http://localhost:11434/v1".into(),
                credential: ProviderCredential::None,
                preset_id: Some("ollama".into()),
            },
        )?;
        assert_eq!(
            state.profiles[&state.core.default_profile].model_id,
            "default"
        );
        assert_eq!(state.providers["empty"].models.len(), 0);
        Ok(())
    }

    #[test]
    fn unqualified_profile_stays_on_original_provider_after_duplicate_id()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("core.toml");
        std::fs::write(
            &path,
            r#"
[profiles.custom]
model_id = "shared"
system_prompt = "keep me"
"#,
        )?;
        std::fs::write(
            path.with_file_name("providers.toml"),
            r#"
[providers.old]
default_protocol = "chat_completions"
base_url = "https://example.invalid/v1"
models = ["shared"]
[providers.new]
default_protocol = "chat_completions"
base_url = "https://other.invalid/v1"
"#,
        )?;
        let loader = loader(&path);
        let spec = test_model("shared", &[]);
        let state = apply(
            &loader,
            &ModelConfigEdit::AddModels {
                provider: "new".into(),
                models: vec![spec],
            },
        )?;
        let custom = state
            .profiles
            .get(&vela_protocol::ProfileId::new("custom")?)
            .ok_or("custom profile missing")?;
        assert_eq!(custom.model_id, "shared:old");
        assert_eq!(custom.system_prompt, "keep me");
        assert_eq!(
            state.profiles[&state.core.default_profile].model_id,
            "shared:old"
        );
        Ok(())
    }

    #[test]
    fn builtin_default_keeps_its_route_on_add_and_moves_to_chosen_replacement()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("core.toml");
        std::fs::write(&path, "")?;
        std::fs::write(
            path.with_file_name("providers.toml"),
            r#"
[providers.a]
default_protocol = "chat_completions"
base_url = "https://a.invalid"
[providers.z]
default_protocol = "chat_completions"
base_url = "https://z.invalid"
models = ["original"]
"#,
        )?;
        let loader = loader(&path);
        let specs = ["first", "replacement"].map(|id| test_model(id, &[]));
        let state = apply(
            &loader,
            &ModelConfigEdit::AddModels {
                provider: "a".into(),
                models: specs.into(),
            },
        )?;
        assert_eq!(
            state.profiles[&state.core.default_profile].model_id,
            "original:z"
        );
        let saved = std::fs::read_to_string(&path)?;
        assert!(!saved.contains("z/original"));
        assert!(std::fs::read_to_string(dir.path().join("state.toml"))?.contains("z/original"));
        assert_eq!(loader.load()?, state);
        assert!(!saved.contains("[profiles.default]"));
        let state = apply(
            &loader,
            &ModelConfigEdit::RemoveProvider {
                provider: "z".into(),
                replacement: Some(("a".into(), "replacement".into())),
            },
        )?;
        assert_eq!(
            state.profiles[&state.core.default_profile].model_id,
            "replacement:a"
        );
        let state = apply(
            &loader,
            &ModelConfigEdit::RemoveProvider {
                provider: "a".into(),
                replacement: None,
            },
        )?;
        assert!(state.providers.is_empty());
        assert!(state.builtin_default);
        Ok(())
    }

    #[test]
    fn replacing_implicit_default_preserves_the_selected_profile()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let core = dir.path().join("core.toml");
        let settings = "[core]\ndefault_profile='editor'\n[profiles.editor]\nmodel_id='chat:z'";
        std::fs::write(&core, settings)?;
        std::fs::write(
            dir.path().join("providers.toml"),
            "[providers.a]\npreset='openai'\nmodels=['first']\n[providers.z]\npreset='openai'\nmodels=['chat','other']",
        )?;
        let loader = loader(&core);
        let state = apply(
            &loader,
            &ModelConfigEdit::RemoveProvider {
                provider: "a".into(),
                replacement: Some(("z".into(), "other".into())),
            },
        )?;
        assert_eq!(state.core.default_profile.as_str(), "editor");
        assert_eq!(state.resolve_profile(None)?.model_id, "chat:z");
        let default = vela_protocol::ProfileId::new("default")?;
        assert_eq!(state.resolve_profile(Some(&default))?.model_id, "other:z");
        assert_eq!(loader.load()?, state);
        assert_eq!(std::fs::read_to_string(&core)?, settings);
        Ok(())
    }

    #[test]
    fn provider_replacement_uses_the_new_models_saved_thinking_effort()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("core.toml");
        std::fs::write(
            &path,
            r#"
[profiles.custom]
model_id = "old:old"
model_options = { thinking_effort = "low" }
"#,
        )?;
        std::fs::write(
            path.with_file_name("providers.toml"),
            r#"
[providers.old]
default_protocol = "chat_completions"
base_url = "https://old.invalid"
models = [{ id = "old", capabilities = { thinking = { supported = true, supported_efforts = ["low"] } } }]
[providers.new]
default_protocol = "chat_completions"
base_url = "https://new.invalid"
models = [{ id = "new", capabilities = { thinking = { supported = true, supported_efforts = ["high"] } } }]
"#,
        )?;
        std::fs::write(
            path.with_file_name("state.toml"),
            r#"
[thinking_efforts.new]
new = "high"
"#,
        )?;
        let loader = loader(&path);
        let state = apply(
            &loader,
            &ModelConfigEdit::RemoveProvider {
                provider: "old".into(),
                replacement: Some(("new".into(), "new".into())),
            },
        )?;
        let custom = state
            .profiles
            .get(&vela_protocol::ProfileId::new("custom")?)
            .ok_or("custom profile missing")?;
        assert_eq!(custom.model_id, "new:new");
        assert_eq!(
            custom.model_options.thinking_effort,
            Some(ThinkingEffort::High)
        );
        Ok(())
    }

    #[test]
    fn set_default_model_persists_for_builtin_and_custom_default_profiles()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("core.toml");
        std::fs::write(&path, "")?;
        std::fs::write(
            path.with_file_name("providers.toml"),
            r#"
[providers.mock]
default_protocol = "chat_completions"
base_url = "https://mock.invalid/v1"
models = ["first", "second"]
"#,
        )?;
        let loader = loader(&path);
        let state = apply(
            &loader,
            &ModelConfigEdit::SetDefaultModel {
                provider: "mock".into(),
                model: "second".into(),
            },
        )?;
        assert_eq!(
            state.profiles[&state.core.default_profile].model_id,
            "second:mock"
        );
        assert_eq!(
            loader.load()?.profiles[&state.core.default_profile].model_id,
            "second:mock"
        );

        // Removing the last provider after SetDefaultModel on builtin default clears default_model cleanly.
        let cleared = apply(
            &loader,
            &ModelConfigEdit::RemoveProvider {
                provider: "mock".into(),
                replacement: None,
            },
        )?;
        assert!(cleared.providers.is_empty());
        assert_eq!(cleared.core.default_profile.as_str(), "default");

        // Custom default_profile with explicit model_id switches default_profile and creates a managed profile if needed.
        std::fs::write(
            &path,
            r#"
[core]
default_profile = "assistant"

[profiles.assistant]
model_id = "first:mock"
"#,
        )?;
        std::fs::write(
            path.with_file_name("providers.toml"),
            r#"
[providers.mock]
default_protocol = "chat_completions"
base_url = "https://mock.invalid/v1"
models = ["first", "second"]
"#,
        )?;
        let state = apply(
            &loader,
            &ModelConfigEdit::SetDefaultModel {
                provider: "mock".into(),
                model: "second".into(),
            },
        )?;
        assert_eq!(
            state.profiles[&state.core.default_profile].model_id,
            "second:mock"
        );
        assert_eq!(
            loader.load()?.profiles[&state.core.default_profile].model_id,
            "second:mock"
        );

        // Switching back to "first" reuses the existing "assistant" profile.
        let state = apply(
            &loader,
            &ModelConfigEdit::SetDefaultModel {
                provider: "mock".into(),
                model: "first".into(),
            },
        )?;
        assert_eq!(state.core.default_profile.as_str(), "assistant");
        Ok(())
    }

    #[test]
    fn policy_edits_only_change_the_global_setting() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("core.toml");
        let saved = dir.path().join("state.toml");
        let original = "# preferences\r\n[core]\r\n# global\r\npolicy_mode  =  'interactive' # keep\r\n\r\n[profiles.user]\r\nmodel_id = 'a:work'\r\npolicy_mode = 'interactive'";
        let state = "# keep even a stale selection\n[selection]\nmodel='unknown/model'\n";
        std::fs::write(&path, original)?;
        let accounts = "[providers.work]\npreset='deepseek'\nmodels=['a']";
        std::fs::write(dir.path().join("providers.toml"), accounts)?;
        std::fs::write(&saved, state)?;
        let loader = loader(&path);
        apply_policy_mode(&loader, PolicyMode::Interactive)?;
        assert_eq!(std::fs::read_to_string(&path)?, original);
        let changed = apply_policy_mode(&loader, PolicyMode::FullAuto)?;
        assert_eq!(changed.core.policy_mode, Some(PolicyMode::FullAuto));
        assert_eq!(loader.load()?, changed);
        assert_eq!(
            std::fs::read_to_string(&path)?,
            original.replacen("'interactive'", "\"full_auto\"", 1)
        );
        assert_eq!(std::fs::read_to_string(saved)?, state);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("providers.toml"))?,
            accounts
        );
        std::fs::write(&path, original)?;
        assert_eq!(
            loader.load()?.core.policy_mode,
            Some(PolicyMode::Interactive)
        );
        Ok(())
    }

    #[test]
    fn policy_edits_create_only_the_main_setting() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("core.toml");
        let loader = loader(&path);
        for config in [
            "",
            "core = { log_level = 'debug' }\n",
            "core.log_level = 'debug'\n",
        ] {
            std::fs::write(&path, config)?;
            let mode = PolicyMode::WorkspaceAuto;
            let saved = apply_policy_mode(&loader, mode)?;
            assert_eq!(saved.core.policy_mode, Some(mode));
            assert_eq!(saved, loader.load()?);
            assert!(!path.with_file_name("state.toml").exists());
            assert!(!path.with_file_name("providers.toml").exists());
            assert_eq!(
                std::fs::read_to_string(&path)?
                    .matches("policy_mode")
                    .count(),
                1
            );
        }
        Ok(())
    }

    #[test]
    fn model_preferences_preserve_user_files_and_respect_new_defaults()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let core = dir.path().join("core.toml");
        let providers = dir.path().join("providers.toml");
        let config =
            "# untouched\r\n[core]\r\ndefault_model = 'work/first'\r\npolicy_mode = 'interactive'";
        let accounts =
            "[providers.work]\npreset='deepseek'\nmodels=['first', 'deepseek-v4-pro', 'third']";
        std::fs::write(&core, config)?;
        std::fs::write(&providers, accounts)?;
        let loader = loader(&core);
        let selected = apply(
            &loader,
            &ModelConfigEdit::SetThinking {
                provider: "work".into(),
                model: "deepseek-v4-pro".into(),
                effort: Some(ThinkingEffort::High),
                make_default: true,
            },
        )?;
        assert_eq!(selected.core.policy_mode, Some(PolicyMode::Interactive));
        assert_eq!(
            selected.resolve_profile(None)?.model_id,
            "deepseek-v4-pro:work"
        );
        assert_eq!(selected, loader.load()?);
        assert_eq!(std::fs::read_to_string(&core)?, config);
        assert_eq!(std::fs::read_to_string(&providers)?, accounts);
        std::fs::write(
            &core,
            config
                .replace("first", "third")
                .replace("interactive", "workspace_auto"),
        )?;
        let reloaded = loader.load()?;
        assert_eq!(reloaded.core.policy_mode, Some(PolicyMode::WorkspaceAuto));
        assert_eq!(reloaded.resolve_profile(None)?.model_id, "third:work");
        std::fs::write(providers, accounts.replace("'deepseek-v4-pro', ", ""))?;
        assert_eq!(loader.load()?.resolve_profile(None)?.model_id, "third:work");
        Ok(())
    }
}
