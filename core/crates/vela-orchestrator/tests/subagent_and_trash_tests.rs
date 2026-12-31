//! Black-box integration tests for single-level read-only `SubAgent` parallel delegation,
//! rolling concurrency queueing, profile tightening, parent cascade cancel, and trash gates.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde_json::json;
use vela_bus::{
    BusHandle, BusRuntime, DeliveryLane, DispatchTable, ModuleContext, ModuleId, ModuleSpec,
};
use vela_orchestrator::{OrchestratorModuleConfig, spawn_orchestrator_module};
use vela_protocol::contracts::config::ConfigGetProfile;
use vela_protocol::contracts::context::{AssembleStats, ContextAssemble, ModelInput};
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::contracts::model::{ModelGenerate, ModelGenerateReply};
use vela_protocol::contracts::orchestrator::{
    FolderTrash, RunCancel, RunCancelled, RunFailed, RunFinished, RunListActive, RunStart,
    RunStarted, SessionTrash, SessionTrashError,
};
use vela_protocol::contracts::policy::{PolicyCheck, PolicyCheckReply, ToolCallVerdict};
use vela_protocol::contracts::session::{
    HistoryEntry, SessionAppendUserMessage, SessionCommitStep, SessionCreate, SessionDelete,
    SessionFinishRun, SessionList, SessionLoad, SessionLoadResult, SessionMeta,
};
use vela_protocol::contracts::session_folder::{FolderDelete, FolderList, SessionFolder};
use vela_protocol::contracts::tool::{ToolExecute, ToolFinished, ToolStarted};
use vela_protocol::{
    CacheHints, CancelReason, ContentPart, ConversationMessage, Envelope, FinishReason, FolderId,
    ModelErrorCode, ModelOptions, PolicyMode, ProfileId, ProfileSnapshot, RunOutcome, StepRecord,
    StepStatus, SystemError, TokenUsage, ToolArguments, ToolCall, ToolCallId, ToolFilter,
    ToolOutcome, ToolResult, TraceContext, TrashBatchId,
};

fn sid(raw: &str) -> vela_protocol::SessionId {
    vela_protocol::SessionId::new(raw).unwrap_or_else(|e| unreachable!("{e}"))
}

fn pid(raw: &str) -> ProfileId {
    ProfileId::new(raw).unwrap_or_else(|e| unreachable!("{e}"))
}

fn fid(raw: &str) -> FolderId {
    FolderId::new(raw).unwrap_or_else(|e| unreachable!("{e}"))
}

fn tcid(raw: &str) -> ToolCallId {
    ToolCallId::new(raw).unwrap_or_else(|e| unreachable!("{e}"))
}

fn make_profile(id: &str, mode: PolicyMode, filter: ToolFilter) -> ProfileSnapshot {
    ProfileSnapshot {
        profile_id: pid(id),
        config_revision: 1,
        system_prompt: "sys".to_owned(),
        model_id: "mock".to_owned(),
        tool_allowlist: filter,
        policy_mode: mode,
        max_steps: 5,
        model_options: ModelOptions::default(),
    }
}

fn make_root_meta(session: &str, folder: Option<&str>) -> SessionMeta {
    let s = sid(session);
    SessionMeta {
        busy_elsewhere: false,
        session_id: s.clone(),
        title: None,
        folder_id: folder.map(fid),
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
            input_tokens: 40,
            output_tokens: 15,
            ..Default::default()
        },
        finish_reason: finish,
        resolved_provider: "mock".to_owned(),
        response_id: None,
    }
}

struct SubMockEnv {
    sessions: Mutex<HashMap<String, SessionMeta>>,
    folders: Mutex<Vec<SessionFolder>>,
    profiles: Mutex<HashMap<String, ProfileSnapshot>>,
    model_queues: Mutex<HashMap<String, VecDeque<ModelGenerateReply>>>,
    child_session_seq: Mutex<u64>,
    next_seq: Mutex<u64>,
    committed_steps: Mutex<HashMap<String, Vec<StepRecord>>>,
    policy_seen: Mutex<Vec<String>>,
    tool_seen: Mutex<Vec<String>>,
    deleted_sessions: Mutex<Vec<String>>,
    deleted_folders: Mutex<Vec<String>>,
    hold_child_model: Mutex<bool>,
    held_creation: Mutex<Option<vela_bus::ReplyHandle<Result<SessionMeta, SystemError>>>>,
    held_child_models: Mutex<Vec<vela_bus::ReplyHandle<Result<ModelGenerateReply, SystemError>>>>,
}

impl SubMockEnv {
    fn new(profiles: Vec<ProfileSnapshot>) -> Arc<Self> {
        let mut pmap = HashMap::new();
        for p in profiles {
            pmap.insert(p.profile_id.as_str().to_owned(), p);
        }
        Arc::new(Self {
            sessions: Mutex::new(HashMap::new()),
            folders: Mutex::new(Vec::new()),
            profiles: Mutex::new(pmap),
            model_queues: Mutex::new(HashMap::new()),
            child_session_seq: Mutex::new(0),
            next_seq: Mutex::new(0),
            committed_steps: Mutex::new(HashMap::new()),
            policy_seen: Mutex::new(Vec::new()),
            tool_seen: Mutex::new(Vec::new()),
            deleted_sessions: Mutex::new(Vec::new()),
            deleted_folders: Mutex::new(Vec::new()),
            hold_child_model: Mutex::new(false),
            held_creation: Mutex::new(None),
            held_child_models: Mutex::new(Vec::new()),
        })
    }

    fn push_model_queue(&self, key: &str, replies: Vec<ModelGenerateReply>) {
        self.model_queues
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .insert(key.to_owned(), replies.into());
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
enum Evt {
    Started(RunStarted),
    ToolStarted(TraceContext, ToolStarted),
    ToolFinished(TraceContext, ToolFinished),
    Failed(TraceContext, RunFailed),
    Finished(TraceContext, RunFinished),
    Cancelled(TraceContext, RunCancelled),
}

#[allow(clippy::too_many_lines)]
fn spawn_sub_mocks(
    runtime: &mut BusRuntime,
    env: &Arc<SubMockEnv>,
) -> (mpsc::Receiver<Evt>, mpsc::Receiver<String>) {
    let (evt_tx, evt_rx) = mpsc::channel();
    let (sig_tx, sig_rx) = mpsc::channel();

    let e_ses = Arc::clone(env);
    let ses_id = ModuleId::new("mock-session").unwrap_or_else(|e| unreachable!("{e}"));
    let _ = runtime.spawn_module(
        ModuleSpec::new(ses_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) = bus.register_command::<SessionCreate>(
                &ses_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                let st = Arc::clone(&e_ses);
                table.on_command::<SessionCreate>(op, move |_ctx, cmd, reply| {
                    let mut seq = st
                        .child_session_seq
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"));
                    *seq += 1;
                    if *seq == 2
                        && *st
                            .hold_child_model
                            .lock()
                            .unwrap_or_else(|e| unreachable!("{e}"))
                    {
                        *st.held_creation
                            .lock()
                            .unwrap_or_else(|e| unreachable!("{e}")) = Some(reply);
                        return;
                    }
                    let child_sid = sid(&format!("child-{seq}"));
                    let root_sid = cmd
                        .payload
                        .parent_session_id
                        .as_ref()
                        .and_then(|pid| {
                            st.sessions
                                .lock()
                                .unwrap_or_else(|e| unreachable!("{e}"))
                                .get(pid.as_str())
                                .map(|m| m.root_session_id.clone())
                        })
                        .unwrap_or_else(|| child_sid.clone());
                    let meta = SessionMeta {
                        busy_elsewhere: false,
                        session_id: child_sid.clone(),
                        title: None,
                        folder_id: None,
                        root_session_id: root_sid,
                        parent_session_id: cmd.payload.parent_session_id,
                        parent_run_id: cmd.payload.parent_run_id,
                        working_directory: cmd
                            .payload
                            .working_directory
                            .unwrap_or_else(|| PathBuf::from("/tmp/ws")),
                        default_profile_id: cmd.payload.default_profile_id,
                        next_seq: 1,
                        created_at: std::time::SystemTime::now(),
                        updated_at: std::time::SystemTime::now(),
                        deleted_at: None,
                        trash_batch_id: None,
                    };
                    st.sessions
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"))
                        .insert(child_sid.as_str().to_owned(), meta.clone());
                    reply.reply(Ok(meta));
                });
            }
            if let Ok(op) =
                bus.register_command::<SessionLoad>(&ses_id, mailbox.clone(), DeliveryLane::Normal)
            {
                let st = Arc::clone(&e_ses);
                table.on_command::<SessionLoad>(op, move |_ctx, cmd, reply| {
                    let meta = st
                        .sessions
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"))
                        .get(cmd.payload.session_id.as_str())
                        .cloned();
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
                let st = Arc::clone(&e_ses);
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
                let st = Arc::clone(&e_ses);
                table.on_command::<SessionCommitStep>(op, move |_ctx, cmd, reply| {
                    st.committed_steps
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"))
                        .entry(cmd.payload.session_id.as_str().to_owned())
                        .or_default()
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
            if let Ok(op) = bus.register_command::<SessionDelete>(
                &ses_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                let st = Arc::clone(&e_ses);
                table.on_command::<SessionDelete>(op, move |_ctx, cmd, reply| {
                    st.deleted_sessions
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"))
                        .push(cmd.payload.session_id.as_str().to_owned());
                    reply.reply(Ok(()));
                });
            }
            if let Ok(op) =
                bus.register_command::<SessionList>(&ses_id, mailbox.clone(), DeliveryLane::Normal)
            {
                let st = Arc::clone(&e_ses);
                table.on_command::<SessionList>(op, move |_ctx, _cmd, reply| {
                    let list: Vec<SessionMeta> = st
                        .sessions
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"))
                        .values()
                        .filter(|s| s.parent_session_id.is_none())
                        .cloned()
                        .collect();
                    reply.reply(Ok(list));
                });
            }
            if let Ok(op) =
                bus.register_command::<FolderList>(&ses_id, mailbox.clone(), DeliveryLane::Normal)
            {
                let st = Arc::clone(&e_ses);
                table.on_command::<FolderList>(op, move |_ctx, _cmd, reply| {
                    let list = st
                        .folders
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"))
                        .clone();
                    reply.reply(Ok(list));
                });
            }
            if let Ok(op) =
                bus.register_command::<FolderDelete>(&ses_id, mailbox.clone(), DeliveryLane::Normal)
            {
                let st = Arc::clone(&e_ses);
                table.on_command::<FolderDelete>(op, move |_ctx, cmd, reply| {
                    st.deleted_folders
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"))
                        .push(cmd.payload.folder_id.as_str().to_owned());
                    reply.reply(Ok(
                        TrashBatchId::new("batch-1").unwrap_or_else(|e| unreachable!("{e}"))
                    ));
                });
            }
        },
    );

    let e_cfg = Arc::clone(env);
    let cfg_id = ModuleId::new("mock-config").unwrap_or_else(|e| unreachable!("{e}"));
    let _ = runtime.spawn_module(
        ModuleSpec::new(cfg_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) = bus.register_command::<ConfigGetProfile>(
                &cfg_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                let st = Arc::clone(&e_cfg);
                table.on_command::<ConfigGetProfile>(op, move |_ctx, cmd, reply| {
                    let target = cmd.payload.profile_id.unwrap_or_else(|| pid("default"));
                    let p = st
                        .profiles
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"))
                        .get(target.as_str())
                        .cloned();
                    match p {
                        Some(prof) => reply.reply(Ok(prof)),
                        None => reply.reply(Err(SystemError::ProfileNotFound(target))),
                    }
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
                    let sid_tag = cmd.payload.session_id.as_str().to_owned();
                    let mut opts = cmd.payload.profile.model_options;
                    // Pass session_id through stop_sequences[0] so mock Model knows root vs child!
                    opts.stop_sequences = vec![
                        sid_tag,
                        format!("{:?}", cmd.payload.profile.policy_mode),
                        format!(
                            "edit={},delegate={}",
                            cmd.payload.profile.tool_allowlist.allows("edit"),
                            cmd.payload.profile.tool_allowlist.allows("delegate_task")
                        ),
                    ];
                    reply.reply(Ok(ModelInput {
                        extensions: vela_protocol::contracts::context::ExtensionRoutes::default(),
                        model_id: cmd.payload.profile.model_id,
                        system_prompt: cmd.payload.profile.system_prompt,
                        messages: Vec::new(),
                        tools: ["broken_tool", "delegate_task", "mock_read", "work"]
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
                        options: opts,
                        estimated_input_tokens: 10,
                        remaining_input_tokens: 64000,
                        stats: AssembleStats::default(),
                    }));
                });
            }
        },
    );

    let e_mod = Arc::clone(env);
    let sig_m = sig_tx;
    let mod_id = ModuleId::new("mock-model").unwrap_or_else(|e| unreachable!("{e}"));
    let _ = runtime.spawn_module(
        ModuleSpec::new(mod_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) = bus.register_command::<ModelGenerate>(
                &mod_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                let st = Arc::clone(&e_mod);
                let sig = sig_m.clone();
                table.on_command::<ModelGenerate>(op, move |_ctx, cmd, reply| {
                    let session_tag = cmd
                        .payload
                        .options
                        .stop_sequences
                        .first()
                        .cloned()
                        .unwrap_or_default();
                    let is_child = session_tag.starts_with("child-");
                    if is_child
                        && *st
                            .hold_child_model
                            .lock()
                            .unwrap_or_else(|e| unreachable!("{e}"))
                    {
                        st.held_child_models
                            .lock()
                            .unwrap_or_else(|e| unreachable!("{e}"))
                            .push(reply);
                        let _ = sig.send(session_tag);
                        return;
                    }
                    let queue_key = if is_child {
                        // Verify read-only tightened policy/allowlist reached child ContextAssemble
                        assert_eq!(
                            cmd.payload.options.stop_sequences[2],
                            "edit=false,delegate=false"
                        );
                        if st
                            .model_queues
                            .lock()
                            .unwrap_or_else(|e| unreachable!("{e}"))
                            .contains_key(&session_tag)
                        {
                            session_tag.clone()
                        } else {
                            "child-any".to_owned()
                        }
                    } else {
                        session_tag.clone()
                    };
                    let next = st
                        .model_queues
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"))
                        .get_mut(&queue_key)
                        .and_then(VecDeque::pop_front);
                    match next {
                        Some(rep) => reply.reply(Ok(rep)),
                        None => reply.reply(Ok(model_reply(
                            &format!("findings from {session_tag}"),
                            Vec::new(),
                            FinishReason::Stop,
                        ))),
                    }
                });
            }
        },
    );

    let e_pol = Arc::clone(env);
    let pol_id = ModuleId::new("mock-policy").unwrap_or_else(|e| unreachable!("{e}"));
    let _ = runtime.spawn_module(
        ModuleSpec::new(pol_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) =
                bus.register_command::<PolicyCheck>(&pol_id, mailbox.clone(), DeliveryLane::Normal)
            {
                let st = Arc::clone(&e_pol);
                table.on_command::<PolicyCheck>(op, move |_ctx, cmd, reply| {
                    let mut g = st
                        .policy_seen
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"));
                    for c in &cmd.payload.tool_calls {
                        g.push(c.name.clone());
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

    let e_tool = Arc::clone(env);
    let tool_id = ModuleId::new("mock-tool").unwrap_or_else(|e| unreachable!("{e}"));
    let _ = runtime.spawn_module(
        ModuleSpec::new(tool_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) =
                bus.register_command::<ToolExecute>(&tool_id, mailbox.clone(), DeliveryLane::Normal)
            {
                let st = Arc::clone(&e_tool);
                table.on_command::<ToolExecute>(op, move |_ctx, cmd, reply| {
                    st.tool_seen
                        .lock()
                        .unwrap_or_else(|e| unreachable!("{e}"))
                        .push(cmd.payload.tool_call.name.clone());
                    if cmd.payload.tool_call.name == "broken_tool" {
                        reply.reply(Err(SystemError::StorageError(
                            "tool backend failure".to_owned(),
                        )));
                        return;
                    }
                    reply.reply(Ok(ToolResult::success(
                        cmd.payload.tool_call.id,
                        cmd.payload.tool_call.name,
                        "read ok",
                        None,
                    )));
                });
            }
        },
    );

    let obs_id = ModuleId::new("mock-observer").unwrap_or_else(|e| unreachable!("{e}"));
    let _ = runtime.spawn_module(
        ModuleSpec::new(obs_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            let t1 = evt_tx.clone();
            let op = bus.subscribe_event::<RunStarted>(&obs_id, mailbox.clone());
            table.on_event::<RunStarted>(op, move |_ctx, env| {
                let _ = t1.send(Evt::Started(env.payload));
            });
            let t2 = evt_tx.clone();
            let op = bus.subscribe_event::<RunFinished>(&obs_id, mailbox.clone());
            table.on_event::<RunFinished>(op, move |_ctx, env| {
                let _ = t2.send(Evt::Finished(env.meta.trace, env.payload));
            });
            let tx = evt_tx.clone();
            let op = bus.subscribe_event::<ToolStarted>(&obs_id, mailbox.clone());
            table.on_event::<ToolStarted>(op, move |_, env| {
                let _ = tx.send(Evt::ToolStarted(env.meta.trace, env.payload));
            });
            let tx = evt_tx.clone();
            let op = bus.subscribe_event::<ToolFinished>(&obs_id, mailbox.clone());
            table.on_event::<ToolFinished>(op, move |_, env| {
                let _ = tx.send(Evt::ToolFinished(env.meta.trace, env.payload));
            });
            let tx = evt_tx.clone();
            let op = bus.subscribe_event::<RunFailed>(&obs_id, mailbox.clone());
            table.on_event::<RunFailed>(op, move |_, env| {
                let _ = tx.send(Evt::Failed(env.meta.trace, env.payload));
            });
            let t3 = evt_tx;
            let op = bus.subscribe_event::<RunCancelled>(&obs_id, mailbox.clone());
            table.on_event::<RunCancelled>(op, move |_ctx, env| {
                let _ = t3.send(Evt::Cancelled(env.meta.trace, env.payload));
            });
        },
    );

    (evt_rx, sig_rx)
}

fn wait_for_evt<F>(rx: &mpsc::Receiver<Evt>, mut pred: F) -> Evt
where
    F: FnMut(&Evt) -> bool,
{
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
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

#[allow(clippy::too_many_lines)]
#[test]
fn mixed_ordinary_and_parallel_subagent_batch_preserves_order_and_blocks_nesting() {
    let mut runtime = BusRuntime::new(BusHandle::new());
    let parent_prof = make_profile("default", PolicyMode::WorkspaceAuto, ToolFilter::All);
    let sub_prof = make_profile("researcher", PolicyMode::FullAuto, ToolFilter::All);
    let env = SubMockEnv::new(vec![parent_prof, sub_prof]);
    env.sessions
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"))
        .insert("root-1".to_owned(), make_root_meta("root-1", None));

    // Parent step 1: mock_read + 3 delegate_task (max concurrent 2 -> rolls) + 1 invalid delegate_task
    let step1_calls = vec![
        ToolCall {
            id: tcid("c-read"),
            name: "mock_read".to_owned(),
            arguments: ToolArguments::Valid(json!({"path": "README.md"})),
        },
        ToolCall {
            id: tcid("c-sub-1"),
            name: "delegate_task".to_owned(),
            arguments: ToolArguments::Valid(json!({"task": "inspect module A\ncheck details"})),
        },
        ToolCall {
            id: tcid("c-sub-bad"),
            name: "delegate_task".to_owned(),
            arguments: ToolArguments::Valid(json!({"task": ""})),
        },
        ToolCall {
            id: tcid("c-sub-2"),
            name: "delegate_task".to_owned(),
            arguments: ToolArguments::Valid(json!({"task": "inspect module B"})),
        },
        ToolCall {
            id: tcid("c-sub-3"),
            name: "delegate_task".to_owned(),
            arguments: ToolArguments::Valid(json!({"task": "inspect module C"})),
        },
    ];
    env.push_model_queue(
        "root-1",
        vec![
            model_reply("delegating", step1_calls, FinishReason::ToolCalls),
            model_reply("final synthesis", Vec::new(), FinishReason::Stop),
        ],
    );
    // Child-1 tries to nest delegate_task -> must receive ToolNotFound and still finish on step 2
    env.push_model_queue(
        "child-1",
        vec![
            model_reply(
                "nesting attempt",
                vec![ToolCall {
                    id: tcid("nested-call"),
                    name: "delegate_task".to_owned(),
                    arguments: ToolArguments::Valid(json!({"task": "nested"})),
                }],
                FinishReason::ToolCalls,
            ),
            model_reply("child-1 recovered", Vec::new(), FinishReason::Stop),
        ],
    );

    let (evt_rx, _) = spawn_sub_mocks(&mut runtime, &env);
    let cfg = OrchestratorModuleConfig {
        max_concurrent_subagents_per_step: 2,
        subagent_profile: Some(pid("researcher")),
        ..Default::default()
    };
    let handle =
        spawn_orchestrator_module(&mut runtime, cfg).unwrap_or_else(|e| unreachable!("{e}"));

    let root_reply = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunStart {
                    session_id: sid("root-1"),
                    input: ConversationMessage::user_text("research everything"),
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

    let mut started = HashMap::new();
    let mut finished = HashMap::new();
    let mut children = HashMap::new();
    wait_for_evt(&evt_rx, |evt| {
        let root = Some(&root_reply.run_id);
        match evt {
            Evt::ToolStarted(t, e) if t.run_id.as_ref() == root => {
                assert_eq!(t.step_index, Some(vela_protocol::StepIndex::FIRST));
                assert_eq!(e.tool_name, "delegate_task");
                assert_eq!(e.risk_level, vela_protocol::ToolRiskLevel::ReadOnly);
                assert!(started.insert(e.tool_call_id.clone(), e.clone()).is_none());
            }
            Evt::Started(e) if e.parent_run_id.as_ref() == root => {
                let call_id = e
                    .parent_tool_call_id
                    .clone()
                    .unwrap_or_else(|| unreachable!());
                assert!(started.contains_key(&call_id));
                assert!(children.insert(call_id, e.session_id.clone()).is_none());
            }
            Evt::ToolFinished(t, e) if t.run_id.as_ref() == root => {
                assert_eq!(t.step_index, Some(vela_protocol::StepIndex::FIRST));
                assert!(started.contains_key(&e.tool_call_id));
                assert!(finished.insert(e.tool_call_id.clone(), e.clone()).is_none());
            }
            Evt::Finished(t, _) if t.run_id.as_ref() == root => return true,
            _ => {}
        }
        false
    });
    assert_eq!((started.len(), children.len(), finished.len()), (4, 3, 4));
    assert_eq!(started[&tcid("c-sub-1")].args_summary, "inspect module A …");
    assert_eq!(
        started[&tcid("c-sub-1")].task.as_deref(),
        Some("inspect module A\ncheck details")
    );
    assert_eq!(
        started
            .get(&tcid("c-sub-bad"))
            .and_then(|e| e.task.as_deref()),
        None
    );
    assert_eq!(children[&tcid("c-sub-1")], sid("child-1"));
    assert_eq!(
        finished[&tcid("c-sub-1")].output_summary,
        "child-1 recovered"
    );
    assert_eq!(
        finished[&tcid("c-sub-bad")].error_code,
        Some(ModelErrorCode::InvalidToolArgs)
    );
    assert!(children.keys().all(|id| finished[id].success));

    // Policy & Tool only ever saw ordinary mock_read, never delegate_task
    assert_eq!(
        *env.policy_seen
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}")),
        vec!["mock_read"]
    );
    assert_eq!(
        *env.tool_seen.lock().unwrap_or_else(|e| unreachable!("{e}")),
        vec!["mock_read"]
    );

    assert_parent_step1_results(&env);

    assert_eq!(handle.metrics().subagents_spawned, 3);
    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
}

fn assert_parent_step1_results(env: &Arc<SubMockEnv>) {
    let steps = env
        .committed_steps
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"));
    let child1_step1 = &steps["child-1"][0];
    assert!(matches!(
        child1_step1.tool_results[0].outcome,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolNotFound,
            ..
        }
    ));

    let parent_complete = steps["root-1"]
        .iter()
        .find(|s| s.step_index.as_u32() == 1 && s.status == StepStatus::Complete)
        .unwrap_or_else(|| unreachable!("expected complete parent step 1"));
    assert_eq!(parent_complete.tool_results.len(), 5);
    assert!(matches!(
        parent_complete.tool_results[0].outcome,
        ToolOutcome::Success { .. }
    ));
    assert!(matches!(
        parent_complete.tool_results[1].outcome,
        ToolOutcome::Success { ref content, .. } if content == "child-1 recovered"
    ));
    assert!(matches!(
        parent_complete.tool_results[2].outcome,
        ToolOutcome::Error {
            code: ModelErrorCode::InvalidToolArgs,
            ..
        }
    ));
    assert!(matches!(
        parent_complete.tool_results[3].outcome,
        ToolOutcome::Success { .. }
    ));
    assert!(matches!(
        parent_complete.tool_results[4].outcome,
        ToolOutcome::Success { .. }
    ));
}

#[allow(clippy::too_many_lines)]
#[test]
fn parent_cancel_cascades_to_children_and_trash_gates_block_until_settled() {
    let mut runtime = BusRuntime::new(BusHandle::new());
    let prof = make_profile("default", PolicyMode::FullAuto, ToolFilter::All);
    let env = SubMockEnv::new(vec![prof]);
    let folder_id = fid("folder-1");
    env.folders
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"))
        .push(SessionFolder {
            folder_id: folder_id.clone(),
            name: "work".to_owned(),
            parent_folder_id: None,
            created_at: std::time::SystemTime::now(),
            updated_at: std::time::SystemTime::now(),
            deleted_at: None,
            trash_batch_id: None,
        });
    env.sessions
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"))
        .insert(
            "root-c".to_owned(),
            make_root_meta("root-c", Some("folder-1")),
        );

    *env.hold_child_model
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}")) = true;
    env.push_model_queue(
        "root-c",
        vec![model_reply(
            "spawn child",
            vec![ToolCall {
                id: tcid("c-sub"),
                name: "delegate_task".to_owned(),
                arguments: ToolArguments::Valid(json!({"task": "long research"})),
            }],
            FinishReason::ToolCalls,
        )],
    );

    let (evt_rx, sig_rx) = spawn_sub_mocks(&mut runtime, &env);
    let _handle = spawn_orchestrator_module(&mut runtime, OrchestratorModuleConfig::default())
        .unwrap_or_else(|e| unreachable!("{e}"));

    let root_reply = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunStart {
                    session_id: sid("root-c"),
                    input: ConversationMessage::user_text("delegate and test trash"),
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

    // Wait until child-1 hits held model
    let held_child_sid = sig_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_else(|e| unreachable!("{e}"));
    assert_eq!(held_child_sid, "child-1");

    // RunListActive reports both parent and child under root-c
    let active = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunListActive {
                    session_id: sid("root-c"),
                },
            ),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| unreachable!("{e}"))
        .unwrap_or_else(|e| unreachable!("{e}"));
    assert_eq!(active.len(), 2);

    // SessionTrash and FolderTrash are rejected with Busy while active
    let st_busy = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                SessionTrash {
                    session_id: sid("root-c"),
                },
            ),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| unreachable!("{e}"));
    assert!(matches!(st_busy, Err(SessionTrashError::Busy(_))));

    let ft_busy = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                FolderTrash {
                    folder_id: folder_id.clone(),
                },
            ),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| unreachable!("{e}"));
    assert!(matches!(ft_busy, Err(SessionTrashError::Busy(_))));

    // Cancel parent while the child model is in flight.
    let _ = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunCancel {
                    run_id: root_reply.run_id.clone(),
                    reason: CancelReason::UserRequested,
                },
            ),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| unreachable!("{e}"))
        .unwrap_or_else(|e| unreachable!("{e}"));

    if let Some(child_reply) = env
        .held_child_models
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"))
        .pop()
    {
        child_reply.reply(Err(SystemError::model_provider("cancelled")));
    }

    wait_for_evt(&evt_rx, |evt| {
        matches!(evt, Evt::Cancelled(trace, RunCancelled {
        outcome: RunOutcome::Cancelled { reason: CancelReason::UserRequested, .. }
    }) if trace.parent_run_id.as_ref() == Some(&root_reply.run_id))
    });
    wait_for_evt(&evt_rx, |evt| {
        matches!(evt, Evt::ToolFinished(trace, finished)
        if trace.run_id.as_ref() == Some(&root_reply.run_id)
        && finished.error_code == Some(ModelErrorCode::ToolCancelled)
        && finished.output_summary.contains("UserRequested"))
    });
    let parent_cancel = wait_for_evt(
        &evt_rx,
        |e| matches!(e, Evt::Cancelled(t, _) if t.run_id.as_ref() == Some(&root_reply.run_id)),
    );
    assert!(matches!(
        parent_cancel,
        Evt::Cancelled(
            _,
            RunCancelled {
                outcome: RunOutcome::Cancelled {
                    reason: CancelReason::UserRequested,
                    ..
                }
            }
        )
    ));

    // Once settled, SessionTrash and FolderTrash succeed
    let st_ok = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                SessionTrash {
                    session_id: sid("root-c"),
                },
            ),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| unreachable!("{e}"));
    assert!(st_ok.is_ok());

    let ft_ok = runtime
        .bus()
        .send_command_wait(
            Envelope::new(TraceContext::new(), FolderTrash { folder_id }),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|e| unreachable!("{e}"));
    assert!(ft_ok.is_ok());
    assert_eq!(
        env.deleted_sessions
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .as_slice(),
        ["root-c"]
    );
    assert_eq!(
        env.deleted_folders
            .lock()
            .unwrap_or_else(|e| unreachable!("{e}"))
            .as_slice(),
        ["folder-1"]
    );

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
}

#[test]
fn interruption_closes_running_spawning_and_queued_delegations() {
    for reason in [
        CancelReason::Timeout,
        CancelReason::SystemShutdown,
        CancelReason::SystemError,
    ] {
        check_interruption(reason);
    }
}

#[allow(clippy::too_many_lines)]
fn check_interruption(reason: CancelReason) {
    let mut runtime = BusRuntime::new(BusHandle::new());
    let env = SubMockEnv::new(vec![make_profile(
        "default",
        PolicyMode::FullAuto,
        ToolFilter::All,
    )]);
    env.sessions
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"))
        .insert("root".to_owned(), make_root_meta("root", None));
    *env.hold_child_model
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}")) = true;
    let mut calls: Vec<_> = ["first", "second", "third"]
        .into_iter()
        .map(|task| ToolCall {
            id: tcid(task),
            name: "delegate_task".to_owned(),
            arguments: ToolArguments::Valid(json!({"task":task})),
        })
        .collect();
    if reason == CancelReason::SystemError {
        calls.push(ToolCall {
            id: tcid("broken"),
            name: "broken_tool".to_owned(),
            arguments: ToolArguments::Valid(json!({})),
        });
    }
    env.push_model_queue(
        "root",
        vec![model_reply("research", calls, FinishReason::ToolCalls)],
    );
    let (events, signals) = spawn_sub_mocks(&mut runtime, &env);
    let config = OrchestratorModuleConfig {
        max_concurrent_subagents_per_step: 2,
        ..Default::default()
    };
    let _handle =
        spawn_orchestrator_module(&mut runtime, config).unwrap_or_else(|e| unreachable!("{e}"));
    let run = runtime
        .bus()
        .send_command_wait(
            Envelope::new(
                TraceContext::new(),
                RunStart {
                    session_id: sid("root"),
                    input: ConversationMessage::user_text("test interruption"),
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
    if reason != CancelReason::SystemError {
        // One child is in ModelGenerate, one is waiting for SessionCreate, one is queued.
        assert_eq!(
            signals.recv_timeout(Duration::from_secs(2)).as_deref(),
            Ok("child-1")
        );
        let ack = runtime
            .bus()
            .send_command_wait(
                Envelope::new(
                    TraceContext::new(),
                    RunCancel {
                        run_id: run.run_id.clone(),
                        reason,
                    },
                ),
                Duration::from_secs(2),
            )
            .unwrap_or_else(|e| unreachable!("{e}"))
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert!(ack.accepted);
    }
    let mut closed = Vec::new();
    let mut child_cancelled = false;
    let terminal = wait_for_evt(&events, |evt| {
        match evt {
            Evt::ToolFinished(t, e) if t.run_id.as_ref() == Some(&run.run_id) => {
                assert_eq!(e.error_code, Some(ModelErrorCode::ToolCancelled));
                assert!(e.output_summary.contains(&format!("{reason:?}")));
                closed.push(e.tool_call_id.clone());
            }
            Evt::Cancelled(t, e) if t.parent_run_id.as_ref() == Some(&run.run_id) => {
                assert!(
                    matches!(e.outcome, RunOutcome::Cancelled { reason: r, .. } if r == reason)
                );
                child_cancelled = true;
            }
            Evt::Cancelled(t, _) | Evt::Failed(t, _) if t.run_id.as_ref() == Some(&run.run_id) => {
                return true;
            }
            _ => {}
        }
        false
    });
    assert_parent_outcome(reason, terminal);
    assert!(child_cancelled || reason == CancelReason::SystemError);
    assert_eq!(closed.len(), 3);
    let steps = env
        .committed_steps
        .lock()
        .unwrap_or_else(|e| unreachable!("{e}"));
    let step = steps["root"].last().unwrap_or_else(|| unreachable!());
    assert_eq!(step.status, StepStatus::Cancelled);
    for result in &step.tool_results[..3] {
        assert!(closed.contains(&result.tool_call_id));
        assert!(matches!(&result.outcome, ToolOutcome::Error {
            code: ModelErrorCode::ToolCancelled, message, retryable: false, ..
        } if message.contains(&format!("{reason:?}"))));
    }
    drop(steps);
    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
}

fn assert_parent_outcome(reason: CancelReason, terminal: Evt) {
    let outcome = match terminal {
        Evt::Failed(_, event) => event.outcome,
        Evt::Cancelled(_, event) => event.outcome,
        _ => unreachable!(),
    };
    assert!(matches!(
        (reason, outcome),
        (
            CancelReason::Timeout,
            RunOutcome::Failed {
                error: SystemError::RunTimeout(_),
                ..
            }
        ) | (
            CancelReason::SystemError,
            RunOutcome::Failed {
                error: SystemError::StorageError(_),
                ..
            }
        ) | (
            CancelReason::SystemShutdown,
            RunOutcome::Cancelled {
                reason: CancelReason::SystemShutdown,
                ..
            }
        )
    ));
}
