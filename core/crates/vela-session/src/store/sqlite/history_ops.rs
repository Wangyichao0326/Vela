//! `SQLite` append-only history, run summary, and step upsert operations.

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use vela_protocol::contracts::session::{
    SessionAppendUserMessage, SessionCommitStep, SessionFinishRun, SessionMeta,
    SessionSaveCompaction, SessionSaveMask, derive_title,
};
use vela_protocol::{RunStatus, SessionId, StepStatus, SystemError};

use crate::store::CommitStepResult;
use crate::store::guard::{
    now_timestamp, run_status_for_outcome, validate_append_user_message, validate_commit_step,
};

use super::codec::{
    KIND_COMPACTION, KIND_OBSERVATION_MASK, KIND_STEP, KIND_USER_MESSAGE, PersistedCompaction,
    PersistedMask, PersistedUserMessage, map_sys_err, ts_to_ns,
};
use super::outcome_codec::{encode_run_outcome, encode_run_status};
use super::ownership::Instance;
use super::session_ops::{fetch_session_sys, insert_session_row, require_active_folder};

pub(super) fn append_user_message(
    conn: &mut Connection,
    instance: &Instance,
    cmd: SessionAppendUserMessage,
    draft: Option<&SessionMeta>,
) -> Result<u64, SystemError> {
    validate_append_user_message(&cmd)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| map_sys_err(&err))?;

    super::reconcile::reconcile(&tx, instance, false)?;
    let now_ns = ts_to_ns(now_timestamp());
    let seq = if let Some(meta) = draft {
        if let Some(folder_id) = &meta.folder_id {
            require_active_folder(&tx, folder_id)?;
        }
        if let Some(parent_id) = &meta.parent_session_id {
            require_active_session(&tx, parent_id)?;
        }
        // The first user message doubles as the session title until the user renames it.
        let stored = meta_with_derived_title(meta, &cmd.message.display_text());
        insert_session_row(&tx, &stored, now_ns)?;
        stored.next_seq
    } else {
        require_active_session(&tx, &cmd.session_id)?.next_seq
    };
    let next_seq = seq.saturating_add(1);

    tx.execute(
        "INSERT INTO runs (run_id, session_id, parent_run_id, status, outcome_json, started_at_ns, finished_at_ns)
         VALUES (?1, ?2, ?3, ?4, NULL, ?5, NULL)",
        params![
            cmd.run_id.as_str(),
            cmd.session_id.as_str(),
            cmd.parent_run_id.as_ref().map(vela_protocol::RunId::as_str),
            encode_run_status(RunStatus::Running),
            now_ns,
        ],
    )
    .map_err(|err| map_sys_err(&err))?;

    instance.claim(&tx, &cmd.session_id, &cmd.run_id)?;
    let payload = serde_json::to_string(&PersistedUserMessage {
        run_id: cmd.run_id.clone(),
        message: cmd.message,
        created_at_ns: now_ns,
    })
    .map_err(|err| SystemError::StorageError(err.to_string()))?;

    insert_history_row(
        &tx,
        &cmd.session_id,
        seq,
        KIND_USER_MESSAGE,
        Some(cmd.run_id.as_str()),
        None,
        &payload,
        now_ns,
    )?;
    bump_session_seq(&tx, &cmd.session_id, next_seq, now_ns)?;
    tx.commit().map_err(|err| map_sys_err(&err))?;
    Ok(seq)
}

pub(super) fn commit_step(
    conn: &mut Connection,
    instance: &Instance,
    cmd: &SessionCommitStep,
) -> Result<CommitStepResult, SystemError> {
    validate_commit_step(cmd)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| map_sys_err(&err))?;

    let meta = require_active_session(&tx, &cmd.session_id)?;
    let now_ns = ts_to_ns(now_timestamp());
    instance.check(&tx, &cmd.session_id, Some(&cmd.step.run_id))?;
    let step_idx = i64::from(cmd.step.step_index.as_u32());
    let final_status = match cmd.step.status {
        StepStatus::Complete | StepStatus::Cancelled => Some(cmd.step.status),
        StepStatus::InProgress | StepStatus::Interrupted => None,
    };
    let payload = serde_json::to_string(&cmd.step)
        .map_err(|err| SystemError::StorageError(err.to_string()))?;

    let existing_seq: Option<i64> = tx
        .query_row(
            "SELECT seq FROM history_items WHERE session_id = ?1 AND run_id = ?2 AND step_index = ?3",
            params![cmd.session_id.as_str(), cmd.step.run_id.as_str(), step_idx],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| map_sys_err(&err))?;

    let seq = if let Some(seq_raw) = existing_seq {
        tx.execute(
            "UPDATE history_items SET payload_json = ?1 WHERE session_id = ?2 AND seq = ?3",
            params![payload, cmd.session_id.as_str(), seq_raw],
        )
        .map_err(|err| map_sys_err(&err))?;
        tx.execute(
            "UPDATE sessions SET updated_at_ns = ?1 WHERE session_id = ?2",
            params![now_ns, cmd.session_id.as_str()],
        )
        .map_err(|err| map_sys_err(&err))?;
        u64::try_from(seq_raw).map_err(|err| SystemError::StorageError(err.to_string()))?
    } else {
        let seq = meta.next_seq;
        let next_seq = seq.saturating_add(1);
        insert_history_row(
            &tx,
            &cmd.session_id,
            seq,
            KIND_STEP,
            Some(cmd.step.run_id.as_str()),
            Some(step_idx),
            &payload,
            now_ns,
        )?;
        bump_session_seq(&tx, &cmd.session_id, next_seq, now_ns)?;
        seq
    };

    tx.commit().map_err(|err| map_sys_err(&err))?;
    Ok(CommitStepResult {
        seq,
        root_session_id: meta.root_session_id,
        final_status,
    })
}

pub(super) fn finish_run(
    conn: &mut Connection,
    instance: &Instance,
    cmd: &SessionFinishRun,
) -> Result<(), SystemError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| map_sys_err(&err))?;
    require_active_session(&tx, &cmd.session_id)?;

    instance.check(&tx, &cmd.session_id, Some(&cmd.run_id))?;
    let status = run_status_for_outcome(&cmd.outcome);
    let outcome_json = encode_run_outcome(&cmd.outcome)?;
    let now_ns = ts_to_ns(now_timestamp());
    let updated = tx
        .execute(
            "UPDATE runs SET status = ?1, outcome_json = ?2, finished_at_ns = ?3
             WHERE run_id = ?4 AND session_id = ?5",
            params![
                encode_run_status(status),
                outcome_json,
                now_ns,
                cmd.run_id.as_str(),
                cmd.session_id.as_str()
            ],
        )
        .map_err(|err| map_sys_err(&err))?;
    if updated == 0 {
        return Err(SystemError::StorageError(format!(
            "run not found: {}",
            cmd.run_id
        )));
    }

    tx.execute(
        "DELETE FROM session_owners WHERE run_id = ?1",
        [cmd.run_id.as_str()],
    )
    .map_err(|err| map_sys_err(&err))?;
    tx.commit().map_err(|err| map_sys_err(&err))?;
    Ok(())
}

pub(super) fn save_mask(
    conn: &mut Connection,
    instance: &Instance,
    run: Option<&vela_protocol::RunId>,
    cmd: &SessionSaveMask,
) -> Result<u64, SystemError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| map_sys_err(&err))?;
    instance.check(&tx, &cmd.session_id, run)?;
    let meta = require_active_session(&tx, &cmd.session_id)?;
    let now_ns = ts_to_ns(now_timestamp());
    let seq = meta.next_seq;
    let next_seq = seq.saturating_add(1);

    let payload = serde_json::to_string(&PersistedMask {
        masked_until_seq: cmd.masked_until_seq,
        created_at_ns: now_ns,
    })
    .map_err(|err| SystemError::StorageError(err.to_string()))?;

    insert_history_row(
        &tx,
        &cmd.session_id,
        seq,
        KIND_OBSERVATION_MASK,
        None,
        None,
        &payload,
        now_ns,
    )?;
    bump_session_seq(&tx, &cmd.session_id, next_seq, now_ns)?;
    tx.commit().map_err(|err| map_sys_err(&err))?;
    Ok(seq)
}

pub(super) fn save_compaction(
    conn: &mut Connection,
    instance: &Instance,
    run: Option<&vela_protocol::RunId>,
    cmd: SessionSaveCompaction,
) -> Result<u64, SystemError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| map_sys_err(&err))?;
    instance.check(&tx, &cmd.session_id, run)?;
    let meta = require_active_session(&tx, &cmd.session_id)?;
    let now_ns = ts_to_ns(now_timestamp());
    let seq = meta.next_seq;
    let next_seq = seq.saturating_add(1);

    let payload = serde_json::to_string(&PersistedCompaction {
        compacted_until_seq: cmd.compacted_until_seq,
        summary: cmd.summary,
        created_at_ns: now_ns,
    })
    .map_err(|err| SystemError::StorageError(err.to_string()))?;

    insert_history_row(
        &tx,
        &cmd.session_id,
        seq,
        KIND_COMPACTION,
        None,
        None,
        &payload,
        now_ns,
    )?;
    bump_session_seq(&tx, &cmd.session_id, next_seq, now_ns)?;
    tx.commit().map_err(|err| map_sys_err(&err))?;
    Ok(seq)
}

fn require_active_session(
    tx: &Transaction<'_>,
    session_id: &SessionId,
) -> Result<vela_protocol::contracts::session::SessionMeta, SystemError> {
    fetch_session_sys(tx, session_id)?
        .filter(|m| m.deleted_at.is_none())
        .ok_or_else(|| SystemError::SessionNotFound(session_id.clone()))
}

#[allow(clippy::too_many_arguments)]
fn insert_history_row(
    tx: &Transaction<'_>,
    session_id: &SessionId,
    seq: u64,
    kind: &str,
    run_id: Option<&str>,
    step_index: Option<i64>,
    payload_json: &str,
    now_ns: i64,
) -> Result<(), SystemError> {
    let seq_i64 = i64::try_from(seq).map_err(|err| SystemError::StorageError(err.to_string()))?;
    tx.execute(
        "INSERT INTO history_items (session_id, seq, kind, run_id, step_index, payload_json, created_at_ns)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            session_id.as_str(),
            seq_i64,
            kind,
            run_id,
            step_index,
            payload_json,
            now_ns,
        ],
    )
    .map_err(|err| map_sys_err(&err))?;
    Ok(())
}

/// Returns a copy of `meta` carrying a title derived from the session's first user message.
fn meta_with_derived_title(meta: &SessionMeta, message: &str) -> SessionMeta {
    let mut stored = meta.clone();
    if stored.title.is_none() {
        stored.title = derive_title(message);
    }
    stored
}

fn bump_session_seq(
    tx: &Transaction<'_>,
    session_id: &SessionId,
    next_seq: u64,
    now_ns: i64,
) -> Result<(), SystemError> {
    let next_seq_i64 =
        i64::try_from(next_seq).map_err(|err| SystemError::StorageError(err.to_string()))?;
    tx.execute(
        "UPDATE sessions SET next_seq = ?1, updated_at_ns = ?2 WHERE session_id = ?3",
        params![next_seq_i64, now_ns, session_id.as_str()],
    )
    .map_err(|err| map_sys_err(&err))?;
    Ok(())
}
