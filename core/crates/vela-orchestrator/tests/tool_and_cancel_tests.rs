//! Black-box integration tests for serial tool dispatch, `PolicyDenied` handling,
//! pre-tool vs side-effect cancellation, and `SessionBusy`.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde_json::json;
use vela_bus::{
    BusHandle, BusRuntime, DeliveryLane, DispatchTable, ModuleContext, ModuleId, ModuleSpec,
    ReplyHandle,
};
use vela_orchestrator::{OrchestratorModuleConfig, spawn_orchestrator_module};
use vela_protocol::contracts::config::ConfigGetProfile;
use vela_protocol::contracts::context::{AssembleStats, ContextAssemble, ModelInput};
use vela_protocol::contracts::control::{RunCancelNotice, ShutdownPhase};
use vela_protocol::contracts::model::{ModelGenerate, ModelGenerateReply};
use vela_protocol::contracts::orchestrator::{
    RunCancel, RunCancelled, RunFailed, RunFinished, RunStart, StepFinished,
};
use vela_protocol::contracts::policy::{PolicyCheck, PolicyCheckReply, ToolCallVerdict};
use vela_protocol::contracts::session::{
    HistoryEntry, SessionAppendUserMessage, SessionCommitStep, SessionFinishRun, SessionLoad,
    SessionLoadResult, SessionMeta,
};
use vela_protocol::contracts::tool::ToolExecute;
use vela_protocol::{
    CacheHints, CancelReason, ContentPart, ConversationMessage, Envelope, FinishReason,
    ModelErrorCode, ModelOptions, PolicyMode, ProfileId, ProfileSnapshot, RunOutcome, StepRecord,
    StepStatus, SystemError, TokenUsage, ToolArguments, ToolCall, ToolCallId, ToolFilter,
    ToolOutcome, ToolResult, TraceContext,
};

fn sid(raw: &str) -> vela_protocol::SessionId {
    vela_protocol::SessionId::new(raw).unwrap_or_else(|e| unreachable!("{e}"))
}

fn pid(raw: &str) -> ProfileId {
    ProfileId::new(raw).unwrap_or_else(|e| unreachable!("{e}"))
}

fn tcid(raw: &str) -> ToolCallId {
    ToolCallId::new(raw).unwrap_or_else(|e| unreachable!("{e}"))
}

fn default_profile() -> ProfileSnapshot {
    ProfileSnapshot {
        profile_id: pid("default"),
        config_revision: 1,
        system_prompt: "sys".to_owned(),
        model_id: "mock".to_owned(),
        tool_allowlist: ToolFilter::All,
        policy_mode: PolicyMode::Interactive,
        max_steps: 5,
        model_options: ModelOptions::default(),
    }
}

fn make_meta(session: &str) -> SessionMeta {
    let s = sid(session);
    SessionMeta {
        busy_elsewhere: false,
        session_id: s.clone(),
        title: None,
        folder_id: None,
        root_session_id: s,
        parent_session_id: None,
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

fn model_reply(text: &str, tool_calls: Vec<ToolCall>, finish: FinishReason) -> ModelGenerateReply {
    ModelGenerateReply {
        assistant_message: ConversationMessage::assistant(
            vec![ContentPart::Text(text.to_owned())],
            tool_calls,
        ),
        usage: TokenUsage {
            input_tokens: 50,
            output_tokens: 10,
            ..Default::default()
        },
        finish_reason: finish,
        resolved_provider: "mock".to_owned(),
        response_id: None,
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
enum ObservedEvt {
    StepFinished(StepFinished),
    RunFinished(RunFinished),
    RunFailed(RunFailed),
    RunCancelled(RunCancelled),
}

type PendingToolSlot = Mutex<Option<(ToolExecute, ReplyHandle<Result<ToolResult, SystemError>>)>>;

struct SharedState {
    model_replies: Mutex<Vec<ModelGenerateReply>>,
    committed_steps: Mutex<Vec<StepRecord>>,
    executed_tools: Mutex<Vec<String>>,
    cancel_notices: Mutex<Vec<String>>,
    policy_modes: Mutex<Vec<PolicyMode>>,
    checked: Mutex<Vec<ToolCall>>,
    dispatched: Mutex<Vec<ToolExecute>>,
    pending_policy: Mutex<Option<ReplyHandle<Result<PolicyCheckReply, SystemError>>>>,
    pending_tool: PendingToolSlot,
    pending_model: Mutex<Option<ReplyHandle<Result<ModelGenerateReply, SystemError>>>>,
    hold_policy: Mutex<bool>,
    hold_first_tool: Mutex<bool>,
    hold_model: Mutex<bool>,
    deny_second_tool: Mutex<bool>,
    next_seq: Mutex<u64>,
}

impl SharedState {
    fn new(replies: Vec<ModelGenerateReply>) -> Arc<Self> {
        Arc::new(Self {
            model_replies: Mutex::new(replies),
            committed_steps: Mutex::new(Vec::new()),
            executed_tools: Mutex::new(Vec::new()),
            cancel_notices: Mutex::new(Vec::new()),
            policy_modes: Mutex::new(Vec::new()),
            checked: Mutex::default(),
            dispatched: Mutex::default(),
            pending_policy: Mutex::new(None),
            pending_tool: Mutex::new(None),
            pending_model: Mutex::new(None),
            hold_policy: Mutex::new(false),
            hold_first_tool: Mutex::new(false),
            hold_model: Mutex::new(false),
            deny_second_tool: Mutex::new(false),
            next_seq: Mutex::new(0),
        })
    }
}

#[allow(clippy::too_many_lines)]
fn spawn_test_peers(
    runtime: &mut BusRuntime,
    shared: &Arc<SharedState>,
) -> (mpsc::Receiver<ObservedEvt>, mpsc::Receiver<&'static str>) {
    let (evt_tx, evt_rx) = mpsc::channel();
    let (signal_tx, signal_rx) = mpsc::channel();

    let s_ses = Arc::clone(shared);
    let ses_id = ModuleId::new("mock-session").unwrap_or_else(|e| unreachable!("{e}"));
    let _ = runtime.spawn_module(
        ModuleSpec::new(ses_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) =
                bus.register_command::<SessionLoad>(&ses_id, mailbox.clone(), DeliveryLane::Normal)
            {
                table.on_command::<SessionLoad>(op, move |_ctx, cmd, reply| {
                    reply.reply(Ok(SessionLoadResult {
                        prompt: None,
                        meta: make_meta(cmd.payload.session_id.as_str()),
                        latest_seq: 0,
                        latest_run: None,
                        entries: Vec::<HistoryEntry>::new(),
                    }));
                });
            }
            if let Ok(op) = bus.register_command::<SessionAppendUserMessage>(
                &ses_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                let st = Arc::clone(&s_ses);
                table.on_command::<SessionAppendUserMessage>(op, move |_ctx, _cmd, reply| {
                    let mut g = st.next_seq.lock().unwrap_or_else(|e| unreachable!("{e}"));
                    *g += 1;
                    reply.reply(Ok(*g));
                });
            }
            if let Ok(op) = bus.register_command::<SessionCommitStep>(
                &ses_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                let st = Arc::clone(&s_ses);
                table.on_command::<SessionCommitStep>(op, move |_ctx, cmd, reply| {
                    st.committed_steps
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"))
                        .push(cmd.payload.step);
                    let mut g = st.next_seq.lock().unwrap_or_else(|e| unreachable!("{e}"));
                    *g += 1;
                    reply.reply(Ok(*g));
                });
            }
            if let Ok(op) = bus.register_command::<SessionFinishRun>(
                &ses_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_command::<SessionFinishRun>(op, move |_ctx, _cmd, reply| {
                    reply.reply(Ok(()));
                });
            }
        },
    );

    let cfg_id = ModuleId::new("mock-config").unwrap_or_else(|e| unreachable!("{e}"));
    let _ = runtime.spawn_module(
        ModuleSpec::new(cfg_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) = bus.register_command::<ConfigGetProfile>(
                &cfg_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_command::<ConfigGetProfile>(op, move |_ctx, _cmd, reply| {
                    reply.reply(Ok(default_profile()));
                });
            }
        },
    );

    let ctx_id = ModuleId::new("mock-context").unwrap_or_else(|e| unreachable!("{e}"));
    let _ = runtime.spawn_module(
        ModuleSpec::new(ctx_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) = bus.register_command::<ContextAssemble>(
                &ctx_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_command::<ContextAssemble>(op, move |_ctx, cmd, reply| {
                    reply.reply(Ok(ModelInput {
                        extensions: mock_routes(),
                        model_id: cmd.payload.profile.model_id,
                        system_prompt: cmd.payload.profile.system_prompt,
                        messages: Vec::new(),
                        tools: [
                            "discover_tools",
                            "invoke_tool",
                            "mock_read",
                            "mock_search",
                            "mock_write",
                            "web_search",
                        ]
                        .into_iter()
                        .map(|name| vela_protocol::ToolSchema {
                            name: name.to_owned(),
                            description: String::new(),
                            parameters_schema: vela_protocol::JsonSchema::new(
                                serde_json::json!({}),
                            ),
                        })
                        .collect(),
                        allow_hosted_web_search: false,
                        cache_hints: CacheHints {
                            cache_static_prefix: false,
                            history_anchor_msg_index: None,
                        },
                        options: cmd.payload.profile.model_options,
                        estimated_input_tokens: 10,
                        remaining_input_tokens: 64000,
                        stats: AssembleStats::default(),
                    }));
                });
            }
        },
    );

    let s_mod = Arc::clone(shared);
    let sig_mod = signal_tx.clone();
    let mod_id = ModuleId::new("mock-model").unwrap_or_else(|e| unreachable!("{e}"));
    let _ = runtime.spawn_module(
        ModuleSpec::new(mod_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) = bus.register_command::<ModelGenerate>(
                &mod_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                let st = Arc::clone(&s_mod);
                let sig = sig_mod.clone();
                table.on_command::<ModelGenerate>(op, move |_ctx, _cmd, reply| {
                    if *st.hold_model.lock().unwrap_or_else(|e| unreachable!("{e}")) {
                        *st.pending_model
                            .lock()
                            .unwrap_or_else(|e| unreachable!("{e}")) = Some(reply);
                        let _ = sig.send("model_held");
                        return;
                    }
                    let next = st
                        .model_replies
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"))
                        .remove(0);
                    reply.reply(Ok(next));
                });
            }
            let op_cancel = bus.registry().control_opcode::<RunCancelNotice>();
            let st_c = Arc::clone(&s_mod);
            table.on_control::<RunCancelNotice>(op_cancel, move |_ctx, _env| {
                st_c.cancel_notices
                    .lock()
                    .unwrap_or_else(|e| unreachable!("{e}"))
                    .push("model".to_owned());
                if let Some(reply) = st_c
                    .pending_model
                    .lock()
                    .unwrap_or_else(|e| unreachable!("{e}"))
                    .take()
                {
                    reply.reply(Err(SystemError::model_provider("cancelled")));
                }
            });
        },
    );

    let s_pol = Arc::clone(shared);
    let sig_pol = signal_tx.clone();
    let pol_id = ModuleId::new("mock-policy").unwrap_or_else(|e| unreachable!("{e}"));
    let _ = runtime.spawn_module(
        ModuleSpec::new(pol_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) =
                bus.register_command::<PolicyCheck>(&pol_id, mailbox.clone(), DeliveryLane::Normal)
            {
                let st = Arc::clone(&s_pol);
                let sig = sig_pol.clone();
                table.on_command::<PolicyCheck>(op, move |_ctx, cmd, reply| {
                    st.checked
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"))
                        .extend(cmd.payload.tool_calls.clone());
                    st.policy_modes
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"))
                        .push(cmd.payload.policy_mode);
                    if *st
                        .hold_policy
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"))
                    {
                        *st.pending_policy
                            .lock()
                            .unwrap_or_else(|e| unreachable!("{e}")) = Some(reply);
                        let _ = sig.send("policy_held");
                        return;
                    }
                    let deny_second = *st
                        .deny_second_tool
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"));
                    let verdicts = cmd
                        .payload
                        .tool_calls
                        .iter()
                        .enumerate()
                        .map(|(i, _)| {
                            if deny_second && i == 1 {
                                ToolCallVerdict::Deny {
                                    reason: "blocked by test policy".to_owned(),
                                }
                            } else {
                                ToolCallVerdict::Allow { matched_rule: None }
                            }
                        })
                        .collect();
                    reply.reply(Ok(PolicyCheckReply { verdicts }));
                });
            }
            let op_cancel = bus.registry().control_opcode::<RunCancelNotice>();
            let st_c = Arc::clone(&s_pol);
            table.on_control::<RunCancelNotice>(op_cancel, move |_ctx, _env| {
                st_c.cancel_notices
                    .lock()
                    .unwrap_or_else(|e| unreachable!("{e}"))
                    .push("policy".to_owned());
                if let Some(reply) = st_c
                    .pending_policy
                    .lock()
                    .unwrap_or_else(|e| unreachable!("{e}"))
                    .take()
                {
                    reply.reply(Err(SystemError::model_provider("approval cancelled")));
                }
            });
        },
    );

    let s_tool = Arc::clone(shared);
    let sig_tool = signal_tx;
    let tool_id = ModuleId::new("mock-tool").unwrap_or_else(|e| unreachable!("{e}"));
    let _ = runtime.spawn_module(
        ModuleSpec::new(tool_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) =
                bus.register_command::<ToolExecute>(&tool_id, mailbox.clone(), DeliveryLane::Normal)
            {
                let st = Arc::clone(&s_tool);
                let sig = sig_tool.clone();
                table.on_command::<ToolExecute>(op, move |_ctx, cmd, reply| {
                    st.dispatched
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"))
                        .push(cmd.payload.clone());
                    st.executed_tools
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"))
                        .push(cmd.payload.tool_call.id.as_str().to_owned());
                    let mut hold = st
                        .hold_first_tool
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"));
                    if *hold {
                        *hold = false;
                        *st.pending_tool
                            .lock()
                            .unwrap_or_else(|e| unreachable!("{e}")) = Some((cmd.payload, reply));
                        let _ = sig.send("tool_held");
                        return;
                    }
                    let metadata = (cmd.payload.tool_call.name == "web_search").then(|| {
                        json!({
                            "model": "research:cloud",
                            "sources": [],
                            "usage": { "input_tokens": 7, "output_tokens": 3 }
                        })
                    });
                    reply.reply(Ok(ToolResult::success(
                        cmd.payload.tool_call.id,
                        cmd.payload.tool_call.name,
                        "ok",
                        metadata,
                    )));
                });
            }
            let op_cancel = bus.registry().control_opcode::<RunCancelNotice>();
            let st_c = Arc::clone(&s_tool);
            table.on_control::<RunCancelNotice>(op_cancel, move |_ctx, _env| {
                st_c.cancel_notices
                    .lock()
                    .unwrap_or_else(|e| unreachable!("{e}"))
                    .push("tool".to_owned());
            });
        },
    );

    let obs_id = ModuleId::new("mock-observer").unwrap_or_else(|e| unreachable!("{e}"));
    let _ = runtime.spawn_module(
        ModuleSpec::new(obs_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            let t1 = evt_tx.clone();
            let op = bus.subscribe_event::<StepFinished>(&obs_id, mailbox.clone());
            table.on_event::<StepFinished>(op, move |_ctx, env| {
                let _ = t1.send(ObservedEvt::StepFinished(env.payload));
            });
            let t2 = evt_tx.clone();
            let op = bus.subscribe_event::<RunFinished>(&obs_id, mailbox.clone());
            table.on_event::<RunFinished>(op, move |_ctx, env| {
                let _ = t2.send(ObservedEvt::RunFinished(env.payload));
            });
            let t3 = evt_tx.clone();
            let op = bus.subscribe_event::<RunFailed>(&obs_id, mailbox.clone());
            table.on_event::<RunFailed>(op, move |_ctx, env| {
                let _ = t3.send(ObservedEvt::RunFailed(env.payload));
            });
            let t4 = evt_tx;
            let op = bus.subscribe_event::<RunCancelled>(&obs_id, mailbox.clone());
            table.on_event::<RunCancelled>(op, move |_ctx, env| {
                let _ = t4.send(ObservedEvt::RunCancelled(env.payload));
            });
        },
    );

    (evt_rx, signal_rx)
}

/// Waits for state that another module's thread updates: control notices and events
/// travel through separate mailboxes, so a notice can land after the event it follows.
fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        if ready() {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn recv_evt<F>(rx: &mpsc::Receiver<ObservedEvt>, pred: F) -> ObservedEvt
where
    F: Fn(&ObservedEvt) -> bool,
{
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let rem = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for event");
        if let Ok(evt) = rx.recv_timeout(rem)
            && pred(&evt)
        {
            return evt;
        }
    }
}

fn mock_routes() -> vela_protocol::contracts::context::ExtensionRoutes {
    use vela_protocol::contracts::tool::{ToolDescriptorSummary, ToolExecutionMode};
    let name = "mcp__repo__push".to_owned();
    let descriptor = ToolDescriptorSummary {
        registration_id: 0,
        schema: vela_protocol::ToolSchema {
            name: name.clone(),
            description: "Push".into(),
            parameters_schema: vela_protocol::JsonSchema::new(json!({"type":"object"})),
        },
        exposure: vela_protocol::ToolExposure::Extension,
        risk_level: vela_protocol::ToolRiskLevel::Mutating,
        main_session_only: false,
        mode: ToolExecutionMode::ModeB,
    };
    vela_protocol::contracts::context::ExtensionRoutes {
        eligible: vec![name.clone(), "mcp__repo__unknown".into()],
        disclosed: [(name, descriptor)].into(),
    }
}

#[test]
#[allow(clippy::too_many_lines, clippy::cognitive_complexity)]
fn invocation_checks_the_real_target_and_preserves_provider_pairing()
-> Result<(), Box<dyn std::error::Error>> {
    let mut runtime = BusRuntime::new(BusHandle::new());
    let target = "mcp__repo__push";
    let args = json!({"branch":"topic"});
    let invoke = |id: &str, name: &str| ToolCall {
        id: tcid(id),
        name: "invoke_tool".into(),
        arguments: ToolArguments::Valid(json!({"name":name,"arguments":args})),
    };
    let calls = vec![
        invoke("allowed", target),
        invoke("denied", target),
        invoke("recursive", "invoke_tool"),
        invoke("builtin", "shell"),
        invoke("undisclosed", "mcp__repo__unknown"),
        ToolCall {
            id: tcid("raw"),
            name: target.into(),
            arguments: ToolArguments::Valid(args.clone()),
        },
    ];
    let shared = SharedState::new(vec![
        model_reply("run", calls.clone(), FinishReason::ToolCalls),
        model_reply("done", vec![], FinishReason::Stop),
    ]);
    *shared.deny_second_tool.lock().map_err(|_| "lock")? = true;
    let (events, _) = spawn_test_peers(&mut runtime, &shared);
    let _handle = spawn_orchestrator_module(&mut runtime, OrchestratorModuleConfig::default())?;
    runtime.bus().send_command_wait(
        Envelope::new(
            TraceContext::new(),
            RunStart {
                session_id: sid("s-extension"),
                input: ConversationMessage::user_text("push"),
                profile_id: None,
                policy_mode: None,
                root_session_id: None,
                parent_run_id: None,
            },
        ),
        Duration::from_secs(2),
    )??;
    recv_evt(&events, |e| matches!(e, ObservedEvt::RunFinished(_)));
    let checked = shared.checked.lock().map_err(|_| "lock")?;
    for real in &checked[..2] {
        assert_eq!(real.name, target);
        assert_eq!(real.arguments, ToolArguments::Valid(args.clone()));
    }
    assert!(
        checked[2..]
            .iter()
            .all(|c| matches!(c.arguments, ToolArguments::Malformed { .. }))
    );
    let dispatched = shared.dispatched.lock().map_err(|_| "lock")?;
    assert_eq!(dispatched.len(), 1);
    assert_eq!(dispatched[0].tool_call, checked[0]);
    assert_eq!(
        dispatched[0].expected_extension.as_deref(),
        mock_routes().disclosed.get(target)
    );
    let steps = shared.committed_steps.lock().map_err(|_| "lock")?;
    let step = steps
        .iter()
        .find(|s| s.step_index.as_u32() == 1 && s.status == StepStatus::Complete)
        .ok_or("step")?;
    assert_eq!(step.assistant_message.tool_calls, calls);
    assert_eq!(step.tool_results.len(), calls.len());
    for (call, result) in calls.iter().zip(&step.tool_results) {
        assert_eq!(result.tool_call_id, call.id);
        assert_eq!(result.tool_name, call.name);
    }
    assert!(matches!(
        step.tool_results[0].outcome,
        ToolOutcome::Success { .. }
    ));
    assert!(matches!(
        step.tool_results[1].outcome,
        ToolOutcome::Error {
            code: ModelErrorCode::PolicyDenied,
            ..
        }
    ));
    assert!(
        step.tool_results[2..]
            .iter()
            .all(|r| matches!(r.outcome, ToolOutcome::Error { .. }))
    );
    drop(steps);
    drop(dispatched);
    drop(checked);
    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
    Ok(())
}

#[test]
fn search_model_usage_is_counted_once_in_run_total() -> Result<(), Box<dyn std::error::Error>> {
    let mut runtime = BusRuntime::new(BusHandle::new());
    let call = ToolCall {
        id: tcid("web"),
        name: "web_search".into(),
        arguments: ToolArguments::Valid(json!({"query": "rust"})),
    };
    let shared = SharedState::new(vec![
        model_reply("search", vec![call], FinishReason::ToolCalls),
        model_reply("done", Vec::new(), FinishReason::Stop),
    ]);
    let (events, _) = spawn_test_peers(&mut runtime, &shared);
    let _handle = spawn_orchestrator_module(&mut runtime, OrchestratorModuleConfig::default())?;
    runtime.bus().send_command_wait(
        Envelope::new(
            TraceContext::new(),
            RunStart {
                session_id: sid("s-search"),
                input: ConversationMessage::user_text("search"),
                profile_id: None,
                policy_mode: None,
                root_session_id: None,
                parent_run_id: None,
            },
        ),
        Duration::from_secs(2),
    )??;
    let ObservedEvt::RunFinished(RunFinished {
        outcome: RunOutcome::Completed { total_usage, .. },
        ..
    }) = recv_evt(&events, |e| matches!(e, ObservedEvt::RunFinished(_)))
    else {
        return Err("run did not complete".into());
    };
    assert_eq!(
        (total_usage.input_tokens, total_usage.output_tokens),
        (107, 23)
    );
    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
    Ok(())
}

#[test]
fn serial_tools_skip_denied_items_and_commit_coalesced_step() {
    let mut runtime = BusRuntime::new(BusHandle::new());
    let calls = vec![
        ToolCall {
            id: tcid("t1"),
            name: "mock_read".to_owned(),
            arguments: ToolArguments::Valid(json!({"path": "a.rs"})),
        },
        ToolCall {
            id: tcid("t2"),
            name: "mock_write".to_owned(),
            arguments: ToolArguments::Valid(json!({"path": "b.rs"})),
        },
        ToolCall {
            id: tcid("t3"),
            name: "mock_search".to_owned(),
            arguments: ToolArguments::Valid(json!({"q": "foo"})),
        },
    ];
    let shared = SharedState::new(vec![
        model_reply("step1", calls, FinishReason::ToolCalls),
        model_reply("done", Vec::new(), FinishReason::Stop),
    ]);
    *shared
        .deny_second_tool
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}")) = true;
    let (evt_rx, _) = spawn_test_peers(&mut runtime, &shared);
    let _handle = spawn_orchestrator_module(&mut runtime, OrchestratorModuleConfig::default())
        .unwrap_or_else(|e| unreachable!("{e}"));

    let _ = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunStart {
                    session_id: sid("s-serial"),
                    input: ConversationMessage::user_text("run tools"),
                    profile_id: None,
                    policy_mode: Some(PolicyMode::FullAuto),
                    root_session_id: None,
                    parent_run_id: None,
                },
            ),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| unreachable!("{e}"))
        .unwrap_or_else(|e| unreachable!("{e}"));

    recv_evt(&evt_rx, |e| matches!(e, ObservedEvt::RunFinished(_)));

    assert_eq!(
        *shared
            .policy_modes
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}")),
        [PolicyMode::FullAuto]
    );
    let executed = shared
        .executed_tools
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"))
        .clone();
    assert_eq!(executed, vec!["t1", "t3"]);

    let steps = shared
        .committed_steps
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"));
    let final_step1 = steps
        .iter()
        .find(|s| s.step_index.as_u32() == 1 && s.status == StepStatus::Complete)
        .unwrap_or_else(|| unreachable!("expected complete step 1"));
    assert_eq!(final_step1.tool_results.len(), 3);
    assert!(matches!(
        final_step1.tool_results[1].outcome,
        ToolOutcome::Error {
            code: ModelErrorCode::PolicyDenied,
            ..
        }
    ));
    drop(steps);

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
}

#[test]
#[allow(clippy::too_many_lines)]
fn pre_tool_cancel_discards_draft_and_forwards_cancel_notice() {
    let mut runtime = BusRuntime::new(BusHandle::new());
    let call = ToolCall {
        id: tcid("t1"),
        name: "mock_write".to_owned(),
        arguments: ToolArguments::Valid(json!({"path": "a.rs"})),
    };
    let shared = SharedState::new(vec![model_reply(
        "step1",
        vec![call],
        FinishReason::ToolCalls,
    )]);
    *shared
        .hold_policy
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}")) = true;
    let (evt_rx, sig_rx) = spawn_test_peers(&mut runtime, &shared);
    let _handle = spawn_orchestrator_module(&mut runtime, OrchestratorModuleConfig::default())
        .unwrap_or_else(|e| unreachable!("{e}"));

    let started = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunStart {
                    session_id: sid("s-pre-cancel"),
                    input: ConversationMessage::user_text("edit file"),
                    profile_id: None,
                    policy_mode: None,
                    root_session_id: None,
                    parent_run_id: None,
                },
            ),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| unreachable!("{e}"))
        .unwrap_or_else(|e| unreachable!("{e}"));

    assert_eq!(
        sig_rx.recv_timeout(Duration::from_secs(2)),
        Ok("policy_held")
    );
    assert_eq!(
        *shared
            .policy_modes
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}")),
        [PolicyMode::Interactive]
    );

    let ack = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunCancel {
                    run_id: started.run_id,
                    reason: CancelReason::UserRequested,
                },
            ),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| unreachable!("{e}"))
        .unwrap_or_else(|e| unreachable!("{e}"));
    assert!(ack.accepted);

    let cancelled = recv_evt(&evt_rx, |e| matches!(e, ObservedEvt::RunCancelled(_)));
    assert!(matches!(
        cancelled,
        ObservedEvt::RunCancelled(RunCancelled {
            outcome: RunOutcome::Cancelled {
                reason: CancelReason::UserRequested,
                ..
            }
        })
    ));
    assert!(
        shared
            .committed_steps
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .is_empty()
    );
    // The notice is delivered on the policy module's own thread, so it can land
    // after the terminal event that this test already observed.
    wait_for("the policy cancel notice", || {
        shared
            .cancel_notices
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .contains(&"policy".to_owned())
    });

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
}

#[allow(clippy::too_many_lines)]
#[test]
fn executing_tools_cancel_waits_for_in_flight_tool_and_pads_remaining() {
    let mut runtime = BusRuntime::new(BusHandle::new());
    let calls = vec![
        ToolCall {
            id: tcid("t1"),
            name: "mock_write".to_owned(),
            arguments: ToolArguments::Valid(json!({"path": "a.rs"})),
        },
        ToolCall {
            id: tcid("t2"),
            name: "mock_read".to_owned(),
            arguments: ToolArguments::Valid(json!({"path": "b.rs"})),
        },
    ];
    let shared = SharedState::new(vec![model_reply("step1", calls, FinishReason::ToolCalls)]);
    *shared
        .hold_first_tool
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}")) = true;
    let (evt_rx, sig_rx) = spawn_test_peers(&mut runtime, &shared);
    let handle = spawn_orchestrator_module(&mut runtime, OrchestratorModuleConfig::default())
        .unwrap_or_else(|e| unreachable!("{e}"));

    let started = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunStart {
                    session_id: sid("s-exec-cancel"),
                    input: ConversationMessage::user_text("edit two files"),
                    profile_id: None,
                    policy_mode: None,
                    root_session_id: None,
                    parent_run_id: None,
                },
            ),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| unreachable!("{e}"))
        .unwrap_or_else(|e| unreachable!("{e}"));

    assert_eq!(sig_rx.recv_timeout(Duration::from_secs(2)), Ok("tool_held"));

    let _ = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunCancel {
                    run_id: started.run_id.clone(),
                    reason: CancelReason::UserRequested,
                },
            ),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| unreachable!("{e}"))
        .unwrap_or_else(|e| unreachable!("{e}"));

    // Complete in-flight Tool 1 with Success (simulating atomic write finished before cancel)
    let (cmd, reply) = shared
        .pending_tool
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"))
        .take()
        .unwrap_or_else(|| unreachable!("expected held tool"));
    reply.reply(Ok(ToolResult::success(
        cmd.tool_call.id,
        cmd.tool_call.name,
        "written",
        None,
    )));

    recv_evt(&evt_rx, |e| matches!(e, ObservedEvt::RunCancelled(_)));

    // Idempotent second cancel returns accepted = false
    let second_ack = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunCancel {
                    run_id: started.run_id,
                    reason: CancelReason::UserRequested,
                },
            ),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| unreachable!("{e}"))
        .unwrap_or_else(|e| unreachable!("{e}"));
    assert!(!second_ack.accepted);

    let executed = shared
        .executed_tools
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"))
        .clone();
    assert_eq!(executed, vec!["t1"]); // t2 never executed

    let steps = shared
        .committed_steps
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"));
    let cancel_step = steps
        .last()
        .unwrap_or_else(|| unreachable!("expected cancelled step"));
    assert_eq!(cancel_step.status, StepStatus::Cancelled);
    assert!(matches!(
        cancel_step.tool_results[0].outcome,
        ToolOutcome::Success { .. }
    ));
    assert!(matches!(
        cancel_step.tool_results[1].outcome,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolCancelled,
            ..
        }
    ));
    drop(steps);

    assert_eq!(handle.metrics().cancelled_with_side_effects, 1);

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
}

#[allow(clippy::too_many_lines)]
#[test]
fn busy_lock_rejects_concurrent_runs_while_approval_pending() {
    let mut runtime = BusRuntime::new(BusHandle::new());
    let call = ToolCall {
        id: tcid("t1"),
        name: "mock_write".to_owned(),
        arguments: ToolArguments::Valid(json!({"path": "a.rs"})),
    };
    let shared = SharedState::new(vec![model_reply(
        "step1",
        vec![call],
        FinishReason::ToolCalls,
    )]);
    *shared
        .hold_policy
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}")) = true;
    let (evt_rx, sig_rx) = spawn_test_peers(&mut runtime, &shared);

    let cfg = OrchestratorModuleConfig {
        max_active_runs: 1,
        ..Default::default()
    };
    let _handle =
        spawn_orchestrator_module(&mut runtime, cfg).unwrap_or_else(|e| unreachable!("{e}"));

    let started = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunStart {
                    session_id: sid("s-busy"),
                    input: ConversationMessage::user_text("pause in approval"),
                    profile_id: None,
                    policy_mode: None,
                    root_session_id: None,
                    parent_run_id: None,
                },
            ),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| unreachable!("{e}"))
        .unwrap_or_else(|e| unreachable!("{e}"));

    assert_eq!(
        sig_rx.recv_timeout(Duration::from_secs(2)),
        Ok("policy_held")
    );

    // Busy lock blocks both same-session and second-session (max_active_runs = 1)
    let busy_same = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunStart {
                    session_id: sid("s-busy"),
                    input: ConversationMessage::user_text("dup"),
                    profile_id: None,
                    policy_mode: None,
                    root_session_id: None,
                    parent_run_id: None,
                },
            ),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| unreachable!("{e}"));
    assert!(matches!(busy_same, Err(SystemError::SessionBusy(_))));

    let busy_global = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunStart {
                    session_id: sid("s-other"),
                    input: ConversationMessage::user_text("other"),
                    profile_id: None,
                    policy_mode: None,
                    root_session_id: None,
                    parent_run_id: None,
                },
            ),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| unreachable!("{e}"));
    assert!(matches!(busy_global, Err(SystemError::SessionBusy(_))));

    // Cancel the pending run to release the session lock for graceful shutdown: a pre-tool
    // `CheckingPolicy` run carries no external side effects, so it cancels immediately.
    let ack = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunCancel {
                    run_id: started.run_id,
                    reason: CancelReason::UserRequested,
                },
            ),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| unreachable!("{e}"))
        .unwrap_or_else(|e| unreachable!("{e}"));
    assert!(ack.accepted);

    let cancelled = recv_evt(&evt_rx, |e| matches!(e, ObservedEvt::RunCancelled(_)));
    assert!(matches!(
        cancelled,
        ObservedEvt::RunCancelled(RunCancelled {
            outcome: RunOutcome::Cancelled {
                reason: CancelReason::UserRequested,
                ..
            }
        })
    ));

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
}
