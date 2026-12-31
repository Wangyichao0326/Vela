//! `VelaReply` handling, `VelaSessionSnapshot` timeline rebuild, and `VelaCallError` rollback.

use std::sync::Arc;
use std::time::{Duration, Instant};

use vela_core::{VelaCallError, VelaCallErrorCode, VelaReply, VelaSessionSnapshot};
use vela_protocol::contracts::session::{HistoryEntry, HistoryItem};
use vela_protocol::contracts::tool::{
    ToolFinished, delegation_task, shell_command, summarize_tool_arguments,
};
use vela_protocol::{ContentPart, ToolArguments};

use crate::contracts::TimelineItemId;
use crate::i18n::UiText;
use crate::state::core_client::PendingCoreRequest;
use crate::state::effect::{StateEffect, TimerKind};
use crate::state::local_exec::plain_shell_output;
use crate::state::store::sessions::shows_tool_call;
use crate::state::store::{
    ActiveStreamBuffer, AgentPhase, AppStore, DividerNotice, NoticeLevel, QueuedTurn, SceneState,
    SessionActivity, SessionState, SessionSyncStatus, TimelineItem, ToastLevel, ToolCardStatus,
};

use super::super::{dispatch_turn_on_session, push_toast};

pub(in crate::state::handler) fn handle_core_response(
    store: &mut AppStore,
    pending: Option<PendingCoreRequest>,
    outcome: Result<VelaReply, VelaCallError>,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    if matches!(pending, Some(PendingCoreRequest::SetPolicyMode)) {
        store.config.finish_policy_save();
    }
    match outcome {
        Ok(reply) => apply_core_reply(store, pending, reply, now, effects),
        Err(err) => rollback_core_error(store, pending, &err, now, effects),
    }
}

fn apply_core_reply(
    store: &mut AppStore,
    pending: Option<PendingCoreRequest>,
    reply: VelaReply,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    match reply {
        VelaReply::SessionCreated(meta) => {
            let sess_id = meta.session_id.clone();
            let mut ws = SessionState::from_meta(meta);
            ws.sync_status = SessionSyncStatus::Synced;
            ws.unsaved = true;
            store.sessions.session_states.insert(sess_id.clone(), ws);
            store.sessions.active_session_id = Some(sess_id.clone());
            store.ui_view.sidebar.awaiting_selection = false;
            store.sessions.draft = None;

            let initial_turn = match pending {
                Some(PendingCoreRequest::CreateSession { purpose }) => purpose.initial_turn,
                _ => None,
            };
            if matches!(store.ui_view.scene, SceneState::Welcome)
                && !matches!(initial_turn, Some(QueuedTurn::InlineShell { .. }))
            {
                store.ui_view.scene = SceneState::Transitioning { started_at: now };
                effects.push(StateEffect::ScheduleTimer {
                    kind: TimerKind::WelcomeTransitionFinish,
                    at: now + Duration::from_millis(300),
                });
            }
            if let Some(turn) = initial_turn {
                dispatch_turn_on_session(store, &sess_id, turn, now, effects);
            }
        }
        VelaReply::SessionLoaded(snap) => {
            if snap.session.meta.busy_elsewhere
                && store.sessions.active_session_id.as_ref() == Some(&snap.session.meta.session_id)
                && !store
                    .sessions
                    .active_session_state()
                    .is_some_and(|ws| ws.meta.busy_elsewhere && !ws.timeline.is_empty())
            {
                push_toast(
                    store,
                    ToastLevel::Info,
                    UiText::key("session-peer-active"),
                    now,
                    effects,
                );
            }
            apply_loaded_snapshot(store, *snap);
        }
        VelaReply::RunStarted(reply) => {
            if let Some(ws) = store.sessions.session_states.get_mut(&reply.session_id) {
                ws.bind_run_metrics(&reply.run_id, now);
                if ws.activity.is_idle() {
                    ws.activity = SessionActivity::AgentRunning {
                        run_id: reply.run_id.clone(),
                        step_index: None,
                        max_steps: None,
                        phase: AgentPhase::Thinking,
                    };
                }
                if ws.stream.is_none() {
                    ws.stream = Some(ActiveStreamBuffer::new(reply.run_id.clone()));
                }
                if let Some(TimelineItem::UserMessage { run_id, .. }) = ws.timeline_mut().last_mut()
                    && run_id.is_none()
                {
                    *run_id = Some(reply.run_id);
                }
            }
        }
        VelaReply::PolicyModeSet(Some(setting)) => {
            store.config.apply_policy_mode(setting);
            // A policy reply contains no models. Only a full read can advance their revision.
            if store
                .config
                .core_config_revision
                .is_none_or(|rev| rev < setting.revision)
            {
                effects.push(StateEffect::RefreshModels);
            }
        }
        VelaReply::RunCancelled(_)
        | VelaReply::ApprovalSubmitted(_)
        | VelaReply::PolicyModeSet(None) => {}
    }
}

fn apply_loaded_snapshot(store: &mut AppStore, snap: VelaSessionSnapshot) {
    let sess_id = snap.session.meta.session_id.clone();
    let Some(ws) = store.sessions.session_states.get_mut(&sess_id) else {
        // The workspace may have moved to trash while its preview was loading.
        return;
    };
    // A poll can finish after a local submission. Never replace live output.
    let refreshing = ws.sync_status == SessionSyncStatus::Refreshing;
    if refreshing && (ws.activity.is_busy() || ws.active_run_metrics.is_some()) {
        ws.sync_status = SessionSyncStatus::Synced;
        return;
    }
    let same_run = refreshing
        && !ws.meta.busy_elsewhere
        && !snap.session.meta.busy_elsewhere
        && snap.session.latest_run.as_ref().is_some_and(|run| {
            ws.timeline.iter().rev().find_map(|item| match item {
                TimelineItem::UserMessage { run_id, .. } => run_id.as_ref(),
                _ => None,
            }) == Some(&run.run_id)
        });
    ws.meta = snap.session.meta;
    ws.unsaved = snap.session.latest_seq == 0;
    ws.sync_status = SessionSyncStatus::Synced;
    // Keep the sidebar row in sync with the persisted metadata (e.g. a core-derived title).
    if let Some(meta) = store
        .sessions
        .summaries
        .iter_mut()
        .find(|meta| meta.session_id == sess_id)
    {
        meta.clone_from(&ws.meta);
    }
    if same_run && snap.active_runs.is_empty() {
        return;
    }
    ws.timeline = Arc::new(rebuild_timeline(&snap.session.entries));
    ws.stream = None;
    ws.active_run_metrics = None;
    ws.queued_approvals.clear();

    let Some(active) = snap
        .active_runs
        .iter()
        .find(|run| run.session_id == sess_id)
    else {
        ws.activity = SessionActivity::Idle;
        return;
    };
    ws.stream = Some(ActiveStreamBuffer::new(active.run_id.clone()));
    let mut approvals = snap.pending_approvals.into_iter().filter(|approval| {
        approval.run_id == active.run_id
            || snap.active_runs.iter().any(|run| {
                run.run_id == approval.run_id && run.parent_run_id.as_ref() == Some(&active.run_id)
            })
    });
    if let Some(approval) = approvals.next() {
        ws.activity = SessionActivity::WaitingApproval {
            run_id: active.run_id.clone(),
            step_index: Some(active.step_index),
            approval,
        };
        ws.queued_approvals.extend(approvals);
        if store.sessions.active_session_id.as_ref() == Some(&sess_id) {
            store.composer.stash_for_approval();
        }
    } else {
        ws.activity = SessionActivity::AgentRunning {
            run_id: active.run_id.clone(),
            step_index: Some(active.step_index),
            max_steps: None,
            phase: AgentPhase::Streaming,
        };
    }
    if store.sessions.active_session_id.as_ref() == Some(&sess_id) {
        super::super::sync_active_approval_prompt(store);
    }
}

fn rebuild_timeline(entries: &[HistoryEntry]) -> Vec<TimelineItem> {
    let mut items = Vec::new();
    for entry in entries {
        match &entry.item {
            HistoryItem::UserMessage {
                run_id, message, ..
            } => {
                items.push(TimelineItem::UserMessage {
                    id: TimelineItemId::next(),
                    text: message.display_text(),
                    run_id: Some(run_id.clone()),
                });
            }
            HistoryItem::Step(step) => append_step_items(&mut items, step),
            HistoryItem::Compaction { summary, .. } => {
                items.push(TimelineItem::SystemNotice {
                    id: TimelineItemId::next(),
                    level: NoticeLevel::Info,
                    text: UiText::with_args("context-summary", [("summary", summary)]),
                });
            }
            HistoryItem::ObservationMask { .. } => {}
        }
    }
    items
}

fn append_step_items(items: &mut Vec<TimelineItem>, step: &vela_protocol::StepRecord) {
    let mut thinking = String::new();
    let mut text = String::new();
    for part in &step.assistant_message.parts {
        match part {
            ContentPart::Thinking { text: t, .. } => thinking.push_str(t),
            ContentPart::Text(t) => text.push_str(t),
            ContentPart::Image(_) => {}
        }
    }
    if !thinking.is_empty() {
        items.push(TimelineItem::ThinkingBlock {
            id: TimelineItemId::next(),
            run_id: step.run_id.clone(),
            step_index: step.step_index,
            text: thinking,
            duration_ms: None,

            collapsed: true,
        });
    }
    if !step.assistant_message.web_searches.is_empty() {
        items.push(TimelineItem::web_search(
            &step.run_id,
            step.assistant_message.web_searches.clone(),
        ));
    }
    if !text.is_empty() || !step.assistant_message.citations.is_empty() {
        items.push(TimelineItem::AssistantTurn {
            citations: step.assistant_message.citations.clone(),
            id: TimelineItemId::next(),
            run_id: step.run_id.clone(),
            step_index: step.step_index,
            text,
            truncated: false,
        });
    }
    append_tool_cards(items, step);
}

fn append_tool_cards(items: &mut Vec<TimelineItem>, step: &vela_protocol::StepRecord) {
    for (call, result) in step
        .assistant_message
        .tool_calls
        .iter()
        .zip(&step.tool_results)
        .filter(|(call, _)| shows_tool_call(&call.name))
    {
        if matches!(call.name.as_str(), "files" | "edit") {
            items.push(super::events::workspace_card(
                &step.run_id,
                step.step_index,
                ToolFinished::from_call(call, &result.outcome),
            ));
            continue;
        }
        let (success, output_summary, error_code) = match &result.outcome {
            vela_protocol::ToolOutcome::Success { content, .. } => (true, content.clone(), None),
            vela_protocol::ToolOutcome::Error { code, message, .. } => {
                (false, message.clone(), Some(*code))
            }
        };
        let advisory = result.outcome.advisory();
        let output_summary = if call.name == "shell" {
            plain_shell_output(output_summary)
        } else {
            output_summary
        };
        let (args_summary, command, task) = match &call.arguments {
            ToolArguments::Valid(args) => (
                summarize_tool_arguments(&call.name, args),
                shell_command(&call.name, args).map(Into::into),
                delegation_task(&call.name, args).map(Into::into),
            ),
            ToolArguments::Malformed { .. } => (String::new(), None, None),
        };
        items.push(TimelineItem::ToolCallCard {
            id: TimelineItemId::next(),
            run_id: step.run_id.clone(),
            step_index: step.step_index,
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            risk_level: if call.name == "shell" {
                vela_protocol::ToolRiskLevel::Destructive
            } else {
                vela_protocol::ToolRiskLevel::Mutating
            },
            args_summary,
            command,
            task,
            detail_output: Some(output_summary.clone()),
            status: if error_code == Some(vela_protocol::ModelErrorCode::ToolPending) {
                ToolCardStatus::Running {
                    started_at: None,
                    child: None,
                }
            } else {
                ToolCardStatus::Finished {
                    success,
                    duration: None,
                    report: None,
                    output_summary,
                    error_code,
                    advisory,
                    child: None,
                }
            },
            collapsed: true,
        });
    }
}

fn rollback_core_error(
    store: &mut AppStore,
    pending: Option<PendingCoreRequest>,
    err: &VelaCallError,
    now: Instant,
    effects: &mut Vec<StateEffect>,
) {
    match pending {
        Some(PendingCoreRequest::StartRun {
            session_id,
            prompt_text,
        }) => {
            // A peer can win the claim between our last catalog read and Enter.
            if err.code == VelaCallErrorCode::SessionBusy
                && store.sessions.active_session_id.as_ref() == Some(&session_id)
                && store.composer.buffer.is_empty()
            {
                store.composer.buffer.set_text(prompt_text, true);
            }
            if let Some(ws) = store.sessions.session_states.get_mut(&session_id) {
                if matches!(
                    ws.timeline.last(),
                    Some(TimelineItem::UserMessage { run_id: None, .. })
                ) {
                    let _ = ws.timeline_mut().pop();
                }
                ws.stream = None;
                ws.active_run_metrics = None;
                ws.activity = SessionActivity::Idle;
                ws.divider_notice = Some(DividerNotice::Error { at: now });
            }
        }
        Some(PendingCoreRequest::LoadSession { session_id }) => {
            if let Some(ws) = store.sessions.session_states.get_mut(&session_id) {
                ws.sync_status = SessionSyncStatus::SummaryOnly;
            }
        }
        Some(PendingCoreRequest::SubmitApproval { session_id, .. }) => {
            if let Some(ws) = store.sessions.session_states.get_mut(&session_id) {
                ws.divider_notice = Some(DividerNotice::Error { at: now });
            }
        }
        Some(
            PendingCoreRequest::CreateSession { .. }
            | PendingCoreRequest::CancelRun { .. }
            | PendingCoreRequest::SetPolicyMode,
        )
        | None => {}
    }
    push_toast(
        store,
        ToastLevel::Error,
        UiText::with_args(request_error_key(err.code), [("error", &err.message)]),
        now,
        effects,
    );
}

const fn request_error_key(code: VelaCallErrorCode) -> &'static str {
    match code {
        VelaCallErrorCode::InvalidRequest => "request-invalid",
        VelaCallErrorCode::ShuttingDown => "request-shutdown",
        VelaCallErrorCode::SessionBusy => "request-session-busy",
        VelaCallErrorCode::SessionNotFound => "request-session-missing",
        VelaCallErrorCode::ProfileNotFound => "request-profile-missing",
        VelaCallErrorCode::ApprovalNotFound => "request-approval-missing",
        VelaCallErrorCode::InvalidApprovalScope => "request-approval-scope",
        VelaCallErrorCode::InternalError => "request-failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use vela_protocol::{
        CommitState, EditKind, EditResult, FileChange, FilesystemReport, FilesystemResult,
        FilesystemStats, FilesystemStatus, LineChanges,
    };
    use vela_protocol::{
        ConversationMessage, RunId, StepIndex, StepRecord, StepStatus, TokenUsage, ToolCall,
        ToolCallId, ToolOutcome, ToolResult,
    };

    fn workspace_examples() -> [(&'static str, ToolOutcome, &'static str); 4] {
        let edit = |status| FilesystemReport::Edit {
            ops: vec![EditResult {
                path: "src/lib.rs".into(),
                op: EditKind::Create,
                status,
            }],
            failed_at: (status != CommitState::Committed).then_some(0),
            files: if status == CommitState::Committed {
                vec![FileChange {
                    first_op: 0,
                    bytes: 8,
                    lines: Some(LineChanges {
                        added: 1,
                        removed: 0,
                    }),
                    diff: Some("@@ -0,0 +1 @@\n+PRIVATE\n".into()),
                    truncated: false,
                }]
            } else {
                vec![]
            },
        };
        let error = || {
            ToolOutcome::from(vela_protocol::ModelFacingError::tool_exec_failed(
                "PRIVATE ops=C",
                false,
            ))
        };
        let success = || ToolOutcome::Success {
            report: None,
            content: "PRIVATE".into(),
            metadata: None,
        };
        [
            (
                "edit",
                success().with_report(edit(CommitState::Committed)),
                "1 committed",
            ),
            (
                "files",
                error().with_report(FilesystemReport::Operations {
                    ops: vec![FilesystemResult {
                        path: Some("src/lib.rs".into()),
                        stats: FilesystemStats::Read { lines: 0 },
                        status: FilesystemStatus::Unavailable,
                        continued: false,
                        capture_limit: false,
                        next_start_line: None,
                    }],
                }),
                "1 failed",
            ),
            (
                "edit",
                error().with_report(edit(CommitState::Unknown)),
                "1 unknown",
            ),
            (
                "edit",
                error().with_report(FilesystemReport::Failed),
                "Edit failed",
            ),
        ]
    }

    #[test]
    fn replay_preserves_edit_diff_and_redacts_workspace_summaries()
    -> Result<(), Box<dyn std::error::Error>> {
        for (name, outcome, marker) in workspace_examples() {
            let id = ToolCallId::new("test")?;
            let event = ToolFinished::from_outcome(&id, name, &outcome);
            let call = ToolCall {
                id: id.clone(),
                name: name.into(),
                arguments: ToolArguments::Valid(if name == "files" {
                    json!({"ops":[{"op":"read","id":"PRIVATE","path":"src/lib.rs","ranges":[[1,1]]}]})
                } else {
                    json!({"ops":[{"path":"src/lib.rs","content":"PRIVATE\n"}]})
                }),
            };
            let result = ToolResult {
                tool_call_id: id,
                tool_name: name.into(),
                outcome,
            };
            let step = StepRecord {
                run_id: RunId::new("test")?,
                step_index: StepIndex::FIRST,
                assistant_message: ConversationMessage::assistant(vec![], vec![call]),
                tool_results: vec![result],
                usage: TokenUsage::default(),
                status: StepStatus::Complete,
            };
            let stored = serde_json::to_string(&step)?;
            assert!(!stored.contains("duration_ms"));
            let step = serde_json::from_str(&stored)?;
            let mut items = vec![];
            append_step_items(&mut items, &step);
            let [
                TimelineItem::ToolCallCard {
                    args_summary,
                    detail_output: Some(detail),
                    status:
                        ToolCardStatus::Finished {
                            output_summary,
                            duration: None,
                            report,
                            ..
                        },
                    ..
                },
            ] = items.as_slice()
            else {
                return Err("missing sanitized card".into());
            };
            assert_eq!(report, &event.report);
            assert_eq!(detail, &event.output_summary);
            assert_eq!(output_summary, detail);
            assert!(detail.contains(marker));
            assert!(!detail.contains("PRIVATE") && !args_summary.contains("PRIVATE"));
        }
        Ok(())
    }
}
