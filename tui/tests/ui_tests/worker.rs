//! Live worker card rendering tests (preview timing, expansion, failure, parallel, narrow).

use super::*;
use vela_protocol::contracts::orchestrator::{RunCancelled, RunFailed, RunFinished, RunStarted};
use vela_protocol::contracts::tool::WORKER_TOOL;
use vela_protocol::{
    CancelReason, FinishReason, ModelErrorCode, ProfileId, RunOutcome, SystemError,
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn ui_core_event(
    handler: &StateHandler,
    store: &mut AppStore,
    trace: &TraceContext,
    kind: VelaEventKind,
    now: Instant,
) {
    let _ = handler.handle_at(
        store,
        StateEvent::CoreEvent(Box::new(VelaEvent {
            trace: trace.clone(),
            kind,
            delivery_class: EventDeliveryClass::CriticalState,
        })),
        now,
    );
}

struct WorkerWorld {
    store: AppStore,
    handler: StateHandler,
    sid: SessionId,
    parent_run: RunId,
    parent_trace: TraceContext,
    now: Instant,
}

impl WorkerWorld {
    fn new(now: Instant) -> Result<Self> {
        let handler = StateHandler::new();
        let mut store = AppStore::with_tui_config(TuiConfig::default());
        store.config.tui_config.ui.language = UiLanguage::English;
        store.config.tui_config.ui.animations = false;
        store.ui_view.scene = SceneState::Workspace;
        let meta = dummy_meta("worker-root", "Workers", ".").ok_or("metadata")?;
        let sid = meta.session_id.clone();
        let parent_run = RunId::new("worker-parent")?;
        let parent_trace = TraceContext::new()
            .with_session_id(sid.clone())
            .with_root_session_id(sid.clone())
            .with_run_id(parent_run.clone());
        store.sessions.active_session_id = Some(sid.clone());
        store
            .sessions
            .session_states
            .insert(sid.clone(), SessionState::from_meta(meta));
        let mut world = Self {
            store,
            handler,
            sid,
            parent_run,
            parent_trace,
            now,
        };
        let parent = world.parent_trace.clone();
        world.send(
            &parent,
            VelaEventKind::RunStarted(RunStarted {
                session_id: world.sid.clone(),
                root_session_id: world.sid.clone(),
                run_id: world.parent_run.clone(),
                parent_run_id: None,
                parent_tool_call_id: None,
                profile_id: ProfileId::default(),
            }),
        );
        world.send(
            &parent,
            VelaEventKind::StepStarted(StepStarted {
                step_index: StepIndex::FIRST,
                max_steps: 8,
            }),
        );
        Ok(world)
    }

    fn send(&mut self, trace: &TraceContext, kind: VelaEventKind) {
        let now = self.now;
        ui_core_event(&self.handler, &mut self.store, trace, kind, now);
    }

    fn start_delegate(
        &mut self,
        tool_name: &str,
        call_id: &str,
        summary: &str,
    ) -> Result<ToolCallId> {
        let id = ToolCallId::new(call_id)?;
        let trace = self.parent_trace.clone();
        self.send(
            &trace,
            VelaEventKind::ToolStarted(ToolStarted {
                tool_call_id: id.clone(),
                tool_name: tool_name.into(),
                risk_level: ToolRiskLevel::ReadOnly,
                args_summary: summary.into(),
                command: None,
                task: None,
            }),
        );
        Ok(id)
    }

    fn start_child(&mut self, tag: &str, call_id: &ToolCallId) -> Result<TraceContext> {
        let session = SessionId::new(format!("worker-sess-{tag}"))?;
        let run = RunId::new(format!("worker-run-{tag}"))?;
        let trace = TraceContext::new()
            .with_session_id(session.clone())
            .with_root_session_id(self.sid.clone())
            .with_run_id(run.clone())
            .with_parent_run_id(self.parent_run.clone());
        self.send(
            &trace,
            VelaEventKind::RunStarted(RunStarted {
                session_id: session,
                root_session_id: self.sid.clone(),
                run_id: run,
                parent_run_id: Some(self.parent_run.clone()),
                parent_tool_call_id: Some(call_id.clone()),
                profile_id: ProfileId::default(),
            }),
        );
        Ok(trace)
    }

    fn finish_delegate(
        &mut self,
        call_id: &ToolCallId,
        success: bool,
        code: Option<ModelErrorCode>,
        output: &str,
    ) {
        let trace = self.parent_trace.clone();
        self.send(
            &trace,
            VelaEventKind::ToolFinished(ToolFinished {
                tool_call_id: call_id.clone(),
                tool_name: WORKER_TOOL.into(),
                success,
                report: None,
                output_summary: output.to_owned(),
                error_code: code,
                advisory: None,
            }),
        );
    }
}

fn read_report() -> vela_protocol::FilesystemReport {
    use vela_protocol::{FilesystemResult, FilesystemStats, FilesystemStatus};
    vela_protocol::FilesystemReport::Operations {
        ops: vec![FilesystemResult {
            path: Some("src/lib.rs".into()),
            stats: FilesystemStats::Read { lines: 3 },
            status: FilesystemStatus::Ok,
            continued: false,
            capture_limit: false,
            next_start_line: None,
        }],
    }
}

fn worker_tool_started(id: &str, name: &str) -> Result<VelaEventKind> {
    Ok(VelaEventKind::ToolStarted(ToolStarted {
        tool_call_id: ToolCallId::new(id)?,
        tool_name: name.into(),
        risk_level: ToolRiskLevel::ReadOnly,
        args_summary: "PRIVATE args".into(),
        command: None,
        task: None,
    }))
}

fn worker_tool_finished(
    id: &str,
    name: &str,
    report: Option<vela_protocol::FilesystemReport>,
) -> Result<VelaEventKind> {
    Ok(VelaEventKind::ToolFinished(ToolFinished {
        tool_call_id: ToolCallId::new(id)?,
        tool_name: name.into(),
        success: true,
        report: report.map(std::sync::Arc::new),
        output_summary: "PRIVATE output".into(),
        error_code: None,
        advisory: None,
    }))
}

fn worker_details_hit(
    world: &mut WorkerWorld,
    visual: &mut VisualRuntime,
    now: Instant,
) -> Result<(TimelineItemId, u16)> {
    let (_, hits) = render_to_buffer(110, 32, &world.store, visual, now);
    hits.regions()
        .iter()
        .find_map(|region| match region.target {
            HitTarget::TimelineToolDetails(id, row) => Some((id, row)),
            _ => None,
        })
        .ok_or_else(|| "worker details hit".into())
}

fn toggle_card(world: &mut WorkerWorld, id: TimelineItemId, row: u16, now: Instant) {
    let _ = world.handler.handle_at(
        &mut world.store,
        StateEvent::Input(InputEvent::Timeline(TimelineEvent::ToggleCardAt(id, row))),
        now,
    );
}

#[test]
fn worker_preview_waits_three_seconds_updates_per_second_and_expands() -> Result<()> {
    let now = Instant::now();
    let mut world = WorkerWorld::new(now)?;
    let tc = world.start_delegate(WORKER_TOOL, "call-a", "review auth")?;
    let child = world.start_child("a", &tc)?;
    world.send(
        &child,
        VelaEventKind::StepStarted(StepStarted {
            step_index: StepIndex::FIRST,
            max_steps: 4,
        }),
    );
    world.send(&child, worker_tool_started("f1", "files")?);
    world.send(
        &child,
        worker_tool_finished("f1", "files", Some(read_report()))?,
    );
    world.send(
        &child,
        VelaEventKind::StepFinished(StepFinished {
            step_index: StepIndex::FIRST,
            has_tool_calls: true,
            usage: TokenUsage {
                input_tokens: 1200,
                output_tokens: 300,
                ..TokenUsage::default()
            },
            status: StepStatus::Complete,
        }),
    );
    world.send(
        &child,
        VelaEventKind::StepStarted(StepStarted {
            step_index: StepIndex::new(2)?,
            max_steps: 4,
        }),
    );
    world.send(&child, worker_tool_started("s1", "search")?);

    let mut renderer = RenderLoop::new(60);
    let mut terminal = Terminal::new(TestBackend::new(110, 32))?;
    renderer.draw_if_needed(&mut terminal, &world.store, now)?;
    assert!(!renderer.needs_redraw(&world.store, now + Duration::from_millis(500)));
    renderer.draw_if_needed(
        &mut terminal,
        &world.store,
        now + Duration::from_millis(2_000),
    )?;
    let early = buffer_all_text(terminal.backend().buffer());
    assert!(
        early.contains("worker") && early.contains("review auth"),
        "{early}"
    );
    assert!(early.contains("step 2 · search"), "{early}");
    assert!(!early.contains('›') && !early.contains('✓'), "{early}");
    assert!(!early.contains("1.5k tok"), "{early}");

    renderer.draw_if_needed(
        &mut terminal,
        &world.store,
        now + Duration::from_millis(3_000),
    )?;
    let preview = buffer_all_text(terminal.backend().buffer());
    assert!(preview.contains("✓ read"), "{preview}");
    assert!(preview.contains("› search · 3s"), "{preview}");
    assert_eq!(preview.matches("search").count(), 1, "{preview}");
    assert!(preview.contains("step 2 · 2 tools · 1.5k tok"), "{preview}");
    assert!(!preview.contains("thinking"), "{preview}");
    assert!(!preview.contains("PRIVATE"));

    renderer.draw_if_needed(
        &mut terminal,
        &world.store,
        now + Duration::from_millis(4_000),
    )?;
    let tick = buffer_all_text(terminal.backend().buffer());
    assert!(tick.contains("› search · 4s"), "{tick}");

    let t4 = now + Duration::from_millis(4_000);
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let (id, row) = worker_details_hit(&mut world, &mut visual, t4)?;
    toggle_card(&mut world, id, row, t4);
    let (expanded, _) = render_to_buffer(110, 32, &world.store, &mut visual, t4);
    let body = buffer_all_text(&expanded);
    assert!(body.contains("Hide details"), "{body}");
    assert_eq!(body.matches('✓').count(), 1, "{body}");
    assert!(
        body.contains("✓ read") && body.contains("› search · 4s"),
        "{body}"
    );

    world.store.config.tui_config.ui.language = UiLanguage::Chinese;
    let (zh, _) = render_to_buffer(110, 32, &world.store, &mut visual, t4);
    let zh_text = buffer_all_text(&zh);
    assert!(
        zh_text.contains("收起详情")
            && zh_text.contains("读取")
            && zh_text.contains("› search · 4s")
            && zh_text.contains("第 2 步 · 2 次工具 · 1.5k token"),
        "{zh_text}"
    );
    world.store.config.tui_config.ui.language = UiLanguage::English;

    toggle_card(&mut world, id, row, t4);
    let (collapsed, _) = render_to_buffer(110, 32, &world.store, &mut visual, t4);
    let collapsed_text = buffer_all_text(&collapsed);
    assert!(collapsed_text.contains("worker"), "{collapsed_text}");
    assert!(
        !collapsed_text.contains('✓') && !collapsed_text.contains('›'),
        "{collapsed_text}"
    );

    toggle_card(&mut world, id, row, t4);
    world.send(
        &child,
        VelaEventKind::RunFinished(RunFinished {
            outcome: RunOutcome::Completed {
                total_steps: 2,
                total_usage: TokenUsage::default(),
                finish_reason: FinishReason::Stop,
                truncated: false,
            },
        }),
    );
    world.finish_delegate(&tc, true, None, "final worker answer");
    let (finished, _) = render_to_buffer(110, 32, &world.store, &mut visual, t4);
    let finished_text = buffer_all_text(&finished);
    assert!(finished_text.contains("Done"), "{finished_text}");
    assert!(
        finished_text.contains("final worker answer"),
        "{finished_text}"
    );
    assert!(finished_text.contains("✓ read"), "{finished_text}");
    Ok(())
}

#[test]
fn worker_failure_hides_raw_output_until_expanded_and_cancel_differs() -> Result<()> {
    let now = Instant::now();
    let mut world = WorkerWorld::new(now)?;
    let tc = world.start_delegate(WORKER_TOOL, "call-fail", "audit")?;
    let child = world.start_child("fail", &tc)?;
    world.send(
        &child,
        VelaEventKind::StepStarted(StepStarted {
            step_index: StepIndex::FIRST,
            max_steps: 4,
        }),
    );
    world.send(&child, worker_tool_started("s1", "shell")?);
    world.send(
        &child,
        VelaEventKind::RunFailed(RunFailed {
            outcome: RunOutcome::Failed {
                error: SystemError::model_provider("child failed"),
                total_steps: 1,
            },
        }),
    );
    let raw = format!(
        "[agent_id=abc123] token=secret provider timeout {}",
        "detail ".repeat(30)
    );
    world.finish_delegate(&tc, false, Some(ModelErrorCode::SubAgentFailed), &raw);
    let now_later = now + Duration::from_millis(500);
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let (failed, _) = render_to_buffer(44, 24, &world.store, &mut visual, now_later);
    let failed_text = buffer_all_text(&failed);
    assert!(
        failed_text.contains("worker failed")
            && failed_text.contains("sub_agent_failed")
            && failed_text.contains("shell"),
        "{failed_text}"
    );
    assert!(!failed_text.contains("provider timeout"), "{failed_text}");
    assert!(!failed_text.contains("secret"), "{failed_text}");
    assert!(failed_text.lines().all(|line| line.width() <= 44));

    let (id, row) = worker_details_hit(&mut world, &mut visual, now_later)?;
    toggle_card(&mut world, id, row, now_later);
    let (expanded, _) = render_to_buffer(44, 24, &world.store, &mut visual, now_later);
    let expanded_text = buffer_all_text(&expanded);
    assert!(
        expanded_text.contains("provider timeout"),
        "{expanded_text}"
    );
    assert!(expanded_text.lines().all(|line| line.width() <= 44));

    let mut cancel_world = WorkerWorld::new(now)?;
    let tc = cancel_world.start_delegate(WORKER_TOOL, "call-cancel", "audit")?;
    let child = cancel_world.start_child("cancel", &tc)?;
    cancel_world.send(&child, worker_tool_started("s1", "shell")?);
    cancel_world.send(
        &child,
        VelaEventKind::RunCancelled(RunCancelled {
            outcome: RunOutcome::Cancelled {
                reason: CancelReason::UserRequested,
                total_steps: 1,
            },
        }),
    );
    cancel_world.finish_delegate(
        &tc,
        false,
        Some(ModelErrorCode::ToolCancelled),
        "sub-agent cancelled (UserRequested)",
    );
    cancel_world.store.config.tui_config.ui.language = UiLanguage::Chinese;
    let mut cancel_visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let (cancelled, _) =
        render_to_buffer(44, 24, &cancel_world.store, &mut cancel_visual, now_later);
    let cancelled_text = buffer_all_text(&cancelled);
    assert!(
        cancelled_text.contains("已取消") && cancelled_text.contains('×'),
        "{cancelled_text}"
    );
    assert!(!cancelled_text.contains("sub-agent"), "{cancelled_text}");
    assert!(cancelled_text.lines().all(|line| line.width() <= 44));
    Ok(())
}

#[test]
fn parallel_workers_stay_compact_until_one_finishes() -> Result<()> {
    let now = Instant::now();
    let mut world = WorkerWorld::new(now)?;
    let tc_a = world.start_delegate("delegate_task", "call-a", "inspect alpha")?;
    let tc_b = world.start_delegate(WORKER_TOOL, "call-b", "inspect beta")?;
    let trace_a = world.start_child("a", &tc_a)?;
    let trace_b = world.start_child("b", &tc_b)?;
    for (trace, prefix) in [(&trace_a, "a"), (&trace_b, "b")] {
        world.send(
            trace,
            VelaEventKind::StepStarted(StepStarted {
                step_index: StepIndex::FIRST,
                max_steps: 4,
            }),
        );
        world.send(
            trace,
            worker_tool_started(&format!("{prefix}-read"), "files")?,
        );
        world.send(
            trace,
            worker_tool_finished(&format!("{prefix}-read"), "files", Some(read_report()))?,
        );
        world.send(
            trace,
            worker_tool_started(&format!("{prefix}-search"), "search")?,
        );
    }
    let t4 = now + Duration::from_millis(4_000);
    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let (both, _) = render_to_buffer(110, 32, &world.store, &mut visual, t4);
    let both_text = buffer_all_text(&both);
    assert!(both_text.contains("inspect alpha") && both_text.contains("inspect beta"));
    assert!(both_text.contains("Workers  0/2 finished"), "{both_text}");
    assert!(
        !both_text.contains('›') && !both_text.contains('✓'),
        "{both_text}"
    );

    // Parallel rows remain expandable with the summary line offsetting the header hit.
    let (id_a, row_a) = worker_details_hit(&mut world, &mut visual, t4)?;
    toggle_card(&mut world, id_a, row_a, t4);
    let (expanded_a, _) = render_to_buffer(110, 32, &world.store, &mut visual, t4);
    let expanded_text = buffer_all_text(&expanded_a);
    assert!(expanded_text.contains("Hide details"), "{expanded_text}");
    assert!(expanded_text.contains("✓ read") && expanded_text.contains("Workers  0/2 finished"));
    toggle_card(&mut world, id_a, row_a, t4);

    world.send(
        &trace_a,
        VelaEventKind::RunFailed(RunFailed {
            outcome: RunOutcome::Failed {
                error: SystemError::model_provider("child failed"),
                total_steps: 1,
            },
        }),
    );
    world.finish_delegate(
        &tc_a,
        false,
        Some(ModelErrorCode::SubAgentFailed),
        "alpha failed",
    );
    let (one, _) = render_to_buffer(110, 32, &world.store, &mut visual, t4);
    let one_text = buffer_all_text(&one);
    assert!(one_text.contains("Workers  1/2 finished"), "{one_text}");
    assert!(one_text.contains("✓ read"), "{one_text}");
    assert_eq!(one_text.matches('›').count(), 1, "{one_text}");
    assert!(one_text.contains("› search · 4s"), "{one_text}");
    assert!(one_text.contains("worker failed"), "{one_text}");
    assert!(!one_text.contains("alpha failed"), "{one_text}");

    world.send(
        &trace_b,
        VelaEventKind::RunFinished(RunFinished {
            outcome: RunOutcome::Completed {
                total_steps: 1,
                total_usage: TokenUsage::default(),
                finish_reason: FinishReason::Stop,
                truncated: false,
            },
        }),
    );
    world.finish_delegate(&tc_b, true, None, "beta done");
    let (done, _) = render_to_buffer(110, 32, &world.store, &mut visual, t4);
    let done_text = buffer_all_text(&done);
    assert!(!done_text.contains("Workers"), "{done_text}");
    assert!(!done_text.contains("beta done"));
    Ok(())
}

#[test]
fn expanded_worker_shows_full_multiline_task_and_collapsed_hides_it() -> Result<()> {
    let now = Instant::now();
    let mut world = WorkerWorld::new(now)?;
    let call_id = ToolCallId::new("call-task")?;
    let long_tail = "TAIL_MARKER_AFTER_MORE_THAN_120_CHARS";
    let first_line = format!("{} {long_tail}", "inspect auth flow ".repeat(8));
    let task = format!("{first_line}\nSECOND_SOURCE_LINE_VERBATIM");
    let trace = world.parent_trace.clone();
    world.send(
        &trace,
        VelaEventKind::ToolStarted(ToolStarted {
            tool_call_id: call_id.clone(),
            tool_name: WORKER_TOOL.into(),
            risk_level: ToolRiskLevel::ReadOnly,
            args_summary: "short summary".into(),
            command: None,
            task: Some(task.clone()),
        }),
    );
    let child = world.start_child("task", &call_id)?;
    world.finish_delegate(&call_id, true, None, "done");
    let _ = child;

    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let (collapsed, _) = render_to_buffer(110, 40, &world.store, &mut visual, now);
    let collapsed_text = buffer_all_text(&collapsed);
    assert!(!collapsed_text.contains(long_tail), "{collapsed_text}");
    assert!(
        !collapsed_text.contains("SECOND_SOURCE_LINE_VERBATIM"),
        "{collapsed_text}"
    );

    let (id, row) = worker_details_hit(&mut world, &mut visual, now)?;
    toggle_card(&mut world, id, row, now);
    let (expanded, _) = render_to_buffer(110, 40, &world.store, &mut visual, now);
    let expanded_text = buffer_all_text(&expanded);
    assert!(expanded_text.contains("Task"), "{expanded_text}");
    assert!(expanded_text.contains(long_tail), "{expanded_text}");
    assert!(
        expanded_text.contains("SECOND_SOURCE_LINE_VERBATIM"),
        "{expanded_text}"
    );
    assert!(expanded_text.lines().all(|line| line.width() <= 110));
    Ok(())
}

#[test]
fn history_worker_card_shows_full_task_when_expanded_and_hides_it_collapsed() -> Result<()> {
    let now = Instant::now();
    let mut world = WorkerWorld::new(now)?;
    let long_tail = "HISTORY_TASK_TAIL_AFTER_MORE_THAN_120_CHARS";
    let first_line = format!(
        "HISTORY_FIRST_LINE_START {} {long_tail}",
        "inspect auth flow ".repeat(8)
    );
    let call = ToolCall {
        id: ToolCallId::new("history-worker-call")?,
        name: WORKER_TOOL.to_owned(),
        arguments: ToolArguments::Valid(
            format!(r#"{{"task":"{first_line}\nSECOND_SOURCE_LINE_VERBATIM"}}"#).parse()?,
        ),
    };
    let assistant_message = ConversationMessage::assistant(Vec::new(), vec![call.clone()]);
    let result = ToolResult::success(call.id.clone(), &call.name, "history worker output", None);
    let meta = world.store.sessions.session_states[&world.sid].meta.clone();
    let _ = world.handler.handle_at(
        &mut world.store,
        StateEvent::CoreResponse {
            request_id: "load-worker-history".into(),
            pending: None,
            outcome: Box::new(Ok(VelaReply::SessionLoaded(Box::new(
                VelaSessionSnapshot {
                    session: SessionLoadResult {
                        prompt: None,
                        meta,
                        entries: vec![HistoryEntry {
                            seq: 1,
                            item: HistoryItem::Step(StepRecord {
                                run_id: world.parent_run.clone(),
                                step_index: StepIndex::FIRST,
                                assistant_message,
                                tool_results: vec![result],
                                usage: TokenUsage::default(),
                                status: StepStatus::Complete,
                            }),
                        }],
                        latest_seq: 1,
                        latest_run: None,
                    },
                    active_runs: Vec::new(),
                    pending_approvals: Vec::new(),
                },
            )))),
        },
        now,
    );

    let mut visual = VisualRuntime::with_seed_and_origin(1, now, ColorDepth::TrueColor);
    let (collapsed, _) = render_to_buffer(110, 40, &world.store, &mut visual, now);
    let collapsed_text = buffer_all_text(&collapsed);
    assert!(!collapsed_text.contains(long_tail), "{collapsed_text}");
    assert!(
        !collapsed_text.contains("SECOND_SOURCE_LINE_VERBATIM"),
        "{collapsed_text}"
    );

    let id = world
        .store
        .sessions
        .active_session_state()
        .and_then(|ws| ws.timeline.last())
        .map(TimelineItem::id)
        .ok_or("history worker timeline item")?;
    let _ = world.handler.handle_at(
        &mut world.store,
        StateEvent::Input(InputEvent::Timeline(TimelineEvent::ToggleCard(id))),
        now,
    );
    let (expanded, _) = render_to_buffer(110, 40, &world.store, &mut visual, now);
    let expanded_text = buffer_all_text(&expanded);
    assert!(expanded_text.contains("Task"), "{expanded_text}");
    assert!(expanded_text.contains(long_tail), "{expanded_text}");
    assert!(
        expanded_text.contains("SECOND_SOURCE_LINE_VERBATIM"),
        "{expanded_text}"
    );
    assert!(expanded_text.lines().all(|line| line.width() <= 110));
    Ok(())
}
