//! `SQLite` row serialization, timestamp conversion, and error mapping helpers.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::Row;
use serde::{Deserialize, Serialize};
use vela_protocol::contracts::session::{HistoryEntry, HistoryItem, SessionMeta, SessionOpError};
use vela_protocol::contracts::session_folder::SessionFolder;
use vela_protocol::{
    ConversationMessage, FolderId, ProfileId, RunId, RunSummary, SessionId, StepRecord,
    SystemError, TrashBatchId,
};

use super::outcome_codec::{decode_run_outcome, decode_run_status};

pub(super) const KIND_USER_MESSAGE: &str = "user_message";
pub(super) const KIND_STEP: &str = "step";
pub(super) const KIND_OBSERVATION_MASK: &str = "observation_mask";
pub(super) const KIND_COMPACTION: &str = "compaction";

#[allow(clippy::cast_possible_truncation)]
pub(super) fn ts_to_ns(ts: SystemTime) -> i64 {
    let nanos = ts.duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    i64::try_from(nanos).unwrap_or(i64::MAX)
}

#[allow(clippy::cast_sign_loss)]
pub(super) fn ns_to_ts(ns: i64) -> SystemTime {
    if ns <= 0 {
        UNIX_EPOCH
    } else {
        UNIX_EPOCH + Duration::from_nanos(ns as u64)
    }
}

pub(super) fn map_sys_err(err: &rusqlite::Error) -> SystemError {
    SystemError::StorageError(err.to_string())
}

pub(super) fn map_op_err(err: &rusqlite::Error) -> SessionOpError {
    if matches!(err, rusqlite::Error::SqliteFailure(_, Some(msg)) if msg == "session is busy") {
        return SessionOpError::Busy;
    }
    SessionOpError::StorageError(err.to_string())
}

pub(super) fn decode_folder_row(row: &Row<'_>) -> rusqlite::Result<SessionFolder> {
    let fid: String = row.get(0)?;
    let name: String = row.get(1)?;
    let parent: Option<String> = row.get(2)?;
    let created_ns: i64 = row.get(3)?;
    let updated_ns: i64 = row.get(4)?;
    let deleted_ns: Option<i64> = row.get(5)?;
    let batch: Option<String> = row.get(6)?;

    Ok(SessionFolder {
        folder_id: parse_id(FolderId::new(&fid), 0)?,
        name,
        parent_folder_id: parent.map(|p| parse_id(FolderId::new(&p), 2)).transpose()?,
        created_at: ns_to_ts(created_ns),
        updated_at: ns_to_ts(updated_ns),
        deleted_at: deleted_ns.map(ns_to_ts),
        trash_batch_id: batch
            .map(|b| parse_id(TrashBatchId::new(&b), 6))
            .transpose()?,
    })
}

pub(super) fn decode_session_row(row: &Row<'_>) -> rusqlite::Result<SessionMeta> {
    let sid: String = row.get(0)?;
    let title: Option<String> = row.get(1)?;
    let folder_id: Option<String> = row.get(2)?;
    let root_id: String = row.get(3)?;
    let parent_session: Option<String> = row.get(4)?;
    let parent_run: Option<String> = row.get(5)?;
    let working_directory: String = row.get(6)?;
    let profile_id: Option<String> = row.get(7)?;
    let next_seq_raw: i64 = row.get(8)?;
    let created_ns: i64 = row.get(9)?;
    let updated_ns: i64 = row.get(10)?;
    let deleted_ns: Option<i64> = row.get(11)?;
    let batch: Option<String> = row.get(12)?;

    let next_seq = u64::try_from(next_seq_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Integer, Box::new(err))
    })?;

    Ok(SessionMeta {
        busy_elsewhere: row.get(13)?,
        session_id: parse_id(SessionId::new(&sid), 0)?,
        title,
        folder_id: folder_id
            .map(|f| parse_id(FolderId::new(&f), 2))
            .transpose()?,
        root_session_id: parse_id(SessionId::new(&root_id), 3)?,
        parent_session_id: parent_session
            .map(|p| parse_id(SessionId::new(&p), 4))
            .transpose()?,
        parent_run_id: parent_run
            .map(|r| parse_id(RunId::new(&r), 5))
            .transpose()?,
        working_directory: PathBuf::from(working_directory),
        default_profile_id: profile_id
            .map(|p| parse_id(ProfileId::new(&p), 7))
            .transpose()?,
        next_seq,
        created_at: ns_to_ts(created_ns),
        updated_at: ns_to_ts(updated_ns),
        deleted_at: deleted_ns.map(ns_to_ts),
        trash_batch_id: batch
            .map(|b| parse_id(TrashBatchId::new(&b), 12))
            .transpose()?,
    })
}

pub(super) fn decode_run_row(row: &Row<'_>) -> rusqlite::Result<RunSummary> {
    let rid: String = row.get(0)?;
    let sid: String = row.get(1)?;
    let parent_run: Option<String> = row.get(2)?;
    let status_str: String = row.get(3)?;
    let outcome_json: Option<String> = row.get(4)?;
    let started_ns: i64 = row.get(5)?;
    let finished_ns: Option<i64> = row.get(6)?;

    let status = decode_run_status(&status_str)?;
    let outcome = outcome_json
        .map(|json| decode_run_outcome(&json))
        .transpose()?;

    Ok(RunSummary {
        run_id: parse_id(RunId::new(&rid), 0)?,
        session_id: parse_id(SessionId::new(&sid), 1)?,
        parent_run_id: parent_run
            .map(|r| parse_id(RunId::new(&r), 2))
            .transpose()?,
        status,
        outcome,
        started_at: ns_to_ts(started_ns),
        finished_at: finished_ns.map(ns_to_ts),
    })
}

pub(super) fn decode_history_row(row: &Row<'_>) -> rusqlite::Result<HistoryEntry> {
    let seq_raw: i64 = row.get(0)?;
    let kind: String = row.get(1)?;
    let payload_json: String = row.get(2)?;

    let seq = u64::try_from(seq_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Integer, Box::new(err))
    })?;

    let item = match kind.as_str() {
        KIND_USER_MESSAGE => {
            let payload: PersistedUserMessage =
                serde_json::from_str(&payload_json).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        2,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?;
            HistoryItem::UserMessage {
                run_id: payload.run_id,
                message: payload.message,
                created_at: ns_to_ts(payload.created_at_ns),
            }
        }
        KIND_STEP => {
            let step: StepRecord = serde_json::from_str(&payload_json).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    2,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?;
            HistoryItem::Step(step)
        }
        KIND_OBSERVATION_MASK => {
            let payload: PersistedMask = serde_json::from_str(&payload_json).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    2,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?;
            HistoryItem::ObservationMask {
                masked_until_seq: payload.masked_until_seq,
                created_at: ns_to_ts(payload.created_at_ns),
            }
        }
        KIND_COMPACTION => {
            let payload: PersistedCompaction =
                serde_json::from_str(&payload_json).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        2,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?;
            HistoryItem::Compaction {
                compacted_until_seq: payload.compacted_until_seq,
                summary: payload.summary,
                created_at: ns_to_ts(payload.created_at_ns),
            }
        }
        other => {
            let err = std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown history item kind: {other}"),
            );
            return Err(rusqlite::Error::FromSqlConversionFailure(
                1,
                rusqlite::types::Type::Text,
                Box::new(err),
            ));
        }
    };

    Ok(HistoryEntry { seq, item })
}

#[derive(Serialize, Deserialize)]
pub(super) struct PersistedUserMessage {
    pub(super) run_id: RunId,
    pub(super) message: ConversationMessage,
    pub(super) created_at_ns: i64,
}

#[derive(Serialize, Deserialize)]
pub(super) struct PersistedMask {
    pub(super) masked_until_seq: u64,
    pub(super) created_at_ns: i64,
}

#[derive(Serialize, Deserialize)]
pub(super) struct PersistedCompaction {
    pub(super) compacted_until_seq: u64,
    pub(super) summary: String,
    pub(super) created_at_ns: i64,
}

fn parse_id<T, E: std::error::Error + Send + Sync + 'static>(
    parsed: Result<T, E>,
    col: usize,
) -> rusqlite::Result<T> {
    parsed.map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(col, rusqlite::types::Type::Text, Box::new(err))
    })
}
