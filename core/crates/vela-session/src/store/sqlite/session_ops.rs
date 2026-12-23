//! `SQLite` persistence operations for session creation, loading, and paginated listing.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use vela_protocol::contracts::session::{
    HistoryEntry, ListScope, SessionCreate, SessionList, SessionLoad, SessionLoadResult,
    SessionMeta, SessionOpError,
};
use vela_protocol::contracts::session_folder::FolderFilter;
use vela_protocol::{FolderId, ProfileId, RunId, RunSummary, SessionId, SystemError};

use crate::store::guard::{next_session_id, now_timestamp, project_history_entries};

use super::codec::{
    decode_history_row, decode_run_row, decode_session_row, map_op_err, map_sys_err, ts_to_ns,
};

const SESSION_COLS: &str = "session_id, title, folder_id, root_session_id, parent_session_id, \
    parent_run_id, working_directory, default_profile_id, next_seq, created_at_ns, updated_at_ns, \
    deleted_at_ns, trash_batch_id, \
    EXISTS(SELECT 1 FROM session_owners o WHERE o.session_id = sessions.session_id \
           AND o.instance_id <> (SELECT id FROM temp.local_instance))";

pub(super) fn fetch_session_sys(
    conn: &Connection,
    session_id: &SessionId,
) -> Result<Option<SessionMeta>, SystemError> {
    let sql = format!("SELECT {SESSION_COLS} FROM sessions WHERE session_id = ?1");
    conn.query_row(&sql, params![session_id.as_str()], decode_session_row)
        .optional()
        .map_err(|err| map_sys_err(&err))
}

pub(super) fn fetch_session_op(
    conn: &Connection,
    session_id: &SessionId,
) -> Result<SessionMeta, SessionOpError> {
    let sql = format!("SELECT {SESSION_COLS} FROM sessions WHERE session_id = ?1");
    conn.query_row(&sql, params![session_id.as_str()], decode_session_row)
        .optional()
        .map_err(|err| map_op_err(&err))?
        .ok_or_else(|| SessionOpError::SessionNotFound(session_id.clone()))
}

pub(super) fn prepare_session(
    conn: &Connection,
    default_working_directory: &Path,
    cmd: SessionCreate,
    parent: Option<SessionMeta>,
) -> Result<SessionMeta, SystemError> {
    let session_id = next_session_id()?;
    let (root_session_id, working_directory, folder_id) =
        resolve_create_parent(conn, default_working_directory, &session_id, &cmd, parent)?;

    let now = now_timestamp();
    Ok(SessionMeta {
        busy_elsewhere: false,
        session_id: session_id.clone(),
        title: cmd.title,
        folder_id,
        root_session_id,
        parent_session_id: cmd.parent_session_id,
        parent_run_id: cmd.parent_run_id,
        working_directory,
        default_profile_id: cmd.default_profile_id,
        next_seq: 1,
        created_at: now,
        updated_at: now,
        deleted_at: None,
        trash_batch_id: None,
    })
}

fn resolve_create_parent(
    conn: &Connection,
    default_working_directory: &Path,
    session_id: &SessionId,
    cmd: &SessionCreate,
    parent: Option<SessionMeta>,
) -> Result<(SessionId, std::path::PathBuf, Option<FolderId>), SystemError> {
    if let Some(ref parent_id) = cmd.parent_session_id {
        let parent = parent
            .filter(|p| p.deleted_at.is_none())
            .ok_or_else(|| SystemError::SessionNotFound(parent_id.clone()))?;
        if parent.parent_session_id.is_some() {
            return Err(SystemError::StorageError(
                "nested sub-sessions are not allowed".to_owned(),
            ));
        }
        return Ok((parent.root_session_id, parent.working_directory, None));
    }

    if let Some(ref fid) = cmd.folder_id {
        require_active_folder(conn, fid)?;
    }

    let working_directory = cmd
        .working_directory
        .clone()
        .unwrap_or_else(|| default_working_directory.to_path_buf());
    Ok((session_id.clone(), working_directory, cmd.folder_id.clone()))
}

pub(super) fn require_active_folder(conn: &Connection, fid: &FolderId) -> Result<(), SystemError> {
    if !active_folder_exists(conn, fid)? {
        return Err(SystemError::StorageError(format!(
            "target folder not found or trashed: {fid}"
        )));
    }
    Ok(())
}

pub(super) fn active_folder_exists(conn: &Connection, fid: &FolderId) -> Result<bool, SystemError> {
    let active: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM folders WHERE folder_id = ?1 AND deleted_at_ns IS NULL",
            params![fid.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| map_sys_err(&err))?;
    Ok(active.is_some())
}

pub(super) fn insert_session_row(
    tx: &Transaction<'_>,
    meta: &SessionMeta,
    now_ns: i64,
) -> Result<(), SystemError> {
    let next_seq =
        i64::try_from(meta.next_seq).map_err(|err| SystemError::StorageError(err.to_string()))?;
    tx.execute(
        "INSERT INTO sessions (
            session_id, title, folder_id, root_session_id, parent_session_id, parent_run_id,
            working_directory, default_profile_id, next_seq, created_at_ns, updated_at_ns,
            deleted_at_ns, trash_batch_id
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL, NULL)",
        params![
            meta.session_id.as_str(),
            meta.title.as_deref(),
            meta.folder_id.as_ref().map(FolderId::as_str),
            meta.root_session_id.as_str(),
            meta.parent_session_id.as_ref().map(SessionId::as_str),
            meta.parent_run_id.as_ref().map(RunId::as_str),
            meta.working_directory.to_string_lossy().as_ref(),
            meta.default_profile_id.as_ref().map(ProfileId::as_str),
            next_seq,
            ts_to_ns(meta.created_at),
            now_ns,
        ],
    )
    .map_err(|err| map_sys_err(&err))?;
    Ok(())
}

pub(super) fn load_session(
    conn: &Connection,
    cmd: &SessionLoad,
) -> Result<SessionLoadResult, SystemError> {
    let snapshot = conn
        .unchecked_transaction()
        .map_err(|err| map_sys_err(&err))?;
    let conn = &snapshot;
    let meta = fetch_session_sys(conn, &cmd.session_id)?
        .filter(|m| cmd.include_trashed || m.deleted_at.is_none())
        .ok_or_else(|| SystemError::SessionNotFound(cmd.session_id.clone()))?;

    let latest_seq = meta.next_seq.saturating_sub(1);
    let latest_run = fetch_latest_run(conn, &cmd.session_id)?;
    let raw_entries = fetch_all_history(conn, &cmd.session_id)?;
    let entries = project_history_entries(raw_entries, cmd.view);

    let prompt = if cmd.view == vela_protocol::contracts::session::LoadView::Effective {
        conn.query_row(
            "SELECT payload_json FROM session_prompts WHERE session_id = ?1",
            params![cmd.session_id.as_str()],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|err| map_sys_err(&err))?
        .map(|data| serde_json::from_str(&data))
        .transpose()
        .map_err(|err| SystemError::StorageError(err.to_string()))?
    } else {
        None
    };
    Ok(SessionLoadResult {
        prompt,
        meta,
        latest_seq,
        latest_run,
        entries,
    })
}

fn fetch_latest_run(
    conn: &Connection,
    session_id: &SessionId,
) -> Result<Option<RunSummary>, SystemError> {
    conn.query_row(
        "SELECT run_id, session_id, parent_run_id, status, outcome_json, started_at_ns, finished_at_ns
         FROM runs WHERE session_id = ?1
         ORDER BY started_at_ns DESC, rowid DESC LIMIT 1",
        params![session_id.as_str()],
        decode_run_row,
    )
    .optional()
    .map_err(|err| map_sys_err(&err))
}

fn fetch_all_history(
    conn: &Connection,
    session_id: &SessionId,
) -> Result<Vec<HistoryEntry>, SystemError> {
    let mut stmt = conn
        .prepare(
            "SELECT seq, kind, payload_json FROM history_items
             WHERE session_id = ?1 ORDER BY seq ASC",
        )
        .map_err(|err| map_sys_err(&err))?;
    let rows = stmt
        .query_map(params![session_id.as_str()], decode_history_row)
        .map_err(|err| map_sys_err(&err))?;
    let mut entries = Vec::new();
    for row in rows {
        entries.push(row.map_err(|err| map_sys_err(&err))?);
    }
    Ok(entries)
}

pub(super) fn list_sessions(
    conn: &Connection,
    cmd: &SessionList,
) -> Result<Vec<SessionMeta>, SystemError> {
    let scope_clause = match cmd.scope {
        ListScope::Active => "deleted_at_ns IS NULL",
        ListScope::Trashed => "deleted_at_ns IS NOT NULL",
    };
    let sub_clause = if cmd.include_sub_sessions {
        ""
    } else {
        " AND parent_session_id IS NULL"
    };
    let folder_clause = match &cmd.folder_id {
        FolderFilter::All => "",
        FolderFilter::RootOnly => " AND folder_id IS NULL",
        FolderFilter::InFolder(_) => " AND folder_id = ?3",
    };
    let sql = format!(
        "SELECT {SESSION_COLS} FROM sessions
         WHERE {scope_clause}{sub_clause}{folder_clause}
         ORDER BY updated_at_ns DESC, created_at_ns DESC, session_id ASC
         LIMIT ?1 OFFSET ?2"
    );

    let limit = i64::try_from(cmd.limit).unwrap_or(i64::MAX);
    let offset = i64::try_from(cmd.offset).unwrap_or(i64::MAX);
    let mut stmt = conn.prepare(&sql).map_err(|err| map_sys_err(&err))?;
    let rows = match &cmd.folder_id {
        FolderFilter::InFolder(fid) => {
            stmt.query_map(params![limit, offset, fid.as_str()], decode_session_row)
        }
        FolderFilter::All | FolderFilter::RootOnly => {
            stmt.query_map(params![limit, offset], decode_session_row)
        }
    }
    .map_err(|err| map_sys_err(&err))?;

    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|err| map_sys_err(&err))?);
    }
    Ok(out)
}
