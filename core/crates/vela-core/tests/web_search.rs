//! Offline coverage of the real Config -> Model -> Tool bus routes.
use std::error::Error;
use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use vela_bus::{BusHandle, BusRuntime};
use vela_config::{ConfigLoader, ConfigOverrides, MapEnv, spawn_config_module};
use vela_model::{ModelModuleConfig, spawn_model_module};
use vela_protocol::contracts::config::{ConfigReload, ConfigSection, WebSearchConfig};
use vela_protocol::contracts::tool::{ToolExecute, ToolExecutionMode, ToolList, WEB_SEARCH};
use vela_protocol::{
    CancellationToken, Command, Envelope, ModelErrorCode, ToolArguments, ToolCall, ToolCallId,
    ToolExposure, ToolFilter, ToolOutcome, TraceContext,
};
use vela_tool::{ToolModuleConfig, spawn_tool_module};

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;
const CONFIG: &str = r#"
[models]
auto_update = false
[profiles.default]
model_id = "main:local"
"#;
const PROVIDERS: &str = r#"
[providers.local]
default_protocol = "chat_completions"
base_url = "http://localhost:12345/v1"
models = ["main"]
[providers.cloud]
preset = "deepseek"
models = ["deepseek-flash"]
"#;
const SEARCH: &str = r#"
[web_search]
mode = "tool"
model = "deepseek-flash:cloud"
"#;

fn loader(dir: &std::path::Path) -> ConfigLoader {
    ConfigLoader::new(
        ConfigOverrides {
            user_config_path: Some(dir.join("core.toml")),
            working_directory: Some(dir.into()),
            ..ConfigOverrides::default()
        },
        Arc::new(MapEnv::new()),
    )
}

fn send<C: Command>(bus: &BusHandle, cmd: C) -> Result<C::Reply> {
    Ok(bus.send_command_wait(
        Envelope::new(TraceContext::new(), cmd),
        Duration::from_secs(3),
    )?)
}

fn web_search_call() -> Result<ToolExecute> {
    Ok(ToolExecute {
        expected_extension: None,
        tool_call: ToolCall {
            id: ToolCallId::new("web")?,
            name: WEB_SEARCH.into(),
            arguments: ToolArguments::Valid(json!({"query":"test"})),
        },
        tool_allowlist: ToolFilter::Allow(vec![]),
        timeout_override_ms: None,
        caller_model_id: None,
        cancellation: CancellationToken::new(),
    })
}

fn assert_visible(bus: &BusHandle, expected: Option<(ToolExposure, ToolExecutionMode)>) -> Result {
    let start = Instant::now();
    loop {
        let list = send(bus, ToolList::default())??;
        let mut search = list.iter().filter(|tool| tool.schema.name == WEB_SEARCH);
        let tool = search.next();
        assert!(search.next().is_none());
        if let Some((exp, mode)) = expected {
            if let Some(tool) = tool
                && tool.exposure == exp
                && tool.mode == mode
            {
                return Ok(());
            }
        } else if tool.is_none() {
            return Ok(());
        }
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "web_search visibility did not change"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn search_config_is_global_and_requires_a_capable_route() -> Result {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("core.toml");
    fs::write(tmp.path().join("providers.toml"), PROVIDERS)?;
    let loader = loader(tmp.path());
    fs::write(&path, CONFIG)?;
    assert_eq!(
        loader.load()?.web_search,
        WebSearchConfig::Tool {
            model: None,
            timeout_ms: 60_000,
        }
    );
    fs::write(&path, format!("{CONFIG}\n[web_search]\nmode = \"tool\""))?;
    assert_eq!(
        loader.load()?.web_search,
        WebSearchConfig::Tool {
            model: None,
            timeout_ms: 60_000,
        }
    );
    for invalid in [
        SEARCH.replace("deepseek-flash:cloud", "main:local"),
        SEARCH.replace("deepseek-flash:cloud", "unknown:cloud"),
        format!("{SEARCH}\ntimeout_ms = 0"),
    ] {
        fs::write(&path, format!("{CONFIG}{invalid}"))?;
        assert!(loader.load().is_err());
    }
    fs::write(&path, format!("{CONFIG}{SEARCH}"))?;
    assert!(matches!(
        loader.load()?.web_search,
        WebSearchConfig::Tool {
            model: Some(_),
            timeout_ms: 60_000,
        }
    ));
    fs::create_dir(tmp.path().join(".vela"))?;
    fs::write(tmp.path().join(".vela/core.toml"), SEARCH)?;
    assert!(loader.load().is_err());
    Ok(())
}

#[test]
fn tool_registration_tracks_search_config_and_endpoint_changes() -> Result {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("core.toml");
    fs::write(tmp.path().join("providers.toml"), PROVIDERS)?;
    let loader = loader(tmp.path());
    fs::write(&path, format!("{CONFIG}{SEARCH}"))?;
    let state = loader.load()?;
    let providers = state.provider_snapshot();
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _config = spawn_config_module(&mut runtime, loader, state)?;
    let _tool = spawn_tool_module(
        &mut runtime,
        ToolModuleConfig::new(tmp.path()).with_web_search_hosted(false),
        vec![],
    )?;
    let _model = spawn_model_module(&mut runtime, ModelModuleConfig::default(), providers)?;
    assert_visible(&bus, Some((ToolExposure::Core, ToolExecutionMode::ModeB)))?;
    let mut call = web_search_call()?;
    assert!(matches!(
        send(&bus, call.clone())??.outcome,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolNotFound,
            ..
        }
    ));
    call.tool_allowlist = ToolFilter::All;
    call.cancellation.cancel();
    assert!(matches!(
        send(&bus, call)??.outcome,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolCancelled,
            ..
        }
    ));

    let direct = Some((ToolExposure::Core, ToolExecutionMode::ModeB));
    let proxy = PROVIDERS.replace(
        "[providers.cloud]",
        "[providers.cloud]\nbase_url = \"https://proxy.invalid\"",
    );
    for (config, accounts, expected) in [
        (
            format!("{CONFIG}\n[web_search]\nmode = \"off\""),
            PROVIDERS,
            None,
        ),
        (format!("{CONFIG}{SEARCH}"), PROVIDERS, direct),
        (format!("{CONFIG}{SEARCH}"), proxy.as_str(), None),
        (format!("{CONFIG}{SEARCH}"), PROVIDERS, direct),
        (
            CONFIG.to_owned(),
            PROVIDERS,
            Some((ToolExposure::Core, ToolExecutionMode::SessionWebSearch)),
        ),
        (
            format!("{CONFIG}\n[web_search]\nmode = \"hosted\""),
            PROVIDERS,
            Some((
                ToolExposure::ProviderHosted,
                ToolExecutionMode::ProviderHosted,
            )),
        ),
    ] {
        fs::write(&path, config)?;
        fs::write(tmp.path().join("providers.toml"), accounts)?;
        let changed = send(&bus, ConfigReload)??;
        assert!(changed.changed_sections.contains(&ConfigSection::Providers));
        assert_visible(&bus, expected)?;
    }
    let report = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
    assert_eq!(report.timed_out, []);
    Ok(())
}

fn spawn_mock_session_and_skills(
    runtime: &mut BusRuntime,
    root_sid: vela_protocol::SessionId,
    ws_root: std::path::PathBuf,
) -> Result {
    use vela_bus::{DeliveryLane, ModuleId, ModuleSpec};
    use vela_protocol::Timestamp;
    use vela_protocol::contracts::control::ShutdownPhase;
    use vela_protocol::contracts::session::{SessionLoad, SessionLoadResult, SessionMeta};
    use vela_protocol::contracts::skill::{SkillCatalog, SkillList, SkillSettings};

    let mock_id = ModuleId::new("mock-session-skill")?;
    let id_for_closure = mock_id.clone();
    runtime.spawn_module(
        ModuleSpec::new(mock_id, ShutdownPhase::Passive),
        move |bus, mailbox, table| {
            let root_for_cmd = root_sid.clone();
            let ws_for_cmd = ws_root.clone();
            if let Ok(op) = bus
                .register_command::<vela_protocol::contracts::session::SessionSavePrompt>(
                    &id_for_closure,
                    mailbox.clone(),
                    DeliveryLane::Normal,
                )
            {
                table.on_command::<vela_protocol::contracts::session::SessionSavePrompt>(
                    op,
                    |_, _, reply| {
                        reply.reply(Ok(()));
                    },
                );
            }
            if let Ok(op) = bus.register_command::<SessionLoad>(
                &id_for_closure,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_command::<SessionLoad>(op, move |_, env, reply| {
                    let is_sub = env.payload.session_id.as_str() == "sub-1";
                    let now = Timestamp::UNIX_EPOCH;
                    reply.reply(Ok(SessionLoadResult {
                        prompt: None,
                        meta: SessionMeta {
                            busy_elsewhere: false,
                            session_id: env.payload.session_id,
                            title: None,
                            folder_id: None,
                            root_session_id: root_for_cmd.clone(),
                            parent_session_id: is_sub.then(|| root_for_cmd.clone()),
                            parent_run_id: None,
                            working_directory: ws_for_cmd.clone(),
                            default_profile_id: None,
                            next_seq: 1,
                            created_at: now,
                            updated_at: now,
                            deleted_at: None,
                            trash_batch_id: None,
                        },
                        latest_seq: 0,
                        latest_run: None,
                        entries: Vec::new(),
                    }));
                });
            }
            if let Ok(op) = bus.register_command::<SkillList>(
                &id_for_closure,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_command::<SkillList>(op, |_, _, reply| {
                    reply.reply((Arc::new(SkillCatalog::default()), SkillSettings::default()));
                });
            }
        },
    )?;
    Ok(())
}

fn assemble_for_allowlist(
    bus: &BusHandle,
    session_id: vela_protocol::SessionId,
    allowlist: ToolFilter,
) -> Result<vela_protocol::contracts::context::ModelInput> {
    use vela_protocol::contracts::context::ContextAssemble;
    use vela_protocol::{ModelOptions, PolicyMode, ProfileId, ProfileSnapshot};

    let profile = ProfileSnapshot {
        profile_id: ProfileId::new("restricted")?,
        config_revision: 1,
        system_prompt: String::new(),
        model_id: "gpt-4o:cloud".into(),
        tool_allowlist: allowlist,
        policy_mode: PolicyMode::Interactive,
        max_steps: 8,
        model_options: ModelOptions::default(),
    };
    Ok(send(
        bus,
        ContextAssemble {
            session_id,
            profile,
            expected_seq: 0,
            committed_delta: None,
            working_state: None,
            last_usage: None,
            last_usage_seq: None,
            is_final_step: false,
            role: vela_protocol::SessionRole::Standard,
            allow_write: false,
            cancellation: CancellationToken::new(),
        },
    )??)
}

#[test]
fn hosted_search_visibility_respects_tool_allowlist_and_allows_subagents() -> Result {
    use vela_context::{ContextModuleConfig, spawn_context_module};
    use vela_protocol::SessionId;
    use vela_protocol::contracts::config::ConfigGetContextConfig;

    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("core.toml");
    let hosted_cfg = PROVIDERS.replace(
        "preset = \"deepseek\"\nmodels = [\"deepseek-flash\"]",
        "preset = \"openai\"\nmodels = [{ id = \"gpt-4o\", protocol = \"responses\", capabilities = { hosted_web_search = true } }]",
    );
    fs::write(&path, format!("{CONFIG}\n[web_search]\nmode = \"hosted\""))?;
    fs::write(tmp.path().join("providers.toml"), hosted_cfg)?;
    let loader = loader(tmp.path());
    let state = loader.load()?;
    assert_eq!(state.web_search, WebSearchConfig::Hosted);
    let providers = state.provider_snapshot();

    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _config = spawn_config_module(&mut runtime, loader, state)?;
    let _tool = spawn_tool_module(
        &mut runtime,
        ToolModuleConfig::new(tmp.path()).with_web_search_hosted(true),
        vec![],
    )?;
    let _model = spawn_model_module(&mut runtime, ModelModuleConfig::default(), providers)?;

    let root_sid = SessionId::new("root-1")?;
    let sub_sid = SessionId::new("sub-1")?;
    spawn_mock_session_and_skills(&mut runtime, root_sid.clone(), tmp.path().to_path_buf())?;

    let initial_context = send(&bus, ConfigGetContextConfig)??;
    let _context = spawn_context_module(
        &mut runtime,
        ContextModuleConfig::default(),
        initial_context,
    )?;
    assert_visible(
        &bus,
        Some((
            ToolExposure::ProviderHosted,
            ToolExecutionMode::ProviderHosted,
        )),
    )?;

    let denied_input = assemble_for_allowlist(&bus, root_sid, ToolFilter::Allow(Vec::new()))?;
    assert!(
        denied_input
            .tools
            .iter()
            .all(|s| matches!(s.name.as_str(), "files" | "shell"))
    );
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    assert_eq!(denied_input.tools.len(), 2);
    assert!(!denied_input.allow_hosted_web_search);

    let subagent_input = assemble_for_allowlist(
        &bus,
        sub_sid,
        ToolFilter::Allow(vec![WEB_SEARCH.to_owned()]),
    )?;
    assert_eq!(subagent_input.tools, denied_input.tools);
    assert!(subagent_input.allow_hosted_web_search);

    let report = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
    assert_eq!(report.timed_out, []);
    Ok(())
}

#[test]
fn default_tool_mode_exposes_search_only_for_capable_session_models() -> Result {
    use vela_context::{ContextModuleConfig, spawn_context_module};
    use vela_protocol::SessionId;
    use vela_protocol::contracts::config::ConfigGetContextConfig;
    use vela_protocol::contracts::context::ContextAssemble;
    use vela_protocol::{ModelOptions, PolicyMode, ProfileId, ProfileSnapshot};

    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("core.toml");
    fs::write(&path, CONFIG)?;
    fs::write(tmp.path().join("providers.toml"), PROVIDERS)?;
    let loader = loader(tmp.path());
    let state = loader.load()?;
    assert_eq!(
        state.web_search,
        WebSearchConfig::Tool {
            model: None,
            timeout_ms: 60_000,
        }
    );
    let providers = state.provider_snapshot();

    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _config = spawn_config_module(&mut runtime, loader, state)?;
    let _tool = spawn_tool_module(
        &mut runtime,
        ToolModuleConfig::new(tmp.path()).with_web_search_hosted(false),
        vec![],
    )?;
    let _model = spawn_model_module(&mut runtime, ModelModuleConfig::default(), providers)?;

    let root_sid = SessionId::new("root-default")?;
    let sub_sid = SessionId::new("sub-default")?;
    spawn_mock_session_and_skills(&mut runtime, root_sid.clone(), tmp.path().to_path_buf())?;
    let initial_context = send(&bus, ConfigGetContextConfig)??;
    let _context = spawn_context_module(
        &mut runtime,
        ContextModuleConfig::default(),
        initial_context,
    )?;

    assert_visible(
        &bus,
        Some((ToolExposure::Core, ToolExecutionMode::SessionWebSearch)),
    )?;

    let assemble = |session_id: SessionId, model_id: &str| -> Result<_> {
        let profile = ProfileSnapshot {
            profile_id: ProfileId::new("default")?,
            config_revision: 1,
            system_prompt: String::new(),
            model_id: model_id.to_owned(),
            tool_allowlist: ToolFilter::All,
            policy_mode: PolicyMode::Interactive,
            max_steps: 8,
            model_options: ModelOptions::default(),
        };
        Ok(send(
            &bus,
            ContextAssemble {
                session_id,
                profile,
                expected_seq: 0,
                committed_delta: None,
                working_state: None,
                last_usage: None,
                last_usage_seq: None,
                is_final_step: false,
                role: vela_protocol::SessionRole::Standard,
                allow_write: false,
                cancellation: CancellationToken::new(),
            },
        )??)
    };

    let capable = assemble(root_sid, "deepseek-flash:cloud")?;
    assert!(!capable.allow_hosted_web_search);
    assert!(capable.tools.iter().any(|t| t.name == WEB_SEARCH));

    let incapable = assemble(sub_sid, "main:local")?;
    assert!(!incapable.allow_hosted_web_search);
    assert!(!incapable.tools.iter().any(|t| t.name == WEB_SEARCH));

    let report = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
    assert_eq!(report.timed_out, []);
    Ok(())
}
