//! Append-only history, run summary, and step upsert operations for [`super::InMemoryStore`].

use vela_protocol::contracts::session::{
    HistoryEntry, HistoryItem, SessionAppendUserMessage, SessionCommitStep, SessionFinishRun,
    SessionSaveCompaction, SessionSaveMask, derive_title,
};
use vela_protocol::{RunStatus, RunSummary, StepStatus, SystemError};

use crate::store::CommitStepResult;
use crate::store::guard::{
    now_timestamp, run_status_for_outcome, validate_append_user_message, validate_commit_step,
};

use super::InMemoryData;
use super::session::{active_session_mut, committed_session_mut};

pub(super) fn append_user_message(
    data: &mut InMemoryData,
    cmd: SessionAppendUserMessage,
) -> Result<u64, SystemError> {
    validate_append_user_message(&cmd)?;
    if let Some(parent_id) = data
        .sessions
        .get(&cmd.session_id)
        .and_then(|stored| stored.meta.parent_session_id.as_ref())
        && !data
            .sessions
            .get(parent_id)
            .is_some_and(|parent| parent.meta.deleted_at.is_none() && !parent.history.is_empty())
    {
        return Err(SystemError::SessionNotFound(parent_id.clone()));
    }
    let stored = active_session_mut(data, &cmd.session_id)?;
    if stored.runs.iter().any(|r| r.run_id == cmd.run_id) {
        return Err(SystemError::StorageError(format!(
            "run already exists: {}",
            cmd.run_id
        )));
    }

    let now = now_timestamp();
    let seq = stored.meta.next_seq;
    stored.meta.next_seq = seq.saturating_add(1);
    stored.meta.updated_at = now;
    // The first user message doubles as the session title until the user renames it.
    if seq == 1 && stored.meta.title.is_none() {
        stored.meta.title = derive_title(&cmd.message.display_text());
    }

    stored.runs.push(RunSummary {
        run_id: cmd.run_id.clone(),
        session_id: cmd.session_id,
        parent_run_id: cmd.parent_run_id,
        status: RunStatus::Running,
        outcome: None,
        started_at: now,
        finished_at: None,
    });
    stored.history.push(HistoryEntry {
        seq,
        item: HistoryItem::UserMessage {
            run_id: cmd.run_id,
            message: cmd.message,
            created_at: now,
        },
    });
    Ok(seq)
}

pub(super) fn commit_step(
    data: &mut InMemoryData,
    cmd: SessionCommitStep,
) -> Result<CommitStepResult, SystemError> {
    validate_commit_step(&cmd)?;
    let stored = committed_session_mut(data, &cmd.session_id)?;
    let key = (cmd.step.run_id.clone(), cmd.step.step_index);
    let final_status = match cmd.step.status {
        StepStatus::Complete | StepStatus::Cancelled => Some(cmd.step.status),
        StepStatus::InProgress | StepStatus::Interrupted => None,
    };

    let now = now_timestamp();
    stored.meta.updated_at = now;

    let seq = if let Some(&pos) = stored.step_positions.get(&key) {
        let entry = &mut stored.history[pos];
        entry.item = HistoryItem::Step(cmd.step);
        entry.seq
    } else {
        let seq = stored.meta.next_seq;
        stored.meta.next_seq = seq.saturating_add(1);
        let pos = stored.history.len();
        stored.history.push(HistoryEntry {
            seq,
            item: HistoryItem::Step(cmd.step),
        });
        stored.step_positions.insert(key, pos);
        seq
    };

    Ok(CommitStepResult {
        seq,
        root_session_id: stored.meta.root_session_id.clone(),
        final_status,
    })
}

pub(super) fn finish_run(
    data: &mut InMemoryData,
    cmd: SessionFinishRun,
) -> Result<(), SystemError> {
    let stored = committed_session_mut(data, &cmd.session_id)?;
    let Some(run) = stored.runs.iter_mut().find(|r| r.run_id == cmd.run_id) else {
        return Err(SystemError::StorageError(format!(
            "run not found: {}",
            cmd.run_id
        )));
    };
    run.status = run_status_for_outcome(&cmd.outcome);
    run.outcome = Some(cmd.outcome);
    run.finished_at = Some(now_timestamp());
    Ok(())
}

pub(super) fn save_mask(
    data: &mut InMemoryData,
    cmd: &SessionSaveMask,
) -> Result<u64, SystemError> {
    let stored = committed_session_mut(data, &cmd.session_id)?;
    let now = now_timestamp();
    let seq = stored.meta.next_seq;
    stored.meta.next_seq = seq.saturating_add(1);
    stored.meta.updated_at = now;
    stored.history.push(HistoryEntry {
        seq,
        item: HistoryItem::ObservationMask {
            masked_until_seq: cmd.masked_until_seq,
            created_at: now,
        },
    });
    Ok(seq)
}

pub(super) fn save_compaction(
    data: &mut InMemoryData,
    cmd: SessionSaveCompaction,
) -> Result<u64, SystemError> {
    let stored = committed_session_mut(data, &cmd.session_id)?;
    let now = now_timestamp();
    let seq = stored.meta.next_seq;
    stored.meta.next_seq = seq.saturating_add(1);
    stored.meta.updated_at = now;
    stored.history.push(HistoryEntry {
        seq,
        item: HistoryItem::Compaction {
            compacted_until_seq: cmd.compacted_until_seq,
            summary: cmd.summary,
            created_at: now,
        },
    });
    Ok(seq)
}
