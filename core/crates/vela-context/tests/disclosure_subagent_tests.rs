//! Black-box integration tests for progressive tool disclosure by keyword
//! and single-level read-only `SubAgent` (`delegate_task` / `edit` visibility).

use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde_json::json;
use tokio_util::sync::CancellationToken;
use vela_bus::{
    BusHandle, BusRuntime, DeliveryLane, DispatchTable, ModuleContext, ModuleId, ModuleSpec,
};
use vela_protocol::contracts::config::ContextConfig;
use vela_protocol::contracts::context::ContextAssemble;
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::contracts::model::{ModelDescriptor, ModelList};
use vela_protocol::contracts::session::{
    HistoryEntry, HistoryItem, SessionLoad, SessionLoadResult, SessionMeta,
};
use vela_protocol::contracts::tool::{ToolDescriptorSummary, ToolExecutionMode, ToolList};
use vela_protocol::{
    ConversationMessage, Envelope, JsonSchema, ModelCapabilities, ModelOptions, PolicyMode,
    ProfileId, ProfileSnapshot, RunId, SessionId, StepIndex, StepRecord, StepStatus, SystemError,
    TokenUsage, ToolArguments, ToolCall, ToolCallId, ToolExposure, ToolFilter, ToolResult,
    ToolRiskLevel, ToolSchema, TraceContext,
};

use vela_context::{ContextModuleConfig, spawn_context_module};

fn sid(raw: &str) -> SessionId {
    SessionId::new(raw).unwrap_or_else(|e| unreachable!("{e}"))
}

fn rid(raw: &str) -> RunId {
    RunId::new(raw).unwrap_or_else(|e| unreachable!("{e}"))
}

fn tool_summary(
    name: &str,
    exposure: ToolExposure,
    risk_level: ToolRiskLevel,
    mode: ToolExecutionMode,
    main_session_only: bool,
) -> ToolDescriptorSummary {
    ToolDescriptorSummary {
        registration_id: 0,
        schema: ToolSchema {
            name: name.to_owned(),
            description: format!("tool {name}"),
            parameters_schema: JsonSchema::new(json!({})),
        },
        risk_level,
        exposure,
        mode,
        main_session_only,
    }
}

fn build_tool_catalog(ext_per_cat: usize) -> Vec<ToolDescriptorSummary> {
    let mut list = vec![
        tool_summary(
            "invoke_tool",
            ToolExposure::Core,
            ToolRiskLevel::Mutating,
            ToolExecutionMode::OrchestratorBuiltin,
            false,
        ),
        tool_summary(
            "files",
            ToolExposure::Core,
            ToolRiskLevel::ReadOnly,
            ToolExecutionMode::FilesystemPlan,
            false,
        ),
        tool_summary(
            "edit",
            ToolExposure::Core,
            ToolRiskLevel::Mutating,
            ToolExecutionMode::FilesystemPlan,
            true,
        ),
        tool_summary(
            "shell",
            ToolExposure::Core,
            ToolRiskLevel::Destructive,
            ToolExecutionMode::ModeA,
            false,
        ),
        tool_summary(
            "discover_tools",
            ToolExposure::Core,
            ToolRiskLevel::ReadOnly,
            ToolExecutionMode::ModeA,
            false,
        ),
        tool_summary(
            "delegate_task",
            ToolExposure::Core,
            ToolRiskLevel::ReadOnly,
            ToolExecutionMode::OrchestratorBuiltin,
            true,
        ),
    ];
    for prefix in ["eng", "web", "data"] {
        for i in 0..ext_per_cat {
            list.push(tool_summary(
                &format!("{prefix}_{i}"),
                ToolExposure::Extension,
                ToolRiskLevel::ReadOnly,
                ToolExecutionMode::ModeB,
                false,
            ));
        }
    }
    list
}

fn spawn_deps(
    runtime: &mut BusRuntime,
    sessions: Arc<Mutex<HashMap<SessionId, SessionLoadResult>>>,
    tools: Vec<ToolDescriptorSummary>,
) -> Result<(), Box<dyn Error>> {
    let ses_id = ModuleId::new("mock-session")?;
    runtime.spawn_module(
        ModuleSpec::new(ses_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) = bus
                .register_command::<vela_protocol::contracts::session::SessionSavePrompt>(
                    &ses_id,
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
            if let Ok(op) =
                bus.register_command::<SessionLoad>(&ses_id, mailbox.clone(), DeliveryLane::Normal)
            {
                let store = Arc::clone(&sessions);
                table.on_command::<SessionLoad>(op, move |_ctx, env, reply| {
                    let res = store
                        .lock()
                        .ok()
                        .and_then(|g| g.get(&env.payload.session_id).cloned())
                        .ok_or_else(|| {
                            SystemError::SessionNotFound(env.payload.session_id.clone())
                        });
                    reply.reply(res);
                });
            }
        },
    )?;

    spawn_catalog(runtime, tools)
}

fn spawn_catalog(
    runtime: &mut BusRuntime,
    tools: Vec<ToolDescriptorSummary>,
) -> Result<(), Box<dyn Error>> {
    let tool_id = ModuleId::new("mock-tool")?;
    runtime.spawn_module(
        ModuleSpec::new(tool_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) =
                bus.register_command::<ToolList>(&tool_id, mailbox.clone(), DeliveryLane::Normal)
            {
                table.on_command::<ToolList>(op, move |_ctx, _env, reply| {
                    reply.reply(Ok(tools.clone()));
                });
            }
        },
    )?;

    let model_id = ModuleId::new("mock-model")?;
    runtime.spawn_module(
        ModuleSpec::new(model_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) =
                bus.register_command::<ModelList>(&model_id, mailbox.clone(), DeliveryLane::Normal)
            {
                table.on_command::<ModelList>(op, |_ctx, _env, reply| {
                    reply.reply(Ok(vec![ModelDescriptor {
                        model_id: "gpt-test".to_owned(),
                        provider: "openai".to_owned(),
                        display_name: None,
                        capabilities: ModelCapabilities {
                            context_window: Some(64_000),
                            max_output_tokens: Some(4_096),
                            ..ModelCapabilities::default()
                        },
                    }]));
                });
            }
        },
    )?;
    Ok(())
}

fn make_meta(session: &str, parent: Option<&str>, next_seq: u64) -> SessionMeta {
    let now = SystemTime::now();
    SessionMeta {
        busy_elsewhere: false,
        session_id: sid(session),
        title: None,
        folder_id: None,
        root_session_id: sid(parent.unwrap_or(session)),
        parent_session_id: parent.map(sid),
        parent_run_id: None,
        working_directory: PathBuf::from("/tmp/ws"),
        default_profile_id: None,
        next_seq,
        created_at: now,
        updated_at: now,
        deleted_at: None,
        trash_batch_id: None,
    }
}

fn make_profile(allowlist: ToolFilter) -> ProfileSnapshot {
    ProfileSnapshot {
        profile_id: ProfileId::new("default").unwrap_or_else(|e| unreachable!("{e}")),
        config_revision: 0,
        system_prompt: "Base rules.".to_owned(),
        model_id: "gpt-test".to_owned(),
        tool_allowlist: allowlist,
        policy_mode: PolicyMode::Interactive,
        max_steps: 10,
        model_options: ModelOptions::default(),
    }
}

fn discover_engineering_delta(seq: u64) -> HistoryEntry {
    let call_id = ToolCallId::new("call-disc").unwrap_or_else(|e| unreachable!("{e}"));
    HistoryEntry {
        seq,
        item: HistoryItem::Step(StepRecord {
            run_id: rid("run-1"),
            step_index: StepIndex::new(1).unwrap_or_else(|e| unreachable!("{e}")),
            assistant_message: ConversationMessage::assistant(
                vec![],
                vec![ToolCall {
                    id: call_id.clone(),
                    name: "discover_tools".to_owned(),
                    arguments: ToolArguments::Valid(json!({ "query": "eng_0" })),
                }],
            ),
            tool_results: vec![ToolResult::success(
                call_id,
                "discover_tools",
                json!({"tools":[{"name":"eng_0","description":"tool eng_0","parameters_schema":{}}],"next_offset":null}).to_string(),
                Some(json!({ "tools": ["eng_0"] })),
            )],
            usage: TokenUsage::default(),
            status: StepStatus::Complete,
        }),
    }
}

fn req_for(session_id: &str, seq: u64, delta: Option<HistoryEntry>) -> Envelope<ContextAssemble> {
    Envelope::new(
        TraceContext::new().with_session_id(sid(session_id)),
        ContextAssemble {
            session_id: sid(session_id),
            profile: make_profile(ToolFilter::All),
            expected_seq: seq,
            committed_delta: delta,
            working_state: None,
            last_usage: None,
            last_usage_seq: None,
            is_final_step: false,
            role: vela_protocol::SessionRole::Standard,
            allow_write: false,
            cancellation: CancellationToken::new(),
        },
    )
}

#[test]
#[allow(clippy::cognitive_complexity)]
fn discovery_preserves_native_prefix_and_appends_paired_definition() -> Result<(), Box<dyn Error>> {
    let mut runtime = BusRuntime::new(BusHandle::new());
    let sessions = Arc::new(Mutex::new(HashMap::new()));
    let now = SystemTime::now();
    {
        let mut guard = sessions.lock().map_err(|e| format!("lock: {e}"))?;
        guard.insert(
            sid("main-1"),
            SessionLoadResult {
                prompt: None,
                meta: make_meta("main-1", None, 2),
                latest_seq: 1,
                latest_run: None,
                entries: vec![HistoryEntry {
                    seq: 1,
                    item: HistoryItem::UserMessage {
                        run_id: rid("run-1"),
                        message: ConversationMessage::user_text("inspect git"),
                        created_at: now,
                    },
                }],
            },
        );
    }

    spawn_deps(&mut runtime, sessions, build_tool_catalog(4))?;
    let ctx_handle = spawn_context_module(
        &mut runtime,
        ContextModuleConfig::default(),
        ContextConfig::default(),
    )?;

    let timeout = Duration::from_secs(2);
    let out1 = runtime
        .bus()
        .send_command_wait(req_for("main-1", 1, None), timeout)??;
    let names1: Vec<&str> = out1.tools.iter().map(|t| t.name.as_str()).collect();
    assert!(names1.contains(&"delegate_task"));
    assert!(names1.contains(&"discover_tools"));
    assert!(!names1.contains(&"eng_0"));
    assert!(!names1.contains(&"web_0"));
    assert!(names1.contains(&"invoke_tool"));
    assert!(!out1.system_prompt.contains("eng_0"));
    assert!(out1.extensions.disclosed.is_empty());

    let out2 = runtime.bus().send_command_wait(
        req_for("main-1", 2, Some(discover_engineering_delta(2))),
        timeout,
    )??;
    assert_eq!(out2.tools, out1.tools);
    assert!(out2.messages.starts_with(&out1.messages));
    assert_eq!(out2.messages.len(), out1.messages.len() + 2);
    assert_eq!(out2.extensions.disclosed.len(), 1);
    assert_eq!(
        out2.extensions.disclosed["eng_0"].schema.description,
        "tool eng_0"
    );
    let result = &out2.messages[2].tool_results[0];
    assert_eq!(result.tool_call_id, out2.messages[1].tool_calls[0].id);
    assert_eq!(
        result.retention(),
        vela_protocol::RetentionPolicy::Protected
    );
    assert_eq!(out2.system_prompt, out1.system_prompt);
    assert_eq!(ctx_handle.metrics().progressive_disclosure_steps, 2);

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
    Ok(())
}

#[test]
fn sub_session_filters_restricted_tools_and_keeps_small_catalog_dynamic()
-> Result<(), Box<dyn Error>> {
    let mut runtime = BusRuntime::new(BusHandle::new());
    let sessions = Arc::new(Mutex::new(HashMap::new()));
    let now = SystemTime::now();
    {
        let mut guard = sessions.lock().map_err(|e| format!("lock: {e}"))?;
        guard.insert(
            sid("sub-1"),
            SessionLoadResult {
                prompt: None,
                meta: make_meta("sub-1", Some("main-1"), 2),
                latest_seq: 1,
                latest_run: None,
                entries: vec![HistoryEntry {
                    seq: 1,
                    item: HistoryItem::UserMessage {
                        run_id: rid("run-sub"),
                        message: ConversationMessage::user_text("scan crate"),
                        created_at: now,
                    },
                }],
            },
        );
    }

    spawn_deps(&mut runtime, sessions, build_tool_catalog(1))?;
    let _handle = spawn_context_module(
        &mut runtime,
        ContextModuleConfig::default(),
        ContextConfig::default(),
    )?;

    let out = runtime.bus().send_command_wait(
        Envelope::new(
            TraceContext::new().with_session_id(sid("sub-1")),
            ContextAssemble {
                session_id: sid("sub-1"),
                profile: make_profile(ToolFilter::Deny(vec!["edit".into()])),
                expected_seq: 1,
                committed_delta: None,
                working_state: None,
                last_usage: None,
                last_usage_seq: None,
                is_final_step: false,
                role: vela_protocol::SessionRole::Standard,
                allow_write: false,
                cancellation: CancellationToken::new(),
            },
        ),
        Duration::from_secs(2),
    )??;

    let names: Vec<&str> = out.tools.iter().map(|t| t.name.as_str()).collect();
    assert!(!names.contains(&"delegate_task"));
    assert!(!names.contains(&"edit"));
    assert!(names.contains(&"shell"));
    assert!(names.contains(&"discover_tools"));
    assert!(names.contains(&"files"));
    assert!(!names.contains(&"eng_0"));
    assert_eq!(out.extensions.eligible.len(), 3);
    assert!(out.system_prompt.contains("## Worker Modes"));
    assert!(out.system_prompt.contains("[mode=read_only]"));
    assert!(out.system_prompt.contains("Base rules."));

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
    Ok(())
}

fn persist_discovery_and_compact(
    bus: &BusHandle,
    timeout: Duration,
) -> Result<
    (
        SessionId,
        u64,
        vela_protocol::contracts::context::ModelInput,
        vela_protocol::contracts::context::ExtensionRoutes,
    ),
    Box<dyn Error>,
> {
    use vela_protocol::contracts::session::{
        SessionAppendUserMessage, SessionCommitStep, SessionCreate, SessionSaveCompaction,
        SessionSaveMask,
    };
    let id = bus
        .send_command_wait(
            Envelope::new(TraceContext::new(), SessionCreate::default()),
            timeout,
        )??
        .session_id;
    let seq = bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            SessionAppendUserMessage {
                session_id: id.clone(),
                run_id: rid("run-1"),
                parent_run_id: None,
                message: ConversationMessage::user_text("find tools"),
            },
        ),
        timeout,
    )??;
    let initial = bus.send_command_wait(req_for(id.as_str(), seq, None), timeout)??;
    let delta = discover_engineering_delta(2);
    let HistoryItem::Step(step) = &delta.item else {
        unreachable!()
    };
    bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            SessionCommitStep {
                session_id: id.clone(),
                step: step.clone(),
            },
        ),
        timeout,
    )??;
    let found = bus.send_command_wait(req_for(id.as_str(), 2, Some(delta)), timeout)??;
    let seq = bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            SessionSaveMask {
                session_id: id.clone(),
                masked_until_seq: 2,
            },
        ),
        timeout,
    )??;
    assert_eq!(seq, 3);
    let masked = bus.send_command_wait(req_for(id.as_str(), seq, None), timeout)??;
    assert_eq!(masked.messages, found.messages);
    assert_eq!(masked.extensions.disclosed.len(), 1);

    // Simulate process exit immediately after persisting the summary. No effective
    // history entry now contains a discover_tools result.
    let seq = bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            SessionSaveCompaction {
                session_id: id.clone(),
                compacted_until_seq: 2,
                summary: "summary without tools".into(),
            },
        ),
        timeout,
    )??;
    assert_eq!(seq, 4);
    Ok((id, seq, initial, found.extensions))
}

fn boot_sqlite(
    cfg: &vela_session::SessionModuleConfig,
    tools: Vec<ToolDescriptorSummary>,
) -> Result<(BusRuntime, BusHandle), Box<dyn Error>> {
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    vela_session::spawn_session_module(&mut runtime, cfg)?;
    spawn_catalog(&mut runtime, tools)?;
    spawn_context_module(
        &mut runtime,
        ContextModuleConfig::default(),
        ContextConfig::default(),
    )?;
    Ok((runtime, bus))
}

#[test]
#[allow(clippy::too_many_lines, clippy::cognitive_complexity)]
fn sqlite_replays_protected_definitions_and_appends_registry_changes() -> Result<(), Box<dyn Error>>
{
    use vela_protocol::contracts::session::SessionAppendUserMessage;
    use vela_session::SessionModuleConfig;

    let tmp = tempfile::tempdir()?;
    let cfg = SessionModuleConfig::sqlite(tmp.path().join("prompt.db"), tmp.path());
    let timeout = Duration::from_secs(3);
    let (mut runtime, bus) = boot_sqlite(&cfg, build_tool_catalog(1))?;
    let (id, seq, initial, disclosed) = persist_discovery_and_compact(&bus, timeout)?;
    assert_eq!(runtime.shutdown_graceful(timeout, timeout).timed_out, []);
    let mut updated = build_tool_catalog(1);
    updated
        .iter_mut()
        .find(|t| t.schema.name == "shell")
        .ok_or("missing shell")?
        .schema
        .description = "changed native description".into();
    let (mut runtime, bus) = boot_sqlite(&cfg, updated.clone())?;
    let restored = bus.send_command_wait(req_for(id.as_str(), seq, None), timeout)??;
    assert_eq!(initial.system_prompt, restored.system_prompt);
    assert_eq!(initial.tools, restored.tools);
    assert_eq!(restored.messages.len(), 2);
    assert!(
        restored.messages[0]
            .plain_text()
            .contains("summary without tools")
    );
    assert!(restored.messages[1].plain_text().contains("tool eng_0"));
    assert!(restored.messages.iter().all(|m| m.tool_results.is_empty()));
    assert_eq!(restored.extensions, disclosed);
    assert_eq!(runtime.shutdown_graceful(timeout, timeout).timed_out, []);

    // A new user turn anchors the refreshed definition after the existing checkpoint.
    updated
        .iter_mut()
        .find(|t| t.schema.name == "eng_0")
        .ok_or("missing extension")?
        .schema
        .description = "UPDATED_DEFINITION".into();
    updated.retain(|t| t.schema.name != "web_0");
    updated.push(tool_summary(
        "mcp__new__find",
        ToolExposure::Extension,
        ToolRiskLevel::ReadOnly,
        ToolExecutionMode::ModeB,
        false,
    ));
    let (mut runtime, bus) = boot_sqlite(&cfg, updated.clone())?;
    let seq = bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            SessionAppendUserMessage {
                session_id: id.clone(),
                run_id: rid("run-2"),
                parent_run_id: None,
                message: ConversationMessage::user_text("continue"),
            },
        ),
        timeout,
    )??;
    let refreshed = bus.send_command_wait(req_for(id.as_str(), seq, None), timeout)??;
    assert!(refreshed.messages.starts_with(&restored.messages));
    let tail = refreshed
        .messages
        .last()
        .ok_or("missing update")?
        .plain_text();
    for expected in ["UPDATED_DEFINITION", "mcp__new__find", "web_0"] {
        assert!(tail.contains(expected));
    }
    assert_eq!(
        refreshed.extensions.disclosed["eng_0"].schema.description,
        "UPDATED_DEFINITION"
    );
    assert_eq!(refreshed.tools, initial.tools);
    assert_eq!(refreshed.system_prompt, initial.system_prompt);
    let again = bus.send_command_wait(req_for(id.as_str(), seq, None), timeout)??;
    assert_eq!(refreshed.messages, again.messages);
    assert_eq!(runtime.shutdown_graceful(timeout, timeout).timed_out, []);

    updated.retain(|t| t.schema.name != "eng_0");
    let (mut runtime, bus) = boot_sqlite(&cfg, updated)?;
    let revoked = bus.send_command_wait(req_for(id.as_str(), seq, None), timeout)??;
    assert!(revoked.messages.starts_with(&refreshed.messages));
    assert!(revoked.extensions.disclosed.is_empty());
    assert!(
        revoked
            .messages
            .last()
            .ok_or("missing removal")?
            .plain_text()
            .contains("eng_0")
    );
    assert_eq!(runtime.shutdown_graceful(timeout, timeout).timed_out, []);
    Ok(())
}
