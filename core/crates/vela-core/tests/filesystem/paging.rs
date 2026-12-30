//! Drive the model one reply at a time, using only the continuation visible in history.
use super::*;
use vela_bus::ReplyHandle;
use vela_protocol::contracts::context::{AssembleStats, ModelInput};
use vela_protocol::contracts::model::{ModelGenerate, ModelGenerateReply};
use vela_protocol::contracts::session::SessionCommitStep;
use vela_protocol::contracts::tool::ToolFinished;
use vela_protocol::{
    CacheHints, ContentPart, FinishReason, StepRecord, StepStatus, SystemError, TokenUsage,
};

type Model = ReplyHandle<Result<ModelGenerateReply, SystemError>>;

struct Driver {
    requests: mpsc::Receiver<Model>,
    finished: mpsc::Receiver<ToolFinished>,
    records: mpsc::Receiver<StepRecord>,
    approvals: mpsc::Receiver<ApprovalRequired>,
    trace: std::cell::RefCell<TraceContext>,
}

fn driver(rt: &mut BusRuntime, root: &Path) -> TestResult<Driver> {
    driver_with_rules(rt, root, vec![])
}

fn driver_with_rules(rt: &mut BusRuntime, root: &Path, deny: Vec<String>) -> TestResult<Driver> {
    driver_with_headroom(rt, root, deny, 512)
}

#[allow(clippy::too_many_lines)]
fn driver_with_headroom(
    rt: &mut BusRuntime,
    root: &Path,
    deny: Vec<String>,
    headroom: u64,
) -> TestResult<Driver> {
    let approvals = peers(rt, root.to_owned(), true)?;
    let id = ModuleId::new("paging-model")?;
    let (model, requests) = mpsc::channel();
    let (finish, finished) = mpsc::channel();
    let (record, records) = mpsc::channel();
    rt.spawn_module(
        ModuleSpec::new(id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            let event = bus.subscribe_event::<ToolFinished>(&id, mailbox.clone());
            table.on_event::<ToolFinished>(event, move |_, env| {
                let _ = finish.send(env.payload);
            });
            if let Ok(op) =
                bus.register_command::<ContextAssemble>(&id, mailbox.clone(), DeliveryLane::Normal)
            {
                table.on_command::<ContextAssemble>(op, move |_, cmd, r| {
                    r.reply(Ok(ModelInput {
                        extensions: vela_protocol::contracts::context::ExtensionRoutes::default(),
                        model_id: cmd.payload.profile.model_id,
                        system_prompt: String::new(),
                        messages: vec![],
                        tools: ["files", "edit", "shell"]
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
                        options: ModelOptions::default(),
                        estimated_input_tokens: 10,
                        remaining_input_tokens: headroom,
                        stats: AssembleStats::default(),
                    }));
                });
            }
            if let Ok(op) =
                bus.register_command::<ModelGenerate>(&id, mailbox.clone(), DeliveryLane::Normal)
            {
                table.on_command::<ModelGenerate>(op, move |_, _, r| {
                    let _ = model.send(r);
                });
            }
            if let Ok(op) = bus.register_command::<SessionCommitStep>(
                &id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                let mut seq = 1;
                table.on_command::<SessionCommitStep>(op, move |_, cmd, r| {
                    seq += 1;
                    if cmd.payload.step.status == StepStatus::Complete {
                        let _ = record.send(cmd.payload.step);
                    }
                    r.reply(Ok(seq));
                });
            }
        },
    )?;
    spawn_tool_module(rt, ToolModuleConfig::new(root), vec![])?;
    spawn_policy_module(
        rt,
        PolicyModuleConfig::default(),
        PolicyStaticConfig {
            revision: 1,
            deny,
            ..PolicyStaticConfig::default()
        },
    )?;
    spawn_orchestrator_module(rt, OrchestratorModuleConfig::default())?;
    Ok(Driver {
        finished,
        requests,
        records,
        approvals,
        trace: std::cell::RefCell::new(start_run(rt)?),
    })
}

impl Driver {
    fn send(&self, calls: Vec<ToolCall>) -> TestResult {
        let stop = calls.is_empty();
        self.requests
            .recv_timeout(WAIT)?
            .reply(Ok(ModelGenerateReply {
                assistant_message: ConversationMessage::assistant(
                    vec![ContentPart::Text("ok".into())],
                    calls,
                ),
                usage: TokenUsage::default(),
                finish_reason: if stop {
                    FinishReason::Stop
                } else {
                    FinishReason::ToolCalls
                },
                resolved_provider: "mock".into(),
                response_id: None,
            }));
        Ok(())
    }
    fn read(&self) -> TestResult<Vec<String>> {
        self.read_budget(1024)
    }
    fn read_budget(&self, budget: usize) -> TestResult<Vec<String>> {
        let record = self.records.recv_timeout(WAIT)?;
        let wire = serde_json::to_string(&record)?;
        assert_eq!(serde_json::from_str::<StepRecord>(&wire)?, record);
        let mut texts = vec![];
        for result in record.tool_results {
            texts.push(match result.outcome {
                ToolOutcome::Success { content, .. } => content,
                ToolOutcome::Error { message, .. } => message,
            });
        }
        assert!(texts.iter().map(String::len).sum::<usize>() <= budget);
        Ok(texts)
    }
    fn approve(&self, bus: &BusHandle, page: bool, allow: bool) -> TestResult {
        let event = self.approvals.recv_timeout(WAIT)?;
        if event.tool_name == "edit" {
            assert_eq!(event.risk_level, vela_protocol::ToolRiskLevel::Mutating);
            assert!(event.args_summary.contains("edit."));
            assert!(!event.args_summary.contains("PRIVATE"));
            assert_eq!(event.suggested_scopes, Vec::<ApprovalScope>::new());
        }
        if page {
            assert!(
                event.args_summary.contains("Captured shell")
                    && !event.args_summary.contains("printf")
            );
            assert_eq!(event.suggested_scopes, Vec::<ApprovalScope>::new());
        }
        bus.send_command_wait(
            Envelope::new(
                self.trace.borrow().clone(),
                ApprovalSubmit {
                    approval_id: event.approval_id,
                    decision: if allow {
                        ApprovalDecision::AllowOnce
                    } else {
                        ApprovalDecision::Deny { reason: None }
                    },
                },
            ),
            WAIT,
        )??;
        Ok(())
    }

    /// Waits for the current run to settle, then starts the next run of the same session.
    fn next_run(&self, rt: &BusRuntime) -> TestResult<TraceContext> {
        use vela_protocol::contracts::orchestrator::RunListActive;
        let session_id = self
            .trace
            .borrow()
            .session_id
            .clone()
            .ok_or("missing trace session")?;
        for _ in 0..300 {
            let active = rt.bus().send_command_wait(
                Envelope::new(
                    TraceContext::new(),
                    RunListActive {
                        session_id: session_id.clone(),
                    },
                ),
                WAIT,
            )??;
            if active.is_empty() {
                let trace = start_run(rt)?;
                *self.trace.borrow_mut() = trace.clone();
                return Ok(trace);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Err("previous run did not settle".into())
    }
}

fn resume(text: &str, id: &str) -> TestResult<ToolCall> {
    let args = text
        .rsplit_once("[truncated] files ")
        .ok_or("missing handle")?
        .1;
    Ok(ToolCall {
        id: ToolCallId::new(id)?,
        name: "files".into(),
        arguments: ToolArguments::Valid(serde_json::from_str(args)?),
    })
}

fn full_auto_driver(rt: &mut BusRuntime, path: &Path) -> TestResult<Driver> {
    use vela_protocol::contracts::orchestrator::SetPolicyMode;

    let d = driver_with_rules(rt, path, vec!["path:private".into()])?;
    rt.bus().send_command_wait(
        Envelope::new(
            d.trace.borrow().clone(),
            SetPolicyMode {
                session_id: d.trace.borrow().session_id.clone(),
                policy_mode: PolicyMode::FullAuto,
            },
        ),
        WAIT,
    )??;
    Ok(d)
}

#[test]
fn finished_file_searches_pair_previews_by_operation_on_live_events_and_replay() -> TestResult {
    use vela_protocol::{FilesystemReport, FilesystemStats};

    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("notes.md"), "needle\nother\n")?;
    let mut rt = BusRuntime::new(BusHandle::new());
    let d = driver_with_headroom(&mut rt, dir.path(), vec![], 4096)?;
    for (ops, expected) in [
        (
            json!([{"id":"a","op":"search","query":"needle"}]),
            vec![Some("“needle”")],
        ),
        (
            json!([
                {"id":"a","op":"search","query":"other","glob":"*.md"},
                {"id":"b","op":"list"},
                {"id":"c","op":"search","query":"missing"},
                {"id":"d","op":"search","glob":"*.md"}
            ]),
            vec![
                Some("“other” · glob “*.md”"),
                None,
                Some("“missing”"),
                Some("glob “*.md”"),
            ],
        ),
    ] {
        d.send(vec![call(&ops)?])?;
        let event = d.finished.recv_timeout(WAIT)?;
        let Some(FilesystemReport::Operations { ops }) = event.report.as_deref() else {
            return Err(format!("missing search report: {event:?}").into());
        };
        let previews = ops
            .iter()
            .map(|op| match &op.stats {
                FilesystemStats::Search { preview, .. } => preview.as_deref(),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(previews, expected);
        assert!(!event.output_summary.contains("needle"));
        let record = d.records.recv_timeout(WAIT)?;
        let saved = serde_json::to_string(&record)?;
        let replay: StepRecord = serde_json::from_str(&saved)?;
        assert_eq!(record, replay);
        let result = &replay.tool_results[0].outcome;
        assert_eq!(
            serde_json::to_value(&event.report)?,
            serde_json::to_value(result.report())?
        );
        assert_eq!(
            event,
            ToolFinished::from_call(&replay.assistant_message.tool_calls[0], result)
        );
    }
    d.send(vec![])?;
    d.read()?;
    let _ = rt.shutdown_graceful(WAIT, WAIT);
    Ok(())
}

#[cfg(windows)]
#[test]
fn full_auto_accepts_plain_and_verbatim_windows_workspaces() -> TestResult {
    let temp = tempfile::tempdir()?;
    for path in [
        temp.path().join("Plain"),
        temp.path().canonicalize()?.join("Verbatim"),
    ] {
        std::fs::create_dir_all(path.join("doc"))?;
        std::fs::write(path.join("doc/notes.md"), "needle\n")?;
        std::fs::write(path.join("private"), "needle PRIVATE")?;
        let mut rt = BusRuntime::new(BusHandle::new());
        let d = full_auto_driver(&mut rt, &path)?;
        d.send(vec![call(&json!([
            {"op":"list","id":"root","path":"."},
            {"op":"search","id":"find","path":".","query":"needle"},
            {"op":"read","id":"read","path":r"doc\notes.md"}
        ]))?])?;
        let page = d.read()?;
        assert!(page[0].contains("[ops[0] root] ok\ndoc/"), "{page:?}");
        assert_eq!(
            page[0].matches("doc/notes.md\n1: needle").count(),
            2,
            "{page:?}"
        );
        assert!(!page[0].contains("PRIVATE"));

        let restricted = call(&json!([{"op":"read","id":"no","path":"private"}]))?;
        d.send(vec![restricted])?;
        let denied = d.read()?;
        assert!(
            denied[0].contains("access_denied: path_policy"),
            "{denied:?}"
        );

        let mut edit = call(&json!([{"path":r"doc\new.md","content":"new"}]))?;
        edit.name = "edit".into();
        d.send(vec![edit])?;
        let result = d.read()?;
        assert!(result[0].contains("committed all"), "{result:?}");
        assert_eq!(std::fs::read_to_string(path.join("doc/new.md"))?, "new");

        assert!(d.approvals.try_recv().is_err());
        d.send(vec![])?;
        d.read()?;
        let _ = rt.shutdown_graceful(WAIT, WAIT);
    }
    Ok(())
}

#[test]
fn searches_with_the_same_relative_path_stay_in_their_own_workspace() -> TestResult {
    let main = tempfile::tempdir()?;
    let extra = tempfile::tempdir()?;
    for (root, text) in [(main.path(), "needle main"), (extra.path(), "needle extra")] {
        std::fs::write(root.join("notes.md"), text)?;
        std::fs::write(root.join("private"), "needle PRIVATE")?;
    }
    let mut rt = BusRuntime::new(BusHandle::new());
    let d = full_auto_driver(&mut rt, &main.path().canonicalize()?)?;
    d.send(vec![ToolCall {
        id: ToolCallId::new("add")?,
        name: "files".into(),
        arguments: ToolArguments::Valid(json!({
            "workspace":{"action":"add","id":"extra","path":extra.path()}
        })),
    }])?;
    let added = d.read()?;
    assert!(added[0].contains("added"), "{added:?}");
    d.send(vec![call(&json!([
        {"op":"search","id":"one","path":".","query":"needle"},
        {"op":"search","id":"two","workspace":"extra","path":".","query":"needle"}
    ]))?])?;
    let hits = d.read()?;
    let (first, second) = hits[0]
        .split_once("[ops[1] two] ok")
        .ok_or("missing second search")?;
    assert!(first.contains("notes.md\n1: needle main"), "{hits:?}");
    assert!(second.contains("notes.md\n1: needle extra"), "{hits:?}");
    assert!(!hits[0].contains("PRIVATE"), "{hits:?}");
    assert!(d.approvals.try_recv().is_err());
    d.send(vec![])?;
    d.read()?;
    let _ = rt.shutdown_graceful(WAIT, WAIT);
    Ok(())
}

#[test]
fn paginates_across_steps_rejects_replay_and_rechecks_dynamic_files() -> TestResult {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("a");
    std::fs::write(&path, format!("needle {}END", "文".repeat(500)))?;
    let mut rt = BusRuntime::new(BusHandle::new());
    let d = driver(&mut rt, temp.path())?;
    let query = call(&json!([{"op":"search","id":"q","path":".","query":"needle"}]))?;
    d.send(vec![query.clone()])?;
    let first = d.read()?;
    assert!(first[0].contains("needle") && !first[0].contains("END"));
    d.send(vec![
        resume(&first[0], "next")?,
        resume(&first[0], "replay")?,
    ])?;
    let second = d.read()?;
    assert!(second[1].contains("resume_unavailable"));
    assert!(!second[0].contains("END"));
    d.send(vec![resume(&second[0], "last")?])?;
    let last = d.read()?;
    assert!(last[0].ends_with("END\n"));
    assert_eq!(
        first[0].matches('文').count()
            + second[0].matches('文').count()
            + last[0].matches('文').count(),
        500
    );
    d.send(vec![query])?;
    let again = d.read()?;
    std::fs::write(&path, "CHANGED")?;
    d.send(vec![resume(&again[0], "stale")?])?;
    let stale = d.read()?;
    assert!(stale[0].contains("stale_filesystem") && !stale[0].contains("END"));
    d.send(vec![])?;
    d.read()?;
    let _ = rt.shutdown_graceful(WAIT, WAIT);
    Ok(())
}

#[test]
fn shell_pages_reauthorize_without_reexecution() -> TestResult {
    let temp = tempfile::tempdir()?;
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    let d = driver(&mut rt, temp.path())?;
    d.send(vec![ToolCall {
        id: ToolCallId::new("initial")?,
        name: "shell".into(),
        arguments: ToolArguments::Valid(json!({"command": if cfg!(windows) {
            "Add-Content -NoNewline -Path marker -Value x; '0' * 2000 + 'END'"
        } else {
            "printf x >> marker && printf '%02000dEND' 1"
        }})),
    }])?;
    d.approve(&bus, false, true)?;
    let first = d.read()?;
    d.send(vec![resume(&first[0], "ok")?])?;
    d.approve(&bus, true, true)?;
    let next = d.read()?;
    assert!(next[0].contains("shell capture"));
    d.send(vec![resume(&next[0], "refused")?])?;
    d.approve(&bus, true, false)?;
    let denied = d.read()?;
    assert!(denied[0].contains("access_denied") && !denied[0].contains("END"));
    assert_eq!(std::fs::read_to_string(temp.path().join("marker"))?, "x");
    d.send(vec![])?;
    d.read()?;
    let _ = rt.shutdown_graceful(WAIT, WAIT);
    Ok(())
}

#[test]
fn insufficient_step_budget_precedes_approval_and_execution() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut rt = BusRuntime::new(BusHandle::new());
    let d = driver(&mut rt, dir.path())?;
    let calls = (1..=6)
        .map(|i| -> TestResult<_> {
            Ok(ToolCall {
                id: ToolCallId::new(format!("small-{i}"))?,
                name: "shell".into(),
                arguments: ToolArguments::Valid(json!({"command":"printf x >> marker"})),
            })
        })
        .collect::<TestResult<Vec<_>>>()?;
    d.send(calls)?;
    let errors = d.read()?;
    assert_eq!(errors.len(), 6);
    assert!(errors.iter().all(|e| e.contains("output_limit")));
    assert!(d.approvals.try_recv().is_err());
    assert!(!dir.path().join("marker").exists());
    d.send(vec![])?;
    d.read()?;
    let _ = rt.shutdown_graceful(WAIT, WAIT);
    Ok(())
}

#[test]
fn edit_requires_fresh_filesystem_and_a_single_explicit_write_approval() -> TestResult {
    let dir = tempfile::tempdir()?;
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    std::fs::write(&a, "文old\r\nold\r\n")?;
    std::fs::write(&b, "old")?;
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    let d = driver(&mut rt, dir.path())?;
    d.send(vec![call(&json!([
        {"id":"src","op":"read","path":"./a","ranges":[[1,2]]},
        {"id":"q","op":"search","path":"b","query":"old"},
        {"id":"ctx","op":"context","from":"q","context":0}
    ]))?])?;
    let pages = d.read()?;
    let versions: Vec<_> = pages[0]
        .split("[version=")
        .skip(1)
        .filter_map(|s| s.split_once(']').map(|(v, _)| v))
        .collect();
    assert_eq!(versions.len(), 3, "{pages:?}");
    assert_eq!(versions[1], versions[2]);
    assert_ne!(versions[0], versions[1]);
    let mut edit = call(&json!([
        {"id":"first","path":"a","version":versions[0],"line":1,"column":2,"old_text":"old","new_text":"PRIVATE\nnew"},
        {"id":"second","path":"b","version":versions[1],"line":1,"old_text":"old","new_text":"done"},
        {"id":"third","path":"a","version":versions[0],"line":2,"old_text":"old","new_text":"last"}
    ]))?;
    edit.name = "edit".into();
    d.send(vec![edit.clone()])?;
    d.approve(&bus, false, false)?;
    assert!(d.read()?[0].contains("access_denied"));
    assert_eq!(std::fs::read_to_string(&a)?, "文old\r\nold\r\n");
    assert_eq!(std::fs::read_to_string(&b)?, "old");
    d.send(vec![edit.clone()])?;
    d.approve(&bus, false, true)?;
    check_edit_receipt(&d)?;
    assert_eq!(std::fs::read_to_string(&a)?, "文PRIVATE\r\nnew\r\nlast\r\n");
    assert_eq!(std::fs::read_to_string(&b)?, "done");
    d.send(vec![edit])?;
    d.approve(&bus, false, true)?;
    let stale = d.read()?;
    assert!(stale[0].contains("stale_version") && !stale[0].contains("PRIVATE"));
    d.send(vec![])?;
    d.read()?;
    let _ = rt.shutdown_graceful(WAIT, WAIT);
    Ok(())
}

#[test]
fn versions_survive_a_new_run_of_the_same_session() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("notes.md");
    std::fs::write(&path, "alpha\nbeta\n")?;
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    let d = driver(&mut rt, dir.path())?;
    d.send(vec![call(&json!([
        {"id":"read","op":"read","path":"notes.md"}
    ]))?])?;
    let pages = d.read()?;
    let version = pages[0]
        .split_once("[version=")
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(version, _)| version.to_owned())
        .ok_or("missing version header")?;
    d.send(vec![])?;
    d.read()?;
    d.next_run(&rt)?;
    let mut edit = call(&json!([
        {"id":"patch","path":"notes.md","version":version,"old_text":"alpha","new_text":"ALPHA"}
    ]))?;
    edit.name = "edit".into();
    d.send(vec![edit])?;
    d.approve(&bus, false, true)?;
    let receipt = d.read()?;
    assert!(receipt[0].contains("committed all"), "{receipt:?}");
    assert_eq!(std::fs::read_to_string(&path)?, "ALPHA\nbeta\n");
    d.send(vec![])?;
    d.read()?;
    let _ = rt.shutdown_graceful(WAIT, WAIT);
    Ok(())
}

#[test]
fn a_mode_change_invalidates_versions_minted_before_it() -> TestResult {
    use vela_protocol::contracts::orchestrator::SetPolicyMode;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("notes.md");
    std::fs::write(&path, "alpha\n")?;
    let mut rt = BusRuntime::new(BusHandle::new());
    let d = driver(&mut rt, dir.path())?;
    d.send(vec![call(&json!([
        {"id":"read","op":"read","path":"notes.md"}
    ]))?])?;
    let pages = d.read()?;
    let version = pages[0]
        .split_once("[version=")
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(version, _)| version.to_owned())
        .ok_or("missing version header")?;
    let _ = rt.bus().send_command_wait(
        Envelope::new(
            d.trace.borrow().clone(),
            SetPolicyMode {
                session_id: d.trace.borrow().session_id.clone(),
                policy_mode: PolicyMode::FullAuto,
            },
        ),
        WAIT,
    )??;
    let mut edit = call(&json!([
        {"id":"patch","path":"notes.md","version":version,"old_text":"alpha","new_text":"ALPHA"}
    ]))?;
    edit.name = "edit".into();
    d.send(vec![edit])?;
    let result = d.read()?;
    assert!(result[0].contains("stale_version"), "{result:?}");
    assert_eq!(std::fs::read_to_string(&path)?, "alpha\n");
    d.send(vec![])?;
    d.read()?;
    let _ = rt.shutdown_graceful(WAIT, WAIT);
    Ok(())
}

#[test]
fn edit_checks_both_underlying_permissions_before_prompting() -> TestResult {
    for rule in ["tool:edit", "path:a"] {
        let dir = tempfile::tempdir()?;
        let a = dir.path().join("a");
        std::fs::write(&a, "old")?;
        let mut rt = BusRuntime::new(BusHandle::new());
        let d = driver_with_rules(&mut rt, dir.path(), vec![rule.into()])?;
        let mut edit = call(&json!([{
            "id":"x", "path":"a", "line":1, "version":"0".repeat(32),
            "old_text":"old", "new_text":"PRIVATE"
        }]))?;
        edit.name = "edit".into();
        d.send(vec![edit])?;
        let result = d.read()?;
        assert!(
            result[0].contains("access_denied") && !result[0].contains("PRIVATE"),
            "{rule}: {result:?}"
        );
        assert!(d.approvals.try_recv().is_err());
        assert_eq!(std::fs::read_to_string(a)?, "old");
        d.send(vec![])?;
        d.read()?;
        let _ = rt.shutdown_graceful(WAIT, WAIT);
    }
    Ok(())
}

#[test]
fn replacing_file_during_edit_review_stops_before_the_first_write() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    for f in ["a", "b", "pending"] {
        std::fs::write(root.join(f), "old")?;
    }
    let d = driver(&mut rt, root)?;
    d.send(vec![call(&json!([
        {"id":"a","op":"read","path":"a","ranges":[[1,1]]},
        {"id":"b","op":"read","path":"b","ranges":[[1,1]]}
    ]))?])?;
    let pages = d.read()?;
    let versions: Vec<_> = pages[0]
        .split("[version=")
        .skip(1)
        .filter_map(|s| s.split_once(']').map(|(v, _)| v))
        .collect();
    let mut edit = call(&json!([
        {"id":"first","path":"a","version":versions[0],"line":1,"old_text":"old","new_text":"PRIVATE"},
        {"id":"second","path":"b","version":versions[1],"line":1,"old_text":"old","new_text":"PRIVATE"}
    ]))?;
    edit.name = "edit".into();
    d.send(vec![edit])?;
    let event = d.approvals.recv_timeout(WAIT)?;
    std::fs::rename(root.join("pending"), root.join("b"))?;
    bus.send_command_wait(
        Envelope::new(
            d.trace.borrow().clone(),
            ApprovalSubmit {
                approval_id: event.approval_id,
                decision: ApprovalDecision::AllowOnce,
            },
        ),
        WAIT,
    )??;
    let result = d.read()?;
    assert!(
        result[0].contains("stale_edit") && result[0].contains("all uncommitted"),
        "{result:?}"
    );
    for f in ["a", "b"] {
        assert_eq!(std::fs::read_to_string(root.join(f))?, "old");
    }
    d.send(vec![])?;
    d.read()?;
    let _ = rt.shutdown_graceful(WAIT, WAIT);
    Ok(())
}
fn check_edit_receipt(d: &Driver) -> TestResult {
    let record = d.records.recv_timeout(WAIT)?;
    let result = &record.tool_results[0];
    assert_eq!(result.tool_name, "edit");
    let wire = serde_json::to_string(&record)?;
    assert_eq!(serde_json::from_str::<StepRecord>(&wire)?, record);
    assert!(!wire.contains("duration_ms"));
    assert_eq!(d.finished.recv_timeout(WAIT)?.tool_name, "files");
    let denied = d.finished.recv_timeout(WAIT)?;
    assert!(
        !denied.success
            && matches!(
                denied.report.as_deref(),
                Some(vela_protocol::FilesystemReport::Failed)
            )
    );
    let event = d.finished.recv_timeout(WAIT)?;
    assert_eq!(event.report.as_ref(), result.outcome.report());
    assert!(!event.output_summary.contains("PRIVATE"));
    assert!(
        matches!(&result.outcome, ToolOutcome::Success {content, report:Some(report), ..}
        if matches!(report.as_ref(),vela_protocol::FilesystemReport::Edit{ops,files,..} if ops.len()==3 && files.len()==2 && files[0].diff.as_ref().is_some_and(|d|d.contains("PRIVATE"))) && content.contains("3 ops in 2 files") && content.contains("+文PRIVATE")),
        "{result:?}"
    );
    Ok(())
}

fn resume_with_op(text: &str, id: &str, op: &str) -> TestResult<ToolCall> {
    let args_str = text
        .rsplit_once("[truncated] files ")
        .ok_or("missing handle")?
        .1;
    let mut args: JsonValue = serde_json::from_str(args_str)?;
    args["op"] = json!(op);
    Ok(ToolCall {
        id: ToolCallId::new(id)?,
        name: "files".into(),
        arguments: ToolArguments::Valid(args),
    })
}

#[test]
fn batch_resume_targets_specific_op_without_burning_handle_on_unknown_op() -> TestResult {
    use std::fmt::Write as _;
    let temp = tempfile::tempdir()?;
    let mut a = String::new();
    let mut b = String::new();
    for i in 1..=40 {
        let _ = writeln!(a, "alpha-{i:02} {}", "A".repeat(40));
        let _ = writeln!(b, "beta-{i:02} {}", "B".repeat(40));
    }
    std::fs::write(temp.path().join("a.txt"), a)?;
    std::fs::write(temp.path().join("b.txt"), b)?;
    let mut rt = BusRuntime::new(BusHandle::new());
    let d = driver_with_headroom(&mut rt, temp.path(), vec![], 1200)?;

    d.send(vec![call(&json!([
        {"id":"first","op":"read","path":"a.txt"},
        {"id":"second","op":"read","path":"b.txt"}
    ]))?])?;
    let page1 = d.read_budget(2400)?;
    assert!(page1[0].contains("B in resume]"), "{page1:?}");
    assert!(!page1[0].contains("… [truncated]"), "{page1:?}");
    assert!(!page1[0].contains("beta-40"), "{page1:?}");

    d.send(vec![resume_with_op(&page1[0], "bad_op", "missing")?])?;
    let invalid = d.read_budget(2400)?;
    assert!(invalid[0].contains("unknown_op"), "{invalid:?}");

    d.send(vec![resume_with_op(&page1[0], "jump_second", "second")?])?;
    let page2 = d.read_budget(2400)?;
    assert!(page2[0].contains("[ops[1] second] continued"), "{page2:?}");
    assert!(page2[0].contains("beta-"), "{page2:?}");

    d.send(vec![resume(&page2[0], "rest")?])?;
    let page3 = d.read_budget(2400)?;
    assert!(
        page3[0].contains("beta-40") || page3[0].contains("alpha-"),
        "{page3:?}"
    );
    d.send(vec![])?;
    d.read_budget(2400)?;
    let _ = rt.shutdown_graceful(WAIT, WAIT);
    Ok(())
}

#[test]
fn parallel_batch_water_fills_budget_and_pages_large_shell() -> TestResult {
    let temp = tempfile::tempdir()?;
    std::fs::write(temp.path().join("tiny.txt"), "hi\n")?;
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    let d = driver_with_headroom(&mut rt, temp.path(), vec![], 64000)?;

    d.send(vec![
        call(&json!([{"id":"t1","op":"read","path":"tiny.txt"}]))?,
        call(&json!([{"id":"t2","op":"read","path":"tiny.txt"}]))?,
        call(&json!([{"id":"t3","op":"read","path":"tiny.txt"}]))?,
        ToolCall {
            id: ToolCallId::new("big-shell")?,
            name: "shell".into(),
            arguments: ToolArguments::Valid(json!({"command": if cfg!(windows) {
                r#"1..4000 | ForEach-Object { "line $_" }"#
            } else {
                "seq 1 4000 | sed 's/^/line /'"
            }})),
        },
    ])?;
    d.approve(&bus, false, true)?;
    let results = d.read_budget(65536)?;
    assert!(
        results[3].len() > 24000 && results[3].len() <= 32768,
        "expected water-filling to grant shell >24 KiB instead of 1/4 split, got {}",
        results[3].len()
    );
    assert!(
        !results[3].contains("omitted bytes unavailable"),
        "{}",
        results[3]
    );

    d.send(vec![resume(&results[3], "shell_page2")?])?;
    d.approve(&bus, true, true)?;
    let page2 = d.read_budget(65536)?;
    assert!(
        page2[0].contains("shell capture") && page2[0].contains("line 4000"),
        "{page2:?}"
    );
    d.send(vec![])?;
    d.read_budget(65536)?;
    let _ = rt.shutdown_graceful(WAIT, WAIT);
    Ok(())
}

#[test]
fn more_than_four_parallel_truncated_calls_all_remain_resumable() -> TestResult {
    use std::fmt::Write as _;
    let temp = tempfile::tempdir()?;
    for i in 1..=6 {
        let mut body = String::new();
        for l in 1..=22 {
            let _ = writeln!(body, "file{i}-line{l:02} {}", "x".repeat(45));
        }
        std::fs::write(temp.path().join(format!("f{i}.txt")), body)?;
    }
    let mut rt = BusRuntime::new(BusHandle::new());
    let d = driver_with_headroom(&mut rt, temp.path(), vec![], 4096)?;

    let calls = (1..=6)
        .map(|i| call(&json!([{"id":format!("r{i}"),"op":"read","path":format!("f{i}.txt")}])))
        .collect::<TestResult<Vec<_>>>()?;
    d.send(calls)?;
    let first = d.read_budget(8192)?;
    assert_eq!(first.len(), 6);

    let resumes = first
        .iter()
        .enumerate()
        .map(|(i, text)| resume(text, &format!("p{i}")))
        .collect::<TestResult<Vec<_>>>()?;
    d.send(resumes)?;
    let second = d.read_budget(8192)?;
    for (i, text) in second.iter().enumerate() {
        assert!(
            !text.contains("resume_unavailable") && text.contains(&format!("file{}-line22", i + 1)),
            "handle {i} failed: {text}"
        );
    }

    d.send(vec![])?;
    d.read_budget(8192)?;
    let _ = rt.shutdown_graceful(WAIT, WAIT);
    Ok(())
}
