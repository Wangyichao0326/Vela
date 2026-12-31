//! Worker child-progress reducer tests (tools, usage, terminal reconciliation, bounds).

use super::*;
use vela_protocol::contracts::model::ModelRequestFinished;
use vela_protocol::contracts::orchestrator::{RunCancelled, RunFailed, RunStarted};
use vela_protocol::contracts::tool::{ToolFinished, ToolStarted, WORKER_TOOL};
use vela_protocol::{FilesystemReport, FilesystemResult, FilesystemStats, FilesystemStatus};
use vela_protocol::{ModelErrorCode, ProfileId};
use vela_tui::contracts::TimelineEvent;
use vela_tui::state::{
    CHILD_ACTIVITY_LIMIT, ChildActivityDetail, ChildFileOperation, ChildOutcome, ChildPhase,
    ChildProgress,
};

struct StateWorld {
    store: AppStore,
    handler: StateHandler,
    sid: SessionId,
    parent_run: RunId,
    parent_trace: TraceContext,
    now: Instant,
}

impl StateWorld {
    fn new(now: Instant) -> Result<Self, Box<dyn std::error::Error>> {
        let handler = StateHandler::new();
        let meta = make_meta("sess-worker", "Workers", PathBuf::from(".")).ok_or("metadata")?;
        let sid = meta.session_id.clone();
        let parent_run = RunId::new("run-worker-parent")?;
        let parent_trace = TraceContext::new()
            .with_session_id(sid.clone())
            .with_root_session_id(sid.clone())
            .with_run_id(parent_run.clone());
        let mut store = AppStore::with_working_directory(TuiConfig::default(), PathBuf::from("."));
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
        world.send_ms(
            &parent,
            VelaEventKind::RunStarted(RunStarted {
                session_id: world.sid.clone(),
                root_session_id: world.sid.clone(),
                run_id: world.parent_run.clone(),
                parent_run_id: None,
                parent_tool_call_id: None,
                profile_id: ProfileId::default(),
            }),
            0,
        );
        world.send_ms(
            &parent,
            VelaEventKind::StepStarted(StepStarted {
                step_index: StepIndex::FIRST,
                max_steps: 8,
            }),
            0,
        );
        Ok(world)
    }

    fn at(&self, ms: u64) -> Instant {
        self.now + Duration::from_millis(ms)
    }

    fn send_ms(&mut self, trace: &TraceContext, kind: VelaEventKind, ms: u64) {
        let now = self.at(ms);
        let _ = emit_core(&self.handler, &mut self.store, trace.clone(), kind, now);
    }

    fn delegate(
        &mut self,
        tool_name: &str,
        call_id: &str,
        ms: u64,
    ) -> Result<ToolCallId, Box<dyn std::error::Error>> {
        let id = ToolCallId::new(call_id)?;
        let trace = self.parent_trace.clone();
        self.send_ms(
            &trace,
            VelaEventKind::ToolStarted(ToolStarted {
                tool_call_id: id.clone(),
                tool_name: tool_name.into(),
                risk_level: ToolRiskLevel::ReadOnly,
                args_summary: "inspect worker".into(),
                command: None,
                task: None,
            }),
            ms,
        );
        Ok(id)
    }

    fn child(
        &mut self,
        tag: &str,
        call_id: &ToolCallId,
        ms: u64,
    ) -> Result<TraceContext, Box<dyn std::error::Error>> {
        let session = SessionId::new(format!("sess-child-{tag}"))?;
        let run = RunId::new(format!("run-child-{tag}"))?;
        let trace = TraceContext::new()
            .with_session_id(session.clone())
            .with_root_session_id(self.sid.clone())
            .with_run_id(run.clone())
            .with_parent_run_id(self.parent_run.clone());
        self.send_ms(
            &trace,
            VelaEventKind::RunStarted(RunStarted {
                session_id: session,
                root_session_id: self.sid.clone(),
                run_id: run,
                parent_run_id: Some(self.parent_run.clone()),
                parent_tool_call_id: Some(call_id.clone()),
                profile_id: ProfileId::default(),
            }),
            ms,
        );
        Ok(trace)
    }

    fn child_progress(&self, id: &ToolCallId) -> Option<ChildProgress> {
        self.store.sessions.session_states[&self.sid]
            .timeline
            .iter()
            .find_map(|item| match item {
                TimelineItem::ToolCallCard {
                    tool_call_id,
                    status,
                    ..
                } if tool_call_id == id => status.child().cloned(),
                _ => None,
            })
    }

    fn toggle(&mut self, id: vela_tui::contracts::TimelineItemId, ms: u64) {
        let now = self.at(ms);
        let _ = self.handler.handle_at(
            &mut self.store,
            StateEvent::Input(InputEvent::Timeline(TimelineEvent::ToggleCard(id))),
            now,
        );
    }

    fn finish_delegate(
        &mut self,
        id: &ToolCallId,
        settlement: (bool, Option<ModelErrorCode>),
        output: &str,
        ms: u64,
    ) {
        let (success, code) = settlement;
        let trace = self.parent_trace.clone();
        self.send_ms(
            &trace,
            VelaEventKind::ToolFinished(ToolFinished {
                tool_call_id: id.clone(),
                tool_name: WORKER_TOOL.into(),
                success,
                report: None,
                output_summary: output.into(),
                error_code: code,
                advisory: None,
            }),
            ms,
        );
    }
}

fn tool_started(id: &str, name: &str) -> Result<VelaEventKind, Box<dyn std::error::Error>> {
    Ok(VelaEventKind::ToolStarted(ToolStarted {
        tool_call_id: ToolCallId::new(id)?,
        tool_name: name.into(),
        risk_level: ToolRiskLevel::ReadOnly,
        args_summary: "PRIVATE args".into(),
        command: None,
        task: None,
    }))
}

fn tool_finished(
    id: &str,
    name: &str,
    report: Option<FilesystemReport>,
) -> Result<VelaEventKind, Box<dyn std::error::Error>> {
    Ok(VelaEventKind::ToolFinished(ToolFinished {
        tool_call_id: ToolCallId::new(id)?,
        tool_name: name.into(),
        success: true,
        report: report.map(Arc::new),
        output_summary: "PRIVATE output".into(),
        error_code: None,
        advisory: None,
    }))
}

fn read_report() -> FilesystemReport {
    FilesystemReport::Operations {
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

fn step_started(step: StepIndex) -> VelaEventKind {
    VelaEventKind::StepStarted(StepStarted {
        step_index: step,
        max_steps: 5,
    })
}

fn step_finished(step: StepIndex, input: u64, output: u64) -> VelaEventKind {
    VelaEventKind::StepFinished(StepFinished {
        step_index: step,
        has_tool_calls: true,
        usage: TokenUsage {
            input_tokens: input,
            output_tokens: output,
            ..TokenUsage::default()
        },
        status: StepStatus::Complete,
    })
}

#[test]
fn worker_progress_tracks_parallel_tools_usage_and_reports()
-> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    let mut world = StateWorld::new(now)?;
    let tc = world.delegate(WORKER_TOOL, "call-a", 0)?;
    let child = world.child("a", &tc, 1)?;
    let started = world.child_progress(&tc).ok_or("child progress")?;
    assert_eq!(started.started_at, Some(world.at(1)));
    assert!(started.usage.is_none());

    world.send_ms(&child, step_started(StepIndex::FIRST), 2);
    let step1 = world.child_progress(&tc).ok_or("step 1")?;
    assert_eq!(step1.phase, ChildPhase::Thinking);
    assert_eq!(step1.phase_started_at, Some(world.at(2)));
    assert!(step1.activities.is_empty());

    world.send_ms(
        &child,
        VelaEventKind::ModelTextDelta(ModelTextDelta {
            delta: "PRIVATE child text".into(),
            attempt: 1,
        }),
        3,
    );
    assert_eq!(
        world.child_progress(&tc).map(|p| p.phase),
        Some(ChildPhase::Writing)
    );
    assert!(
        world
            .child_progress(&tc)
            .is_some_and(|p| p.activities.is_empty())
    );

    world.send_ms(&child, tool_started("f1", "files")?, 4);
    world.send_ms(&child, tool_started("s1", "search")?, 5);
    let parallel = world.child_progress(&tc).ok_or("parallel")?;
    assert_eq!(parallel.active_tools.len(), 2);
    assert_eq!(parallel.tool_count, 2);
    assert_eq!(parallel.phase, ChildPhase::Tool("search".into()));
    assert_eq!(parallel.phase_started_at, Some(world.at(5)));

    world.send_ms(
        &child,
        tool_finished("f1", "files", Some(read_report()))?,
        6,
    );
    let after_f1 = world.child_progress(&tc).ok_or("after f1")?;
    assert_eq!(after_f1.active_tools.len(), 1);
    assert_eq!(after_f1.phase, ChildPhase::Tool("search".into()));
    assert_eq!(after_f1.phase_started_at, Some(world.at(5)));
    let read = after_f1.activities.back().ok_or("read")?;
    assert_eq!(
        read.detail,
        Some(ChildActivityDetail::Files(vec![ChildFileOperation::Read {
            count: 1
        }]))
    );

    world.send_ms(&child, tool_started("f2", "files")?, 7);
    world.send_ms(
        &child,
        tool_finished("f2", "files", Some(read_report()))?,
        8,
    );
    let merged = world.child_progress(&tc).ok_or("merged")?;
    assert_eq!(merged.phase, ChildPhase::Tool("search".into()));
    assert_eq!(merged.phase_started_at, Some(world.at(5)));
    let merged_read = merged.activities.back().ok_or("merged read")?;
    assert_eq!(merged_read.count, 2);

    world.send_ms(&child, tool_finished("s1", "search", None)?, 9);
    let idle_again = world.child_progress(&tc).ok_or("idle")?;
    assert_eq!(idle_again.active_tools, Vec::new());
    assert_eq!(idle_again.phase, ChildPhase::Running);
    assert_eq!(idle_again.phase_started_at, Some(world.at(9)));

    let parent_usage = world.store.sessions.session_states[&world.sid].usage;
    world.send_ms(&child, step_finished(StepIndex::FIRST, 7, 3), 10);
    let settled = world.child_progress(&tc).ok_or("settled")?;
    let usage = settled.usage.ok_or("child usage")?;
    assert_eq!(
        (
            settled.settled_steps,
            usage.input_tokens,
            usage.output_tokens
        ),
        (1, 7, 3)
    );
    assert_eq!(
        world.store.sessions.session_states[&world.sid].usage,
        parent_usage
    );

    world.send_ms(
        &child,
        VelaEventKind::ModelRequestFinished(ModelRequestFinished {
            model_id: "child-model".into(),
            provider: "provider".into(),
            usage: Some(TokenUsage {
                input_tokens: 999,
                output_tokens: 999,
                ..TokenUsage::default()
            }),
            timing: None,
            cost_micros: Some(5),
            success: true,
        }),
        11,
    );
    let after_request = world.child_progress(&tc).ok_or("after request")?;
    let usage = after_request.usage.ok_or("retained usage")?;
    assert_eq!((usage.input_tokens, usage.output_tokens), (7, 3));
    assert_eq!(
        world.store.sessions.session_states[&world.sid].usage,
        parent_usage
    );

    world.send_ms(&child, step_started(StepIndex::new(2)?), 12);
    world.send_ms(&child, step_finished(StepIndex::new(2)?, 5, 2), 13);
    let two_steps = world.child_progress(&tc).ok_or("two steps")?;
    let usage = two_steps.usage.ok_or("two step usage")?;
    assert_eq!((usage.input_tokens, usage.output_tokens), (12, 5));
    assert_eq!(two_steps.settled_steps, 2);

    for index in 0..CHILD_ACTIVITY_LIMIT + 3 {
        let name = format!("extra_{index}");
        world.send_ms(&child, tool_started(&name, &name)?, 20);
        world.send_ms(&child, tool_finished(&name, &name, None)?, 20);
    }
    let bounded = world.child_progress(&tc).ok_or("bounded")?;
    assert_eq!(bounded.activities.len(), CHILD_ACTIVITY_LIMIT);

    world.send_ms(
        &child,
        VelaEventKind::RunFailed(RunFailed {
            outcome: RunOutcome::Failed {
                error: SystemError::model_provider("child failed"),
                total_steps: 2,
            },
        }),
        30,
    );
    let failed = world.child_progress(&tc).ok_or("failed")?;
    assert_eq!(failed.outcome, ChildOutcome::Failed);
    assert_eq!(failed.finished_at, Some(world.at(30)));
    assert_eq!(failed.activities.len(), CHILD_ACTIVITY_LIMIT);

    world.finish_delegate(&tc, (false, None), "worker failed output", 32);
    let (id, collapsed) = world.store.sessions.session_states[&world.sid]
        .timeline
        .iter()
        .find_map(|item| match item {
            TimelineItem::ToolCallCard {
                tool_call_id,
                id,
                collapsed,
                ..
            } if tool_call_id == &tc => Some((*id, *collapsed)),
            _ => None,
        })
        .ok_or("delegate card")?;
    assert!(collapsed);
    assert_eq!(
        world.child_progress(&tc).map(|p| p.outcome),
        Some(ChildOutcome::Failed)
    );
    world.toggle(id, 33);
    let expanded = world.child_progress(&tc).ok_or("expanded")?;
    assert!(!expanded.auto_preview_suppressed);
    world.toggle(id, 34);
    assert!(
        world
            .child_progress(&tc)
            .ok_or("collapsed")?
            .auto_preview_suppressed
    );
    Ok(())
}

#[test]
fn parallel_workers_keep_isolated_progress_and_successful_expand()
-> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    let mut world = StateWorld::new(now)?;
    let tc_a = world.delegate("delegate_task", "delegate-a", 0)?;
    let tc_b = world.delegate(WORKER_TOOL, "delegate-b", 0)?;
    let trace_a = world.child("a", &tc_a, 0)?;
    let trace_b = world.child("b", &tc_b, 0)?;
    world.send_ms(&trace_a, tool_started("a-tool", "search")?, 1);
    world.send_ms(&trace_b, tool_started("b-tool", "shell")?, 1);
    let a = world.child_progress(&tc_a).ok_or("a")?;
    let b = world.child_progress(&tc_b).ok_or("b")?;
    assert_eq!(a.phase, ChildPhase::Tool("search".into()));
    assert_eq!(b.phase, ChildPhase::Tool("shell".into()));

    world.send_ms(&trace_a, step_finished(StepIndex::FIRST, 9, 4), 2);
    world.send_ms(
        &trace_a,
        VelaEventKind::RunFinished(RunFinished {
            outcome: RunOutcome::Completed {
                total_steps: 1,
                total_usage: TokenUsage::default(),
                finish_reason: FinishReason::Stop,
                truncated: false,
            },
        }),
        3,
    );
    let id_a = world.store.sessions.session_states[&world.sid]
        .timeline
        .iter()
        .find_map(|item| match item {
            TimelineItem::ToolCallCard {
                tool_call_id, id, ..
            } if tool_call_id == &tc_a => Some(*id),
            _ => None,
        })
        .ok_or("card a")?;
    world.toggle(id_a, 3);
    world.finish_delegate(&tc_a, (true, None), "worker a done", 4);
    let a_done = world.child_progress(&tc_a).ok_or("a done")?;
    assert_eq!(a_done.outcome, ChildOutcome::Completed);
    assert_eq!(
        a_done.usage.map(|u| (u.input_tokens, u.output_tokens)),
        Some((9, 4))
    );
    let collapsed = world.store.sessions.session_states[&world.sid]
        .timeline
        .iter()
        .find_map(|item| match item {
            TimelineItem::ToolCallCard {
                tool_call_id,
                collapsed,
                ..
            } if tool_call_id == &tc_a => Some(*collapsed),
            _ => None,
        })
        .ok_or("card a collapsed")?;
    assert!(!collapsed);
    assert_eq!(world.child_progress(&tc_b), Some(b));

    world.send_ms(
        &trace_b,
        VelaEventKind::RunCancelled(RunCancelled {
            outcome: RunOutcome::Cancelled {
                reason: CancelReason::UserRequested,
                total_steps: 1,
            },
        }),
        5,
    );
    let b_done = world.child_progress(&tc_b).ok_or("b done")?;
    assert_eq!(b_done.outcome, ChildOutcome::Cancelled);
    assert_eq!(b_done.active_tools, Vec::new());
    Ok(())
}

#[test]
fn worker_terminal_reconciliation_and_same_step_tool_tracking()
-> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    let mut world = StateWorld::new(now)?;
    let tc = world.delegate(WORKER_TOOL, "call-a", 0)?;
    let child = world.child("a", &tc, 1)?;
    world.send_ms(&child, step_started(StepIndex::FIRST), 2);
    world.send_ms(&child, tool_started("a", "files")?, 3);
    world.send_ms(&child, tool_started("b", "files")?, 4);
    let both = world.child_progress(&tc).ok_or("both")?;
    assert_eq!(both.phase_started_at, Some(world.at(4)));
    world.send_ms(&child, tool_finished("b", "files", Some(read_report()))?, 5);
    let remaining = world.child_progress(&tc).ok_or("remaining")?;
    assert_eq!(remaining.active_tools.len(), 1);
    assert_eq!(remaining.phase, ChildPhase::Tool("files".into()));
    assert_eq!(remaining.phase_started_at, Some(world.at(3)));
    world.send_ms(&child, tool_finished("a", "files", Some(read_report()))?, 6);
    let finished = world.child_progress(&tc).ok_or("finished tools")?;
    assert_eq!(
        (
            finished.tool_count,
            finished.phase.clone(),
            finished.phase_started_at
        ),
        (2, ChildPhase::Running, Some(world.at(6)))
    );
    let read = finished.activities.back().ok_or("read")?;
    assert_eq!(read.count, 2);
    let before_dup = finished.clone();
    world.send_ms(&child, tool_finished("a", "files", None)?, 7);
    assert_eq!(world.child_progress(&tc), Some(before_dup));

    world.send_ms(&child, step_finished(StepIndex::FIRST, 1, 1), 8);
    world.send_ms(&child, step_started(StepIndex::new(2)?), 9);
    world.send_ms(&child, tool_started("a", "search")?, 10);
    let reused = world.child_progress(&tc).ok_or("reused id")?;
    assert_eq!(reused.tool_count, 3);
    assert_eq!(reused.active_tools.len(), 1);
    world.send_ms(&child, tool_finished("a", "search", None)?, 11);
    let last = world
        .child_progress(&tc)
        .and_then(|p| p.activities.back().cloned())
        .ok_or("search activity")?;
    assert_eq!(last.phase, ChildPhase::Tool("search".into()));

    world.send_ms(
        &child,
        VelaEventKind::RunFinished(RunFinished {
            outcome: RunOutcome::Completed {
                total_steps: 2,
                total_usage: TokenUsage::default(),
                finish_reason: FinishReason::Stop,
                truncated: false,
            },
        }),
        12,
    );
    let completed = world.child_progress(&tc).ok_or("completed")?;
    assert_eq!(completed.outcome, ChildOutcome::Completed);
    world.finish_delegate(
        &tc,
        (false, Some(ModelErrorCode::SubAgentFailed)),
        "failed after completion",
        13,
    );
    let escalated = world.child_progress(&tc).ok_or("escalated")?;
    assert_eq!(escalated.outcome, ChildOutcome::Failed);
    assert_eq!(escalated.finished_at, Some(world.at(12)));

    for (success, code, expected) in [
        (
            false,
            Some(ModelErrorCode::SubAgentFailed),
            ChildOutcome::Failed,
        ),
        (
            false,
            Some(ModelErrorCode::ToolCancelled),
            ChildOutcome::Cancelled,
        ),
    ] {
        let mut world = StateWorld::new(now)?;
        let tc = world.delegate(WORKER_TOOL, "call-b", 0)?;
        let child = world.child("b", &tc, 1)?;
        world.send_ms(&child, step_started(StepIndex::FIRST), 2);
        world.send_ms(
            &child,
            VelaEventKind::RunFinished(RunFinished {
                outcome: RunOutcome::Completed {
                    total_steps: 1,
                    total_usage: TokenUsage::default(),
                    finish_reason: FinishReason::Stop,
                    truncated: false,
                },
            }),
            3,
        );
        world.finish_delegate(&tc, (success, code), "parent terminal", 4);
        let state = world.child_progress(&tc).ok_or("terminal state")?;
        assert_eq!(state.outcome, expected);
        assert_eq!(state.finished_at, Some(world.at(3)));
    }

    let mut world = StateWorld::new(now)?;
    let tc = world.delegate(WORKER_TOOL, "call-c", 0)?;
    let child = world.child("c", &tc, 1)?;
    world.send_ms(&child, tool_started("s", "shell")?, 2);
    world.send_ms(
        &child,
        VelaEventKind::RunFailed(RunFailed {
            outcome: RunOutcome::Failed {
                error: SystemError::model_provider("child failed"),
                total_steps: 1,
            },
        }),
        3,
    );
    world.finish_delegate(&tc, (true, None), "late parent success", 4);
    let state = world.child_progress(&tc).ok_or("failed child")?;
    assert_eq!(state.outcome, ChildOutcome::Failed);
    assert_eq!(state.finished_at, Some(world.at(3)));
    Ok(())
}
