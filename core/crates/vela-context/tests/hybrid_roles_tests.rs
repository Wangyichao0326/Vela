//! Integration tests for hybrid role tool exposure, prompt guidance, `delegate_task` alias
//! allowlist compatibility, and legacy `PromptKey` deserialization.

use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use vela_bus::{
    BusHandle, BusRuntime, DeliveryLane, DispatchTable, ModuleContext, ModuleId, ModuleSpec,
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
    DELEGATE_EYE, DELEGATE_HAND, DELEGATE_TASK, INVOKE_TOOL, ToolDescriptorSummary,
    ToolExecutionMode, ToolList,
};
use vela_protocol::{
    CancellationToken, Envelope, JsonSchema, ModelCapabilities, ModelOptions, PolicyMode,
    ProfileId, ProfileSnapshot, SessionId, SessionRole, ToolExposure, ToolFilter, ToolRiskLevel,
    ToolSchema, TraceContext,
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn sid(raw: &str) -> SessionId {
    SessionId::new(raw).unwrap_or_else(|e| unreachable!("{e}"))
}

fn tool_desc(
    name: &str,
    risk: ToolRiskLevel,
    exposure: ToolExposure,
    mode: ToolExecutionMode,
    main_only: bool,
) -> ToolDescriptorSummary {
    ToolDescriptorSummary {
        registration_id: 1,
        schema: ToolSchema {
            name: name.to_owned(),
            description: format!("base {name} description"),
            parameters_schema: JsonSchema::new(json!({"type": "object"})),
        },
        risk_level: risk,
        exposure,
        mode,
        main_session_only: main_only,
    }
}

fn test_tools() -> Vec<ToolDescriptorSummary> {
    use ToolExecutionMode::{FilesystemPlan, ModeA, ModeB, OrchestratorBuiltin};
    use ToolExposure::{Core, Extension};
    use ToolRiskLevel::{Mutating, ReadOnly};
    vec![
        tool_desc("files", ReadOnly, Core, FilesystemPlan, false),
        tool_desc("edit", Mutating, Core, FilesystemPlan, true),
        tool_desc("shell", Mutating, Core, ModeA, false),
        tool_desc(DELEGATE_TASK, ReadOnly, Core, OrchestratorBuiltin, true),
        tool_desc(DELEGATE_EYE, ReadOnly, Core, OrchestratorBuiltin, true),
        tool_desc(DELEGATE_HAND, Mutating, Core, OrchestratorBuiltin, true),
        tool_desc("discover_tools", ReadOnly, Core, ModeA, false),
        tool_desc(INVOKE_TOOL, Mutating, Core, OrchestratorBuiltin, false),
        tool_desc("ext_read", ReadOnly, Extension, ModeB, false),
        tool_desc("ext_write", Mutating, Extension, ModeB, false),
        tool_desc("mcp__repo__push", Mutating, Extension, ModeB, false),
    ]
}

fn meta(id: &str, parent: Option<&str>) -> SessionMeta {
    SessionMeta {
        busy_elsewhere: false,
        session_id: sid(id),
        title: None,
        folder_id: None,
        root_session_id: sid(parent.unwrap_or(id)),
        parent_session_id: parent.map(sid),
        parent_run_id: None,
        working_directory: PathBuf::from("/tmp/vela-ws"),
        default_profile_id: None,
        next_seq: 1,
        created_at: std::time::SystemTime::now(),
        updated_at: std::time::SystemTime::now(),
        deleted_at: None,
        trash_batch_id: None,
    }
}

fn mount_session_mock(
    runtime: &mut BusRuntime,
    sessions: HashMap<SessionId, SessionMeta>,
) -> TestResult {
    let sessions = Arc::new(Mutex::new(sessions));
    let mod_session = ModuleId::new("mock-session")?;
    runtime.spawn_module(
        ModuleSpec::new(mod_session.clone(), ShutdownPhase::Passive),
        move |bus: &BusHandle, mb, table: &mut DispatchTable<ModuleContext<()>>| {
            let op_load = bus
                .register_command::<SessionLoad>(&mod_session, mb.clone(), DeliveryLane::Normal)
                .unwrap_or_else(|e| unreachable!("{e}"));
            let s = Arc::clone(&sessions);
            table.on_command::<SessionLoad>(op_load, move |_ctx, env, reply| {
                let found = s
                    .lock()
                    .unwrap_or_else(|e| unreachable!("{e}"))
                    .get(&env.payload.session_id)
                    .cloned();
                let res = found.map(|meta| SessionLoadResult {
                    meta,
                    prompt: None,
                    entries: Vec::new(),
                    latest_seq: 0,
                    latest_run: None,
                });
                reply.reply(res.ok_or_else(|| {
                    vela_protocol::SystemError::SessionNotFound(env.payload.session_id.clone())
                }));
            });
            let op_save = bus
                .register_command::<SessionSavePrompt>(
                    &mod_session,
                    mb.clone(),
                    DeliveryLane::Normal,
                )
                .unwrap_or_else(|e| unreachable!("{e}"));
            table.on_command::<SessionSavePrompt>(op_save, |_ctx, _env, reply| reply.reply(Ok(())));
        },
    )?;
    Ok(())
}

fn mount_mocks(runtime: &mut BusRuntime, sessions: HashMap<SessionId, SessionMeta>) -> TestResult {
    mount_session_mock(runtime, sessions)?;
    let tools = Arc::new(test_tools());
    let mod_tool = ModuleId::new("mock-tool")?;
    runtime.spawn_module(
        ModuleSpec::new(mod_tool.clone(), ShutdownPhase::Passive),
        move |bus: &BusHandle, mb, table: &mut DispatchTable<ModuleContext<()>>| {
            let op = bus
                .register_command::<ToolList>(&mod_tool, mb.clone(), DeliveryLane::Normal)
                .unwrap_or_else(|e| unreachable!("{e}"));
            table.on_command::<ToolList>(op, move |_ctx, _env, reply| {
                reply.reply(Ok((*tools).clone()));
            });
        },
    )?;
    let mod_model = ModuleId::new("mock-model")?;
    runtime.spawn_module(
        ModuleSpec::new(mod_model.clone(), ShutdownPhase::Passive),
        move |bus: &BusHandle, mb, table: &mut DispatchTable<ModuleContext<()>>| {
            let op = bus
                .register_command::<ModelList>(&mod_model, mb.clone(), DeliveryLane::Normal)
                .unwrap_or_else(|e| unreachable!("{e}"));
            table.on_command::<ModelList>(op, |_ctx, _env, reply| {
                reply.reply(Ok(vec![ModelDescriptor {
                    provider: "p".to_owned(),
                    model_id: "m".to_owned(),
                    display_name: None,
                    capabilities: ModelCapabilities::default(),
                }]));
            });
        },
    )?;
    let mod_cfg = ModuleId::new("mock-cfg")?;
    runtime.spawn_module(
        ModuleSpec::new(mod_cfg.clone(), ShutdownPhase::Passive),
        move |bus: &BusHandle, mb, table: &mut DispatchTable<ModuleContext<()>>| {
            let op = bus
                .register_command::<ConfigGetContextConfig>(
                    &mod_cfg,
                    mb.clone(),
                    DeliveryLane::Normal,
                )
                .unwrap_or_else(|e| unreachable!("{e}"));
            table.on_command::<ConfigGetContextConfig>(op, |_ctx, _env, reply| {
                reply.reply(Ok(ContextConfig::default()));
            });
        },
    )?;
    Ok(())
}

fn assemble(
    bus: &BusHandle,
    session_id: &str,
    allowlist: ToolFilter,
    role: SessionRole,
    has_hand: bool,
) -> TestResult<ModelInput> {
    Ok(bus.send_command_wait(
        Envelope::new(
            TraceContext::new().with_session_id(sid(session_id)),
            ContextAssemble {
                session_id: sid(session_id),
                profile: ProfileSnapshot {
                    profile_id: ProfileId::default(),
                    config_revision: 1,
                    system_prompt: String::new(),
                    model_id: "m:p".to_owned(),
                    tool_allowlist: allowlist,
                    policy_mode: PolicyMode::WorkspaceAuto,
                    max_steps: 10,
                    model_options: ModelOptions::default(),
                },
                expected_seq: 0,
                committed_delta: None,
                working_state: None,
                last_usage: None,
                last_usage_seq: None,
                is_final_step: false,
                role,
                has_hand,
                cancellation: CancellationToken::new(),
            },
        ),
        Duration::from_secs(2),
    )??)
}

fn names(input: &ModelInput) -> Vec<&str> {
    input.tools.iter().map(|t| t.name.as_str()).collect()
}

fn desc<'a>(input: &'a ModelInput, name: &str) -> &'a str {
    input
        .tools
        .iter()
        .find(|t| t.name == name)
        .map_or("", |t| t.description.as_str())
}

fn start_harness(ids: &[(&str, Option<&str>)]) -> TestResult<(BusHandle, BusRuntime)> {
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let sessions = ids
        .iter()
        .map(|&(id, parent)| (sid(id), meta(id, parent)))
        .collect();
    mount_mocks(&mut runtime, sessions)?;
    let _ctx = spawn_context_module(
        &mut runtime,
        ContextModuleConfig::default(),
        ContextConfig::default(),
    )?;
    Ok((bus, runtime))
}

#[test]
fn standard_and_brain_modes_expose_expected_tools_and_hints() -> TestResult {
    let (bus, mut runtime) =
        start_harness(&[("std", None), ("brain-full", None), ("brain-eye", None)])?;

    let std_out = assemble(&bus, "std", ToolFilter::All, SessionRole::Standard, false)?;
    assert!(names(&std_out).contains(&DELEGATE_TASK));
    assert!(!names(&std_out).contains(&DELEGATE_EYE));
    assert!(!names(&std_out).contains(&DELEGATE_HAND));

    let brain_full = assemble(
        &bus,
        "brain-full",
        ToolFilter::All,
        SessionRole::Brain,
        true,
    )?;
    let full_names = names(&brain_full);
    assert!(full_names.contains(&DELEGATE_EYE) && full_names.contains(&DELEGATE_HAND));
    assert!(!full_names.contains(&DELEGATE_TASK));
    assert!(full_names.contains(&"files") && full_names.contains(&"edit"));
    assert!(
        brain_full
            .system_prompt
            .contains("## Hybrid Delegation (Brain)")
    );
    assert!(desc(&brain_full, "edit").contains("prefer delegate_hand"));
    assert!(desc(&brain_full, "files").contains("prefer delegate_eye"));

    let brain_eye = assemble(
        &bus,
        "brain-eye",
        ToolFilter::All,
        SessionRole::Brain,
        false,
    )?;
    let eye_only_names = names(&brain_eye);
    assert!(eye_only_names.contains(&DELEGATE_EYE));
    assert!(!eye_only_names.contains(&DELEGATE_HAND));
    assert!(
        brain_eye
            .system_prompt
            .contains("## Hybrid Delegation (Brain + Eye)")
    );
    assert!(!desc(&brain_eye, "edit").contains("delegate_hand"));

    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn brain_hints_and_guidance_follow_the_profile_filter_not_the_hybrid_config() -> TestResult {
    let (bus, mut runtime) = start_harness(&[("no-hand", None), ("no-eye", None)])?;

    // `hand` is configured but filtered out: no tool hint or guidance may mention it.
    let no_hand = assemble(
        &bus,
        "no-hand",
        ToolFilter::Deny(vec![DELEGATE_HAND.to_owned()]),
        SessionRole::Brain,
        true,
    )?;
    assert!(!names(&no_hand).contains(&DELEGATE_HAND));
    assert!(!desc(&no_hand, "edit").contains("delegate_hand"));
    assert!(!desc(&no_hand, "shell").contains("delegate_hand"));
    assert!(
        no_hand
            .system_prompt
            .contains("## Hybrid Delegation (Brain + Eye)")
    );
    assert!(
        !no_hand
            .system_prompt
            .contains("Changes & commands → `delegate_hand`"),
        "{}",
        no_hand.system_prompt
    );

    // The reverse: `eye` filtered out, `hand` still visible => hand-only guidance.
    let no_eye = assemble(
        &bus,
        "no-eye",
        ToolFilter::Deny(vec![DELEGATE_EYE.to_owned(), DELEGATE_TASK.to_owned()]),
        SessionRole::Brain,
        true,
    )?;
    assert!(!names(&no_eye).contains(&DELEGATE_EYE));
    assert!(!desc(&no_eye, "files").contains("delegate_eye"));
    assert!(
        no_eye
            .system_prompt
            .contains("## Hybrid Delegation (Brain + Hand)")
    );
    assert!(
        !no_eye
            .system_prompt
            .contains("Research & reading → `delegate_eye`"),
        "{}",
        no_eye.system_prompt
    );

    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn legacy_delegate_task_filters_map_to_delegate_eye() -> TestResult {
    let (bus, mut runtime) = start_harness(&[("allow", None), ("deny", None)])?;
    let allowed = assemble(
        &bus,
        "allow",
        ToolFilter::Allow(vec![DELEGATE_TASK.to_owned()]),
        SessionRole::Brain,
        false,
    )?;
    assert!(names(&allowed).contains(&DELEGATE_EYE));

    let denied = assemble(
        &bus,
        "deny",
        ToolFilter::Deny(vec![DELEGATE_TASK.to_owned()]),
        SessionRole::Brain,
        true,
    )?;
    assert!(!names(&denied).contains(&DELEGATE_EYE));
    assert!(names(&denied).contains(&DELEGATE_HAND));

    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn eye_subsession_stays_read_only_without_delegation_or_mcp() -> TestResult {
    let (bus, mut runtime) = start_harness(&[("root", None), ("eye", Some("root"))])?;
    let eye_out = assemble(&bus, "eye", ToolFilter::All, SessionRole::Eye, false)?;
    let eye_names = names(&eye_out);
    assert!(!eye_names.contains(&"edit"));
    assert!(!eye_names.contains(&DELEGATE_TASK));
    assert!(!eye_names.contains(&DELEGATE_EYE));
    assert!(!eye_names.contains(&DELEGATE_HAND));
    assert!(eye_out.extensions.eligible.contains(&"ext_read".to_owned()));
    assert!(
        !eye_out
            .extensions
            .eligible
            .contains(&"ext_write".to_owned())
    );
    assert!(
        !eye_out
            .extensions
            .eligible
            .contains(&"mcp__repo__push".to_owned())
    );
    assert!(eye_out.system_prompt.contains("## Sub-Session Focus"));
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn hand_subsession_allows_edit_and_mcp_without_delegation() -> TestResult {
    let (bus, mut runtime) = start_harness(&[("root", None), ("hand", Some("root"))])?;
    let hand_out = assemble(&bus, "hand", ToolFilter::All, SessionRole::Hand, false)?;
    let hand_names = names(&hand_out);
    assert!(hand_names.contains(&"edit") && hand_names.contains(&"shell"));
    assert!(!hand_names.contains(&DELEGATE_TASK));
    assert!(!hand_names.contains(&DELEGATE_EYE));
    assert!(!hand_names.contains(&DELEGATE_HAND));
    assert!(
        hand_out
            .extensions
            .eligible
            .contains(&"ext_write".to_owned())
    );
    assert!(
        hand_out
            .extensions
            .eligible
            .contains(&"mcp__repo__push".to_owned())
    );
    assert!(
        hand_out
            .system_prompt
            .contains("## Sub-Session Execution (Hand)")
    );
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn legacy_prompt_key_without_role_or_has_hand_deserializes_cleanly() -> TestResult {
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
    assert!(!key.has_hand);
    Ok(())
}
