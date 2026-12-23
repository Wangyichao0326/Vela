//! `SQLite` folder hierarchy, cycle checking, and batch trash operations.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use vela_protocol::contracts::session::{ListScope, SessionOpError};
use vela_protocol::contracts::session_folder::{
    FolderCreate, FolderDelete, FolderFilter, FolderList, FolderMove, FolderPurge, FolderRename,
    FolderRestore, SessionFolder,
};
use vela_protocol::{FolderId, TrashBatchId};

use crate::store::guard::{
    next_folder_id, next_trash_batch_id, now_timestamp, validate_folder_name,
};

use super::codec::{decode_folder_row, map_op_err, ts_to_ns};

const FOLDER_COLS: &str = "folder_id, name, parent_folder_id, created_at_ns, updated_at_ns, \
    deleted_at_ns, trash_batch_id";

pub(super) fn create_folder(
    conn: &mut Connection,
    cmd: FolderCreate,
) -> Result<SessionFolder, SessionOpError> {
    validate_folder_name(&cmd.name)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| map_op_err(&err))?;

    if let Some(ref pid) = cmd.parent_folder_id {
        require_active_folder(&tx, pid)?;
    }
    ensure_unique_sibling_name(&tx, cmd.parent_folder_id.as_ref(), &cmd.name, None)?;

    let folder_id = next_folder_id()?;
    let now = now_timestamp();
    let now_ns = ts_to_ns(now);
    let folder = SessionFolder {
        folder_id: folder_id.clone(),
        name: cmd.name,
        parent_folder_id: cmd.parent_folder_id,
        created_at: now,
        updated_at: now,
        deleted_at: None,
        trash_batch_id: None,
    };

    tx.execute(
        "INSERT INTO folders (folder_id, name, parent_folder_id, created_at_ns, updated_at_ns, deleted_at_ns, trash_batch_id)
         VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL)",
        params![
            folder.folder_id.as_str(),
            folder.name,
            folder.parent_folder_id.as_ref().map(FolderId::as_str),
            now_ns,
            now_ns,
        ],
    )
    .map_err(|err| map_op_err(&err))?;
    tx.commit().map_err(|err| map_op_err(&err))?;
    Ok(folder)
}

pub(super) fn rename_folder(
    conn: &mut Connection,
    cmd: &FolderRename,
) -> Result<SessionFolder, SessionOpError> {
    validate_folder_name(&cmd.name)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| map_op_err(&err))?;

    let existing = require_active_folder(&tx, &cmd.folder_id)?;
    ensure_unique_sibling_name(
        &tx,
        existing.parent_folder_id.as_ref(),
        &cmd.name,
        Some(&cmd.folder_id),
    )?;

    let now_ns = ts_to_ns(now_timestamp());
    tx.execute(
        "UPDATE folders SET name = ?1, updated_at_ns = ?2 WHERE folder_id = ?3",
        params![cmd.name, now_ns, cmd.folder_id.as_str()],
    )
    .map_err(|err| map_op_err(&err))?;
    let updated = fetch_folder(&tx, &cmd.folder_id)?;
    tx.commit().map_err(|err| map_op_err(&err))?;
    Ok(updated)
}

pub(super) fn move_folder(
    conn: &mut Connection,
    cmd: &FolderMove,
) -> Result<SessionFolder, SessionOpError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| map_op_err(&err))?;

    let folder = require_active_folder(&tx, &cmd.folder_id)?;
    if let Some(ref new_parent) = cmd.new_parent_id {
        if new_parent == &cmd.folder_id {
            return Err(SessionOpError::FolderCycle);
        }
        require_active_folder(&tx, new_parent)?;
        if is_descendant_or_self(&tx, new_parent, &cmd.folder_id)? {
            return Err(SessionOpError::FolderCycle);
        }
    }

    ensure_unique_sibling_name(
        &tx,
        cmd.new_parent_id.as_ref(),
        &folder.name,
        Some(&cmd.folder_id),
    )?;

    let now_ns = ts_to_ns(now_timestamp());
    tx.execute(
        "UPDATE folders SET parent_folder_id = ?1, updated_at_ns = ?2 WHERE folder_id = ?3",
        params![
            cmd.new_parent_id.as_ref().map(FolderId::as_str),
            now_ns,
            cmd.folder_id.as_str()
        ],
    )
    .map_err(|err| map_op_err(&err))?;
    let updated = fetch_folder(&tx, &cmd.folder_id)?;
    tx.commit().map_err(|err| map_op_err(&err))?;
    Ok(updated)
}

pub(super) fn list_folders(
    conn: &Connection,
    cmd: &FolderList,
) -> Result<Vec<SessionFolder>, SessionOpError> {
    let scope_clause = match cmd.scope {
        ListScope::Active => "deleted_at_ns IS NULL",
        ListScope::Trashed => "deleted_at_ns IS NOT NULL",
    };
    let parent_clause = match &cmd.parent_folder_id {
        FolderFilter::All => "",
        FolderFilter::RootOnly => " AND parent_folder_id IS NULL",
        FolderFilter::InFolder(_) => " AND parent_folder_id = ?1",
    };
    let sql = format!(
        "SELECT {FOLDER_COLS} FROM folders
         WHERE {scope_clause}{parent_clause}
         ORDER BY name ASC, folder_id ASC"
    );

    let mut stmt = conn.prepare(&sql).map_err(|err| map_op_err(&err))?;
    let rows = match &cmd.parent_folder_id {
        FolderFilter::InFolder(pid) => stmt.query_map(params![pid.as_str()], decode_folder_row),
        FolderFilter::All | FolderFilter::RootOnly => stmt.query_map([], decode_folder_row),
    }
    .map_err(|err| map_op_err(&err))?;

    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|err| map_op_err(&err))?);
    }
    Ok(out)
}

pub(super) fn delete_folder(
    conn: &mut Connection,
    cmd: &FolderDelete,
) -> Result<TrashBatchId, SessionOpError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| map_op_err(&err))?;

    require_active_folder(&tx, &cmd.folder_id)?;
    let batch_id = next_trash_batch_id()?;
    let now_ns = ts_to_ns(now_timestamp());

    // Mark the active folder subtree and active sessions inside it under one trash_batch_id.
    tx.execute(
        "WITH RECURSIVE active_tree(fid) AS (
            SELECT folder_id FROM folders WHERE folder_id = ?1 AND deleted_at_ns IS NULL
            UNION ALL
            SELECT f.folder_id FROM folders f
            JOIN active_tree t ON f.parent_folder_id = t.fid
            WHERE f.deleted_at_ns IS NULL
        )
        UPDATE folders
        SET deleted_at_ns = ?2, trash_batch_id = ?3, updated_at_ns = ?2
        WHERE folder_id IN (SELECT fid FROM active_tree)",
        params![cmd.folder_id.as_str(), now_ns, batch_id.as_str()],
    )
    .map_err(|err| map_op_err(&err))?;

    tx.execute(
        "UPDATE sessions
         SET deleted_at_ns = ?1, trash_batch_id = ?2, updated_at_ns = ?1
         WHERE deleted_at_ns IS NULL AND (
             trash_batch_id IS NULL AND folder_id IN (
                 SELECT folder_id FROM folders WHERE trash_batch_id = ?2
             )
         )",
        params![now_ns, batch_id.as_str()],
    )
    .map_err(|err| map_op_err(&err))?;

    tx.execute(
        "UPDATE sessions
         SET deleted_at_ns = ?1, trash_batch_id = ?2, updated_at_ns = ?1
         WHERE deleted_at_ns IS NULL AND parent_session_id IN (
             SELECT session_id FROM sessions WHERE trash_batch_id = ?2
         )",
        params![now_ns, batch_id.as_str()],
    )
    .map_err(|err| map_op_err(&err))?;

    tx.commit().map_err(|err| map_op_err(&err))?;
    Ok(batch_id)
}

pub(super) fn restore_folder(
    conn: &mut Connection,
    cmd: &FolderRestore,
) -> Result<SessionFolder, SessionOpError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| map_op_err(&err))?;

    let folder = fetch_folder(&tx, &cmd.folder_id)?;
    if folder.deleted_at.is_none() {
        return Err(SessionOpError::InvalidOperation(
            "folder is not in trash".to_owned(),
        ));
    }

    let target_parent = match folder.parent_folder_id {
        Some(ref pid) => {
            let active: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM folders WHERE folder_id = ?1 AND deleted_at_ns IS NULL",
                    params![pid.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|err| map_op_err(&err))?;
            active.map(|_| pid.clone())
        }
        None => None,
    };

    ensure_unique_sibling_name(
        &tx,
        target_parent.as_ref(),
        &folder.name,
        Some(&cmd.folder_id),
    )?;

    let now_ns = ts_to_ns(now_timestamp());
    if let Some(ref bid) = folder.trash_batch_id {
        tx.execute(
            "UPDATE folders SET deleted_at_ns = NULL, trash_batch_id = NULL, updated_at_ns = ?1
             WHERE trash_batch_id = ?2",
            params![now_ns, bid.as_str()],
        )
        .map_err(|err| map_op_err(&err))?;
        tx.execute(
            "UPDATE sessions SET deleted_at_ns = NULL, trash_batch_id = NULL, updated_at_ns = ?1
             WHERE trash_batch_id = ?2",
            params![now_ns, bid.as_str()],
        )
        .map_err(|err| map_op_err(&err))?;
    }

    tx.execute(
        "UPDATE folders
         SET parent_folder_id = ?1, deleted_at_ns = NULL, trash_batch_id = NULL, updated_at_ns = ?2
         WHERE folder_id = ?3",
        params![
            target_parent.as_ref().map(FolderId::as_str),
            now_ns,
            cmd.folder_id.as_str()
        ],
    )
    .map_err(|err| map_op_err(&err))?;

    let updated = fetch_folder(&tx, &cmd.folder_id)?;
    tx.commit().map_err(|err| map_op_err(&err))?;
    Ok(updated)
}

pub(super) fn purge_folder(conn: &mut Connection, cmd: &FolderPurge) -> Result<(), SessionOpError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| map_op_err(&err))?;
    let folder = fetch_folder(&tx, &cmd.folder_id)?;
    if folder.deleted_at.is_none() {
        return Err(SessionOpError::NotInTrash);
    }

    // Foreign keys with ON DELETE CASCADE remove descendant folders, contained sessions,
    // child sub-sessions, runs, and history_items atomically.
    tx.execute(
        "DELETE FROM folders WHERE folder_id = ?1",
        params![cmd.folder_id.as_str()],
    )
    .map_err(|err| map_op_err(&err))?;
    tx.commit().map_err(|err| map_op_err(&err))?;
    Ok(())
}

fn fetch_folder(
    tx: &Transaction<'_>,
    folder_id: &FolderId,
) -> Result<SessionFolder, SessionOpError> {
    let sql = format!("SELECT {FOLDER_COLS} FROM folders WHERE folder_id = ?1");
    tx.query_row(&sql, params![folder_id.as_str()], decode_folder_row)
        .optional()
        .map_err(|err| map_op_err(&err))?
        .ok_or_else(|| SessionOpError::FolderNotFound(folder_id.clone()))
}

fn require_active_folder(
    tx: &Transaction<'_>,
    folder_id: &FolderId,
) -> Result<SessionFolder, SessionOpError> {
    let folder = fetch_folder(tx, folder_id)?;
    if folder.deleted_at.is_some() {
        return Err(SessionOpError::InvalidOperation(format!(
            "folder is in trash: {folder_id}"
        )));
    }
    Ok(folder)
}

fn ensure_unique_sibling_name(
    tx: &Transaction<'_>,
    parent_id: Option<&FolderId>,
    name: &str,
    exclude_id: Option<&FolderId>,
) -> Result<(), SessionOpError> {
    let exclude = exclude_id.map_or("", FolderId::as_str);
    let dup: Option<i64> = match parent_id {
        Some(pid) => tx
            .query_row(
                "SELECT 1 FROM folders
                 WHERE parent_folder_id = ?1 AND name = ?2 AND deleted_at_ns IS NULL AND folder_id != ?3
                 LIMIT 1",
                params![pid.as_str(), name, exclude],
                |row| row.get(0),
            )
            .optional(),
        None => tx
            .query_row(
                "SELECT 1 FROM folders
                 WHERE parent_folder_id IS NULL AND name = ?1 AND deleted_at_ns IS NULL AND folder_id != ?2
                 LIMIT 1",
                params![name, exclude],
                |row| row.get(0),
            )
            .optional(),
    }
    .map_err(|err| map_op_err(&err))?;

    if dup.is_some() {
        return Err(SessionOpError::DuplicateFolderName {
            name: name.to_owned(),
        });
    }
    Ok(())
}

fn is_descendant_or_self(
    tx: &Transaction<'_>,
    candidate_parent: &FolderId,
    ancestor: &FolderId,
) -> Result<bool, SessionOpError> {
    let mut cursor = Some(candidate_parent.clone());
    let mut visited = HashSet::new();
    while let Some(id) = cursor {
        if &id == ancestor {
            return Ok(true);
        }
        if !visited.insert(id.clone()) {
            return Ok(true);
        }
        let next_raw: Option<String> = tx
            .query_row(
                "SELECT parent_folder_id FROM folders WHERE folder_id = ?1",
                params![id.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|err| map_op_err(&err))?
            .flatten();
        cursor = next_raw
            .map(|s| FolderId::new(s).map_err(|e| SessionOpError::StorageError(e.to_string())))
            .transpose()?;
    }
    Ok(false)
}
