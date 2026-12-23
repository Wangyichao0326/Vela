//! `SQLite` session metadata mutations and two-stage trash transitions.

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use vela_protocol::contracts::session::{
    SessionDelete, SessionMeta, SessionMove, SessionOpError, SessionPurge, SessionRename,
    SessionRestore,
};
use vela_protocol::{FolderId, SessionId};

use crate::store::SessionTrashResult;
use crate::store::guard::now_timestamp;

use super::codec::{map_op_err, ts_to_ns};
use super::session_ops::fetch_session_op;

pub(super) fn rename_session(
    conn: &mut Connection,
    cmd: &SessionRename,
) -> Result<SessionMeta, SessionOpError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| map_op_err(&err))?;
    let meta = fetch_session_op(&tx, &cmd.session_id)?;
    if meta.deleted_at.is_some() {
        return Err(SessionOpError::InvalidOperation(
            "cannot rename trashed session".to_owned(),
        ));
    }

    let now_ns = ts_to_ns(now_timestamp());
    tx.execute(
        "UPDATE sessions SET title = ?1, updated_at_ns = ?2 WHERE session_id = ?3",
        params![cmd.title, now_ns, cmd.session_id.as_str()],
    )
    .map_err(|err| map_op_err(&err))?;
    let updated = fetch_session_op(&tx, &cmd.session_id)?;
    tx.commit().map_err(|err| map_op_err(&err))?;
    Ok(updated)
}

pub(super) fn move_session(
    conn: &mut Connection,
    cmd: &SessionMove,
) -> Result<SessionMeta, SessionOpError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| map_op_err(&err))?;

    validate_move_target(&tx, cmd.target_folder_id.as_ref())?;
    let meta = fetch_session_op(&tx, &cmd.session_id)?;
    validate_movable(&meta)?;

    let now_ns = ts_to_ns(now_timestamp());
    tx.execute(
        "UPDATE sessions SET folder_id = ?1, updated_at_ns = ?2 WHERE session_id = ?3",
        params![
            cmd.target_folder_id.as_ref().map(FolderId::as_str),
            now_ns,
            cmd.session_id.as_str()
        ],
    )
    .map_err(|err| map_op_err(&err))?;
    let updated = fetch_session_op(&tx, &cmd.session_id)?;
    tx.commit().map_err(|err| map_op_err(&err))?;
    Ok(updated)
}

pub(super) fn validate_move_target(
    conn: &Connection,
    folder_id: Option<&FolderId>,
) -> Result<(), SessionOpError> {
    if let Some(fid) = folder_id {
        let deleted_ns: Option<Option<i64>> = conn
            .query_row(
                "SELECT deleted_at_ns FROM folders WHERE folder_id = ?1",
                params![fid.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|err| map_op_err(&err))?;
        match deleted_ns {
            None => return Err(SessionOpError::FolderNotFound(fid.clone())),
            Some(Some(_)) => {
                return Err(SessionOpError::InvalidOperation(
                    "cannot move session into trashed folder".to_owned(),
                ));
            }
            Some(None) => {}
        }
    }
    Ok(())
}

pub(super) fn validate_movable(meta: &SessionMeta) -> Result<(), SessionOpError> {
    if meta.deleted_at.is_some() {
        return Err(SessionOpError::InvalidOperation(
            "cannot move trashed session".to_owned(),
        ));
    }
    if meta.parent_session_id.is_some() {
        return Err(SessionOpError::InvalidOperation(
            "cannot move child sub-session".to_owned(),
        ));
    }

    Ok(())
}

pub(super) fn delete_session(
    conn: &mut Connection,
    cmd: SessionDelete,
) -> Result<SessionTrashResult, SessionOpError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| map_op_err(&err))?;
    let meta = fetch_session_op(&tx, &cmd.session_id)?;
    if meta.deleted_at.is_some() {
        return Err(SessionOpError::InvalidOperation(
            "session is already in trash".to_owned(),
        ));
    }

    let child_ids = fetch_child_session_ids(&tx, &cmd.session_id, true)?;
    let now_ns = ts_to_ns(now_timestamp());

    tx.execute(
        "UPDATE sessions SET deleted_at_ns = ?1, trash_batch_id = NULL, updated_at_ns = ?1
         WHERE session_id = ?2 OR (parent_session_id = ?2 AND deleted_at_ns IS NULL)",
        params![now_ns, cmd.session_id.as_str()],
    )
    .map_err(|err| map_op_err(&err))?;
    tx.commit().map_err(|err| map_op_err(&err))?;

    let mut affected = Vec::with_capacity(1 + child_ids.len());
    affected.push(cmd.session_id);
    affected.extend(child_ids);
    Ok(SessionTrashResult {
        affected_sessions: affected,
    })
}

pub(super) fn restore_session(
    conn: &mut Connection,
    cmd: &SessionRestore,
) -> Result<SessionMeta, SessionOpError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| map_op_err(&err))?;
    let meta = fetch_session_op(&tx, &cmd.session_id)?;
    if meta.deleted_at.is_none() {
        return Err(SessionOpError::InvalidOperation(
            "session is not in trash".to_owned(),
        ));
    }

    let target_folder_id = match meta.folder_id {
        Some(ref fid) => {
            let active: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM folders WHERE folder_id = ?1 AND deleted_at_ns IS NULL",
                    params![fid.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|err| map_op_err(&err))?;
            active.map(|_| fid.clone())
        }
        None => None,
    };

    let now_ns = ts_to_ns(now_timestamp());
    tx.execute(
        "UPDATE sessions
         SET folder_id = ?1, deleted_at_ns = NULL, trash_batch_id = NULL, updated_at_ns = ?2
         WHERE session_id = ?3",
        params![
            target_folder_id.as_ref().map(FolderId::as_str),
            now_ns,
            cmd.session_id.as_str()
        ],
    )
    .map_err(|err| map_op_err(&err))?;
    let updated = fetch_session_op(&tx, &cmd.session_id)?;
    tx.commit().map_err(|err| map_op_err(&err))?;
    Ok(updated)
}

pub(super) fn purge_session(
    conn: &mut Connection,
    cmd: SessionPurge,
) -> Result<SessionTrashResult, SessionOpError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| map_op_err(&err))?;
    let meta = fetch_session_op(&tx, &cmd.session_id)?;
    if meta.deleted_at.is_none() {
        return Err(SessionOpError::NotInTrash);
    }

    let child_ids = fetch_child_session_ids(&tx, &cmd.session_id, false)?;
    tx.execute(
        "DELETE FROM sessions WHERE session_id = ?1",
        params![cmd.session_id.as_str()],
    )
    .map_err(|err| map_op_err(&err))?;
    tx.commit().map_err(|err| map_op_err(&err))?;

    let mut affected = Vec::with_capacity(1 + child_ids.len());
    affected.push(cmd.session_id);
    affected.extend(child_ids);
    Ok(SessionTrashResult {
        affected_sessions: affected,
    })
}

fn fetch_child_session_ids(
    tx: &Transaction<'_>,
    parent_id: &SessionId,
    active_only: bool,
) -> Result<Vec<SessionId>, SessionOpError> {
    let sql = if active_only {
        "SELECT session_id FROM sessions WHERE parent_session_id = ?1 AND deleted_at_ns IS NULL"
    } else {
        "SELECT session_id FROM sessions WHERE parent_session_id = ?1"
    };
    let mut stmt = tx.prepare(sql).map_err(|err| map_op_err(&err))?;
    let rows = stmt
        .query_map(params![parent_id.as_str()], |row| row.get::<_, String>(0))
        .map_err(|err| map_op_err(&err))?;
    let mut ids = Vec::new();
    for row in rows {
        let raw = row.map_err(|err| map_op_err(&err))?;
        let sid =
            SessionId::new(raw).map_err(|err| SessionOpError::StorageError(err.to_string()))?;
        ids.push(sid);
    }
    Ok(ids)
}
