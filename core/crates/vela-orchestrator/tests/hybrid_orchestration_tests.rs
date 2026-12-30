//! Black-box integration tests for hybrid `Brain` / `Eye` / `Hand` orchestration:
//! parallel `Eye`, serial `Hand`, `delegate_task` alias compatibility, `ConfigUpdated` refresh,
//! and cascading cancellation into active `Hand` child runs.

use std::collections::{BTreeMap, HashMap, VecDeque};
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
use vela_protocol::contracts::filesystem::{
    AuthorizeFilesystem, CompileFilesystem, FilesystemOp, FilesystemPermit, FilesystemPlan,
    FilesystemResources, FilesystemStep,
};
use vela_protocol::contracts::model::{ModelGenerate, ModelGenerateReply};
use vela_protocol::contracts::orchestrator::{
    RunCancel, RunCancelled, RunFinished, RunStart, RunStarted,
};
use vela_protocol::contracts::policy::{PolicyCheck, PolicyCheckReply, ToolCallVerdict};
use vela_protocol::contracts::session::{
    SessionAppendUserMessage, SessionCommitStep, SessionCreate, SessionFinishRun, SessionLoad,
    SessionLoadResult, SessionMeta,
};
use vela_protocol::contracts::tool::{DELEGATE_EYE, DELEGATE_HAND, DELEGATE_TASK, ToolExecute};
use vela_protocol::{
    CacheHints, CancelReason, ContentPart, ConversationMessage, Envelope, FinishReason, JsonSchema,
    ModelErrorCode, ModelOptions, PolicyMode, ProfileId, ProfileSnapshot, RunOutcome, SessionId,
    SessionRole, StepRecord, SystemError, ThinkingEffort, TokenUsage, ToolArguments, ToolCall,
    ToolCallId, ToolFilter, ToolOutcome, ToolResult, ToolSchema, TraceContext,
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
    model_seen: Mutex<Vec<(String, String, Option<ThinkingEffort>)>>,
    order_log: Mutex<Vec<String>>,
    committed: Mutex<HashMap<String, Vec<StepRecord>>>,
    child_seq: Mutex<u64>,
    next_seq: Mutex<u64>,
    hybrid_live: Mutex<HybridSnapshot>,
    hold_hand_model: Mutex<bool>,
    held_hand: Mutex<Option<vela_bus::ReplyHandle<Result<ModelGenerateReply, SystemError>>>>,
}

impl HybridMock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            sessions: Mutex::new(HashMap::new()),
            profile: default_profile(),
            model_queues: Mutex::new(HashMap::new()),
            context_seen: Mutex::new(Vec::new()),
            model_seen: Mutex::new(Vec::new()),
            order_log: Mutex::new(Vec::new()),
            committed: Mutex::new(HashMap::new()),
            child_seq: Mutex::new(0),
            next_seq: Mutex::new(0),
            hybrid_live: Mutex::new(HybridSnapshot::default()),
            hold_hand_model: Mutex::new(false),
            held_hand: Mutex::new(None),
        })
    }

    fn seed_sessions(&self, names: &[&str]) {
        let mut map = self.sessions.lock().unwrap_or_else(|e| unreachable!("{e}"));
        for name in names {
            map.insert((*name).to_owned(), root_meta(name));
        }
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
        let mut seq = e.child_seq.lock().unwrap_or_else(|e| unreachable!("{e}"));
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
    let e = Arc::clone(env);
    let op = bus
        .register_command::<SessionAppendUserMessage>(mod_id, mb.clone(), DeliveryLane::Normal)
        .unwrap_or_else(|e| unreachable!("{e}"));
    table.on_command::<SessionAppendUserMessage>(op, move |_ctx, _req, r| {
        let mut s = e.next_seq.lock().unwrap_or_else(|e| unreachable!("{e}"));
        *s += 1;
        r.reply(Ok(*s));
    });
    reg_session_commit(bus, mod_id, mb, table, env);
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
        if let Some(existing) = steps
            .iter_mut()
            .find(|s| s.step_index == req.payload.step.step_index)
        {
            *existing = req.payload.step;
        } else {
            steps.push(req.payload.step);
        }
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
        e.context_seen
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .push((
                req.payload.session_id.as_str().to_owned(),
                req.payload.role,
                req.payload.has_hand,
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
            tools: vec![tool("files"), tool("mcp__repo__push"), tool("mock_after")],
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

/// Answers the filesystem round-trips with a single `WorkspaceAdd` plan and a live permit.
fn reg_workspace_add_mocks(
    bus: &BusHandle,
    mod_id: &ModuleId,
    mb: &MailboxSender,
    table: &mut MockTable,
) {
    let op = bus
        .register_command::<CompileFilesystem>(mod_id, mb.clone(), DeliveryLane::Normal)
        .unwrap_or_else(|e| unreachable!("{e}"));
    table.on_command::<CompileFilesystem>(op, |_ctx, req, r| {
        let plan = FilesystemPlan::compiled(
            req.meta.trace.clone(),
            req.payload,
            vec![FilesystemStep {
                id: "workspace_add".to_owned(),
                workspace: "workspace".to_owned(),
                op: FilesystemOp::WorkspaceAdd {
                    id: "extra".to_owned(),
                    path: "/tmp".to_owned(),
                    description: None,
                },
            }],
        );
        r.reply(Ok(Ok(plan)));
    });
    let op = bus
        .register_command::<AuthorizeFilesystem>(mod_id, mb.clone(), DeliveryLane::Normal)
        .unwrap_or_else(|e| unreachable!("{e}"));
    table.on_command::<AuthorizeFilesystem>(op, |_ctx, req, r| {
        r.reply(Ok(Ok(FilesystemPermit::issue(
            req.payload.0.clone(),
            1,
            vela_protocol::CancellationToken::new(),
            FilesystemResources {
                root: None,
                workspace_roots: BTreeMap::new(),
                targets: Vec::new(),
                allows_path: Box::new(|_| true),
            },
        ))));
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
                .hold_hand_model
                .lock()
                .unwrap_or_else(|e| unreachable!("{e}"))
        {
            *e.held_hand.lock().unwrap_or_else(|e| unreachable!("{e}")) = Some(r);
            return;
        }
        e.order_log
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .push(format!("model:{s}"));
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
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let mod_id = ModuleId::new("hybrid-mocks")?;
    let e = Arc::clone(env);
    runtime.spawn_module(
        ModuleSpec::new(mod_id.clone(), ShutdownPhase::Passive),
        move |bus, mb, table| {
            reg_session_mocks(bus, &mod_id, mb, table, &e);
            reg_support_mocks(bus, &mod_id, mb, table, &e);
            reg_workspace_add_mocks(bus, &mod_id, mb, table);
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
    let _orc = spawn_orchestrator_module(
        &mut runtime,
        OrchestratorModuleConfig {
            hybrid,
            ..OrchestratorModuleConfig::default()
        },
    )?;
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

fn route(model_id: &str, effort: Option<ThinkingEffort>) -> HybridRoleRoute {
    HybridRoleRoute {
        model_id: model_id.to_owned(),
        thinking_effort: effort,
    }
}

fn first_outcome_matches(
    env: &HybridMock,
    session: &str,
    check: impl Fn(&ToolOutcome) -> bool,
) -> bool {
    env.committed
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"))
        .get(session)
        .is_some_and(|steps| check(&steps[0].tool_results[0].outcome))
}

#[test]
fn hybrid_routes_eye_alias_and_runs_hand_serially_with_mcp_access() -> TestResult {
    let env = HybridMock::new();
    env.seed_sessions(&["root"]);
    env.queue(
        "root",
        vec![
            reply(
                "",
                vec![
                    call("c1", DELEGATE_EYE, json!({"task": "scan a"})),
                    call("c2", DELEGATE_TASK, json!({"task": "scan b"})),
                    call("c3", DELEGATE_HAND, json!({"task": "edit x"})),
                    call("c4", "mock_after", json!({})),
                ],
                FinishReason::ToolCalls,
            ),
            reply("all done", Vec::new(), FinishReason::Stop),
        ],
    );
    // advance_normal_tools spawns child-1 (hand) before advance_subagent_queue spawns eye children.
    env.queue(
        "child-1",
        vec![
            reply(
                "",
                vec![call("h1", "mcp__repo__push", json!({}))],
                FinishReason::ToolCalls,
            ),
            reply("hand", Vec::new(), FinishReason::Stop),
        ],
    );
    env.queue(
        "child-2",
        vec![
            reply(
                "",
                vec![call("n1", DELEGATE_HAND, json!({"task": "nested"}))],
                FinishReason::ToolCalls,
            ),
            reply("e1", Vec::new(), FinishReason::Stop),
        ],
    );
    env.queue(
        "child-3",
        vec![
            reply(
                "",
                vec![call("n2", "mcp__repo__push", json!({}))],
                FinishReason::ToolCalls,
            ),
            reply("e2", Vec::new(), FinishReason::Stop),
        ],
    );

    let hybrid = HybridSnapshot {
        revision: 2,
        brain: None,
        eye: Some(route("flash-eye:alpha", Some(ThinkingEffort::Low))),
        hand: Some(route("flash-hand:beta", Some(ThinkingEffort::High))),
        eye_reuses_hand: false,
    };
    let (bus, mut runtime, rx) = start_harness(&env, hybrid)?;
    start_run(&bus, "root")?;
    wait_finished(&rx, "root")?;
    assert_mixed_step_outcomes(&env)?;
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

fn assert_mixed_step_outcomes(env: &HybridMock) -> TestResult {
    let ctx_seen = env
        .context_seen
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"));
    assert!(ctx_seen.contains(&("root".to_owned(), SessionRole::Brain, true)));
    assert!(ctx_seen.contains(&("child-1".to_owned(), SessionRole::Hand, false)));
    assert!(ctx_seen.contains(&("child-2".to_owned(), SessionRole::Eye, false)));
    assert!(ctx_seen.contains(&("child-3".to_owned(), SessionRole::Eye, false)));
    let models = env
        .model_seen
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"));
    assert!(models.iter().any(|(s, m, e)| s == "child-1"
        && m == "flash-hand:beta"
        && *e == Some(ThinkingEffort::High)));
    assert!(models.iter().any(|(s, m, e)| s == "child-2"
        && m == "flash-eye:alpha"
        && *e == Some(ThinkingEffort::Low)));
    assert!(models.iter().any(|(s, m, e)| s == "child-3"
        && m == "flash-eye:alpha"
        && *e == Some(ThinkingEffort::Low)));
    assert!(first_outcome_matches(env, "child-1", |o| matches!(
        o,
        ToolOutcome::Success { .. }
    )));
    assert!(first_outcome_matches(env, "child-2", |o| matches!(
        o,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolNotFound,
            ..
        }
    )));
    assert!(first_outcome_matches(env, "child-3", |o| matches!(
        o,
        ToolOutcome::Error {
            code: ModelErrorCode::PolicyDenied,
            ..
        }
    )));

    let order = env.order_log.lock().unwrap_or_else(|e| unreachable!("{e}"));
    let hand_pos = order
        .iter()
        .position(|e| e == "model:child-1")
        .ok_or("missing hand")?;
    let after_pos = order
        .iter()
        .position(|e| e == "tool:mock_after")
        .ok_or("missing after")?;
    assert!(hand_pos < after_pos, "expected serial order: {order:?}");
    Ok(())
}

#[test]
fn eye_only_hybrid_rejects_delegate_hand_and_config_updated_applies_to_new_runs() -> TestResult {
    let env = HybridMock::new();
    env.seed_sessions(&["r1", "r2"]);
    env.queue(
        "r1",
        vec![
            reply(
                "",
                vec![call("h1", DELEGATE_HAND, json!({"task": "no"}))],
                FinishReason::ToolCalls,
            ),
            reply("done", Vec::new(), FinishReason::Stop),
        ],
    );
    env.queue("r2", vec![reply("done", Vec::new(), FinishReason::Stop)]);

    let initial = HybridSnapshot {
        revision: 1,
        brain: None,
        eye: Some(route("flash-eye:alpha", None)),
        hand: None,
        eye_reuses_hand: false,
    };
    let (bus, mut runtime, rx) = start_harness(&env, initial)?;
    start_run(&bus, "r1")?;
    wait_finished(&rx, "r1")?;
    assert!(first_outcome_matches(&env, "r1", |o| matches!(
        o,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolNotFound,
            ..
        }
    )));

    *env.hybrid_live
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}")) = HybridSnapshot {
        revision: 3,
        brain: None,
        eye: Some(route("flash-eye:alpha", None)),
        hand: Some(route("flash-hand:beta", None)),
        eye_reuses_hand: false,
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
            .contains(&("r2".to_owned(), SessionRole::Brain, true))
    );
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn cancel_cascades_into_running_hand_child() -> TestResult {
    let env = HybridMock::new();
    env.seed_sessions(&["root"]);
    *env.hold_hand_model
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}")) = true;
    env.queue(
        "root",
        vec![reply(
            "",
            vec![call("h1", DELEGATE_HAND, json!({"task": "slow"}))],
            FinishReason::ToolCalls,
        )],
    );

    let hybrid = HybridSnapshot {
        revision: 1,
        brain: None,
        eye: Some(route("flash:beta", None)),
        hand: Some(route("flash:beta", None)),
        eye_reuses_hand: true,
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
    assert!(child_started, "hand child did not start");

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
    let _ = env
        .held_hand
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"))
        .take();
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn sub_session_workspace_add_is_denied() -> TestResult {
    let env = HybridMock::new();
    env.seed_sessions(&["root"]);
    env.queue(
        "root",
        vec![reply(
            "",
            vec![call("h1", DELEGATE_HAND, json!({"task": "add a root"}))],
            FinishReason::ToolCalls,
        )],
    );
    // The hand child asks to add a workspace root before reporting back.
    env.queue(
        "child-1",
        vec![
            reply(
                "",
                vec![call(
                    "f1",
                    "files",
                    json!({"workspace": {"action": "add", "id": "extra", "path": "/tmp"}}),
                )],
                FinishReason::ToolCalls,
            ),
            reply("hand done", Vec::new(), FinishReason::Stop),
        ],
    );
    let hybrid = HybridSnapshot {
        revision: 1,
        brain: None,
        eye: Some(route("flash:beta", None)),
        hand: Some(route("flash:beta", None)),
        eye_reuses_hand: true,
    };
    let (bus, mut runtime, rx) = start_harness(&env, hybrid)?;
    start_run(&bus, "root")?;
    wait_finished(&rx, "root")?;
    assert!(first_outcome_matches(&env, "child-1", |o| matches!(
        o,
        ToolOutcome::Error {
            code: ModelErrorCode::PolicyDenied,
            ..
        }
    )));
    let _ = runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}
