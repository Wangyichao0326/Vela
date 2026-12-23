//! Session lifecycle, listing, loading, and trash operations for [`super::InMemoryStore`].

use std::collections::HashMap;
use std::path::Path;

use vela_protocol::contracts::session::{
    ListScope, SessionCreate, SessionDelete, SessionList, SessionLoad, SessionLoadResult,
    SessionMeta, SessionMove, SessionOpError, SessionPurge, SessionRename, SessionRestore,
};
use vela_protocol::contracts::session_folder::FolderFilter;
use vela_protocol::{FolderId, SessionId, SystemError};

use crate::store::SessionTrashResult;
use crate::store::guard::{next_session_id, now_timestamp, project_history_entries};

use super::{InMemoryData, StoredSession};

pub(super) fn create_session(
    data: &mut InMemoryData,
    default_working_directory: &Path,
    cmd: SessionCreate,
) -> Result<SessionMeta, SystemError> {
    let (root_session_id, working_directory, folder_id, session_id) =
        resolve_create_fields(data, default_working_directory, &cmd)?;

    let now = now_timestamp();
    let meta = SessionMeta {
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
    };

    data.sessions.insert(
        session_id,
        StoredSession {
            prompt: None,
            meta: meta.clone(),
            history: Vec::new(),
            step_positions: HashMap::new(),
            runs: Vec::new(),
        },
    );
    Ok(meta)
}

fn resolve_create_fields(
    data: &InMemoryData,
    default_working_directory: &Path,
    cmd: &SessionCreate,
) -> Result<(SessionId, std::path::PathBuf, Option<FolderId>, SessionId), SystemError> {
    let session_id = next_session_id()?;
    if let Some(ref parent_id) = cmd.parent_session_id {
        let parent = data
            .sessions
            .get(parent_id)
            .filter(|s| s.meta.deleted_at.is_none())
            .ok_or_else(|| SystemError::SessionNotFound(parent_id.clone()))?;
        if parent.meta.parent_session_id.is_some() {
            return Err(SystemError::StorageError(
                "nested sub-sessions are not allowed".to_owned(),
            ));
        }
        return Ok((
            parent.meta.root_session_id.clone(),
            parent.meta.working_directory.clone(),
            None,
            session_id,
        ));
    }

    if let Some(ref fid) = cmd.folder_id {
        let folder_active = data
            .folders
            .get(fid)
            .is_some_and(|folder| folder.deleted_at.is_none());
        if !folder_active {
            return Err(SystemError::StorageError(format!(
                "target folder not found or trashed: {fid}"
            )));
        }
    }

    let working_directory = cmd
        .working_directory
        .clone()
        .unwrap_or_else(|| default_working_directory.to_path_buf());
    Ok((
        session_id.clone(),
        working_directory,
        cmd.folder_id.clone(),
        session_id,
    ))
}

pub(super) fn load_session(
    data: &InMemoryData,
    cmd: &SessionLoad,
) -> Result<SessionLoadResult, SystemError> {
    let stored = data
        .sessions
        .get(&cmd.session_id)
        .filter(|s| cmd.include_trashed || s.meta.deleted_at.is_none())
        .ok_or_else(|| SystemError::SessionNotFound(cmd.session_id.clone()))?;

    let latest_seq = stored.meta.next_seq.saturating_sub(1);
    let latest_run = stored.runs.last().cloned();
    let entries = project_history_entries(stored.history.clone(), cmd.view);

    Ok(SessionLoadResult {
        prompt: if cmd.view == vela_protocol::contracts::session::LoadView::Effective {
            stored.prompt.clone()
        } else {
            None
        },
        meta: stored.meta.clone(),
        latest_seq,
        latest_run,
        entries,
    })
}

pub(super) fn list_sessions(data: &InMemoryData, cmd: &SessionList) -> Vec<SessionMeta> {
    let mut items: Vec<SessionMeta> = data
        .sessions
        .values()
        .filter(|s| !s.history.is_empty())
        .filter(|s| match cmd.scope {
            ListScope::Active => s.meta.deleted_at.is_none(),
            ListScope::Trashed => s.meta.deleted_at.is_some(),
        })
        .filter(|s| cmd.include_sub_sessions || s.meta.parent_session_id.is_none())
        .filter(|s| match &cmd.folder_id {
            FolderFilter::All => true,
            FolderFilter::RootOnly => s.meta.folder_id.is_none(),
            FolderFilter::InFolder(fid) => s.meta.folder_id.as_ref() == Some(fid),
        })
        .map(|s| s.meta.clone())
        .collect();

    items.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });

    items.into_iter().skip(cmd.offset).take(cmd.limit).collect()
}

pub(super) fn rename_session(
    data: &mut InMemoryData,
    cmd: SessionRename,
) -> Result<SessionMeta, SessionOpError> {
    let stored = data
        .sessions
        .get_mut(&cmd.session_id)
        .ok_or_else(|| SessionOpError::SessionNotFound(cmd.session_id.clone()))?;
    if stored.meta.deleted_at.is_some() {
        return Err(SessionOpError::InvalidOperation(
            "cannot rename trashed session".to_owned(),
        ));
    }
    stored.meta.title = Some(cmd.title);
    stored.meta.updated_at = now_timestamp();
    Ok(stored.meta.clone())
}

pub(super) fn move_session(
    data: &mut InMemoryData,
    cmd: SessionMove,
) -> Result<SessionMeta, SessionOpError> {
    if let Some(ref fid) = cmd.target_folder_id {
        let folder = data
            .folders
            .get(fid)
            .ok_or_else(|| SessionOpError::FolderNotFound(fid.clone()))?;
        if folder.deleted_at.is_some() {
            return Err(SessionOpError::InvalidOperation(
                "cannot move session into trashed folder".to_owned(),
            ));
        }
    }

    let stored = data
        .sessions
        .get_mut(&cmd.session_id)
        .ok_or_else(|| SessionOpError::SessionNotFound(cmd.session_id.clone()))?;
    if stored.meta.deleted_at.is_some() {
        return Err(SessionOpError::InvalidOperation(
            "cannot move trashed session".to_owned(),
        ));
    }
    if stored.meta.parent_session_id.is_some() {
        return Err(SessionOpError::InvalidOperation(
            "cannot move child sub-session".to_owned(),
        ));
    }
    stored.meta.folder_id = cmd.target_folder_id;
    stored.meta.updated_at = now_timestamp();
    Ok(stored.meta.clone())
}

pub(super) fn delete_session(
    data: &mut InMemoryData,
    cmd: SessionDelete,
) -> Result<SessionTrashResult, SessionOpError> {
    let target = data
        .sessions
        .get(&cmd.session_id)
        .ok_or_else(|| SessionOpError::SessionNotFound(cmd.session_id.clone()))?;
    if target.meta.deleted_at.is_some() {
        return Err(SessionOpError::InvalidOperation(
            "session is already in trash".to_owned(),
        ));
    }

    if target.history.is_empty() {
        let mut affected_sessions = vec![cmd.session_id.clone()];
        data.sessions.retain(|id, session| {
            if session.meta.parent_session_id.as_ref() == Some(&cmd.session_id) {
                affected_sessions.push(id.clone());
                false
            } else {
                id != &cmd.session_id
            }
        });
        return Ok(SessionTrashResult { affected_sessions });
    }

    let now = now_timestamp();
    let child_ids: Vec<SessionId> = data
        .sessions
        .values()
        .filter(|s| {
            s.meta.parent_session_id.as_ref() == Some(&cmd.session_id)
                && s.meta.deleted_at.is_none()
        })
        .map(|s| s.meta.session_id.clone())
        .collect();

    let mut affected = Vec::with_capacity(1 + child_ids.len());
    if let Some(parent) = data.sessions.get_mut(&cmd.session_id) {
        parent.meta.deleted_at = Some(now);
        parent.meta.trash_batch_id = None;
        parent.meta.updated_at = now;
        affected.push(cmd.session_id);
    }
    for cid in child_ids {
        if let Some(child) = data.sessions.get_mut(&cid) {
            child.meta.deleted_at = Some(now);
            child.meta.trash_batch_id = None;
            child.meta.updated_at = now;
            affected.push(cid);
        }
    }

    Ok(SessionTrashResult {
        affected_sessions: affected,
    })
}

pub(super) fn restore_session(
    data: &mut InMemoryData,
    cmd: SessionRestore,
) -> Result<SessionMeta, SessionOpError> {
    let folder_fallback = {
        let target = data
            .sessions
            .get(&cmd.session_id)
            .ok_or_else(|| SessionOpError::SessionNotFound(cmd.session_id.clone()))?;
        if target.meta.deleted_at.is_none() {
            return Err(SessionOpError::InvalidOperation(
                "session is not in trash".to_owned(),
            ));
        }
        target
            .meta
            .folder_id
            .as_ref()
            .is_some_and(|fid| data.folders.get(fid).is_none_or(|f| f.deleted_at.is_some()))
    };

    let stored = data
        .sessions
        .get_mut(&cmd.session_id)
        .ok_or(SessionOpError::SessionNotFound(cmd.session_id))?;
    if folder_fallback {
        stored.meta.folder_id = None;
    }
    stored.meta.deleted_at = None;
    stored.meta.trash_batch_id = None;
    stored.meta.updated_at = now_timestamp();
    Ok(stored.meta.clone())
}

pub(super) fn purge_session(
    data: &mut InMemoryData,
    cmd: SessionPurge,
) -> Result<SessionTrashResult, SessionOpError> {
    let target = data
        .sessions
        .get(&cmd.session_id)
        .ok_or_else(|| SessionOpError::SessionNotFound(cmd.session_id.clone()))?;
    if target.meta.deleted_at.is_none() {
        return Err(SessionOpError::NotInTrash);
    }

    let child_ids: Vec<SessionId> = data
        .sessions
        .values()
        .filter(|s| s.meta.parent_session_id.as_ref() == Some(&cmd.session_id))
        .map(|s| s.meta.session_id.clone())
        .collect();

    let mut affected = Vec::with_capacity(1 + child_ids.len());
    data.sessions.remove(&cmd.session_id);
    affected.push(cmd.session_id);
    for cid in child_ids {
        data.sessions.remove(&cid);
        affected.push(cid);
    }

    Ok(SessionTrashResult {
        affected_sessions: affected,
    })
}

pub(super) fn active_session_mut<'a>(
    data: &'a mut InMemoryData,
    session_id: &SessionId,
) -> Result<&'a mut StoredSession, SystemError> {
    data.sessions
        .get_mut(session_id)
        .filter(|s| s.meta.deleted_at.is_none())
        .ok_or_else(|| SystemError::SessionNotFound(session_id.clone()))
}

pub(super) fn committed_session_mut<'a>(
    data: &'a mut InMemoryData,
    session_id: &SessionId,
) -> Result<&'a mut StoredSession, SystemError> {
    let stored = active_session_mut(data, session_id)?;
    if stored.history.is_empty() {
        return Err(SystemError::SessionNotFound(session_id.clone()));
    }
    Ok(stored)
}
