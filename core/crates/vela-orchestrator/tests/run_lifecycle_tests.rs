//! Black-box integration tests for `RunStart` validation, three-tier profile resolution,
//! multi-step loop, `Length` truncation, `ContentFilter`, `MaxStepsExceeded`, and `WorkingState`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde_json::json;
use vela_bus::{
    BusHandle, BusRuntime, DeliveryLane, DispatchTable, ModuleContext, ModuleId, ModuleSpec,
};
use vela_orchestrator::{OrchestratorModuleConfig, spawn_orchestrator_module};
use vela_protocol::contracts::config::ConfigGetProfile;
use vela_protocol::contracts::context::{AssembleStats, ContextAssemble, ModelInput, WorkingState};
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::contracts::model::{ModelGenerate, ModelGenerateReply};
use vela_protocol::contracts::orchestrator::{
    RunFailed, RunFinished, RunStart, RunStarted, StepFinished, StepStarted,
};
use vela_protocol::contracts::policy::{PolicyCheck, PolicyCheckReply, ToolCallVerdict};
use vela_protocol::contracts::session::{
    HistoryEntry, SessionAppendUserMessage, SessionCommitStep, SessionFinishRun, SessionLoad,
    SessionLoadResult, SessionMeta,
};
use vela_protocol::contracts::tool::ToolExecute;
use vela_protocol::{
    CacheHints, ContentPart, ConversationMessage, Envelope, FinishReason, ModelOptions, PolicyMode,
    ProfileId, ProfileSnapshot, RunOutcome, StepRecord, SystemError, TokenUsage, ToolArguments,
    ToolCall, ToolCallId, ToolFilter, ToolResult, TraceContext,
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

fn make_profile(id: &str, max_steps: u32) -> ProfileSnapshot {
    ProfileSnapshot {
        profile_id: pid(id),
        config_revision: 1,
        system_prompt: "system".to_owned(),
        model_id: "mock-model".to_owned(),
        tool_allowlist: ToolFilter::All,
        policy_mode: PolicyMode::FullAuto,
        max_steps,
        model_options: ModelOptions::default(),
    }
}

fn make_meta(session: &str, default_profile: Option<&str>) -> SessionMeta {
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
        default_profile_id: default_profile.map(pid),
        next_seq: 1,
        created_at: std::time::SystemTime::now(),
        updated_at: std::time::SystemTime::now(),
        deleted_at: None,
        trash_batch_id: None,
    }
}

#[derive(Default)]
struct MockRecords {
    committed_steps: Vec<StepRecord>,
    finished_outcomes: Vec<RunOutcome>,
    working_states_seen: Vec<Option<WorkingState>>,
    is_final_steps_seen: Vec<bool>,
    hosted_search_allowed: Vec<bool>,
    policy_calls: usize,
    tool_calls: usize,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
enum ObservedEvent {
    RunStarted(RunStarted),
    StepStarted(StepStarted),
    StepFinished(StepFinished),
    RunFinished(RunFinished),
    RunFailed(RunFailed),
}

struct MockEnv {
    sessions: Mutex<HashMap<String, SessionMeta>>,
    next_seq: Mutex<HashMap<String, u64>>,
    profiles: Mutex<HashMap<String, ProfileSnapshot>>,
    model_replies: Mutex<Vec<ModelGenerateReply>>,
    records: Arc<Mutex<MockRecords>>,
}

impl MockEnv {
    fn new(profiles: Vec<ProfileSnapshot>, replies: Vec<ModelGenerateReply>) -> Arc<Self> {
        let mut pmap = HashMap::new();
        for p in profiles {
            pmap.insert(p.profile_id.as_str().to_owned(), p);
        }
        Arc::new(Self {
            sessions: Mutex::new(HashMap::new()),
            next_seq: Mutex::new(HashMap::new()),
            profiles: Mutex::new(pmap),
            model_replies: Mutex::new(replies),
            records: Arc::new(Mutex::new(MockRecords::default())),
        })
    }

    fn insert_session(&self, meta: SessionMeta) {
        if let Ok(mut guard) = self.sessions.lock() {
            guard.insert(meta.session_id.as_str().to_owned(), meta);
        }
    }
}

#[allow(clippy::too_many_lines)]
fn spawn_mocks(
    runtime: &mut BusRuntime,
    env: &Arc<MockEnv>,
) -> mpsc::Receiver<(TraceContext, ObservedEvent)> {
    let ses_env = Arc::clone(env);
    let ses_id = ModuleId::new("mock-session").unwrap_or_else(|e| unreachable!("{e}"));
    let _ = runtime.spawn_module(
        ModuleSpec::new(ses_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) =
                bus.register_command::<SessionLoad>(&ses_id, mailbox.clone(), DeliveryLane::Normal)
            {
                let e = Arc::clone(&ses_env);
                table.on_command::<SessionLoad>(op, move |_ctx, cmd, reply| {
                    let key = cmd.payload.session_id.as_str().to_owned();
                    let meta = e.sessions.lock().ok().and_then(|g| g.get(&key).cloned());
                    match meta {
                        Some(m) => reply.reply(Ok(SessionLoadResult {
                            prompt: None,
                            meta: m,
                            latest_seq: 0,
                            latest_run: None,
                            entries: Vec::<HistoryEntry>::new(),
                        })),
                        None => {
                            reply.reply(Err(SystemError::SessionNotFound(cmd.payload.session_id)));
                        }
                    }
                });
            }
            if let Ok(op) = bus.register_command::<SessionAppendUserMessage>(
                &ses_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                let e = Arc::clone(&ses_env);
                table.on_command::<SessionAppendUserMessage>(op, move |_ctx, cmd, reply| {
                    let seq = if let Ok(mut guard) = e.next_seq.lock() {
                        let entry = guard
                            .entry(cmd.payload.session_id.as_str().to_owned())
                            .or_insert(0);
                        *entry += 1;
                        *entry
                    } else {
                        1
                    };
                    reply.reply(Ok(seq));
                });
            }
            if let Ok(op) = bus.register_command::<SessionCommitStep>(
                &ses_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                let e = Arc::clone(&ses_env);
                table.on_command::<SessionCommitStep>(op, move |_ctx, cmd, reply| {
                    if let Ok(mut rec) = e.records.lock() {
                        rec.committed_steps.push(cmd.payload.step);
                    }
                    let seq = if let Ok(mut guard) = e.next_seq.lock() {
                        let entry = guard
                            .entry(cmd.payload.session_id.as_str().to_owned())
                            .or_insert(0);
                        *entry += 1;
                        *entry
                    } else {
                        1
                    };
                    reply.reply(Ok(seq));
                });
            }
            if let Ok(op) = bus.register_command::<SessionFinishRun>(
                &ses_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                let e = Arc::clone(&ses_env);
                table.on_command::<SessionFinishRun>(op, move |_ctx, cmd, reply| {
                    if let Ok(mut rec) = e.records.lock() {
                        rec.finished_outcomes.push(cmd.payload.outcome);
                    }
                    reply.reply(Ok(()));
                });
            }
        },
    );

    let cfg_env = Arc::clone(env);
    let cfg_id = ModuleId::new("mock-config").unwrap_or_else(|e| unreachable!("{e}"));
    let _ = runtime.spawn_module(
        ModuleSpec::new(cfg_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) = bus.register_command::<ConfigGetProfile>(
                &cfg_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                let e = Arc::clone(&cfg_env);
                table.on_command::<ConfigGetProfile>(op, move |_ctx, cmd, reply| {
                    let target = cmd.payload.profile_id.unwrap_or_else(|| pid("default"));
                    let prof = e
                        .profiles
                        .lock()
                        .ok()
                        .and_then(|g| g.get(target.as_str()).cloned());
                    match prof {
                        Some(p) => reply.reply(Ok(p)),
                        None => reply.reply(Err(SystemError::ProfileNotFound(target))),
                    }
                });
            }
        },
    );

    let ctx_env = Arc::clone(env);
    let ctx_id = ModuleId::new("mock-context").unwrap_or_else(|e| unreachable!("{e}"));
    let _ = runtime.spawn_module(
        ModuleSpec::new(ctx_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) = bus.register_command::<ContextAssemble>(
                &ctx_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                let e = Arc::clone(&ctx_env);
                table.on_command::<ContextAssemble>(op, move |_ctx, cmd, reply| {
                    if let Ok(mut rec) = e.records.lock() {
                        rec.working_states_seen.push(cmd.payload.working_state);
                        rec.is_final_steps_seen.push(cmd.payload.is_final_step);
                    }
                    reply.reply(Ok(ModelInput {
                        extensions: vela_protocol::contracts::context::ExtensionRoutes::default(),
                        model_id: cmd.payload.profile.model_id,
                        system_prompt: cmd.payload.profile.system_prompt,
                        messages: Vec::new(),
                        tools: ["mock_read"]
                            .into_iter()
                            .map(|name| vela_protocol::ToolSchema {
                                name: name.to_owned(),
                                description: String::new(),
                                parameters_schema: vela_protocol::JsonSchema::new(
                                    serde_json::json!({}),
                                ),
                            })
                            .collect(),
                        allow_hosted_web_search: !cmd.payload.is_final_step,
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

    let mod_env = Arc::clone(env);
    let mod_id = ModuleId::new("mock-model").unwrap_or_else(|e| unreachable!("{e}"));
    let _ = runtime.spawn_module(
        ModuleSpec::new(mod_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) = bus.register_command::<ModelGenerate>(
                &mod_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                let e = Arc::clone(&mod_env);
                table.on_command::<ModelGenerate>(op, move |_ctx, cmd, reply| {
                    if let Ok(mut rec) = e.records.lock() {
                        rec.hosted_search_allowed
                            .push(cmd.payload.allow_hosted_web_search);
                    }
                    let next = e.model_replies.lock().ok().and_then(|mut q| {
                        if q.is_empty() {
                            None
                        } else {
                            Some(q.remove(0))
                        }
                    });
                    match next {
                        Some(rep) => reply.reply(Ok(rep)),
                        None => reply.reply(Err(SystemError::model_provider(
                            "no mock model reply queued",
                        ))),
                    }
                });
            }
        },
    );

    let pol_env = Arc::clone(env);
    let pol_id = ModuleId::new("mock-policy").unwrap_or_else(|e| unreachable!("{e}"));
    let _ = runtime.spawn_module(
        ModuleSpec::new(pol_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) =
                bus.register_command::<PolicyCheck>(&pol_id, mailbox.clone(), DeliveryLane::Normal)
            {
                let e = Arc::clone(&pol_env);
                table.on_command::<PolicyCheck>(op, move |_ctx, cmd, reply| {
                    if let Ok(mut rec) = e.records.lock() {
                        rec.policy_calls += 1;
                    }
                    let verdicts = cmd
                        .payload
                        .tool_calls
                        .iter()
                        .map(|_| ToolCallVerdict::Allow { matched_rule: None })
                        .collect();
                    reply.reply(Ok(PolicyCheckReply { verdicts }));
                });
            }
        },
    );

    let tool_env = Arc::clone(env);
    let tool_id = ModuleId::new("mock-tool").unwrap_or_else(|e| unreachable!("{e}"));
    let _ = runtime.spawn_module(
        ModuleSpec::new(tool_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) =
                bus.register_command::<ToolExecute>(&tool_id, mailbox.clone(), DeliveryLane::Normal)
            {
                let e = Arc::clone(&tool_env);
                table.on_command::<ToolExecute>(op, move |_ctx, cmd, reply| {
                    if let Ok(mut rec) = e.records.lock() {
                        rec.tool_calls += 1;
                    }
                    reply.reply(Ok(ToolResult::success(
                        cmd.payload.tool_call.id,
                        cmd.payload.tool_call.name,
                        "file content",
                        None,
                    )));
                });
            }
        },
    );

    let (evt_tx, evt_rx) = mpsc::channel();
    let obs_id = ModuleId::new("mock-observer").unwrap_or_else(|e| unreachable!("{e}"));
    let _ = runtime.spawn_module(
        ModuleSpec::new(obs_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            let tx1 = evt_tx.clone();
            let op = bus.subscribe_event::<RunStarted>(&obs_id, mailbox.clone());
            table.on_event::<RunStarted>(op, move |_ctx, env| {
                let _ = tx1.send((env.meta.trace, ObservedEvent::RunStarted(env.payload)));
            });
            let tx2 = evt_tx.clone();
            let op = bus.subscribe_event::<StepStarted>(&obs_id, mailbox.clone());
            table.on_event::<StepStarted>(op, move |_ctx, env| {
                let _ = tx2.send((env.meta.trace, ObservedEvent::StepStarted(env.payload)));
            });
            let tx3 = evt_tx.clone();
            let op = bus.subscribe_event::<StepFinished>(&obs_id, mailbox.clone());
            table.on_event::<StepFinished>(op, move |_ctx, env| {
                let _ = tx3.send((env.meta.trace, ObservedEvent::StepFinished(env.payload)));
            });
            let tx4 = evt_tx.clone();
            let op = bus.subscribe_event::<RunFinished>(&obs_id, mailbox.clone());
            table.on_event::<RunFinished>(op, move |_ctx, env| {
                let _ = tx4.send((env.meta.trace, ObservedEvent::RunFinished(env.payload)));
            });
            let tx5 = evt_tx;
            let op = bus.subscribe_event::<RunFailed>(&obs_id, mailbox.clone());
            table.on_event::<RunFailed>(op, move |_ctx, env| {
                let _ = tx5.send((env.meta.trace, ObservedEvent::RunFailed(env.payload)));
            });
        },
    );

    evt_rx
}

fn model_reply(
    text: &str,
    tool_calls: Vec<ToolCall>,
    finish_reason: FinishReason,
) -> ModelGenerateReply {
    ModelGenerateReply {
        assistant_message: ConversationMessage::assistant(
            vec![ContentPart::Text(text.to_owned())],
            tool_calls,
        ),
        usage: TokenUsage {
            input_tokens: 100,
            output_tokens: 20,
            ..Default::default()
        },
        finish_reason,
        resolved_provider: "mock".to_owned(),
        response_id: None,
    }
}

fn recv_until<F>(rx: &mpsc::Receiver<(TraceContext, ObservedEvent)>, pred: F) -> ObservedEvent
where
    F: Fn(&ObservedEvent) -> bool,
{
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let rem = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for expected event");
        if let Ok((_, evt)) = rx.recv_timeout(rem)
            && pred(&evt)
        {
            return evt;
        }
    }
}

#[allow(clippy::too_many_lines)]
#[test]
fn three_tier_profile_precedence_and_validation_lock_cleanup() {
    let mut runtime = BusRuntime::new(BusHandle::new());
    let env = MockEnv::new(
        vec![
            make_profile("default", 5),
            make_profile("session-prof", 5),
            make_profile("override-prof", 5),
        ],
        vec![
            model_reply("done 1", Vec::new(), FinishReason::Stop),
            model_reply("done 2", Vec::new(), FinishReason::Stop),
            model_reply("done 3", Vec::new(), FinishReason::Stop),
        ],
    );
    env.insert_session(make_meta("s-default", None));
    env.insert_session(make_meta("s-with-prof", Some("session-prof")));
    let evt_rx = spawn_mocks(&mut runtime, &env);
    let _handle = spawn_orchestrator_module(&mut runtime, OrchestratorModuleConfig::default())
        .unwrap_or_else(|e| unreachable!("{e}"));

    // Non-user message rejected immediately without touching session lock
    let bad_role = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunStart {
                    session_id: sid("s-default"),
                    input: ConversationMessage::assistant(Vec::new(), Vec::new()),
                    profile_id: None,
                    policy_mode: None,
                    root_session_id: None,
                    parent_run_id: None,
                },
            ),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| unreachable!("{e}"));
    assert!(bad_role.is_err());

    // Unknown session releases PendingInit lock
    let missing_ses = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunStart {
                    session_id: sid("missing"),
                    input: ConversationMessage::user_text("hi"),
                    profile_id: None,
                    policy_mode: None,
                    root_session_id: None,
                    parent_run_id: None,
                },
            ),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| unreachable!("{e}"));
    assert!(matches!(missing_ses, Err(SystemError::SessionNotFound(_))));

    // Unknown profile releases PendingInit lock so subsequent valid RunStart succeeds
    let missing_prof = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunStart {
                    session_id: sid("s-default"),
                    input: ConversationMessage::user_text("hi"),
                    profile_id: Some(pid("nope")),
                    policy_mode: None,
                    root_session_id: None,
                    parent_run_id: None,
                },
            ),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| unreachable!("{e}"));
    assert!(matches!(missing_prof, Err(SystemError::ProfileNotFound(_))));

    // Tier 3 fallback -> default
    let r1 = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunStart {
                    session_id: sid("s-default"),
                    input: ConversationMessage::user_text("hi"),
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
    assert_eq!(r1.resolved_profile_id, pid("default"));
    recv_until(&evt_rx, |e| matches!(e, ObservedEvent::RunFinished(_)));

    // Tier 2 -> SessionMeta.default_profile_id
    let r2 = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunStart {
                    session_id: sid("s-with-prof"),
                    input: ConversationMessage::user_text("hi"),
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
    assert_eq!(r2.resolved_profile_id, pid("session-prof"));
    recv_until(&evt_rx, |e| matches!(e, ObservedEvent::RunFinished(_)));

    // Tier 1 -> RunStart.profile_id overrides session default
    let r3 = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunStart {
                    session_id: sid("s-with-prof"),
                    input: ConversationMessage::user_text("hi"),
                    profile_id: Some(pid("override-prof")),
                    policy_mode: None,
                    root_session_id: None,
                    parent_run_id: None,
                },
            ),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| unreachable!("{e}"))
        .unwrap_or_else(|e| unreachable!("{e}"));
    assert_eq!(r3.resolved_profile_id, pid("override-prof"));
    recv_until(&evt_rx, |e| matches!(e, ObservedEvent::RunFinished(_)));

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
}

#[test]
fn multi_step_tracks_working_state_and_final_step_flag() {
    let mut runtime = BusRuntime::new(BusHandle::new());
    let call = ToolCall {
        id: tcid("tc-1"),
        name: "mock_read".to_owned(),
        arguments: ToolArguments::Valid(json!({"path": "crates/app.rs"})),
    };
    let env = MockEnv::new(
        vec![make_profile("default", 3)],
        vec![
            model_reply("", Vec::new(), FinishReason::PauseTurn),
            model_reply("reading", vec![call], FinishReason::ToolCalls),
            model_reply("summary complete", Vec::new(), FinishReason::Stop),
        ],
    );
    env.insert_session(make_meta("s-1", None));
    let evt_rx = spawn_mocks(&mut runtime, &env);
    let _handle = spawn_orchestrator_module(&mut runtime, OrchestratorModuleConfig::default())
        .unwrap_or_else(|e| unreachable!("{e}"));

    let reply = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunStart {
                    session_id: sid("s-1"),
                    input: ConversationMessage::user_text("Check crates/app.rs"),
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
    assert_eq!(reply.session_id, sid("s-1"));

    let finished = recv_until(&evt_rx, |e| matches!(e, ObservedEvent::RunFinished(_)));
    let ObservedEvent::RunFinished(RunFinished {
        outcome:
            RunOutcome::Completed {
                total_steps,
                truncated,
                finish_reason,
                ..
            },
    }) = finished
    else {
        unreachable!("expected RunFinished::Completed");
    };
    assert_eq!(total_steps, 3);
    assert!(!truncated);
    assert_eq!(finish_reason, FinishReason::Stop);

    let rec = env.records.lock().unwrap_or_else(|e| unreachable!("{e}"));
    assert_eq!(rec.is_final_steps_seen, vec![false, false, true]);
    assert_eq!(rec.hosted_search_allowed, vec![true, true, false]);
    assert_eq!(rec.working_states_seen.len(), 3);
    assert_eq!(
        rec.working_states_seen[0].as_ref().map(|w| w.goal.as_str()),
        Some("Check crates/app.rs")
    );
    assert_eq!(
        rec.working_states_seen[2]
            .as_ref()
            .map(|w| w.active_files.clone()),
        Some(Vec::new())
    );
    drop(rec);

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
}

#[allow(clippy::too_many_lines)]
#[test]
fn length_truncation_completes_while_content_filter_and_max_steps_fail_without_tool_exec() {
    let mut runtime = BusRuntime::new(BusHandle::new());
    let call = ToolCall {
        id: tcid("tc-max"),
        name: "mock_read".to_owned(),
        arguments: ToolArguments::Valid(json!({"path": "a.rs"})),
    };
    let env = MockEnv::new(
        vec![make_profile("default", 1)],
        vec![
            model_reply("partial text", Vec::new(), FinishReason::Length),
            model_reply("blocked", Vec::new(), FinishReason::ContentFilter),
            model_reply(
                "wants tool at max_steps",
                vec![call],
                FinishReason::ToolCalls,
            ),
        ],
    );
    env.insert_session(make_meta("s-len", None));
    env.insert_session(make_meta("s-cf", None));
    env.insert_session(make_meta("s-max", None));
    let evt_rx = spawn_mocks(&mut runtime, &env);
    let handle = spawn_orchestrator_module(&mut runtime, OrchestratorModuleConfig::default())
        .unwrap_or_else(|e| unreachable!("{e}"));

    // 1. FinishReason::Length -> Completed { truncated: true }
    let _ = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunStart {
                    session_id: sid("s-len"),
                    input: ConversationMessage::user_text("hello"),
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
    let len_evt = recv_until(&evt_rx, |e| matches!(e, ObservedEvent::RunFinished(_)));
    assert!(matches!(
        len_evt,
        ObservedEvent::RunFinished(RunFinished {
            outcome: RunOutcome::Completed {
                truncated: true,
                finish_reason: FinishReason::Length,
                ..
            }
        })
    ));

    // 2. FinishReason::ContentFilter -> RunFailed(ModelProviderError)
    let _ = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunStart {
                    session_id: sid("s-cf"),
                    input: ConversationMessage::user_text("hello"),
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
    let cf_evt = recv_until(&evt_rx, |e| matches!(e, ObservedEvent::RunFailed(_)));
    assert!(matches!(
        cf_evt,
        ObservedEvent::RunFailed(RunFailed {
            outcome: RunOutcome::Failed {
                error: SystemError::ModelProviderError { .. },
                ..
            }
        })
    ));

    // 3. MaxStepsExceeded -> neither PolicyCheck nor ToolExecute invoked
    let _ = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunStart {
                    session_id: sid("s-max"),
                    input: ConversationMessage::user_text("hello"),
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
    let max_evt = recv_until(&evt_rx, |e| matches!(e, ObservedEvent::RunFailed(_)));
    assert!(matches!(
        max_evt,
        ObservedEvent::RunFailed(RunFailed {
            outcome: RunOutcome::Failed {
                error: SystemError::MaxStepsExceeded { max_steps: 1 },
                ..
            }
        })
    ));

    let rec = env.records.lock().unwrap_or_else(|e| unreachable!("{e}"));
    assert_eq!(rec.policy_calls, 0);
    assert_eq!(rec.tool_calls, 0);
    assert_eq!(rec.committed_steps.len(), 1); // Only the Length-truncated step committed
    drop(rec);

    let snap = handle.metrics();
    assert_eq!(snap.runs_completed, 1);
    assert_eq!(snap.runs_failed, 2);
    assert_eq!(snap.max_steps_exceeded, 1);

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
}
