//! Thread-safe in-memory [`SessionStore`] implementation for unit and integration tests.

mod folder;
mod history;
mod session;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use vela_protocol::contracts::session::{
    HistoryEntry, SessionAppendUserMessage, SessionCommitStep, SessionCreate, SessionDelete,
    SessionFinishRun, SessionList, SessionLoad, SessionLoadResult, SessionMeta, SessionMove,
    SessionOpError, SessionPurge, SessionRename, SessionRestore, SessionSaveCompaction,
    SessionSaveMask,
};
use vela_protocol::contracts::session_folder::{
    FolderCreate, FolderDelete, FolderList, FolderMove, FolderPurge, FolderRename, FolderRestore,
    SessionFolder,
};
use vela_protocol::{FolderId, RunId, RunSummary, SessionId, StepIndex, SystemError, TrashBatchId};

use crate::metrics::StoreCounts;
use crate::store::{CommitStepResult, SessionReadStore, SessionStore, SessionTrashResult};

#[derive(Debug, Clone)]
pub(super) struct StoredSession {
    pub(super) prompt: Option<Arc<vela_protocol::contracts::context::SessionPrompt>>,
    pub(super) meta: SessionMeta,
    pub(super) history: Vec<HistoryEntry>,
    pub(super) step_positions: HashMap<(RunId, StepIndex), usize>,
    pub(super) runs: Vec<RunSummary>,
}

#[derive(Debug, Default)]
pub(super) struct InMemoryData {
    pub(super) folders: HashMap<FolderId, SessionFolder>,
    pub(super) sessions: HashMap<SessionId, StoredSession>,
}

impl InMemoryData {
    fn collect_counts(&self) -> StoreCounts {
        let mut active_sessions = 0usize;
        let mut trashed_sessions = 0usize;
        let mut total_history_items = 0u64;
        for ses in self.sessions.values() {
            if ses.history.is_empty() {
                continue;
            }
            if ses.meta.deleted_at.is_none() {
                active_sessions = active_sessions.saturating_add(1);
            } else {
                trashed_sessions = trashed_sessions.saturating_add(1);
            }
            total_history_items = total_history_items.saturating_add(ses.history.len() as u64);
        }
        let active_folders = self
            .folders
            .values()
            .filter(|f| f.deleted_at.is_none())
            .count();

        StoreCounts {
            active_sessions,
            trashed_sessions,
            active_folders,
            total_history_items,
            wal_size_bytes: 0,
        }
    }
}

/// In-memory [`SessionStore`] supporting concurrent readers via `RwLock`.
#[derive(Debug, Clone)]
pub(crate) struct InMemoryStore {
    data: Arc<RwLock<InMemoryData>>,
    default_working_directory: PathBuf,
}

impl InMemoryStore {
    pub(crate) fn new(default_working_directory: PathBuf) -> Self {
        Self {
            data: Arc::new(RwLock::new(InMemoryData::default())),
            default_working_directory,
        }
    }

    fn read_lock(&self) -> Result<std::sync::RwLockReadGuard<'_, InMemoryData>, SystemError> {
        self.data
            .read()
            .map_err(|_| SystemError::StorageError("in-memory store lock poisoned".to_owned()))
    }

    fn write_lock(&self) -> Result<std::sync::RwLockWriteGuard<'_, InMemoryData>, SystemError> {
        self.data
            .write()
            .map_err(|_| SystemError::StorageError("in-memory store lock poisoned".to_owned()))
    }

    fn read_lock_op(&self) -> Result<std::sync::RwLockReadGuard<'_, InMemoryData>, SessionOpError> {
        self.data
            .read()
            .map_err(|_| SessionOpError::StorageError("in-memory store lock poisoned".to_owned()))
    }

    fn write_lock_op(
        &self,
    ) -> Result<std::sync::RwLockWriteGuard<'_, InMemoryData>, SessionOpError> {
        self.data
            .write()
            .map_err(|_| SessionOpError::StorageError("in-memory store lock poisoned".to_owned()))
    }
}

/// Read-only handle sharing the underlying [`InMemoryData`].
#[derive(Debug, Clone)]
pub(crate) struct InMemoryReadStore {
    data: Arc<RwLock<InMemoryData>>,
}

impl SessionReadStore for InMemoryReadStore {
    fn load_session(&mut self, cmd: &SessionLoad) -> Result<SessionLoadResult, SystemError> {
        let guard = self
            .data
            .read()
            .map_err(|_| SystemError::StorageError("in-memory store lock poisoned".to_owned()))?;
        session::load_session(&guard, cmd)
    }

    fn list_sessions(&mut self, cmd: &SessionList) -> Result<Vec<SessionMeta>, SystemError> {
        let guard = self
            .data
            .read()
            .map_err(|_| SystemError::StorageError("in-memory store lock poisoned".to_owned()))?;
        Ok(session::list_sessions(&guard, cmd))
    }

    fn list_folders(&mut self, cmd: &FolderList) -> Result<Vec<SessionFolder>, SessionOpError> {
        let guard = self.data.read().map_err(|_| {
            SessionOpError::StorageError("in-memory store lock poisoned".to_owned())
        })?;
        Ok(folder::list_folders(&guard, cmd))
    }
}

impl SessionStore for InMemoryStore {
    fn open_reader(&self) -> Option<Box<dyn SessionReadStore>> {
        Some(Box::new(InMemoryReadStore {
            data: Arc::clone(&self.data),
        }))
    }

    fn collect_counts(&mut self) -> StoreCounts {
        self.data
            .read()
            .map_or_else(|_| StoreCounts::default(), |guard| guard.collect_counts())
    }

    fn create_session(&mut self, cmd: SessionCreate) -> Result<SessionMeta, SystemError> {
        let mut guard = self.write_lock()?;
        session::create_session(&mut guard, &self.default_working_directory, cmd)
    }

    fn load_session(&mut self, cmd: &SessionLoad) -> Result<SessionLoadResult, SystemError> {
        let guard = self.read_lock()?;
        session::load_session(&guard, cmd)
    }

    fn list_sessions(&mut self, cmd: &SessionList) -> Result<Vec<SessionMeta>, SystemError> {
        let guard = self.read_lock()?;
        Ok(session::list_sessions(&guard, cmd))
    }

    fn rename_session(&mut self, cmd: SessionRename) -> Result<SessionMeta, SessionOpError> {
        let mut guard = self.write_lock_op()?;
        session::rename_session(&mut guard, cmd)
    }

    fn move_session(&mut self, cmd: SessionMove) -> Result<SessionMeta, SessionOpError> {
        let mut guard = self.write_lock_op()?;
        session::move_session(&mut guard, cmd)
    }

    fn delete_session(&mut self, cmd: SessionDelete) -> Result<SessionTrashResult, SessionOpError> {
        let mut guard = self.write_lock_op()?;
        session::delete_session(&mut guard, cmd)
    }

    fn restore_session(&mut self, cmd: SessionRestore) -> Result<SessionMeta, SessionOpError> {
        let mut guard = self.write_lock_op()?;
        session::restore_session(&mut guard, cmd)
    }

    fn purge_session(&mut self, cmd: SessionPurge) -> Result<SessionTrashResult, SessionOpError> {
        let mut guard = self.write_lock_op()?;
        session::purge_session(&mut guard, cmd)
    }

    fn append_user_message(&mut self, cmd: SessionAppendUserMessage) -> Result<u64, SystemError> {
        let mut guard = self.write_lock()?;
        history::append_user_message(&mut guard, cmd)
    }

    fn commit_step(&mut self, cmd: SessionCommitStep) -> Result<CommitStepResult, SystemError> {
        let mut guard = self.write_lock()?;
        history::commit_step(&mut guard, cmd)
    }

    fn finish_run(&mut self, cmd: SessionFinishRun) -> Result<(), SystemError> {
        let mut guard = self.write_lock()?;
        history::finish_run(&mut guard, cmd)
    }

    fn save_prompt(
        &mut self,
        _run: Option<&vela_protocol::RunId>,
        cmd: vela_protocol::contracts::session::SessionSavePrompt,
    ) -> Result<(), SystemError> {
        let mut data = self.write_lock()?;
        let stored = data
            .sessions
            .get_mut(&cmd.session_id)
            .filter(|s| s.meta.deleted_at.is_none())
            .ok_or_else(|| SystemError::SessionNotFound(cmd.session_id.clone()))?;
        if stored.meta.next_seq.saturating_sub(1) != cmd.expected_seq {
            return Err(SystemError::StorageError("stale prompt checkpoint".into()));
        }
        stored.prompt = Some(cmd.prompt);
        Ok(())
    }

    fn save_mask(
        &mut self,
        _run: Option<&vela_protocol::RunId>,
        cmd: SessionSaveMask,
    ) -> Result<u64, SystemError> {
        let mut guard = self.write_lock()?;
        history::save_mask(&mut guard, &cmd)
    }

    fn save_compaction(
        &mut self,
        _run: Option<&vela_protocol::RunId>,
        cmd: SessionSaveCompaction,
    ) -> Result<u64, SystemError> {
        let mut guard = self.write_lock()?;
        history::save_compaction(&mut guard, cmd)
    }

    fn create_folder(&mut self, cmd: FolderCreate) -> Result<SessionFolder, SessionOpError> {
        let mut guard = self.write_lock_op()?;
        folder::create_folder(&mut guard, cmd)
    }

    fn rename_folder(&mut self, cmd: FolderRename) -> Result<SessionFolder, SessionOpError> {
        let mut guard = self.write_lock_op()?;
        folder::rename_folder(&mut guard, cmd)
    }

    fn move_folder(&mut self, cmd: FolderMove) -> Result<SessionFolder, SessionOpError> {
        let mut guard = self.write_lock_op()?;
        folder::move_folder(&mut guard, cmd)
    }

    fn list_folders(&mut self, cmd: &FolderList) -> Result<Vec<SessionFolder>, SessionOpError> {
        let guard = self.read_lock_op()?;
        Ok(folder::list_folders(&guard, cmd))
    }

    fn delete_folder(&mut self, cmd: FolderDelete) -> Result<TrashBatchId, SessionOpError> {
        let mut guard = self.write_lock_op()?;
        folder::delete_folder(&mut guard, &cmd)
    }

    fn restore_folder(&mut self, cmd: FolderRestore) -> Result<SessionFolder, SessionOpError> {
        let mut guard = self.write_lock_op()?;
        folder::restore_folder(&mut guard, cmd)
    }

    fn purge_folder(&mut self, cmd: FolderPurge) -> Result<(), SessionOpError> {
        let mut guard = self.write_lock_op()?;
        folder::purge_folder(&mut guard, &cmd)
    }
}
