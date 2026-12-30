//! Black-box integration tests for `vela-context` basic assembly, Cache-Aside hits,
//! `SessionTrashChanged` invalidation, sub-session LRU isolation, and protocol sanitization.

use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde_json::json;
use tokio_util::sync::CancellationToken;
use vela_bus::{
    BusHandle, BusRuntime, DeliveryLane, DispatchTable, ModuleContext, ModuleId, ModuleSpec,
};
use vela_protocol::contracts::config::{ConfigGetContextConfig, ContextConfig};
use vela_protocol::contracts::context::{
    ContextAssemble, WorkingState, WorkingStateItem, WorkingStateItemStatus,
};
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::contracts::model::{ModelDescriptor, ModelList};
use vela_protocol::contracts::session::{
    HistoryEntry, HistoryItem, LoadView, SessionLoad, SessionLoadResult, SessionMeta,
    SessionTrashAction, SessionTrashChanged,
};
use vela_protocol::contracts::tool::{ToolDescriptorSummary, ToolExecutionMode, ToolList};
use vela_protocol::{
    ConversationMessage, Envelope, JsonSchema, MessageRole, ModelCapabilities, ModelErrorCode,
    ModelFacingError, ModelOptions, PolicyMode, ProfileId, ProfileSnapshot, RunId, SessionId,
    StepIndex, StepRecord, StepStatus, SystemError, TokenUsage, ToolArguments, ToolCall,
    ToolCallId, ToolExposure, ToolFilter, ToolResult, ToolRiskLevel, ToolSchema, TraceContext,
};

use vela_context::{ContextModuleConfig, spawn_context_module};

fn sid(raw: &str) -> SessionId {
    SessionId::new(raw).unwrap_or_else(|e| unreachable!("{e}"))
}

fn rid(raw: &str) -> RunId {
    RunId::new(raw).unwrap_or_else(|e| unreachable!("{e}"))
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

fn user_entry(seq: u64, text: &str) -> HistoryEntry {
    HistoryEntry {
        seq,
        item: HistoryItem::UserMessage {
            run_id: rid("run-1"),
            message: ConversationMessage::user_text(text),
            created_at: SystemTime::now(),
        },
    }
}

fn core_tools() -> Vec<ToolDescriptorSummary> {
    ["files", "edit", "shell", "discover_tools", "delegate_task"]
        .into_iter()
        .map(|name| ToolDescriptorSummary {
            registration_id: 0,
            schema: ToolSchema {
                name: name.to_owned(),
                description: format!("core {name}"),
                parameters_schema: JsonSchema::new(json!({})),
            },
            risk_level: match name {
                "edit" => ToolRiskLevel::Mutating,
                "shell" => ToolRiskLevel::Destructive,
                _ => ToolRiskLevel::ReadOnly,
            },
            exposure: ToolExposure::Core,
            mode: match name {
                "files" | "edit" => ToolExecutionMode::FilesystemPlan,
                "delegate_task" => ToolExecutionMode::OrchestratorBuiltin,
                _ => ToolExecutionMode::ModeA,
            },
            main_session_only: matches!(name, "edit" | "delegate_task"),
        })
        .collect()
}

fn make_profile(model_id: &str) -> ProfileSnapshot {
    ProfileSnapshot {
        profile_id: ProfileId::new("default").unwrap_or_else(|e| unreachable!("{e}")),
        config_revision: 1,
        system_prompt: "You are Vela.".to_owned(),
        model_id: model_id.to_owned(),
        tool_allowlist: ToolFilter::All,
        policy_mode: PolicyMode::Interactive,
        max_steps: 10,
        model_options: ModelOptions::default(),
    }
}

#[allow(clippy::too_many_lines)]
fn spawn_mock_deps(
    runtime: &mut BusRuntime,
    sessions: Arc<Mutex<HashMap<SessionId, SessionLoadResult>>>,
    session_loads: Arc<AtomicUsize>,
    models: Vec<ModelDescriptor>,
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
                let loads = Arc::clone(&session_loads);
                table.on_command::<SessionLoad>(op, move |_ctx, env, reply| {
                    assert_eq!(env.payload.view, LoadView::Effective);
                    loads.fetch_add(1, Ordering::Relaxed);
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

    let tool_id = ModuleId::new("mock-tool")?;
    runtime.spawn_module(
        ModuleSpec::new(tool_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) =
                bus.register_command::<ToolList>(&tool_id, mailbox.clone(), DeliveryLane::Normal)
            {
                let tools = core_tools();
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
                table.on_command::<ModelList>(op, move |_ctx, _env, reply| {
                    reply.reply(Ok(models.clone()));
                });
            }
        },
    )?;

    let cfg_id = ModuleId::new("mock-config")?;
    runtime.spawn_module(
        ModuleSpec::new(cfg_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) = bus.register_command::<ConfigGetContextConfig>(
                &cfg_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_command::<ConfigGetContextConfig>(op, |_ctx, _env, reply| {
                    reply.reply(Ok(ContextConfig {
                        revision: 1,
                        max_cached_sessions: 2,
                        ..ContextConfig::default()
                    }));
                });
            }
        },
    )?;

    Ok(())
}

fn assemble_req(
    session_id: &str,
    model_id: &str,
    expected_seq: u64,
    committed_delta: Option<HistoryEntry>,
) -> Envelope<ContextAssemble> {
    Envelope::new(
        TraceContext::new().with_session_id(sid(session_id)),
        ContextAssemble {
            session_id: sid(session_id),
            profile: make_profile(model_id),
            expected_seq,
            committed_delta,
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

fn seed_cache_test_sessions(
    sessions: &Arc<Mutex<HashMap<SessionId, SessionLoadResult>>>,
) -> Result<(), Box<dyn Error>> {
    let mut guard = sessions.lock().map_err(|e| format!("lock: {e}"))?;
    for name in ["root-1", "root-2"] {
        guard.insert(
            sid(name),
            SessionLoadResult {
                prompt: None,
                meta: make_meta(name, None, 2),
                latest_seq: 1,
                latest_run: None,
                entries: vec![user_entry(1, "hello")],
            },
        );
    }
    for sub in ["sub-1", "sub-2", "sub-3"] {
        guard.insert(
            sid(sub),
            SessionLoadResult {
                prompt: None,
                meta: make_meta(sub, Some("root-1"), 2),
                latest_seq: 1,
                latest_run: None,
                entries: vec![user_entry(1, "investigate")],
            },
        );
    }
    Ok(())
}

#[test]
fn cache_aside_hit_trash_invalidation_and_sub_session_isolation() -> Result<(), Box<dyn Error>> {
    let mut runtime = BusRuntime::new(BusHandle::new());
    let sessions = Arc::new(Mutex::new(HashMap::new()));
    let loads = Arc::new(AtomicUsize::new(0));
    seed_cache_test_sessions(&sessions)?;

    let models = vec![ModelDescriptor {
        model_id: "gpt-test".to_owned(),
        provider: "openai".to_owned(),
        display_name: None,
        capabilities: ModelCapabilities {
            context_window: Some(32_000),
            max_output_tokens: Some(4_096),
            ..ModelCapabilities::default()
        },
    }];
    spawn_mock_deps(
        &mut runtime,
        Arc::clone(&sessions),
        Arc::clone(&loads),
        models,
    )?;

    let ctx_handle = spawn_context_module(
        &mut runtime,
        ContextModuleConfig {
            sub_session_cache_slots: 2,
            ..ContextModuleConfig::default()
        },
        ContextConfig {
            revision: 1,
            max_cached_sessions: 2,
            ..ContextConfig::default()
        },
    )?;

    let bus = runtime.bus();
    let timeout = Duration::from_secs(2);

    for name in ["root-1", "root-2"] {
        let out = bus.send_command_wait(assemble_req(name, "gpt-test", 1, None), timeout)??;
        assert_eq!(out.messages.len(), 1);
    }
    assert_eq!(loads.load(Ordering::Relaxed), 2);

    for sub in ["sub-1", "sub-2", "sub-3"] {
        let _ = bus.send_command_wait(assemble_req(sub, "gpt-test", 1, None), timeout)??;
    }
    assert_eq!(loads.load(Ordering::Relaxed), 5);

    let delta = user_entry(2, "follow-up");
    let out =
        bus.send_command_wait(assemble_req("root-1", "gpt-test", 2, Some(delta)), timeout)??;
    assert_eq!(out.messages.len(), 2);
    assert_eq!(loads.load(Ordering::Relaxed), 5);

    bus.publish_event(&Envelope::new(
        TraceContext::new(),
        SessionTrashChanged {
            session_id: sid("root-1"),
            action: SessionTrashAction::Trashed,
        },
    ));
    std::thread::sleep(Duration::from_millis(30));

    let _ = bus.send_command_wait(assemble_req("root-1", "gpt-test", 1, None), timeout)??;
    assert_eq!(loads.load(Ordering::Relaxed), 6);

    let snap = ctx_handle.metrics();
    assert_eq!(snap.cache_hits, 1);
    assert_eq!(snap.cache_misses, 6);
    assert_eq!(snap.cached_root_sessions, 2);
    assert_eq!(snap.cached_sub_sessions, 2);

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
    Ok(())
}

/// Directory metadata reports `output == context` for shared-window models. The
/// output reserve must not claim the whole window: otherwise the fixed prompt and
/// protected tool definitions cannot fit and assembly fails before any request.
#[test]
fn shared_window_model_keeps_room_for_input() -> Result<(), Box<dyn Error>> {
    const WINDOW: u32 = 1_048_576;

    let mut runtime = BusRuntime::new(BusHandle::new());
    let sessions = Arc::new(Mutex::new(HashMap::new()));
    let loads = Arc::new(AtomicUsize::new(0));
    seed_cache_test_sessions(&sessions)?;

    let models = vec![ModelDescriptor {
        model_id: "shared-window".to_owned(),
        provider: "mock".to_owned(),
        display_name: None,
        capabilities: ModelCapabilities {
            context_window: Some(WINDOW),
            max_output_tokens: Some(WINDOW),
            ..ModelCapabilities::default()
        },
    }];
    spawn_mock_deps(
        &mut runtime,
        Arc::clone(&sessions),
        Arc::clone(&loads),
        models,
    )?;
    let _handle = spawn_context_module(
        &mut runtime,
        ContextModuleConfig::default(),
        ContextConfig::default(),
    )?;

    let out = runtime.bus().send_command_wait(
        assemble_req("root-1", "shared-window", 1, None),
        Duration::from_secs(2),
    )??;

    assert_eq!(out.messages.len(), 1);
    assert!(!out.tools.is_empty(), "protected definitions stay exposed");
    // The reserve is capped at a quarter of the window.
    let budget = u64::from(WINDOW) - u64::from(WINDOW / 4);
    assert_eq!(
        out.estimated_input_tokens + out.remaining_input_tokens,
        budget
    );

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
    Ok(())
}

fn build_malformed_step(call_id: &ToolCallId) -> StepRecord {
    StepRecord {
        run_id: rid("run-1"),
        step_index: StepIndex::new(1).unwrap_or_else(|e| unreachable!("{e}")),
        assistant_message: ConversationMessage::assistant(
            vec![],
            vec![ToolCall {
                id: call_id.clone(),
                name: "files".to_owned(),
                arguments: ToolArguments::Malformed {
                    raw: "{bad".to_owned(),
                    error: "unexpected eof".to_owned(),
                },
            }],
        ),
        tool_results: vec![ToolResult::from_error(
            call_id.clone(),
            "files",
            ModelFacingError::new(ModelErrorCode::InvalidToolArgs, "invalid json", true),
        )],
        usage: TokenUsage::default(),
        status: StepStatus::Complete,
    }
}

fn seed_sanitized_session(
    sessions: &Arc<Mutex<HashMap<SessionId, SessionLoadResult>>>,
    step: StepRecord,
) -> Result<(), Box<dyn Error>> {
    let mut guard = sessions.lock().map_err(|e| format!("lock: {e}"))?;
    guard.insert(
        sid("s-san"),
        SessionLoadResult {
            prompt: None,
            meta: make_meta("s-san", None, 4),
            latest_seq: 3,
            latest_run: None,
            entries: vec![
                HistoryEntry {
                    seq: 2,
                    item: HistoryItem::Compaction {
                        compacted_until_seq: 1,
                        summary: "Earlier goal summary".to_owned(),
                        created_at: SystemTime::now(),
                    },
                },
                HistoryEntry {
                    seq: 3,
                    item: HistoryItem::Step(step),
                },
            ],
        },
    );
    Ok(())
}

#[test]
fn sanitizes_malformed_args_translates_compaction_and_handles_final_step()
-> Result<(), Box<dyn Error>> {
    let mut runtime = BusRuntime::new(BusHandle::new());
    let sessions = Arc::new(Mutex::new(HashMap::new()));
    let loads = Arc::new(AtomicUsize::new(0));
    let call_id = ToolCallId::new("c1")?;
    seed_sanitized_session(&sessions, build_malformed_step(&call_id))?;

    let models = vec![ModelDescriptor {
        model_id: "no-tools-model".to_owned(),
        provider: "mock".to_owned(),
        display_name: None,
        capabilities: ModelCapabilities {
            tool_calling: false,
            context_window: Some(16_000),
            max_output_tokens: Some(2_000),
            ..ModelCapabilities::default()
        },
    }];
    spawn_mock_deps(&mut runtime, sessions, loads, models)?;
    let _handle = spawn_context_module(
        &mut runtime,
        ContextModuleConfig::default(),
        ContextConfig::default(),
    )?;

    let ws = WorkingState {
        goal_seq: 0,
        skill_positions: std::collections::BTreeMap::new(),
        skills: vela_protocol::contracts::skill::RunSkills::default(),
        goal: "Fix context module".to_owned(),
        items: vec![WorkingStateItem {
            title: "Write tests".to_owned(),
            status: WorkingStateItemStatus::InProgress,
        }],
        constraints: vec!["No unwrap".to_owned()],
        active_files: vec!["crates/vela-context/src/lib.rs".to_owned()],
    };

    let out = runtime.bus().send_command_wait(
        Envelope::new(
            TraceContext::new().with_session_id(sid("s-san")),
            ContextAssemble {
                session_id: sid("s-san"),
                profile: make_profile("no-tools-model"),
                expected_seq: 3,
                committed_delta: None,
                working_state: Some(ws),
                last_usage: None,
                last_usage_seq: None,
                is_final_step: true,
                role: vela_protocol::SessionRole::Standard,
                allow_write: false,
                cancellation: CancellationToken::new(),
            },
        ),
        Duration::from_secs(2),
    )??;

    assert_eq!(out.messages.len(), 5);
    assert_eq!(out.messages[0].role, MessageRole::User);
    assert!(
        out.messages[0]
            .plain_text()
            .contains("Earlier goal summary")
    );
    assert_eq!(out.cache_hints.history_anchor_msg_index, Some(0));
    assert!(out.cache_hints.cache_static_prefix);
    assert!(matches!(
        out.messages[2].tool_calls[0].arguments,
        ToolArguments::Valid(_)
    ));
    assert_eq!(out.tools.len(), 0);
    let tail_text = out.messages[4].plain_text();
    assert!(out.messages[1].plain_text().contains("Fix context module"));
    assert!(tail_text.contains("step limit notice"));

    let err = runtime
        .bus()
        .send_command_wait(
            assemble_req("s-san", "non-existent-model", 3, None),
            Duration::from_secs(2),
        )?
        .err();
    assert!(matches!(err, Some(SystemError::ModelProviderError { .. })));

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
    Ok(())
}
