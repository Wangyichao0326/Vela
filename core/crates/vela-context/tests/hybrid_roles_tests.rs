//! Integration tests for `Standard`, `Manager`, and `Worker` (`read_only` / `write`)
//! tool exposure, system prompt framing, and legacy `PromptKey` deserialization.

use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use vela_bus::{
    BusHandle, BusRuntime, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId,
    ModuleSpec,
};
use vela_context::{ContextModuleConfig, spawn_context_module};
use vela_protocol::contracts::config::{ConfigGetContextConfig, ContextConfig};
use vela_protocol::contracts::context::{ContextAssemble, ModelInput, PromptKey};
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::contracts::model::{ModelDescriptor, ModelList};
use vela_protocol::contracts::session::{
    SessionLoad, SessionLoadResult, SessionMeta, SessionSavePrompt,
};
use vela_protocol::contracts::tool::{
    DELEGATE_TASK, ToolDescriptorSummary, ToolExecutionMode, ToolList, WORKER_TOOL,
};
use vela_protocol::{
    CancellationToken, Envelope, JsonSchema, ModelCapabilities, ModelOptions, PolicyMode,
    ProfileId, ProfileSnapshot, SessionId, SessionRole, ToolExposure, ToolFilter, ToolRiskLevel,
    ToolSchema, TraceContext,
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
type MockTable = DispatchTable<ModuleContext<()>>;

fn sid(raw: &str) -> SessionId {
    SessionId::new(raw).unwrap_or_else(|e| unreachable!("{e}"))
}

fn tool_desc(
    name: &str,
    exposure: ToolExposure,
    risk_level: ToolRiskLevel,
    main_session_only: bool,
) -> ToolDescriptorSummary {
    ToolDescriptorSummary {
        registration_id: 1,
        schema: ToolSchema {
            name: name.to_owned(),
            description: format!("base {name}."),
            parameters_schema: JsonSchema::new(json!({"type": "object"})),
        },
        risk_level,
        exposure,
        mode: ToolExecutionMode::OrchestratorBuiltin,
        main_session_only,
    }
}

fn meta(session: &str, parent: Option<&str>) -> SessionMeta {
    let s = sid(session);
    SessionMeta {
        busy_elsewhere: false,
        root_session_id: parent.map_or_else(|| s.clone(), sid),
        parent_session_id: parent.map(sid),
        session_id: s,
        title: None,
        folder_id: None,
        parent_run_id: parent.map(|_| {
            vela_protocol::RunId::new("run-parent").unwrap_or_else(|e| unreachable!("{e}"))
        }),
        working_directory: PathBuf::from("/tmp/ws"),
        default_profile_id: None,
        next_seq: 1,
        created_at: std::time::SystemTime::now(),
        updated_at: std::time::SystemTime::now(),
        deleted_at: None,
        trash_batch_id: None,
    }
}

fn mock_tools() -> Vec<ToolDescriptorSummary> {
    vec![
        tool_desc("files", ToolExposure::Core, ToolRiskLevel::ReadOnly, false),
        tool_desc("edit", ToolExposure::Core, ToolRiskLevel::Mutating, true),
        tool_desc("shell", ToolExposure::Core, ToolRiskLevel::Mutating, false),
        tool_desc(
            "discover_tools",
            ToolExposure::Core,
            ToolRiskLevel::ReadOnly,
            false,
        ),
        tool_desc(
            "invoke_tool",
            ToolExposure::Core,
            ToolRiskLevel::Mutating,
            false,
        ),
        tool_desc(
            DELEGATE_TASK,
            ToolExposure::Core,
            ToolRiskLevel::ReadOnly,
            true,
        ),
        tool_desc(
            WORKER_TOOL,
            ToolExposure::Core,
            ToolRiskLevel::Mutating,
            true,
        ),
        tool_desc(
            "ext_read",
            ToolExposure::Extension,
            ToolRiskLevel::ReadOnly,
            false,
        ),
        tool_desc(
            "mcp__repo__push",
            ToolExposure::Extension,
            ToolRiskLevel::Mutating,
            false,
        ),
    ]
}

fn mock_models() -> Vec<ModelDescriptor> {
    vec![ModelDescriptor {
        provider: "p".to_owned(),
        model_id: "m".to_owned(),
        display_name: None,
        capabilities: ModelCapabilities {
            tool_calling: true,
            ..ModelCapabilities::default()
        },
    }]
}

fn reg_mocks(
    bus: &BusHandle,
    mod_id: &ModuleId,
    mb: &MailboxSender,
    table: &mut MockTable,
    sessions: Arc<HashMap<String, SessionMeta>>,
) {
    let op = bus
        .register_command::<ConfigGetContextConfig>(mod_id, mb.clone(), DeliveryLane::Normal)
        .unwrap_or_else(|e| unreachable!("{e}"));
    table.on_command::<ConfigGetContextConfig>(op, |_ctx, _req, r| {
        r.reply(Ok(ContextConfig::default()));
    });
    let op = bus
        .register_command::<ToolList>(mod_id, mb.clone(), DeliveryLane::Normal)
        .unwrap_or_else(|e| unreachable!("{e}"));
    let tools = mock_tools();
    table.on_command::<ToolList>(op, move |_ctx, _req, r| r.reply(Ok(tools.clone())));
    let op = bus
        .register_command::<ModelList>(mod_id, mb.clone(), DeliveryLane::Normal)
        .unwrap_or_else(|e| unreachable!("{e}"));
    let models = mock_models();
    table.on_command::<ModelList>(op, move |_ctx, _req, r| r.reply(Ok(models.clone())));
    let op = bus
        .register_command::<SessionLoad>(mod_id, mb.clone(), DeliveryLane::Normal)
        .unwrap_or_else(|e| unreachable!("{e}"));
    table.on_command::<SessionLoad>(op, move |_ctx, req, r| {
        let found = sessions.get(req.payload.session_id.as_str()).cloned();
        r.reply(
            found
                .map(|m| SessionLoadResult {
                    meta: m,
                    prompt: None,
                    entries: Vec::new(),
                    latest_seq: 0,
                    latest_run: None,
                })
                .ok_or(vela_protocol::SystemError::SessionNotFound(
                    req.payload.session_id,
                )),
        );
    });
    let op = bus
        .register_command::<SessionSavePrompt>(mod_id, mb.clone(), DeliveryLane::Normal)
        .unwrap_or_else(|e| unreachable!("{e}"));
    table.on_command::<SessionSavePrompt>(op, |_ctx, _req, r| r.reply(Ok(())));
}

fn start_context(sessions: HashMap<String, SessionMeta>) -> TestResult<(BusHandle, BusRuntime)> {
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let mod_id = ModuleId::new("ctx-mocks")?;
    let map = Arc::new(sessions);
    runtime.spawn_module(
        ModuleSpec::new(mod_id.clone(), ShutdownPhase::Passive),
        move |bus, mb, table| reg_mocks(bus, &mod_id, mb, table, map),
    )?;
    let _ctx = spawn_context_module(
        &mut runtime,
        ContextModuleConfig::default(),
        ContextConfig::default(),
    )?;
    Ok((bus, runtime))
}

fn assemble(
    bus: &BusHandle,
    session_id: &str,
    allowlist: ToolFilter,
    role: SessionRole,
    allow_write: bool,
) -> TestResult<ModelInput> {
    Ok(bus.send_command_wait(
        Envelope::new(
            TraceContext::new().with_session_id(sid(session_id)),
            ContextAssemble {
                session_id: sid(session_id),
                profile: ProfileSnapshot {
                    profile_id: ProfileId::new("default")?,
                    config_revision: 1,
                    system_prompt: "Main session instructions".to_owned(),
                    model_id: "m:p".to_owned(),
                    tool_allowlist: allowlist,
                    policy_mode: PolicyMode::WorkspaceAuto,
                    max_steps: 5,
                    model_options: ModelOptions::default(),
                },
                expected_seq: 0,
                committed_delta: None,
                working_state: None,
                last_usage: None,
                last_usage_seq: None,
                is_final_step: false,
                role,
                allow_write,
                cancellation: CancellationToken::new(),
            },
        ),
        Duration::from_secs(2),
    )??)
}

fn tool_names(input: &ModelInput) -> Vec<&str> {
    input.tools.iter().map(|t| t.name.as_str()).collect()
}

fn tool_desc_of<'a>(input: &'a ModelInput, name: &str) -> &'a str {
    input
        .tools
        .iter()
        .find(|t| t.name == name)
        .map_or("", |t| t.description.as_str())
}

#[test]
fn standard_and_manager_modes_expose_expected_tools_and_hints() -> TestResult {
    let sessions = HashMap::from([
        ("std".to_owned(), meta("std", None)),
        ("mgr".to_owned(), meta("mgr", None)),
    ]);
    let (bus, mut runtime) = start_context(sessions)?;

    let std_in = assemble(&bus, "std", ToolFilter::All, SessionRole::Standard, false)?;
    assert!(
        std_in
            .system_prompt
            .starts_with("Main session instructions")
    );
    assert!(tool_names(&std_in).contains(&DELEGATE_TASK));
    assert!(!tool_names(&std_in).contains(&WORKER_TOOL));
    assert!(!tool_desc_of(&std_in, "files").contains("hybrid mode"));

    let mgr_in = assemble(&bus, "mgr", ToolFilter::All, SessionRole::Manager, false)?;
    assert!(
        mgr_in
            .system_prompt
            .starts_with("Main session instructions")
    );
    assert!(tool_names(&mgr_in).contains(&WORKER_TOOL));
    assert!(!tool_names(&mgr_in).contains(&DELEGATE_TASK));
    assert!(tool_desc_of(&mgr_in, "files").contains("worker"));
    assert!(tool_desc_of(&mgr_in, "edit").contains("worker"));
    assert!(tool_desc_of(&mgr_in, "shell").contains("worker"));
    assert!(mgr_in.system_prompt.contains("Manager -> Worker"));
    assert!(mgr_in.system_prompt.contains("resume="));

    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn worker_read_only_and_write_modes_gate_edit_mcp_and_delegation() -> TestResult {
    let sessions = HashMap::from([("w".to_owned(), meta("w", Some("mgr")))]);
    let (bus, mut runtime) = start_context(sessions)?;

    let ro = assemble(&bus, "w", ToolFilter::All, SessionRole::Worker, false)?;
    let read_only_names = tool_names(&ro);
    assert!(read_only_names.contains(&"files"));
    assert!(read_only_names.contains(&"shell"));
    assert!(!read_only_names.contains(&"edit"));
    assert!(!read_only_names.contains(&WORKER_TOOL));
    assert!(!read_only_names.contains(&DELEGATE_TASK));
    assert!(
        !ro.extensions
            .eligible
            .iter()
            .any(|name| name == "mcp__repo__push")
    );
    assert!(ro.extensions.eligible.iter().any(|name| name == "ext_read"));

    let rw = assemble(&bus, "w", ToolFilter::All, SessionRole::Worker, true)?;
    let write_names = tool_names(&rw);
    assert!(write_names.contains(&"edit"));
    assert!(!write_names.contains(&WORKER_TOOL));
    assert!(!write_names.contains(&DELEGATE_TASK));
    assert!(
        rw.extensions
            .eligible
            .iter()
            .any(|name| name == "mcp__repo__push")
    );
    assert_worker_prompts(&ro, &rw);

    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

fn assert_worker_prompts(ro: &ModelInput, rw: &ModelInput) {
    assert!(ro.system_prompt.contains("Worker · Read-Only"));
    assert!(ro.system_prompt.contains("only for read-only commands"));
    assert!(!ro.system_prompt.contains("## Editing files"));
    assert!(rw.system_prompt.contains("Worker · Write"));
    assert!(rw.system_prompt.contains("## Editing files"));
    assert!(!rw.system_prompt.contains("Worker · Read-Only"));
    assert!(!rw.system_prompt.contains("only for read-only commands"));
    for prompt in [&ro.system_prompt, &rw.system_prompt] {
        assert!(prompt.starts_with("# Vela Worker"));
        assert!(!prompt.contains("Main session instructions"));
        assert!(!prompt.contains("## Hybrid Delegation"));
        assert!(prompt.contains("/tmp/ws"));
        assert!(prompt.contains("## Shell"));
    }
}

#[test]
fn legacy_prompt_key_without_role_or_allow_write_deserializes_cleanly() -> TestResult {
    let legacy = json!({
        "version": 2,
        "platform": "linux",
        "profile": "default",
        "model": "m:p",
        "instructions": "",
        "filter": "All",
        "child": false,
        "tool_calling": true,
        "hosted_search": false,
        "search_binding": null
    });
    let key: PromptKey = serde_json::from_value(legacy)?;
    assert_eq!(key.role, SessionRole::Standard);
    assert!(!key.allow_write);
    Ok(())
}
