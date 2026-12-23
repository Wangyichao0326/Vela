//! Recover abandoned runs and their unfinished tool calls without disturbing live writers.

use rusqlite::{Transaction, params};
use tracing::info;
use vela_protocol::{RunOutcome, RunStatus, StepRecord, StepStatus, SystemError};

use crate::store::guard::{now_timestamp, reconcile_in_progress_step};

use super::codec::{KIND_STEP, map_sys_err, ts_to_ns};
use super::outcome_codec::{encode_run_outcome, encode_run_status};
use super::ownership::Instance;

pub(super) fn maintenance(store: &mut super::SqliteStore) -> Result<(), SystemError> {
    let has_peers: bool = store.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_owners WHERE instance_id <> (SELECT id FROM temp.local_instance))",
        [], |r| r.get(0)).map_err(|err| map_sys_err(&err))?;
    if !has_peers && store.failed_finishes.is_empty() {
        return Ok(());
    }
    let tx = store
        .conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|err| map_sys_err(&err))?;
    // A transient disk error on the last write must not pin a finished run
    // until its otherwise healthy instance exits.
    for run in &store.failed_finishes {
        tx.execute(
            "DELETE FROM session_owners WHERE run_id = ?1
                    AND instance_id = (SELECT id FROM temp.local_instance)",
            [run.as_str()],
        )
        .map_err(|err| map_sys_err(&err))?;
    }
    reconcile(&tx, &store.instance, !store.failed_finishes.is_empty())?;
    tx.commit().map_err(|err| map_sys_err(&err))?;
    store.failed_finishes.clear();
    Ok(())
}

pub(super) fn reconcile(
    tx: &Transaction<'_>,
    instance: &Instance,
    scan_unclaimed: bool,
) -> Result<(), SystemError> {
    if !instance.reap(tx)? && !scan_unclaimed {
        return Ok(());
    }
    // Older databases have no claims. Settle their unfinished records once, too.
    let interrupted_steps = reconcile_in_progress_steps(tx)?;
    let failed_runs = reconcile_running_runs(tx)?;
    if interrupted_steps > 0 || failed_runs > 0 {
        info!(
            interrupted_steps,
            failed_runs, "session recovery settled incomplete records"
        );
    }
    Ok(())
}

fn reconcile_in_progress_steps(tx: &rusqlite::Transaction<'_>) -> Result<usize, SystemError> {
    let mut rows = Vec::new();
    {
        let mut stmt = tx
            .prepare(
                "SELECT session_id, seq, payload_json FROM history_items
                 WHERE kind = ?1 AND json_extract(payload_json, '$.status') = 'InProgress'
                   AND NOT EXISTS (SELECT 1 FROM session_owners o WHERE o.run_id = history_items.run_id)",
            )
            .map_err(|err| map_sys_err(&err))?;
        let iter = stmt
            .query_map(params![KIND_STEP], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(|err| map_sys_err(&err))?;
        for item in iter {
            rows.push(item.map_err(|err| map_sys_err(&err))?);
        }
    }

    let mut count = 0usize;
    for (session_id, seq, payload_json) in rows {
        let mut step: StepRecord = serde_json::from_str(&payload_json)
            .map_err(|err| SystemError::StorageError(err.to_string()))?;
        if step.status != StepStatus::InProgress {
            continue;
        }
        reconcile_in_progress_step(&mut step);
        let updated_json = serde_json::to_string(&step)
            .map_err(|err| SystemError::StorageError(err.to_string()))?;
        tx.execute(
            "UPDATE history_items SET payload_json = ?1 WHERE session_id = ?2 AND seq = ?3",
            params![updated_json, session_id, seq],
        )
        .map_err(|err| map_sys_err(&err))?;
        count = count.saturating_add(1);
    }
    Ok(count)
}

fn reconcile_running_runs(tx: &rusqlite::Transaction<'_>) -> Result<usize, SystemError> {
    let mut active_runs = Vec::new();
    {
        let mut stmt = tx
            .prepare(
                "SELECT run_id, session_id FROM runs WHERE status = 'Running'
                      AND NOT EXISTS (SELECT 1 FROM session_owners o WHERE o.run_id = runs.run_id)",
            )
            .map_err(|err| map_sys_err(&err))?;
        let iter = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|err| map_sys_err(&err))?;
        for item in iter {
            active_runs.push(item.map_err(|err| map_sys_err(&err))?);
        }
    }

    let finished_ns = ts_to_ns(now_timestamp());
    let mut count = 0usize;
    for (run_id, session_id) in active_runs {
        let step_count_raw: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM history_items
                 WHERE session_id = ?1 AND run_id = ?2 AND kind = ?3",
                params![session_id, run_id, KIND_STEP],
                |row| row.get(0),
            )
            .map_err(|err| map_sys_err(&err))?;
        let total_steps = u32::try_from(step_count_raw.max(0)).unwrap_or(u32::MAX);
        let outcome = RunOutcome::Failed {
            error: SystemError::StorageError("run ended without a persisted outcome".to_owned()),
            total_steps,
        };
        let outcome_json = encode_run_outcome(&outcome)?;
        tx.execute(
            "UPDATE runs SET status = ?1, outcome_json = ?2, finished_at_ns = ?3 WHERE run_id = ?4",
            params![
                encode_run_status(RunStatus::Failed),
                outcome_json,
                finished_ns,
                run_id
            ],
        )
        .map_err(|err| map_sys_err(&err))?;
        count = count.saturating_add(1);
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::super::{SessionStore, SqliteStore};
    use crate::SessionSyncMode;
    use vela_protocol::contracts::session::{
        SessionAppendUserMessage, SessionCreate, SessionFinishRun,
    };
    use vela_protocol::{
        ConversationMessage, FinishReason, RunId, RunOutcome, SystemError, TokenUsage,
    };

    #[test]
    fn transient_finish_failure_releases_only_the_failed_run()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut store = SqliteStore::open(None, SessionSyncMode::Normal, ".".into())?;
        let mut start = |name: &str| -> Result<_, Box<dyn std::error::Error>> {
            let session_id = store.create_session(SessionCreate::default())?.session_id;
            let run_id = RunId::new(name)?;
            store.append_user_message(SessionAppendUserMessage {
                session_id: session_id.clone(),
                run_id: run_id.clone(),
                parent_run_id: None,
                message: ConversationMessage::user_text(name),
            })?;
            Ok(SessionFinishRun {
                session_id,
                run_id,
                outcome: RunOutcome::Completed {
                    total_steps: 0,
                    total_usage: TokenUsage::default(),
                    finish_reason: FinishReason::Stop,
                    truncated: false,
                },
            })
        };
        let failed = start("disk-failure")?;
        let active = start("active")?;
        store.conn.execute_batch(
            "CREATE TRIGGER fail_write BEFORE UPDATE ON runs
            BEGIN SELECT RAISE(ABORT, 'write failed'); END;",
        )?;
        assert!(matches!(
            store.finish_run(failed),
            Err(SystemError::StorageError(_))
        ));
        store.conn.execute_batch("DROP TRIGGER fail_write;")?;
        store.recover_abandoned()?;
        let status: String = store.conn.query_row(
            "SELECT status FROM runs WHERE run_id = 'disk-failure'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(status, "Failed");
        store.finish_run(active)?;
        Ok(())
    }
}
