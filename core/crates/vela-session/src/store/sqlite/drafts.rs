//! Session metadata held in memory until the first user message is committed.

use std::collections::HashMap;
use std::path::Path;
use std::sync::RwLock;

use rusqlite::Connection;
use vela_protocol::contracts::session::{
    SessionAppendUserMessage, SessionCreate, SessionLoad, SessionLoadResult, SessionMeta,
    SessionMove, SessionOpError, SessionRename,
};
use vela_protocol::{SessionId, SystemError};

use crate::store::SessionTrashResult;
use crate::store::guard::now_timestamp;

use super::{history_ops, session_mutations, session_ops};

#[derive(Default)]
pub(super) struct SessionDrafts(RwLock<HashMap<SessionId, SessionMeta>>);

impl SessionDrafts {
    pub(super) fn create(
        &self,
        conn: &Connection,
        working_directory: &Path,
        cmd: SessionCreate,
    ) -> Result<SessionMeta, SystemError> {
        let mut drafts = self.0.write().map_err(lock_error)?;
        let parent = match &cmd.parent_session_id {
            Some(id) => find_parent(conn, &drafts, id)?,
            None => None,
        };
        let meta = session_ops::prepare_session(conn, working_directory, cmd, parent)?;
        drafts.insert(meta.session_id.clone(), meta.clone());
        Ok(meta)
    }

    pub(super) fn load(
        &self,
        conn: &Connection,
        cmd: &SessionLoad,
    ) -> Result<SessionLoadResult, SystemError> {
        let drafts = self.0.read().map_err(lock_error)?;
        if let Some(meta) = drafts.get(&cmd.session_id) {
            if let Some(folder_id) = &meta.folder_id
                && !session_ops::active_folder_exists(conn, folder_id)?
            {
                return Err(SystemError::SessionNotFound(cmd.session_id.clone()));
            }
            if let Some(parent_id) = &meta.parent_session_id
                && find_parent(conn, &drafts, parent_id)?.is_none()
            {
                return Err(SystemError::SessionNotFound(cmd.session_id.clone()));
            }
            return Ok(SessionLoadResult {
                prompt: None,
                meta: meta.clone(),
                latest_seq: 0,
                latest_run: None,
                entries: Vec::new(),
            });
        }
        drop(drafts);
        session_ops::load_session(conn, cmd)
    }

    pub(super) fn append_user_message(
        &self,
        conn: &mut Connection,
        instance: &super::ownership::Instance,
        cmd: SessionAppendUserMessage,
    ) -> Result<u64, SystemError> {
        let mut drafts = self.0.write().map_err(lock_error)?;
        let session_id = cmd.session_id.clone();
        let Some(meta) = drafts.get(&session_id) else {
            drop(drafts);
            return history_ops::append_user_message(conn, instance, cmd, None);
        };
        let seq = history_ops::append_user_message(conn, instance, cmd, Some(meta))?;
        drafts.remove(&session_id);
        Ok(seq)
    }

    pub(super) fn rename(
        &self,
        cmd: &SessionRename,
    ) -> Result<Option<SessionMeta>, SessionOpError> {
        let mut drafts = self.0.write().map_err(op_lock_error)?;
        let Some(meta) = drafts.get_mut(&cmd.session_id) else {
            return Ok(None);
        };
        meta.title = Some(cmd.title.clone());
        meta.updated_at = now_timestamp();
        Ok(Some(meta.clone()))
    }

    pub(super) fn move_session(
        &self,
        conn: &Connection,
        cmd: &SessionMove,
    ) -> Result<Option<SessionMeta>, SessionOpError> {
        let mut drafts = self.0.write().map_err(op_lock_error)?;
        let Some(meta) = drafts.get_mut(&cmd.session_id) else {
            return Ok(None);
        };
        session_mutations::validate_move_target(conn, cmd.target_folder_id.as_ref())?;
        session_mutations::validate_movable(meta)?;
        meta.folder_id.clone_from(&cmd.target_folder_id);
        meta.updated_at = now_timestamp();
        Ok(Some(meta.clone()))
    }

    pub(super) fn discard(
        &self,
        id: &SessionId,
    ) -> Result<Option<SessionTrashResult>, SessionOpError> {
        let mut drafts = self.0.write().map_err(op_lock_error)?;
        if drafts.remove(id).is_none() {
            return Ok(None);
        }
        let mut affected_sessions = vec![id.clone()];
        drafts.retain(|child_id, meta| {
            if meta.parent_session_id.as_ref() == Some(id) {
                affected_sessions.push(child_id.clone());
                false
            } else {
                true
            }
        });
        Ok(Some(SessionTrashResult { affected_sessions }))
    }
}

fn find_parent(
    conn: &Connection,
    drafts: &HashMap<SessionId, SessionMeta>,
    id: &SessionId,
) -> Result<Option<SessionMeta>, SystemError> {
    if let Some(meta) = drafts.get(id) {
        if let Some(folder_id) = &meta.folder_id
            && !session_ops::active_folder_exists(conn, folder_id)?
        {
            return Ok(None);
        }
        return Ok(Some(meta.clone()));
    }
    Ok(session_ops::fetch_session_sys(conn, id)?.filter(|meta| meta.deleted_at.is_none()))
}

fn lock_error<T>(_: std::sync::PoisonError<T>) -> SystemError {
    SystemError::StorageError("session draft lock poisoned".to_owned())
}

fn op_lock_error<T>(_: std::sync::PoisonError<T>) -> SessionOpError {
    SessionOpError::StorageError("session draft lock poisoned".to_owned())
}
