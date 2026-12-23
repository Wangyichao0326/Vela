//! Storage port trait (`SessionStore`) and pluggable backend implementations.

pub(crate) mod guard;
pub(crate) mod memory;
pub(crate) mod sqlite;

use vela_protocol::contracts::session::{
    SessionAppendUserMessage, SessionCommitStep, SessionCreate, SessionDelete, SessionFinishRun,
    SessionList, SessionLoad, SessionLoadResult, SessionMeta, SessionMove, SessionOpError,
    SessionPurge, SessionRename, SessionRestore, SessionSaveCompaction, SessionSaveMask,
};
use vela_protocol::contracts::session_folder::{
    FolderCreate, FolderDelete, FolderList, FolderMove, FolderPurge, FolderRename, FolderRestore,
    SessionFolder,
};
use vela_protocol::{SessionId, StepStatus, SystemError, TrashBatchId};

use crate::metrics::StoreCounts;

/// Outcome returned by [`SessionStore::commit_step`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommitStepResult {
    pub(crate) seq: u64,
    pub(crate) root_session_id: SessionId,
    pub(crate) final_status: Option<StepStatus>,
}

/// Outcome returned by [`SessionStore::delete_session`] and [`SessionStore::purge_session`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionTrashResult {
    pub(crate) affected_sessions: Vec<SessionId>,
}

/// Read-only query interface allowing concurrent WAL reads alongside single-writer transactions.
pub(crate) trait SessionReadStore: Send {
    fn load_session(&mut self, cmd: &SessionLoad) -> Result<SessionLoadResult, SystemError>;
    fn list_sessions(&mut self, cmd: &SessionList) -> Result<Vec<SessionMeta>, SystemError>;
    fn list_folders(&mut self, cmd: &FolderList) -> Result<Vec<SessionFolder>, SessionOpError>;
}

/// Persistence abstraction separating `Session` bus handlers from concrete storage engines.
pub(crate) trait SessionStore: Send + 'static {
    /// Reconcile owners that exited while this instance remained open.
    fn recover_abandoned(&mut self) -> Result<(), SystemError> {
        Ok(())
    }

    /// Opens an independent read-only handle when the backend supports concurrent reads.
    fn open_reader(&self) -> Option<Box<dyn SessionReadStore>>;

    /// Computes up-to-date scale counters for [`crate::metrics::SessionMetrics`].
    fn collect_counts(&mut self) -> StoreCounts;

    // -- Session lifecycle & metadata --
    fn create_session(&mut self, cmd: SessionCreate) -> Result<SessionMeta, SystemError>;
    fn load_session(&mut self, cmd: &SessionLoad) -> Result<SessionLoadResult, SystemError>;
    fn list_sessions(&mut self, cmd: &SessionList) -> Result<Vec<SessionMeta>, SystemError>;
    fn rename_session(&mut self, cmd: SessionRename) -> Result<SessionMeta, SessionOpError>;
    fn move_session(&mut self, cmd: SessionMove) -> Result<SessionMeta, SessionOpError>;
    fn delete_session(&mut self, cmd: SessionDelete) -> Result<SessionTrashResult, SessionOpError>;
    fn restore_session(&mut self, cmd: SessionRestore) -> Result<SessionMeta, SessionOpError>;
    fn purge_session(&mut self, cmd: SessionPurge) -> Result<SessionTrashResult, SessionOpError>;

    // -- Append-only history & step commits --
    fn append_user_message(&mut self, cmd: SessionAppendUserMessage) -> Result<u64, SystemError>;
    fn commit_step(&mut self, cmd: SessionCommitStep) -> Result<CommitStepResult, SystemError>;
    fn finish_run(&mut self, cmd: SessionFinishRun) -> Result<(), SystemError>;
    fn save_prompt(
        &mut self,
        run: Option<&vela_protocol::RunId>,
        cmd: vela_protocol::contracts::session::SessionSavePrompt,
    ) -> Result<(), SystemError>;
    fn save_mask(
        &mut self,
        run: Option<&vela_protocol::RunId>,
        cmd: SessionSaveMask,
    ) -> Result<u64, SystemError>;
    fn save_compaction(
        &mut self,
        run: Option<&vela_protocol::RunId>,
        cmd: SessionSaveCompaction,
    ) -> Result<u64, SystemError>;

    // -- Folder hierarchy --
    fn create_folder(&mut self, cmd: FolderCreate) -> Result<SessionFolder, SessionOpError>;
    fn rename_folder(&mut self, cmd: FolderRename) -> Result<SessionFolder, SessionOpError>;
    fn move_folder(&mut self, cmd: FolderMove) -> Result<SessionFolder, SessionOpError>;
    fn list_folders(&mut self, cmd: &FolderList) -> Result<Vec<SessionFolder>, SessionOpError>;
    fn delete_folder(&mut self, cmd: FolderDelete) -> Result<TrashBatchId, SessionOpError>;
    fn restore_folder(&mut self, cmd: FolderRestore) -> Result<SessionFolder, SessionOpError>;
    fn purge_folder(&mut self, cmd: FolderPurge) -> Result<(), SessionOpError>;
}
