//! Pure in-memory invariant guards, ID generation, view projections, and crash reconciliation.

use std::time::SystemTime;

use uuid::Uuid;
use vela_protocol::contracts::session::{
    HistoryEntry, HistoryItem, LoadView, SessionAppendUserMessage, SessionCommitStep,
    SessionOpError,
};
use vela_protocol::{
    FolderId, MessageRole, ModelErrorCode, ModelFacingError, RunOutcome, RunStatus, SessionId,
    StepRecord, StepStatus, SystemError, ToolOutcome, ToolResult, TrashBatchId,
};

/// Canonical interruption message written by startup crash reconciliation.
pub(crate) const INTERRUPTED_TOOL_MESSAGE: &str = "Process terminated unexpectedly before tool completion was persisted; external side effects may have occurred.";

/// Generates a globally unique [`SessionId`].
pub(crate) fn next_session_id() -> Result<SessionId, SystemError> {
    let raw = format!("ses_{}", Uuid::new_v4().simple());
    SessionId::new(raw).map_err(|err| SystemError::StorageError(err.to_string()))
}

/// Generates a globally unique [`FolderId`].
pub(crate) fn next_folder_id() -> Result<FolderId, SessionOpError> {
    let raw = format!("fld_{}", Uuid::new_v4().simple());
    FolderId::new(raw).map_err(|err| SessionOpError::StorageError(err.to_string()))
}

/// Generates a globally unique [`TrashBatchId`].
pub(crate) fn next_trash_batch_id() -> Result<TrashBatchId, SessionOpError> {
    let raw = format!("trb_{}", Uuid::new_v4().simple());
    TrashBatchId::new(raw).map_err(|err| SessionOpError::StorageError(err.to_string()))
}

/// Validates [`SessionAppendUserMessage`] payload invariants prior to storage IO.
pub(crate) fn validate_append_user_message(
    cmd: &SessionAppendUserMessage,
) -> Result<(), SystemError> {
    if cmd.message.role != MessageRole::User {
        return Err(SystemError::StorageError(
            "SessionAppendUserMessage requires message.role == MessageRole::User".to_owned(),
        ));
    }
    if !cmd.message.has_text() && !cmd.message.has_image() {
        return Err(SystemError::StorageError(
            "user message must contain text or an image".to_owned(),
        ));
    }
    Ok(())
}

/// Validates [`SessionCommitStep`] pairing invariants prior to storage IO.
pub(crate) fn validate_commit_step(cmd: &SessionCommitStep) -> Result<(), SystemError> {
    cmd.step
        .validate_pairing()
        .map_err(|err| SystemError::StorageError(err.to_string()))
}

/// Validates that a folder display name is non-empty after trimming whitespace.
pub(crate) fn validate_folder_name(name: &str) -> Result<(), SessionOpError> {
    if name.trim().is_empty() {
        return Err(SessionOpError::InvalidOperation(
            "folder name must not be empty".to_owned(),
        ));
    }
    Ok(())
}

/// Derives the terminal [`RunStatus`] corresponding to a [`RunOutcome`].
#[must_use]
pub(crate) const fn run_status_for_outcome(outcome: &RunOutcome) -> RunStatus {
    match outcome {
        RunOutcome::Completed { .. } => RunStatus::Completed,
        RunOutcome::Failed { .. } => RunStatus::Failed,
        RunOutcome::Cancelled { .. } => RunStatus::Cancelled,
    }
}

/// Projects raw ascending-`seq` history entries according to the requested [`LoadView`].
#[must_use]
pub(crate) fn project_history_entries(
    entries: Vec<HistoryEntry>,
    view: LoadView,
) -> Vec<HistoryEntry> {
    match view {
        LoadView::AuditRaw => entries,
        LoadView::Full => entries
            .into_iter()
            .filter(|entry| !matches!(entry.item, HistoryItem::ObservationMask { .. }))
            .collect(),
        LoadView::Effective => project_effective_entries(entries),
    }
}

fn project_effective_entries(entries: Vec<HistoryEntry>) -> Vec<HistoryEntry> {
    let last_compaction_idx = entries
        .iter()
        .rposition(|entry| matches!(entry.item, HistoryItem::Compaction { .. }));

    let Some(comp_idx) = last_compaction_idx else {
        let last_mask_idx = entries
            .iter()
            .rposition(|entry| matches!(entry.item, HistoryItem::ObservationMask { .. }));
        return entries
            .into_iter()
            .enumerate()
            .filter(|(idx, entry)| {
                Some(*idx) == last_mask_idx
                    || matches!(
                        entry.item,
                        HistoryItem::UserMessage { .. } | HistoryItem::Step(_)
                    )
            })
            .map(|(_, entry)| entry)
            .collect();
    };

    let compacted_until_seq = match &entries[comp_idx].item {
        HistoryItem::Compaction {
            compacted_until_seq,
            ..
        } => *compacted_until_seq,
        _ => 0,
    };

    let last_mask_idx = entries
        .iter()
        .enumerate()
        .skip(comp_idx + 1)
        .filter(|(_, entry)| matches!(entry.item, HistoryItem::ObservationMask { .. }))
        .map(|(idx, _)| idx)
        .next_back();

    entries
        .into_iter()
        .enumerate()
        .filter(|(idx, entry)| {
            *idx == comp_idx
                || Some(*idx) == last_mask_idx
                || (entry.seq > compacted_until_seq
                    && matches!(
                        entry.item,
                        HistoryItem::UserMessage { .. } | HistoryItem::Step(_)
                    ))
        })
        .map(|(_, entry)| entry)
        .collect()
}

/// Reconciles a residual `InProgress` step during startup crash recovery.
///
/// Rewrites incomplete placeholder tool slots to [`ModelErrorCode::ToolInterrupted`] while
/// preserving any already-persisted tool outcomes, and transitions `status` to
/// [`StepStatus::Interrupted`].
pub(crate) fn reconcile_in_progress_step(step: &mut StepRecord) {
    if step.status != StepStatus::InProgress {
        return;
    }

    for result in &mut step.tool_results {
        if is_incomplete_placeholder(result) {
            result.outcome = ToolOutcome::from(ModelFacingError::tool_interrupted(
                if result.tool_name == "edit" {
                    vela_protocol::contracts::filesystem::EDIT_UNKNOWN
                } else {
                    INTERRUPTED_TOOL_MESSAGE
                },
            ))
            .for_tool(&result.tool_name);
        }
    }
    step.status = StepStatus::Interrupted;
}

fn is_incomplete_placeholder(result: &ToolResult) -> bool {
    matches!(
        result.outcome,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolPending,
            ..
        }
    )
}

/// Returns current wall-clock timestamp.
#[must_use]
pub(crate) fn now_timestamp() -> SystemTime {
    SystemTime::now()
}

#[cfg(test)]
mod tests {
    use vela_protocol::{
        ConversationMessage, RunId, StepIndex, TokenUsage, ToolArguments, ToolCall, ToolCallId,
    };

    use super::*;

    fn sample_step(
        run_id: &RunId,
        step: u32,
        status: StepStatus,
    ) -> Result<StepRecord, Box<dyn std::error::Error>> {
        let tc1 = ToolCallId::new("tc-1")?;
        let tc2 = ToolCallId::new("tc-2")?;
        Ok(StepRecord {
            run_id: run_id.clone(),
            step_index: StepIndex::new(step)?,
            assistant_message: ConversationMessage::assistant(
                Vec::new(),
                vec![
                    ToolCall {
                        id: tc1.clone(),
                        name: "files".to_owned(),
                        arguments: ToolArguments::Valid(serde_json::json!({})),
                    },
                    ToolCall {
                        id: tc2.clone(),
                        name: "shell".to_owned(),
                        arguments: ToolArguments::Valid(serde_json::json!({})),
                    },
                ],
            ),
            tool_results: vec![
                ToolResult::success(tc1, "files", "ok", None),
                ToolResult::pending(tc2, "shell"),
            ],
            usage: TokenUsage::default(),
            status,
        })
    }

    #[test]
    fn effective_view_selects_latest_compaction_and_post_compaction_mask()
    -> Result<(), Box<dyn std::error::Error>> {
        let run_id = RunId::new("run-1")?;
        let now = SystemTime::UNIX_EPOCH;
        let entries = vec![
            HistoryEntry {
                seq: 1,
                item: HistoryItem::UserMessage {
                    run_id: run_id.clone(),
                    message: ConversationMessage::user_text("u1"),
                    created_at: now,
                },
            },
            HistoryEntry {
                seq: 2,
                item: HistoryItem::ObservationMask {
                    masked_until_seq: 1,
                    created_at: now,
                },
            },
            HistoryEntry {
                seq: 3,
                item: HistoryItem::Compaction {
                    compacted_until_seq: 1,
                    summary: "sum".to_owned(),
                    created_at: now,
                },
            },
            HistoryEntry {
                seq: 4,
                item: HistoryItem::UserMessage {
                    run_id,
                    message: ConversationMessage::user_text("u2"),
                    created_at: now,
                },
            },
            HistoryEntry {
                seq: 5,
                item: HistoryItem::ObservationMask {
                    masked_until_seq: 4,
                    created_at: now,
                },
            },
        ];

        let effective = project_history_entries(entries, LoadView::Effective);
        let seqs: Vec<u64> = effective.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![3, 4, 5]);
        Ok(())
    }

    #[test]
    fn edit_recovery_cannot_assume_a_rename_failed() -> Result<(), Box<dyn std::error::Error>> {
        let mut step = sample_step(&RunId::new("run-1")?, 1, StepStatus::InProgress)?;
        step.tool_results[1].tool_name = "edit".into();
        reconcile_in_progress_step(&mut step);
        assert!(matches!(&step.tool_results[1].outcome, ToolOutcome::Error {
            code: ModelErrorCode::ToolInterrupted, retryable:false, message, ..
        } if message.contains("unknown") && message.contains("Do not replay")));
        Ok(())
    }

    #[test]
    fn reconcile_preserves_completed_tool_and_marks_pending_interrupted()
    -> Result<(), Box<dyn std::error::Error>> {
        let run_id = RunId::new("run-1")?;
        let mut step = sample_step(&run_id, 1, StepStatus::InProgress)?;
        reconcile_in_progress_step(&mut step);

        assert_eq!(step.status, StepStatus::Interrupted);
        assert!(!step.tool_results[0].is_error());
        assert!(matches!(
            step.tool_results[1].outcome,
            ToolOutcome::Error {
                code: ModelErrorCode::ToolInterrupted,
                ..
            }
        ));
        Ok(())
    }
}
