//! Black-box integration tests for `Manager` + `Worker` orchestration:
//! parallel `read_only` surveys returning `[agent_id=...]`, resuming a surveyed worker into
//! `mode="write"` with full history reuse, cross-session resume rejection, dynamic
//! `thinking_effort` clamping, `ConfigUpdated` refresh, and cascading cancellation.

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde_json::json;
use vela_bus::{
    BusHandle, BusRuntime, DeliveryLane, DispatchTable, MailboxSender, ModuleContext, ModuleId,
    ModuleSpec,
};
use vela_orchestrator::{OrchestratorModuleConfig, spawn_orchestrator_module};
use vela_protocol::contracts::config::{
    ConfigGetHybrid, ConfigGetProfile, ConfigSection, ConfigUpdated, HybridRoleRoute,
    HybridSnapshot,
};
use vela_protocol::contracts::context::{
    AssembleStats, ContextAssemble, ExtensionRoutes, ModelInput,
};
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::contracts::model::{ModelGenerate, ModelGenerateReply};
use vela_protocol::contracts::orchestrator::{
    RunCancel, RunCancelled, RunFinished, RunStart, RunStarted,
};
use vela_protocol::contracts::policy::{PolicyCheck, PolicyCheckReply, ToolCallVerdict};
use vela_protocol::contracts::session::{
    SessionAppendUserMessage, SessionCommitStep, SessionCreate, SessionFinishRun, SessionLoad,
    SessionLoadResult, SessionMeta,
};
use vela_protocol::contracts::tool::{ToolExecute, WORKER_TOOL};
use vela_protocol::{
    CacheHints, CancelReason, ContentPart, ConversationMessage, Envelope, FinishReason, JsonSchema,
    ModelErrorCode, ModelOptions, PolicyMode, ProfileId, ProfileSnapshot, RunOutcome, SessionId,
    SessionRole, StepRecord, SystemError, ThinkingCapability, ThinkingEffort, TokenUsage,
    ToolArguments, ToolCall, ToolCallId, ToolFilter, ToolOutcome, ToolResult, ToolSchema,
    TraceContext,
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
type MockTable = DispatchTable<ModuleContext<()>>;

fn sid(raw: &str) -> SessionId {
    SessionId::new(raw).unwrap_or_else(|e| unreachable!("{e}"))
}

fn pid(raw: &str) -> ProfileId {
    ProfileId::new(raw).unwrap_or_else(|e| unreachable!("{e}"))
}

fn tcid(raw: &str) -> ToolCallId {
    ToolCallId::new(raw).unwrap_or_else(|e| unreachable!("{e}"))
}

fn call(id: &str, name: &str, args: serde_json::Value) -> ToolCall {
    ToolCall {
        id: tcid(id),
        name: name.to_owned(),
        arguments: ToolArguments::Valid(args),
    }
}

fn root_meta(session: &str) -> SessionMeta {
    let s = sid(session);
    SessionMeta {
        busy_elsewhere: false,
        session_id: s.clone(),
        title: None,
        folder_id: None,
        root_session_id: s,
        parent_session_id: None,
        parent_run_id: None,
        working_directory: PathBuf::from("/tmp/vela-hybrid"),
        default_profile_id: None,
        next_seq: 1,
        created_at: std::time::SystemTime::now(),
        updated_at: std::time::SystemTime::now(),
        deleted_at: None,
        trash_batch_id: None,
    }
}

fn default_profile() -> ProfileSnapshot {
    ProfileSnapshot {
        profile_id: pid("default"),
        config_revision: 1,
        system_prompt: String::new(),
        model_id: "opus:alpha".to_owned(),
        tool_allowlist: ToolFilter::All,
        policy_mode: PolicyMode::WorkspaceAuto,
        max_steps: 6,
        model_options: ModelOptions::default(),
    }
}

fn reply(text: &str, calls: Vec<ToolCall>, finish: FinishReason) -> ModelGenerateReply {
    ModelGenerateReply {
        assistant_message: ConversationMessage::assistant(
            vec![ContentPart::Text(text.to_owned())],
            calls,
        ),
        usage: TokenUsage {
            input_tokens: 20,
            output_tokens: 10,
            ..Default::default()
        },
        finish_reason: finish,
        resolved_provider: "mock".to_owned(),
        response_id: None,
    }
}

struct HybridMock {
    sessions: Mutex<HashMap<String, SessionMeta>>,
    profile: ProfileSnapshot,
    model_queues: Mutex<HashMap<String, VecDeque<ModelGenerateReply>>>,
    context_seen: Mutex<Vec<(String, SessionRole, bool)>>,
    worker_final_steps: Mutex<Vec<bool>>,
    model_seen: Mutex<Vec<(String, String, Option<ThinkingEffort>)>>,
    order_log: Mutex<Vec<String>>,
    committed: Mutex<HashMap<String, Vec<StepRecord>>>,
    user_messages: Mutex<Vec<(String, String)>>,
    load_seen: Mutex<Vec<String>>,
    created_count: Mutex<u64>,
    next_seq: Mutex<u64>,
    hybrid_live: Mutex<HybridSnapshot>,
    hold_worker_model: Mutex<bool>,
    held_worker: Mutex<Option<vela_bus::ReplyHandle<Result<ModelGenerateReply, SystemError>>>>,
}

impl HybridMock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            sessions: Mutex::new(HashMap::new()),
            profile: default_profile(),
            model_queues: Mutex::new(HashMap::new()),
            context_seen: Mutex::new(Vec::new()),
            worker_final_steps: Mutex::new(Vec::new()),
            model_seen: Mutex::new(Vec::new()),
            order_log: Mutex::new(Vec::new()),
            committed: Mutex::new(HashMap::new()),
            user_messages: Mutex::new(Vec::new()),
            load_seen: Mutex::new(Vec::new()),
            created_count: Mutex::new(0),
            next_seq: Mutex::new(0),
            hybrid_live: Mutex::new(HybridSnapshot::default()),
            hold_worker_model: Mutex::new(false),
            held_worker: Mutex::new(None),
        })
    }

    fn seed_sessions(&self, names: &[&str]) {
        let mut map = self.sessions.lock().unwrap_or_else(|e| unreachable!("{e}"));
        for name in names {
            map.insert((*name).to_owned(), root_meta(name));
        }
    }

    fn seed_child_session(&self, id: &str, owner: &str) {
        let mut map = self.sessions.lock().unwrap_or_else(|e| unreachable!("{e}"));
        map.insert(
            id.to_owned(),
            SessionMeta {
                session_id: sid(id),
                root_session_id: sid(owner),
                parent_session_id: Some(sid(owner)),
                ..root_meta(id)
            },
        );
    }

    fn queue(&self, session: &str, replies: Vec<ModelGenerateReply>) {
        self.model_queues
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .insert(session.to_owned(), replies.into());
    }
}

fn reg_session_mocks(
    bus: &BusHandle,
    mod_id: &ModuleId,
    mb: &MailboxSender,
    table: &mut MockTable,
    env: &Arc<HybridMock>,
) {
    let e = Arc::clone(env);
    let op = bus
        .register_command::<SessionLoad>(mod_id, mb.clone(), DeliveryLane::Normal)
        .unwrap_or_else(|e| unreachable!("{e}"));
    table.on_command::<SessionLoad>(op, move |_ctx, req, r| {
        e.load_seen
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .push(req.payload.session_id.as_str().to_owned());
        let meta = e
            .sessions
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .get(req.payload.session_id.as_str())
            .cloned();
        r.reply(
            meta.map(|meta| SessionLoadResult {
                meta,
                prompt: None,
                entries: Vec::new(),
                latest_seq: 0,
                latest_run: None,
            })
            .ok_or_else(|| SystemError::SessionNotFound(req.payload.session_id.clone())),
        );
    });
    let e = Arc::clone(env);
    let op = bus
        .register_command::<SessionCreate>(mod_id, mb.clone(), DeliveryLane::Normal)
        .unwrap_or_else(|e| unreachable!("{e}"));
    table.on_command::<SessionCreate>(op, move |_ctx, req, r| {
        let mut seq = e
            .created_count
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"));
        *seq += 1;
        let id = format!("child-{seq}");
        let parent = req
            .payload
            .parent_session_id
            .clone()
            .unwrap_or_else(|| sid("root"));
        let meta = SessionMeta {
            session_id: sid(&id),
            root_session_id: parent.clone(),
            parent_session_id: Some(parent),
            parent_run_id: req.payload.parent_run_id.clone(),
            working_directory: req
                .payload
                .working_directory
                .unwrap_or_else(|| PathBuf::from("/tmp")),
            default_profile_id: req.payload.default_profile_id,
            ..root_meta(&id)
        };
        e.sessions
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .insert(id, meta.clone());
        r.reply(Ok(meta));
    });
    reg_session_append(bus, mod_id, mb, table, env);
    reg_session_commit(bus, mod_id, mb, table, env);
}

fn reg_session_append(
    bus: &BusHandle,
    mod_id: &ModuleId,
    mb: &MailboxSender,
    table: &mut MockTable,
    env: &Arc<HybridMock>,
) {
    let e = Arc::clone(env);
    let op = bus
        .register_command::<SessionAppendUserMessage>(mod_id, mb.clone(), DeliveryLane::Normal)
        .unwrap_or_else(|e| unreachable!("{e}"));
    table.on_command::<SessionAppendUserMessage>(op, move |_ctx, req, r| {
        let text = req
            .payload
            .message
            .parts
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        e.user_messages
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .push((req.payload.session_id.as_str().to_owned(), text));
        let mut s = e.next_seq.lock().unwrap_or_else(|e| unreachable!("{e}"));
        *s += 1;
        r.reply(Ok(*s));
    });
}

fn reg_session_commit(
    bus: &BusHandle,
    mod_id: &ModuleId,
    mb: &MailboxSender,
    table: &mut MockTable,
    env: &Arc<HybridMock>,
) {
    let e = Arc::clone(env);
    let op = bus
        .register_command::<SessionCommitStep>(mod_id, mb.clone(), DeliveryLane::Normal)
        .unwrap_or_else(|e| unreachable!("{e}"));
    table.on_command::<SessionCommitStep>(op, move |_ctx, req, r| {
        let mut map = e.committed.lock().unwrap_or_else(|e| unreachable!("{e}"));
        let steps = map
            .entry(req.payload.session_id.as_str().to_owned())
            .or_default();
        steps.push(req.payload.step);
        drop(map);
        let mut s = e.next_seq.lock().unwrap_or_else(|e| unreachable!("{e}"));
        *s += 1;
        r.reply(Ok(*s));
    });
    let op = bus
        .register_command::<SessionFinishRun>(mod_id, mb.clone(), DeliveryLane::Normal)
        .unwrap_or_else(|e| unreachable!("{e}"));
    table.on_command::<SessionFinishRun>(op, |_ctx, _req, r| r.reply(Ok(())));
}

fn reg_support_mocks(
    bus: &BusHandle,
    mod_id: &ModuleId,
    mb: &MailboxSender,
    table: &mut MockTable,
    env: &Arc<HybridMock>,
) {
    let e = Arc::clone(env);
    let op = bus
        .register_command::<ConfigGetProfile>(mod_id, mb.clone(), DeliveryLane::Normal)
        .unwrap_or_else(|e| unreachable!("{e}"));
    table.on_command::<ConfigGetProfile>(op, move |_ctx, _req, r| r.reply(Ok(e.profile.clone())));
    let e = Arc::clone(env);
    let op = bus
        .register_command::<ConfigGetHybrid>(mod_id, mb.clone(), DeliveryLane::Normal)
        .unwrap_or_else(|e| unreachable!("{e}"));
    table.on_command::<ConfigGetHybrid>(op, move |_ctx, _req, r| {
        r.reply(Ok(e
            .hybrid_live
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .clone()));
    });
    let e = Arc::clone(env);
    let op = bus
        .register_command::<ContextAssemble>(mod_id, mb.clone(), DeliveryLane::Normal)
        .unwrap_or_else(|e| unreachable!("{e}"));
    table.on_command::<ContextAssemble>(op, move |_ctx, req, r| {
        if req.payload.role == SessionRole::Worker {
            e.worker_final_steps
                .lock()
                .unwrap_or_else(|e| unreachable!("{e}"))
                .push(req.payload.is_final_step);
        }
        e.context_seen
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .push((
                req.payload.session_id.as_str().to_owned(),
                req.payload.role,
                req.payload.allow_write,
            ));
        let tool = |name: &str| ToolSchema {
            name: name.to_owned(),
            description: String::new(),
            parameters_schema: JsonSchema::new(json!({"type": "object"})),
        };
        r.reply(Ok(ModelInput {
            extensions: ExtensionRoutes::default(),
            model_id: req.payload.profile.model_id,
            system_prompt: String::new(),
            messages: Vec::new(),
            tools: vec![tool("edit"), tool("mcp__repo__push"), tool("mock_after")],
            allow_hosted_web_search: false,
            cache_hints: CacheHints::default(),
            options: req.payload.profile.model_options,
            estimated_input_tokens: 100,
            remaining_input_tokens: 100_000,
            stats: AssembleStats::default(),
        }));
    });
    let op = bus
        .register_command::<PolicyCheck>(mod_id, mb.clone(), DeliveryLane::Normal)
        .unwrap_or_else(|e| unreachable!("{e}"));
    table.on_command::<PolicyCheck>(op, |_ctx, req, r| {
        let verdicts = req
            .payload
            .tool_calls
            .iter()
            .map(|_| ToolCallVerdict::Allow { matched_rule: None })
            .collect();
        r.reply(Ok(PolicyCheckReply { verdicts }));
    });
}

fn reg_model_and_tool_mocks(
    bus: &BusHandle,
    mod_id: &ModuleId,
    mb: &MailboxSender,
    table: &mut MockTable,
    env: &Arc<HybridMock>,
) {
    let e = Arc::clone(env);
    let op = bus
        .register_command::<ModelGenerate>(mod_id, mb.clone(), DeliveryLane::Normal)
        .unwrap_or_else(|e| unreachable!("{e}"));
    table.on_command::<ModelGenerate>(op, move |_ctx, req, r| {
        let s = req
            .meta
            .trace
            .session_id
            .as_ref()
            .map_or("unknown", SessionId::as_str)
            .to_owned();
        e.model_seen
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .push((
                s.clone(),
                req.payload.model_id,
                req.payload.options.thinking_effort,
            ));
        if s.starts_with("child-")
            && *e
                .hold_worker_model
                .lock()
                .unwrap_or_else(|e| unreachable!("{e}"))
        {
            *e.held_worker.lock().unwrap_or_else(|e| unreachable!("{e}")) = Some(r);
            return;
        }
        e.order_log
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .push(if s.starts_with("child-") && req.payload.tools.is_empty() {
                format!("report-only:{s}")
            } else {
                format!("model:{s}")
            });
        let next = e
            .model_queues
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .get_mut(&s)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| reply("done", Vec::new(), FinishReason::Stop));
        r.reply(Ok(next));
    });
    let e = Arc::clone(env);
    let op = bus
        .register_command::<ToolExecute>(mod_id, mb.clone(), DeliveryLane::Normal)
        .unwrap_or_else(|e| unreachable!("{e}"));
    table.on_command::<ToolExecute>(op, move |_ctx, req, r| {
        e.order_log
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .push(format!("tool:{}", req.payload.tool_call.name));
        r.reply(Ok(ToolResult::success(
            req.payload.tool_call.id,
            req.payload.tool_call.name,
            "ok",
            None,
        )));
    });
}

#[derive(Debug)]
enum Evt {
    Started(RunStarted),
    Finished(TraceContext),
    Cancelled(TraceContext, RunOutcome),
}

fn start_harness(
    env: &Arc<HybridMock>,
    hybrid: HybridSnapshot,
) -> TestResult<(BusHandle, BusRuntime, mpsc::Receiver<Evt>)> {
    start_harness_with_config(
        env,
        OrchestratorModuleConfig {
            hybrid,
            ..OrchestratorModuleConfig::default()
        },
    )
}

fn start_harness_with_config(
    env: &Arc<HybridMock>,
    config: OrchestratorModuleConfig,
) -> TestResult<(BusHandle, BusRuntime, mpsc::Receiver<Evt>)> {
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let mod_id = ModuleId::new("hybrid-mocks")?;
    let e = Arc::clone(env);
    runtime.spawn_module(
        ModuleSpec::new(mod_id.clone(), ShutdownPhase::Passive),
        move |bus, mb, table| {
            reg_session_mocks(bus, &mod_id, mb, table, &e);
            reg_support_mocks(bus, &mod_id, mb, table, &e);
            reg_model_and_tool_mocks(bus, &mod_id, mb, table, &e);
        },
    )?;
    let (tx, rx) = mpsc::channel();
    let sub = ModuleId::new("hybrid-sub")?;
    runtime.spawn_module(
        ModuleSpec::new(sub.clone(), ShutdownPhase::Passive),
        move |bus, mb, table: &mut MockTable| {
            let t = tx.clone();
            table.on_event::<RunStarted>(
                bus.subscribe_event::<RunStarted>(&sub, mb.clone()),
                move |_, e| {
                    let _ = t.send(Evt::Started(e.payload));
                },
            );
            let t = tx.clone();
            table.on_event::<RunFinished>(
                bus.subscribe_event::<RunFinished>(&sub, mb.clone()),
                move |_, e| {
                    let _ = t.send(Evt::Finished(e.meta.trace));
                },
            );
            let t = tx.clone();
            table.on_event::<RunCancelled>(
                bus.subscribe_event::<RunCancelled>(&sub, mb.clone()),
                move |_, e| {
                    let _ = t.send(Evt::Cancelled(e.meta.trace, e.payload.outcome));
                },
            );
        },
    )?;
    let _orc = spawn_orchestrator_module(&mut runtime, config)?;
    Ok((bus, runtime, rx))
}

fn start_run(bus: &BusHandle, session: &str) -> TestResult<vela_protocol::RunId> {
    Ok(bus
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunStart {
                    session_id: sid(session),
                    input: ConversationMessage::user_text("go"),
                    profile_id: None,
                    policy_mode: None,
                    root_session_id: None,
                    parent_run_id: None,
                },
            ),
            Duration::from_secs(2),
        )??
        .run_id)
}

fn wait_finished(rx: &mpsc::Receiver<Evt>, session: &str) -> TestResult {
    while let Ok(evt) = rx.recv_timeout(Duration::from_secs(3)) {
        if let Evt::Finished(trace) = evt
            && trace.session_id.as_ref().map(SessionId::as_str) == Some(session)
        {
            return Ok(());
        }
    }
    Err(format!("session {session} did not finish").into())
}

fn worker_route(model_id: &str) -> HybridRoleRoute {
    HybridRoleRoute {
        model_id: model_id.to_owned(),
        thinking: ThinkingCapability {
            supported: true,
            supported_efforts: vec![ThinkingEffort::Low, ThinkingEffort::High],
            default_effort: None,
        },
    }
}

fn tool_outcome_matches(
    env: &HybridMock,
    session: &str,
    call_id: &str,
    check: impl Fn(&ToolOutcome) -> bool,
) -> bool {
    let target = tcid(call_id);
    env.committed
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"))
        .get(session)
        .is_some_and(|steps| {
            steps.iter().any(|step| {
                step.tool_results
                    .iter()
                    .any(|r| r.tool_call_id == target && check(&r.outcome))
            })
        })
}

#[test]
fn worker_read_only_returns_agent_id_and_resumes_into_write_mode() -> TestResult {
    let env = HybridMock::new();
    env.seed_sessions(&["root"]);
    env.queue(
        "root",
        vec![
            reply(
                "",
                vec![call(
                    "s1",
                    WORKER_TOOL,
                    json!({"task": "survey", "thinking_effort": "low"}),
                )],
                FinishReason::ToolCalls,
            ),
            reply(
                "",
                vec![
                    call(
                        "s2",
                        WORKER_TOOL,
                        json!({"task": "edit now", "mode": "write", "resume": "child-1", "thinking_effort": "high"}),
                    ),
                    call("s3", "mock_after", json!({})),
                ],
                FinishReason::ToolCalls,
            ),
            reply(
                "",
                vec![call(
                    "s4",
                    WORKER_TOOL,
                    json!({"task": "review", "resume": "child-1"}),
                )],
                FinishReason::ToolCalls,
            ),
            reply("done", Vec::new(), FinishReason::Stop),
        ],
    );
    env.queue(
        "child-1",
        vec![
            // Run 1 (read_only): MCP push and edit must both be denied at runtime.
            reply(
                "",
                vec![
                    call("ro-mcp", "mcp__repo__push", json!({})),
                    call("ro-edit", "edit", json!({"ops": []})),
                ],
                FinishReason::ToolCalls,
            ),
            reply("survey findings", Vec::new(), FinishReason::Stop),
            // Run 2 (resumed write): MCP push must succeed in the same session.
            reply(
                "",
                vec![call("rw-mcp", "mcp__repo__push", json!({}))],
                FinishReason::ToolCalls,
            ),
            reply("applied fix", Vec::new(), FinishReason::Stop),
            // Resuming without mode must drop write access even in the same session.
            reply(
                "",
                vec![call("review-edit", "edit", json!({"ops": []}))],
                FinishReason::ToolCalls,
            ),
            reply("reviewed", Vec::new(), FinishReason::Stop),
        ],
    );
    let hybrid = HybridSnapshot {
        revision: 1,
        manager: None,
        worker: Some(worker_route("flash:beta")),
    };
    let (bus, mut runtime, rx) = start_harness(&env, hybrid)?;
    start_run(&bus, "root")?;
    wait_finished(&rx, "root")?;

    assert_resumed_worker_outcomes(&env);
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

fn assert_resumed_worker_outcomes(env: &HybridMock) {
    assert_eq!(
        *env.created_count
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}")),
        1,
        "resuming child-1 must reuse its session instead of creating a new one"
    );
    let ctx_seen = env
        .context_seen
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"));
    assert!(ctx_seen.contains(&("root".to_owned(), SessionRole::Manager, false)));
    assert!(ctx_seen.contains(&("child-1".to_owned(), SessionRole::Worker, false)));
    assert!(ctx_seen.contains(&("child-1".to_owned(), SessionRole::Worker, true)));

    let models = env
        .model_seen
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"));
    let child_efforts: Vec<Option<ThinkingEffort>> = models
        .iter()
        .filter(|(s, _, _)| s == "child-1")
        .map(|(_, _, e)| *e)
        .collect();
    assert_eq!(
        child_efforts,
        vec![
            Some(ThinkingEffort::Low),
            Some(ThinkingEffort::Low),
            Some(ThinkingEffort::High),
            Some(ThinkingEffort::High),
            None,
            None
        ],
        "create effort applies, explicit High applies on resume, omitted effort on resume stays default None"
    );

    let msgs = env
        .user_messages
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"));
    let child_msgs: Vec<&str> = msgs
        .iter()
        .filter(|(s, _)| s == "child-1")
        .map(|(_, t)| t.as_str())
        .collect();
    assert_eq!(child_msgs.len(), 3, "{child_msgs:?}");
    assert!(
        child_msgs[0].starts_with("[mode=read_only]"),
        "{child_msgs:?}"
    );
    assert!(child_msgs[1].starts_with("[mode=write]"), "{child_msgs:?}");
    assert!(
        child_msgs[2].starts_with("[mode=read_only]"),
        "{child_msgs:?}"
    );
    drop(msgs);

    assert!(tool_outcome_matches(env, "root", "s1", |o| {
        matches!(o, ToolOutcome::Success { content, .. } if content.contains("[agent_id=child-1]"))
    }));
    let is_policy_denied = |o: &ToolOutcome| {
        matches!(
            o,
            ToolOutcome::Error {
                code: ModelErrorCode::PolicyDenied,
                ..
            }
        )
    };
    for call_id in ["ro-mcp", "ro-edit", "review-edit"] {
        assert!(tool_outcome_matches(
            env,
            "child-1",
            call_id,
            is_policy_denied
        ));
    }
    assert!(tool_outcome_matches(env, "child-1", "rw-mcp", |o| {
        matches!(o, ToolOutcome::Success { .. })
    }));
}

#[test]
fn resume_unknown_agent_id_fails_without_creating_worker_and_recovers() -> TestResult {
    let env = HybridMock::new();
    env.seed_sessions(&["r1"]);
    env.queue(
        "r1",
        vec![
            reply(
                "",
                vec![call(
                    "bad-resume",
                    WORKER_TOOL,
                    json!({"task": "continue", "resume": "missing-agent"}),
                )],
                FinishReason::ToolCalls,
            ),
            reply(
                "",
                vec![call("fresh", WORKER_TOOL, json!({"task": "fresh survey"}))],
                FinishReason::ToolCalls,
            ),
            reply("done", Vec::new(), FinishReason::Stop),
        ],
    );
    let initial = HybridSnapshot {
        revision: 1,
        manager: None,
        worker: Some(worker_route("flash:beta")),
    };
    let (bus, mut runtime, rx) = start_harness(&env, initial)?;
    start_run(&bus, "r1")?;
    wait_finished(&rx, "r1")?;

    assert!(tool_outcome_matches(
        &env,
        "r1",
        "bad-resume",
        |o| matches!(
            o,
            ToolOutcome::Error {
                code: ModelErrorCode::InvalidToolArgs,
                message,
                retryable: true,
                ..
            } if message.contains("was not found in this conversation")
                && message.contains("no worker was started")
                && message.contains("omit `resume`")
        )
    ));
    assert_eq!(
        *env.created_count
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}")),
        1,
        "only the follow-up omitted-resume worker may be created; unknown resume must not create one"
    );
    assert!(tool_outcome_matches(&env, "r1", "fresh", |o| matches!(
        o,
        ToolOutcome::Success { content, .. } if content.contains("[agent_id=child-1]")
    )));
    assert!(
        !env.model_seen
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .iter()
            .any(|(s, _, _)| s == "missing-agent")
    );

    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn resume_rejects_foreign_child_and_config_updated_activates_manager() -> TestResult {
    let env = HybridMock::new();
    env.seed_sessions(&["r1", "other"]);
    env.seed_child_session("foreign-child", "other");
    env.queue(
        "r1",
        vec![
            reply(
                "",
                vec![call(
                    "bad",
                    WORKER_TOOL,
                    json!({"task": "hijack", "resume": "foreign-child"}),
                )],
                FinishReason::ToolCalls,
            ),
            reply("done", Vec::new(), FinishReason::Stop),
        ],
    );
    let initial = HybridSnapshot {
        revision: 1,
        manager: None,
        worker: Some(worker_route("flash:beta")),
    };
    let (bus, mut runtime, rx) = start_harness(&env, initial)?;
    start_run(&bus, "r1")?;
    wait_finished(&rx, "r1")?;
    assert!(tool_outcome_matches(&env, "r1", "bad", |o| matches!(
        o,
        ToolOutcome::Error {
            code: ModelErrorCode::InvalidToolArgs,
            message,
            retryable: true,
            ..
        } if message.contains("does not belong to this session")
            && message.contains("no worker was started")
            && message.contains("omit `resume`")
    )));
    assert_eq!(
        *env.created_count
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}")),
        0,
        "foreign resume must not create a new worker session"
    );

    // Verify dynamic ConfigUpdated activates worker for new sessions.
    env.seed_sessions(&["r2"]);
    env.queue("r2", vec![reply("done", Vec::new(), FinishReason::Stop)]);
    *env.hybrid_live
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}")) = HybridSnapshot {
        revision: 3,
        manager: None,
        worker: Some(worker_route("flash:beta")),
    };
    bus.publish_event(&Envelope::new(
        TraceContext::new(),
        ConfigUpdated {
            revision: 3,
            changed_sections: vec![ConfigSection::Hybrid],
        },
    ));
    std::thread::sleep(Duration::from_millis(80));
    start_run(&bus, "r2")?;
    wait_finished(&rx, "r2")?;
    assert!(
        env.context_seen
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .contains(&("r2".to_owned(), SessionRole::Manager, false))
    );
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn cancel_cascades_into_running_write_worker() -> TestResult {
    let env = HybridMock::new();
    env.seed_sessions(&["root"]);
    *env.hold_worker_model
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}")) = true;
    env.queue(
        "root",
        vec![reply(
            "",
            vec![call(
                "w1",
                WORKER_TOOL,
                json!({"task": "slow", "mode": "write"}),
            )],
            FinishReason::ToolCalls,
        )],
    );
    let hybrid = HybridSnapshot {
        revision: 1,
        manager: None,
        worker: Some(worker_route("flash:beta")),
    };
    let (bus, mut runtime, rx) = start_harness(&env, hybrid)?;
    let run_id = start_run(&bus, "root")?;
    let mut child_started = false;
    while let Ok(evt) = rx.recv_timeout(Duration::from_secs(2)) {
        if let Evt::Started(s) = evt
            && s.parent_run_id.as_ref() == Some(&run_id)
        {
            child_started = true;
            break;
        }
    }
    assert!(child_started, "worker child did not start");

    bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            RunCancel {
                run_id: run_id.clone(),
                reason: CancelReason::UserRequested,
            },
        ),
        Duration::from_secs(2),
    )??;
    let mut cancelled = false;
    while let Ok(evt) = rx.recv_timeout(Duration::from_secs(2)) {
        if let Evt::Cancelled(trace, RunOutcome::Cancelled { .. }) = evt
            && trace.run_id.as_ref() == Some(&run_id)
        {
            cancelled = true;
            break;
        }
    }
    assert!(cancelled, "parent run did not settle as cancelled");
    assert!(tool_outcome_matches(&env, "root", "w1", |o| matches!(
        o,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolCancelled,
            message,
            ..
        } if message.starts_with("[agent_id=child-1]\n")
    )));
    let _ = env
        .held_worker
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"))
        .take();
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

fn hybrid_snapshot() -> HybridSnapshot {
    HybridSnapshot {
        revision: 1,
        manager: None,
        worker: Some(worker_route("flash:beta")),
    }
}

fn run_root_worker_calls(env: &Arc<HybridMock>, calls: Vec<ToolCall>) -> TestResult<BusRuntime> {
    env.seed_sessions(&["root"]);
    env.queue(
        "root",
        vec![
            reply("", calls, FinishReason::ToolCalls),
            reply("done", Vec::new(), FinishReason::Stop),
        ],
    );
    let (bus, runtime, rx) = start_harness(env, hybrid_snapshot())?;
    start_run(&bus, "root")?;
    wait_finished(&rx, "root")?;
    Ok(runtime)
}

fn assert_no_worker_resume_load(env: &HybridMock) {
    let loaded = env
        .load_seen
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"))
        .clone();
    assert!(
        loaded.iter().all(|id| id == "root"),
        "placeholder resume must never trigger SessionLoad, got {loaded:?}"
    );
}

#[test]
fn worker_budget_wraps_up_after_tools_and_resets_on_resume() -> TestResult {
    let env = HybridMock::new();
    env.seed_sessions(&["root"]);
    let delegate = |id, args| {
        reply(
            "",
            vec![call(id, WORKER_TOOL, args)],
            FinishReason::ToolCalls,
        )
    };
    env.queue(
        "root",
        vec![
            delegate("scan", json!({"task":"survey"})),
            delegate(
                "deep",
                json!({"task":"verify", "resume":"child-1","thinking_effort":"high"}),
            ),
            delegate(
                "write",
                json!({"task":"fix", "resume":"child-1","mode":"write"}),
            ),
            reply("done", vec![], FinishReason::Stop),
        ],
    );
    let investigate = |id, tokens| {
        let mut response = reply(
            "",
            vec![call(id, "mock_after", json!({}))],
            FinishReason::ToolCalls,
        );
        response.usage.output_tokens = tokens;
        response
    };
    env.queue(
        "child-1",
        vec![
            investigate("first", 12_288),
            reply("partial evidence", vec![], FinishReason::Stop),
            investigate("second", 12_288),
            investigate("third", 12_288),
            reply("reviewed", vec![], FinishReason::Stop),
            investigate("fourth", 25_000),
            reply("fixed", vec![], FinishReason::Stop),
        ],
    );
    let (bus, mut runtime, rx) = start_harness(&env, hybrid_snapshot())?;
    start_run(&bus, "root")?;
    wait_finished(&rx, "root")?;
    assert_eq!(
        *env.worker_final_steps
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}")),
        [false, true, false, false, true, false, false]
    );
    assert!(tool_outcome_matches(&env, "root", "scan", |o| matches!(
        o, ToolOutcome::Success { content, .. }
        if content.starts_with("[agent_id=child-1]\n[Worker budget reached")
            && content.ends_with("partial evidence")
    )));
    assert!(tool_outcome_matches(&env, "root", "write", |o| matches!(
        o, ToolOutcome::Success { content, .. } if content == "[agent_id=child-1]\nfixed"
    )));
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn worker_report_cannot_dispatch_another_tool_batch() -> TestResult {
    let env = HybridMock::new();
    let mut ask = reply(
        "",
        vec![call("late", "mock_after", json!({}))],
        FinishReason::ToolCalls,
    );
    ask.usage.output_tokens = 12_288;
    env.queue("child-1", vec![ask.clone(), ask]);
    let mut runtime = run_root_worker_calls(
        &env,
        vec![call("scan", WORKER_TOOL, json!({"task":"survey"}))],
    )?;
    assert!(tool_outcome_matches(&env, "root", "scan", |o| matches!(
        o, ToolOutcome::Error { code: ModelErrorCode::SubAgentFailed, message, .. }
        if message.starts_with("[agent_id=child-1]\n")
    )));
    assert_eq!(
        env.order_log
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .iter()
            .filter(|entry| entry.as_str() == "tool:mock_after")
            .count(),
        1
    );
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn empty_budget_report_can_recover_only_within_profile_limit() -> TestResult {
    for max_steps in [2, 3] {
        let mut env = HybridMock::new();
        Arc::get_mut(&mut env)
            .ok_or("shared mock")?
            .profile
            .max_steps = max_steps;
        let mut inspect = reply(
            "",
            vec![call("inspect", "mock_after", json!({}))],
            FinishReason::ToolCalls,
        );
        inspect.usage.output_tokens = 12_288;
        env.queue(
            "child-1",
            vec![
                inspect,
                reply("", vec![], FinishReason::Length),
                reply("recovered", vec![], FinishReason::Stop),
            ],
        );
        let mut runtime = run_root_worker_calls(
            &env,
            vec![call("scan", WORKER_TOOL, json!({"task":"survey"}))],
        )?;
        let can_retry = max_steps == 3;
        assert_eq!(
            env.order_log
                .lock()
                .unwrap_or_else(|e| unreachable!("{e}"))
                .iter()
                .any(|line| line == "report-only:child-1"),
            can_retry,
        );
        assert!(tool_outcome_matches(&env, "root", "scan", |o| match o {
            ToolOutcome::Success { content, .. } => can_retry && content.ends_with("recovered"),
            ToolOutcome::Error { code, .. } =>
                !can_retry && *code == ModelErrorCode::SubAgentFailed,
        }));
        let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    }
    Ok(())
}

#[test]
fn thinking_only_worker_gets_one_report_attempt_and_never_leaks_reasoning() -> TestResult {
    for recovered in [true, false] {
        let env = HybridMock::new();
        let mut empty = reply("", vec![], FinishReason::Stop);
        empty.assistant_message.parts = vec![ContentPart::Thinking {
            text: "private reasoning".into(),
            signature: None,
        }];
        let report = if recovered {
            reply("evidence", vec![], FinishReason::Stop)
        } else {
            reply(" \n", vec![], FinishReason::Length)
        };
        env.queue("child-1", vec![empty, report]);
        let mut runtime = run_root_worker_calls(
            &env,
            vec![call("scan", WORKER_TOOL, json!({"task":"survey"}))],
        )?;
        assert_eq!(
            *env.worker_final_steps
                .lock()
                .unwrap_or_else(|e| unreachable!("{e}")),
            [false, true]
        );
        assert!(tool_outcome_matches(&env, "root", "scan", |o| match o {
            ToolOutcome::Success { content, .. } =>
                recovered
                    && content.starts_with("[agent_id=child-1]\n")
                    && content.ends_with("evidence")
                    && !content.contains("private reasoning"),
            ToolOutcome::Error { code, message, .. } =>
                !recovered
                    && *code == ModelErrorCode::SubAgentFailed
                    && message.starts_with("[agent_id=child-1]\n")
                    && message.contains("no visible report")
                    && !message.contains("may already have been applied")
                    && !message.contains("private reasoning"),
        }));
        let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    }
    Ok(())
}

#[test]
fn write_worker_empty_report_warns_that_changes_may_already_be_applied() -> TestResult {
    let env = HybridMock::new();
    env.queue(
        "child-1",
        vec![
            reply(
                "",
                vec![call("rw-push", "mcp__repo__push", json!({}))],
                FinishReason::ToolCalls,
            ),
            reply("", vec![], FinishReason::Stop),
            reply("", vec![], FinishReason::Stop),
        ],
    );
    let mut runtime = run_root_worker_calls(
        &env,
        vec![call(
            "scan",
            WORKER_TOOL,
            json!({"task": "fix", "mode": "write"}),
        )],
    )?;
    assert!(tool_outcome_matches(
        &env,
        "child-1",
        "rw-push",
        |o| matches!(o, ToolOutcome::Success { .. })
    ));
    assert!(tool_outcome_matches(&env, "root", "scan", |o| matches!(
        o,
        ToolOutcome::Error { code: ModelErrorCode::SubAgentFailed, message, .. }
        if message.starts_with("[agent_id=child-1]\n")
            && message.contains("no visible report")
            && message.contains("may already have been applied")
            && message.contains("inspect the workspace before retrying")
    )));
    let order = env.order_log.lock().unwrap_or_else(|e| unreachable!("{e}"));
    assert_eq!(
        order
            .iter()
            .filter(|line| line.as_str() == "tool:mcp__repo__push")
            .count(),
        1,
        "the completed write must not be re-executed: {order:?}"
    );
    assert_eq!(
        order
            .iter()
            .filter(|line| line.as_str() == "report-only:child-1")
            .count(),
        1,
        "exactly one report-only retry is attempted: {order:?}"
    );
    drop(order);
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn parallel_read_only_resumes_two_children_without_new_sessions() -> TestResult {
    let env = HybridMock::new();
    env.seed_sessions(&["root"]);
    env.seed_child_session("child-1", "root");
    env.seed_child_session("child-2", "root");
    env.queue(
        "child-1",
        vec![reply("child one findings", Vec::new(), FinishReason::Stop)],
    );
    env.queue(
        "child-2",
        vec![reply("child two findings", Vec::new(), FinishReason::Stop)],
    );
    let calls = vec![
        call(
            "r1",
            WORKER_TOOL,
            json!({"task": "follow up one", "resume": "child-1"}),
        ),
        call(
            "r2",
            WORKER_TOOL,
            json!({"task": "follow up two", "mode": "read_only", "resume": "child-2"}),
        ),
    ];
    let mut runtime = run_root_worker_calls(&env, calls)?;

    assert_eq!(
        env.load_seen
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .clone(),
        vec![
            "root".to_owned(),
            "child-1".to_owned(),
            "child-2".to_owned()
        ],
        "both resumed children must be loaded via SessionLoad"
    );
    assert!(tool_outcome_matches(&env, "root", "r1", |o| matches!(
        o,
        ToolOutcome::Success { content, .. }
            if content == "[agent_id=child-1]\nchild one findings"
    )));
    assert!(tool_outcome_matches(&env, "root", "r2", |o| matches!(
        o,
        ToolOutcome::Success { content, .. }
            if content == "[agent_id=child-2]\nchild two findings"
    )));
    let ctx_seen = env
        .context_seen
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"));
    assert!(ctx_seen.contains(&("child-1".to_owned(), SessionRole::Worker, false)));
    assert!(ctx_seen.contains(&("child-2".to_owned(), SessionRole::Worker, false)));
    drop(ctx_seen);
    let msgs = env
        .user_messages
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"));
    let child_msgs: Vec<(String, String)> = msgs
        .iter()
        .filter(|(s, _)| s == "child-1" || s == "child-2")
        .cloned()
        .collect();
    assert_eq!(child_msgs.len(), 2, "{child_msgs:?}");
    assert!(
        child_msgs
            .iter()
            .all(|(_, text)| text.starts_with("[mode=read_only]")),
        "{child_msgs:?}"
    );
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn duplicate_parallel_read_only_resume_fails_fast_busy() -> TestResult {
    let env = HybridMock::new();
    env.seed_sessions(&["root"]);
    env.seed_child_session("child-1", "root");
    env.queue(
        "child-1",
        vec![reply("child findings", Vec::new(), FinishReason::Stop)],
    );
    let calls = vec![
        call(
            "d1",
            WORKER_TOOL,
            json!({"task": "first resume", "resume": "child-1"}),
        ),
        call(
            "d2",
            WORKER_TOOL,
            json!({"task": "second resume", "resume": "child-1"}),
        ),
    ];
    let mut runtime = run_root_worker_calls(&env, calls)?;

    let success = ["d1", "d2"].iter().any(|id| {
        tool_outcome_matches(&env, "root", id, |o| {
            matches!(
                o,
                ToolOutcome::Success { content, .. }
                    if content == "[agent_id=child-1]\nchild findings"
            )
        })
    });
    let busy = ["d1", "d2"].iter().any(|id| {
        tool_outcome_matches(&env, "root", id, |o| {
            matches!(
                o,
                ToolOutcome::Error {
                    code: ModelErrorCode::SubAgentFailed,
                    message,
                    retryable: true,
                    ..
                } if message.contains("[agent_id=child-1]")
                    && message.contains("is busy")
                    && message.contains("no worker was started")
            )
        })
    });
    assert!(
        success,
        "one duplicate resume must run the existing child session"
    );
    assert!(busy, "the other duplicate resume must fail fast as busy");
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn parallel_read_only_resume_waits_for_per_step_limit() -> TestResult {
    let env = HybridMock::new();
    *env.hold_worker_model
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}")) = true;
    env.seed_sessions(&["root"]);
    env.seed_child_session("child-1", "root");
    env.seed_child_session("child-2", "root");
    env.queue(
        "root",
        vec![reply(
            "",
            vec![
                call(
                    "w1",
                    WORKER_TOOL,
                    json!({"task": "first", "resume": "child-1"}),
                ),
                call(
                    "w2",
                    WORKER_TOOL,
                    json!({"task": "second", "resume": "child-2"}),
                ),
            ],
            FinishReason::ToolCalls,
        )],
    );
    env.queue(
        "child-1",
        vec![reply("one", Vec::new(), FinishReason::Stop)],
    );
    env.queue(
        "child-2",
        vec![reply("two", Vec::new(), FinishReason::Stop)],
    );
    let (bus, mut runtime, rx) = start_harness_with_config(
        &env,
        OrchestratorModuleConfig {
            hybrid: hybrid_snapshot(),
            max_concurrent_subagents_per_step: 1,
            ..OrchestratorModuleConfig::default()
        },
    )?;
    let run_id = start_run(&bus, "root")?;
    let mut child_started = false;
    while let Ok(evt) = rx.recv_timeout(Duration::from_secs(2)) {
        if let Evt::Started(s) = evt
            && s.parent_run_id.as_ref() == Some(&run_id)
        {
            child_started = true;
            break;
        }
    }
    assert!(child_started, "first resumed worker child did not start");
    let loads = env
        .load_seen
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"))
        .clone();
    assert!(
        loads.iter().filter(|id| *id == "child-1").count() == 1
            && loads.iter().filter(|id| *id == "child-2").count() == 0,
        "second resumed child must wait for per-step capacity: {loads:?}"
    );
    let _ = env
        .held_worker
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"))
        .take();
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn placeholder_resume_values_create_parallel_fresh_read_only_workers() -> TestResult {
    let env = HybridMock::new();
    let calls = vec![
        call(
            "p1",
            WORKER_TOOL,
            json!({"task": "scan none", "resume": "none"}),
        ),
        call(
            "p2",
            WORKER_TOOL,
            json!({"task": "scan initial", "resume": " Initial "}),
        ),
        call(
            "p3",
            WORKER_TOOL,
            json!({"task": "scan null", "resume": "NULL"}),
        ),
        call(
            "p4",
            WORKER_TOOL,
            json!({"task": "scan json null", "resume": null}),
        ),
    ];
    let mut runtime = run_root_worker_calls(&env, calls)?;

    assert_eq!(
        *env.created_count
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}")),
        4,
        "every placeholder resume value must create a fresh worker session"
    );
    assert_no_worker_resume_load(&env);
    for call_id in ["p1", "p2", "p3", "p4"] {
        assert!(
            tool_outcome_matches(&env, "root", call_id, |o| matches!(
                o,
                ToolOutcome::Success { content, .. }
                    if content.starts_with("[agent_id=child-")
                        && !content.starts_with("[agent_id=none")
                        && !content.starts_with("[agent_id=initial")
                        && !content.starts_with("[agent_id=null")
            )),
            "{call_id} must report a real fresh child agent_id"
        );
    }
    let ctx_seen = env
        .context_seen
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"));
    let workers: Vec<_> = ctx_seen
        .iter()
        .filter(|(session, role, _)| session.starts_with("child-") && *role == SessionRole::Worker)
        .collect();
    assert_eq!(workers.len(), 4);
    assert!(
        workers.iter().all(|(_, _, allow_write)| !allow_write),
        "fresh placeholder read_only calls must stay read-only"
    );
    drop(ctx_seen);
    let msgs = env
        .user_messages
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"));
    let worker_msgs: Vec<&str> = msgs
        .iter()
        .filter(|(session, _)| session.starts_with("child-"))
        .map(|(_, text)| text.as_str())
        .collect();
    assert_eq!(worker_msgs.len(), 4, "{worker_msgs:?}");
    assert!(
        worker_msgs
            .iter()
            .all(|msg| msg.starts_with("[mode=read_only]")),
        "{worker_msgs:?}"
    );
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn placeholder_resume_with_write_mode_starts_fresh_worker() -> TestResult {
    let env = HybridMock::new();
    let calls = vec![call(
        "w1",
        WORKER_TOOL,
        json!({"task": "edit now", "mode": "write", "resume": "none"}),
    )];
    let mut runtime = run_root_worker_calls(&env, calls)?;

    assert_eq!(
        *env.created_count
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}")),
        1,
        "write mode with placeholder resume must create a fresh worker"
    );
    assert_no_worker_resume_load(&env);
    assert!(tool_outcome_matches(&env, "root", "w1", |o| matches!(
        o,
        ToolOutcome::Success { content, .. }
            if content.starts_with("[agent_id=child-")
                && !content.starts_with("[agent_id=none")
    )));
    assert!(
        env.context_seen
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .contains(&("child-1".to_owned(), SessionRole::Worker, true))
    );
    let msgs = env
        .user_messages
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"));
    let child_msg = msgs
        .iter()
        .find(|(session, _)| session == "child-1")
        .map(|(_, text)| text.as_str());
    assert!(
        child_msg.is_some_and(|msg| msg.starts_with("[mode=write]")),
        "{msgs:?}"
    );
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}
