//! Black-box integration tests for observation masking, silent compaction,
//! `ContextOverflow`, priority `RunCancelNotice`, and `ConfigUpdated` hot reload.

use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, SystemTime};

use serde_json::json;
use tokio_util::sync::CancellationToken;
use vela_bus::{
    BusHandle, BusRuntime, DeliveryLane, DispatchTable, ModuleContext, ModuleId, ModuleSpec,
};
use vela_protocol::contracts::config::{
    ConfigGetContextConfig, ConfigSection, ConfigUpdated, ContextConfig,
};
use vela_protocol::contracts::context::{
    ContextAssemble, ContextCompacted, ContextCompacting, ContextMasked, WorkingState,
};
use vela_protocol::contracts::control::{RunCancelNotice, ShutdownPhase};
use vela_protocol::contracts::model::{
    ModelDescriptor, ModelGenerate, ModelGenerateReply, ModelList,
};
use vela_protocol::contracts::session::{
    HistoryEntry, HistoryItem, SessionLoad, SessionLoadResult, SessionMeta, SessionSaveCompaction,
    SessionSaveMask,
};
use vela_protocol::contracts::skill::{RunSkills, SkillSummary};
use vela_protocol::contracts::tool::{ToolDescriptorSummary, ToolExecutionMode, ToolList};
use vela_protocol::{
    BusError, CancelReason, ConversationMessage, Envelope, FinishReason, JsonSchema,
    ModelCapabilities, ModelFacingError, ModelOptions, ModelVisibility, PolicyMode, ProfileId,
    ProfileSnapshot, RunId, SessionId, StepIndex, StepRecord, StepStatus, SystemError, TokenUsage,
    ToolArguments, ToolCall, ToolCallId, ToolExposure, ToolFilter, ToolResult, ToolRiskLevel,
    ToolSchema, TraceContext,
};

use vela_context::{ContextModuleConfig, spawn_context_module};

fn sid(raw: &str) -> SessionId {
    SessionId::new(raw).unwrap_or_else(|e| unreachable!("{e}"))
}

fn rid(raw: &str) -> RunId {
    RunId::new(raw).unwrap_or_else(|e| unreachable!("{e}"))
}

fn make_step(seq: u64, step_num: u32, payload_len: usize, as_error: bool) -> HistoryEntry {
    let call_id = ToolCallId::new(format!("c-{seq}")).unwrap_or_else(|e| unreachable!("{e}"));
    let body = "x".repeat(payload_len);
    let result = if as_error {
        ToolResult::from_error(
            call_id.clone(),
            "shell",
            ModelFacingError::tool_exec_failed(format!("ENOENT: missing file\n{body}"), false),
        )
    } else {
        ToolResult::success(call_id.clone(), "shell", body, None)
    };
    HistoryEntry {
        seq,
        item: HistoryItem::Step(StepRecord {
            run_id: rid("run-1"),
            step_index: StepIndex::new(step_num).unwrap_or_else(|e| unreachable!("{e}")),
            assistant_message: ConversationMessage::assistant(
                vec![],
                vec![ToolCall {
                    id: call_id,
                    name: "shell".to_owned(),
                    arguments: ToolArguments::Valid(json!({ "command": "cat src/main.rs" })),
                }],
            ),
            tool_results: vec![result],
            usage: TokenUsage::default(),
            status: StepStatus::Complete,
        }),
    }
}

fn make_session(session: &str, entries: Vec<HistoryEntry>) -> SessionLoadResult {
    let now = SystemTime::now();
    let latest_seq = entries.last().map_or(0, |e| e.seq);
    SessionLoadResult {
        prompt: None,
        meta: SessionMeta {
            busy_elsewhere: false,
            session_id: sid(session),
            title: None,
            folder_id: None,
            root_session_id: sid(session),
            parent_session_id: None,
            parent_run_id: None,
            working_directory: PathBuf::from("/tmp/ws"),
            default_profile_id: None,
            next_seq: latest_seq + 1,
            created_at: now,
            updated_at: now,
            deleted_at: None,
            trash_batch_id: None,
        },
        latest_seq,
        latest_run: None,
        entries,
    }
}

fn make_profile(revision: u64) -> ProfileSnapshot {
    ProfileSnapshot {
        profile_id: ProfileId::new("default").unwrap_or_else(|e| unreachable!("{e}")),
        config_revision: revision,
        system_prompt: "Base rules.".to_owned(),
        model_id: "small-win".to_owned(),
        tool_allowlist: ToolFilter::Deny(vec!["files".into()]),
        policy_mode: PolicyMode::Interactive,
        max_steps: 10,
        model_options: ModelOptions::default(),
    }
}

struct MockControl {
    sessions: Arc<Mutex<HashMap<SessionId, SessionLoadResult>>>,
    cfg: Arc<Mutex<ContextConfig>>,
    generate_calls: Arc<AtomicUsize>,
    hold_generate: Arc<AtomicBool>,
    held_token_tx: Option<mpsc::Sender<CancellationToken>>,
}

fn spawn_mock_session(
    runtime: &mut BusRuntime,
    sessions: &Arc<Mutex<HashMap<SessionId, SessionLoadResult>>>,
) -> Result<(), Box<dyn Error>> {
    let ses_id = ModuleId::new("mock-session")?;
    let s_load = Arc::clone(sessions);
    let s_mask = Arc::clone(sessions);
    let s_comp = Arc::clone(sessions);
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
                table.on_command::<SessionLoad>(op, move |_ctx, env, reply| {
                    let res = s_load
                        .lock()
                        .ok()
                        .and_then(|g| g.get(&env.payload.session_id).cloned())
                        .ok_or_else(|| {
                            SystemError::SessionNotFound(env.payload.session_id.clone())
                        });
                    reply.reply(res);
                });
            }
            if let Ok(op) = bus.register_command::<SessionSaveMask>(
                &ses_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_command::<SessionSaveMask>(op, move |_ctx, env, reply| {
                    reply.reply(save_mask_to_mock(&s_mask, &env.payload));
                });
            }
            if let Ok(op) = bus.register_command::<SessionSaveCompaction>(
                &ses_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_command::<SessionSaveCompaction>(op, move |_ctx, env, reply| {
                    reply.reply(save_compaction_to_mock(&s_comp, env.payload));
                });
            }
        },
    )?;
    Ok(())
}

fn save_mask_to_mock(
    sessions: &Arc<Mutex<HashMap<SessionId, SessionLoadResult>>>,
    cmd: &SessionSaveMask,
) -> Result<u64, SystemError> {
    let Ok(mut guard) = sessions.lock() else {
        return Err(SystemError::StorageError("lock poisoned".to_owned()));
    };
    let Some(s) = guard.get_mut(&cmd.session_id) else {
        return Err(SystemError::SessionNotFound(cmd.session_id.clone()));
    };
    s.latest_seq += 1;
    let seq = s.latest_seq;
    s.meta.next_seq = seq + 1;
    s.entries.push(HistoryEntry {
        seq,
        item: HistoryItem::ObservationMask {
            masked_until_seq: cmd.masked_until_seq,
            created_at: SystemTime::now(),
        },
    });
    Ok(seq)
}

fn save_compaction_to_mock(
    sessions: &Arc<Mutex<HashMap<SessionId, SessionLoadResult>>>,
    cmd: SessionSaveCompaction,
) -> Result<u64, SystemError> {
    let Ok(mut guard) = sessions.lock() else {
        return Err(SystemError::StorageError("lock poisoned".to_owned()));
    };
    let Some(s) = guard.get_mut(&cmd.session_id) else {
        return Err(SystemError::SessionNotFound(cmd.session_id));
    };
    s.latest_seq += 1;
    let seq = s.latest_seq;
    s.meta.next_seq = seq + 1;
    s.entries.push(HistoryEntry {
        seq,
        item: HistoryItem::Compaction {
            compacted_until_seq: cmd.compacted_until_seq,
            summary: cmd.summary,
            created_at: SystemTime::now(),
        },
    });
    Ok(seq)
}

fn spawn_mocks(
    runtime: &mut BusRuntime,
    ctrl: MockControl,
    context_window: u32,
) -> Result<(), Box<dyn Error>> {
    spawn_mock_session(runtime, &ctrl.sessions)?;
    spawn_mock_tool(runtime)?;
    spawn_mock_model(
        runtime,
        ctrl.generate_calls,
        ctrl.hold_generate,
        ctrl.held_token_tx,
        context_window,
    )?;
    spawn_mock_config(runtime, ctrl.cfg)?;
    Ok(())
}

fn spawn_mock_tool(runtime: &mut BusRuntime) -> Result<(), Box<dyn Error>> {
    let tool_id = ModuleId::new("mock-tool")?;
    runtime.spawn_module(
        ModuleSpec::new(tool_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) =
                bus.register_command::<ToolList>(&tool_id, mailbox.clone(), DeliveryLane::Normal)
            {
                table.on_command::<ToolList>(op, |_ctx, _env, reply| {
                    reply.reply(Ok(vec![ToolDescriptorSummary {
                        registration_id: 0,
                        schema: ToolSchema {
                            name: "files".to_owned(),
                            description: "files".to_owned(),
                            parameters_schema: JsonSchema::new(json!({})),
                        },
                        risk_level: ToolRiskLevel::ReadOnly,
                        exposure: ToolExposure::Core,
                        mode: ToolExecutionMode::ModeA,
                        main_session_only: false,
                    }]));
                });
            }
        },
    )?;
    Ok(())
}

fn spawn_mock_model(
    runtime: &mut BusRuntime,
    gen_calls: Arc<AtomicUsize>,
    hold_gen: Arc<AtomicBool>,
    token_tx: Option<mpsc::Sender<CancellationToken>>,
    context_window: u32,
) -> Result<(), Box<dyn Error>> {
    let model_id = ModuleId::new("mock-model")?;
    runtime.spawn_module(
        ModuleSpec::new(model_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) =
                bus.register_command::<ModelList>(&model_id, mailbox.clone(), DeliveryLane::Normal)
            {
                table.on_command::<ModelList>(op, move |_ctx, _env, reply| {
                    reply.reply(Ok(vec![ModelDescriptor {
                        model_id: "small-win".to_owned(),
                        provider: "mock".to_owned(),
                        display_name: None,
                        capabilities: ModelCapabilities {
                            context_window: Some(context_window),
                            max_output_tokens: Some(200),
                            ..ModelCapabilities::default()
                        },
                    }]));
                });
            }
            if let Ok(op) = bus.register_command::<ModelGenerate>(
                &model_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_command::<ModelGenerate>(op, move |_ctx, env, reply| {
                    assert_eq!(env.payload.visibility, ModelVisibility::InternalSilent);
                    assert!(!env.payload.allow_hosted_web_search);
                    assert!(
                        env.payload
                            .messages
                            .iter()
                            .all(|msg| !msg.plain_text().contains("SKILL_BODY"))
                    );
                    gen_calls.fetch_add(1, Ordering::Relaxed);
                    if hold_gen.load(Ordering::Relaxed) {
                        if let Some(tx) = &token_tx {
                            let _ = tx.send(env.payload.cancellation.clone());
                        }
                        std::thread::spawn(move || {
                            let start = std::time::Instant::now();
                            while !env.payload.cancellation.is_cancelled()
                                && start.elapsed() < Duration::from_secs(3)
                            {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            reply.reply(Err(SystemError::model_provider("cancelled")));
                        });
                        return;
                    }
                    reply.reply(Ok(ModelGenerateReply {
                        assistant_message: ConversationMessage::assistant(
                            vec![vela_protocol::ContentPart::Text(
                                "1. Goal\n2. Done\n3. Files\n4. Next".to_owned(),
                            )],
                            vec![],
                        ),
                        usage: TokenUsage::default(),
                        finish_reason: FinishReason::Stop,
                        resolved_provider: "mock".to_owned(),
                        response_id: None,
                    }));
                });
            }
        },
    )?;
    Ok(())
}

fn spawn_mock_config(
    runtime: &mut BusRuntime,
    cfg_ref: Arc<Mutex<ContextConfig>>,
) -> Result<(), Box<dyn Error>> {
    let cfg_id = ModuleId::new("mock-config")?;
    runtime.spawn_module(
        ModuleSpec::new(cfg_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) = bus.register_command::<ConfigGetContextConfig>(
                &cfg_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_command::<ConfigGetContextConfig>(op, move |_ctx, _env, reply| {
                    let c = cfg_ref
                        .lock()
                        .map_or_else(|_| ContextConfig::default(), |g| g.clone());
                    reply.reply(Ok(c));
                });
            }
        },
    )?;
    Ok(())
}

fn subscribe_context_events(
    runtime: &mut BusRuntime,
) -> Result<mpsc::Receiver<&'static str>, Box<dyn Error>> {
    let (evt_tx, evt_rx) = mpsc::channel::<&'static str>();
    let obs_id = ModuleId::new("obs")?;
    runtime.spawn_module(
        ModuleSpec::new(obs_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            let tx1 = evt_tx.clone();
            let op_mask = bus.subscribe_event::<ContextMasked>(&obs_id, mailbox.clone());
            table.on_event::<ContextMasked>(op_mask, move |_, _| {
                let _ = tx1.send("masked");
            });
            let tx2 = evt_tx.clone();
            let op_starting = bus.subscribe_event::<ContextCompacting>(&obs_id, mailbox.clone());
            table.on_event::<ContextCompacting>(op_starting, move |_, _| {
                let _ = tx2.send("compacting");
            });
            let tx3 = evt_tx;
            let op_done = bus.subscribe_event::<ContextCompacted>(&obs_id, mailbox.clone());
            table.on_event::<ContextCompacted>(op_done, move |_, _| {
                let _ = tx3.send("compacted");
            });
        },
    )?;
    Ok(evt_rx)
}

fn reduction_config() -> ContextConfig {
    ContextConfig {
        revision: 1,
        mask_watermark_ratio: 0.50,
        compact_watermark_ratio: 0.80,
        protected_recent_steps_mask: 1,
        protected_recent_steps_compact: 1,
        max_cached_sessions: 16,
    }
}

fn seed_reduction_session(
    sessions: &Arc<Mutex<HashMap<SessionId, SessionLoadResult>>>,
) -> Result<(), Box<dyn Error>> {
    let mut guard = sessions.lock().map_err(|e| format!("lock: {e}"))?;
    guard.insert(
        sid("s-red"),
        make_session(
            "s-red",
            vec![
                HistoryEntry {
                    seq: 1,
                    item: HistoryItem::UserMessage {
                        run_id: rid("run-1"),
                        message: ConversationMessage::user_text("debug"),
                        created_at: SystemTime::now(),
                    },
                },
                make_step(2, 1, 1_200, true),
                make_step(3, 2, 2_000, false),
                make_step(4, 3, 40, false),
            ],
        ),
    );
    Ok(())
}

fn active_test_skill() -> RunSkills {
    let skill = SkillSummary {
        name: "test".into(),
        description: "example".into(),
        path: "/test/SKILL.md".into(),
    };
    RunSkills {
        active: vec![(skill, "SKILL_BODY".into())],
        ..RunSkills::default()
    }
}

#[test]
fn triggers_observation_mask_then_silent_compaction_and_rehydrates() -> Result<(), Box<dyn Error>> {
    let mut runtime = BusRuntime::new(BusHandle::new());
    let sessions = Arc::new(Mutex::new(HashMap::new()));
    let cfg = Arc::new(Mutex::new(reduction_config()));
    seed_reduction_session(&sessions)?;

    let gen_calls = Arc::new(AtomicUsize::new(0));
    spawn_mocks(
        &mut runtime,
        MockControl {
            sessions,
            cfg: Arc::clone(&cfg),
            generate_calls: Arc::clone(&gen_calls),
            hold_generate: Arc::new(AtomicBool::new(false)),
            held_token_tx: None,
        },
        2_000,
    )?;
    let evt_rx = subscribe_context_events(&mut runtime)?;
    let ctx_handle = spawn_context_module(
        &mut runtime,
        ContextModuleConfig::default(),
        reduction_config(),
    )?;

    let out1 = send_assemble(&runtime, "s-red", 4, None, None)?;
    assert_eq!(out1.stats.newly_masked_until_seq, Some(3));
    assert_eq!(out1.stats.newly_compacted_until_seq, None);
    assert_eq!(gen_calls.load(Ordering::Relaxed), 0);
    assert!(out1.cache_hints.history_anchor_msg_index.is_some());
    assert_eq!(evt_rx.recv_timeout(Duration::from_secs(1))?, "masked");
    assert_step_error_preserved(&out1.messages[2]);

    let long_user_msg = HistoryEntry {
        seq: 6,
        item: HistoryItem::UserMessage {
            run_id: rid("run-1"),
            message: ConversationMessage::user_text("u".repeat(3_800)),
            created_at: SystemTime::now(),
        },
    };
    let ws = WorkingState {
        goal_seq: 0,
        skill_positions: std::collections::BTreeMap::new(),
        skills: active_test_skill(),
        goal: "Recover from large output".to_owned(),
        items: vec![],
        constraints: vec![],
        active_files: vec!["src/big.rs".to_owned()],
    };
    let out2 = send_assemble(&runtime, "s-red", 6, Some(long_user_msg), Some(ws))?;

    assert_eq!(gen_calls.load(Ordering::Relaxed), 1);
    assert_eq!(out2.stats.newly_compacted_until_seq, Some(3));
    assert_eq!(evt_rx.recv_timeout(Duration::from_secs(1))?, "compacting");
    assert_eq!(evt_rx.recv_timeout(Duration::from_secs(1))?, "compacted");
    assert!(out2.messages[0].plain_text().contains("1. Goal"));
    assert_eq!(
        out2.messages
            .iter()
            .filter(|m| m.plain_text().contains("SKILL_BODY"))
            .count(),
        1
    );
    assert!(
        out2.messages[1]
            .plain_text()
            .contains("Recover from large output")
    );

    if let Ok(mut g) = cfg.lock() {
        g.revision = 2;
    }
    runtime.bus().publish_event(&Envelope::new(
        TraceContext::new(),
        ConfigUpdated {
            revision: 2,
            changed_sections: vec![ConfigSection::Context],
        },
    ));
    std::thread::sleep(Duration::from_millis(40));
    assert_eq!(ctx_handle.metrics().config_revision, 2);

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
    Ok(())
}

fn send_assemble(
    runtime: &BusRuntime,
    session_id: &str,
    expected_seq: u64,
    delta: Option<HistoryEntry>,
    ws: Option<WorkingState>,
) -> Result<vela_protocol::contracts::context::ModelInput, Box<dyn Error>> {
    let res = runtime.bus().send_command_wait(
        Envelope::new(
            TraceContext::new().with_session_id(sid(session_id)),
            ContextAssemble {
                session_id: sid(session_id),
                profile: make_profile(1),
                expected_seq,
                committed_delta: delta,
                working_state: ws,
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
    Ok(res)
}

fn assert_step_error_preserved(msg: &ConversationMessage) {
    match &msg.tool_results[0].outcome {
        vela_protocol::ToolOutcome::Error { message, .. } => {
            assert!(message.contains("ENOENT: missing file"));
        }
        vela_protocol::ToolOutcome::Success { .. } => unreachable!("expected error preserved"),
    }
}

fn overflow_config() -> ContextConfig {
    ContextConfig {
        revision: 1,
        protected_recent_steps_mask: 1,
        protected_recent_steps_compact: 1,
        ..ContextConfig::default()
    }
}

#[test]
fn context_overflow_returns_tier2_error() -> Result<(), Box<dyn Error>> {
    let mut runtime = BusRuntime::new(BusHandle::new());
    let sessions = Arc::new(Mutex::new(HashMap::new()));
    {
        let mut guard = sessions.lock().map_err(|e| format!("lock: {e}"))?;
        guard.insert(
            sid("s-ovf"),
            make_session("s-ovf", vec![make_step(1, 1, 8_000, false)]),
        );
    }
    spawn_mocks(
        &mut runtime,
        MockControl {
            sessions,
            cfg: Arc::new(Mutex::new(overflow_config())),
            generate_calls: Arc::new(AtomicUsize::new(0)),
            hold_generate: Arc::new(AtomicBool::new(false)),
            held_token_tx: None,
        },
        1_200,
    )?;
    let ctx_handle = spawn_context_module(
        &mut runtime,
        ContextModuleConfig::default(),
        overflow_config(),
    )?;

    let ovf_res = send_assemble(&runtime, "s-ovf", 1, None, None);
    assert!(matches!(
        ovf_res
            .err()
            .and_then(|e| e.downcast::<SystemError>().ok())
            .as_deref(),
        Some(SystemError::ContextOverflow(_))
    ));
    assert_eq!(ctx_handle.metrics().overflow_errors, 1);

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
    Ok(())
}

#[test]
fn priority_run_cancel_notice_aborts_compaction() -> Result<(), Box<dyn Error>> {
    let mut runtime = BusRuntime::new(BusHandle::new());
    let sessions = Arc::new(Mutex::new(HashMap::from([(
        sid("s-can"),
        make_session(
            "s-can",
            vec![
                HistoryEntry {
                    seq: 1,
                    item: HistoryItem::UserMessage {
                        run_id: rid("run-cancel-me"),
                        message: ConversationMessage::user_text("u".repeat(3_200)),
                        created_at: SystemTime::now(),
                    },
                },
                make_step(2, 1, 40, false),
            ],
        ),
    )])));

    let (tok_tx, tok_rx) = mpsc::channel();
    let cfg = overflow_config();
    let ctrl = MockControl {
        sessions,
        cfg: Arc::new(Mutex::new(cfg.clone())),
        generate_calls: Arc::new(AtomicUsize::new(0)),
        hold_generate: Arc::new(AtomicBool::new(true)),
        held_token_tx: Some(tok_tx),
    };
    spawn_mocks(&mut runtime, ctrl, 1_200)?;
    let ctx_handle = spawn_context_module(&mut runtime, ContextModuleConfig::default(), cfg)?;

    let bus = runtime.bus();
    let cancel_run = rid("run-cancel-me");
    let run_clone = cancel_run.clone();
    let caller = std::thread::spawn(move || {
        bus.send_command_wait(
            Envelope::new(
                TraceContext::new()
                    .with_session_id(sid("s-can"))
                    .with_run_id(run_clone),
                ContextAssemble {
                    session_id: sid("s-can"),
                    profile: make_profile(1),
                    expected_seq: 2,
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
        )
    });

    let child_token = tok_rx.recv_timeout(Duration::from_secs(1))?;
    assert!(!child_token.is_cancelled());
    runtime.bus().send_control(
        ctx_handle.mailbox(),
        Envelope::new(
            TraceContext::new().with_run_id(cancel_run.clone()),
            RunCancelNotice {
                run_id: cancel_run,
                reason: CancelReason::UserRequested,
            },
        ),
    )?;

    let cancel_res = caller.join().map_err(|_| "caller thread panicked")??;
    assert!(matches!(
        cancel_res,
        Err(SystemError::BusError(BusError::MailboxClosed { .. }))
    ));
    assert!(child_token.is_cancelled());
    assert_eq!(ctx_handle.metrics().assemble_cancelled, 1);

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
    Ok(())
}
