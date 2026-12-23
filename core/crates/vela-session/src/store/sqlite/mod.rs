//! `SQLite`-backed [`SessionStore`] with WAL concurrency, cascade deletes, and startup reconciliation.

mod codec;
mod drafts;
mod folder_ops;
mod history_ops;
mod outcome_codec;
mod ownership;
mod reconcile;
mod session_mutations;
mod session_ops;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use vela_protocol::contracts::session::{
    SessionAppendUserMessage, SessionCommitStep, SessionCreate, SessionDelete, SessionFinishRun,
    SessionList, SessionLoad, SessionLoadResult, SessionMeta, SessionMove, SessionOpError,
    SessionPurge, SessionRename, SessionRestore, SessionSaveCompaction, SessionSaveMask,
};
use vela_protocol::contracts::session_folder::{
    FolderCreate, FolderDelete, FolderList, FolderMove, FolderPurge, FolderRename, FolderRestore,
    SessionFolder,
};
use vela_protocol::{SystemError, TrashBatchId};

use crate::config::SessionSyncMode;
use crate::metrics::StoreCounts;
use crate::store::{CommitStepResult, SessionReadStore, SessionStore, SessionTrashResult};

use codec::map_sys_err;

const SCHEMA_SQL: &str = r"
CREATE TABLE IF NOT EXISTS folders (
    folder_id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    parent_folder_id TEXT NULL REFERENCES folders(folder_id) ON DELETE CASCADE,
    created_at_ns INTEGER NOT NULL,
    updated_at_ns INTEGER NOT NULL,
    deleted_at_ns INTEGER NULL,
    trash_batch_id TEXT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_folders_active_root_name
    ON folders(name) WHERE parent_folder_id IS NULL AND deleted_at_ns IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS idx_folders_active_child_name
    ON folders(parent_folder_id, name) WHERE parent_folder_id IS NOT NULL AND deleted_at_ns IS NULL;
CREATE INDEX IF NOT EXISTS idx_folders_parent_deleted
    ON folders(deleted_at_ns, parent_folder_id, name);

CREATE TABLE IF NOT EXISTS sessions (
    session_id TEXT PRIMARY KEY,
    title TEXT NULL,
    folder_id TEXT NULL REFERENCES folders(folder_id) ON DELETE CASCADE,
    root_session_id TEXT NOT NULL,
    parent_session_id TEXT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    parent_run_id TEXT NULL,
    working_directory TEXT NOT NULL,
    default_profile_id TEXT NULL,
    next_seq INTEGER NOT NULL,
    created_at_ns INTEGER NOT NULL,
    updated_at_ns INTEGER NOT NULL,
    deleted_at_ns INTEGER NULL,
    trash_batch_id TEXT NULL
);
CREATE INDEX IF NOT EXISTS idx_sessions_list
    ON sessions(deleted_at_ns, folder_id, updated_at_ns DESC);
CREATE INDEX IF NOT EXISTS idx_sessions_parent
    ON sessions(parent_session_id);

CREATE TABLE IF NOT EXISTS session_prompts (
    session_id TEXT PRIMARY KEY REFERENCES sessions(session_id) ON DELETE CASCADE,
    payload_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS runs (
    run_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    parent_run_id TEXT NULL,
    status TEXT NOT NULL,
    outcome_json TEXT NULL,
    started_at_ns INTEGER NOT NULL,
    finished_at_ns INTEGER NULL
);
CREATE INDEX IF NOT EXISTS idx_runs_session_started
    ON runs(session_id, started_at_ns DESC);

CREATE TABLE IF NOT EXISTS history_items (
    session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    kind TEXT NOT NULL,
    run_id TEXT NULL,
    step_index INTEGER NULL,
    payload_json TEXT NOT NULL,
    created_at_ns INTEGER NOT NULL,
    PRIMARY KEY (session_id, seq)
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_history_step_upsert
    ON history_items(session_id, run_id, step_index)
    WHERE run_id IS NOT NULL AND step_index IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_history_unfinished
    ON history_items(kind) WHERE json_extract(payload_json, '$.status') = 'InProgress';
";

/// `SQLite` persistence backend owned exclusively by the single-writer IO thread.
pub(crate) struct SqliteStore {
    conn: Connection,
    db_path: Option<PathBuf>,
    instance: ownership::Instance,
    failed_finishes: std::collections::HashSet<vela_protocol::RunId>,
    default_working_directory: PathBuf,
    drafts: Arc<drafts::SessionDrafts>,
}

/// Independent read-only `SQLite` connection used for concurrent WAL queries.
pub(crate) struct SqliteReadStore {
    conn: Connection,
    drafts: Arc<drafts::SessionDrafts>,
}

impl SqliteStore {
    /// Opens (or creates) the `SQLite` database, enables WAL + foreign keys, initializes schema,
    /// and performs startup crash reconciliation.
    pub(crate) fn open(
        db_path: Option<&Path>,
        sync_mode: SessionSyncMode,
        default_working_directory: PathBuf,
    ) -> Result<Self, SystemError> {
        let mut conn = if let Some(path) = db_path {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)
                    .map_err(|err| SystemError::StorageError(err.to_string()))?;
            }
            Connection::open(path).map_err(|err| map_sys_err(&err))?
        } else {
            Connection::open_in_memory().map_err(|err| map_sys_err(&err))?
        };

        configure_writer_connection(&conn, sync_mode)?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|err| map_sys_err(&err))?;
        tx.execute_batch(SCHEMA_SQL)
            .map_err(|err| map_sys_err(&err))?;
        tx.execute_batch(ownership::SCHEMA)
            .map_err(|err| map_sys_err(&err))?;
        let instance = ownership::Instance::acquire(db_path)?;
        instance.identify(&tx)?;
        reconcile::reconcile(&tx, &instance, true)?;
        tx.commit().map_err(|err| map_sys_err(&err))?;

        Ok(Self {
            failed_finishes: std::collections::HashSet::new(),
            instance,
            conn,
            db_path: db_path.map(Path::to_path_buf),
            default_working_directory,
            drafts: Arc::default(),
        })
    }
}

fn configure_writer_connection(
    conn: &Connection,
    sync_mode: SessionSyncMode,
) -> Result<(), SystemError> {
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|err| map_sys_err(&err))?;
    // Two first launches can race to switch a new database into WAL mode.
    // SQLite can fail the lock upgrade immediately despite busy_timeout.
    let start = std::time::Instant::now();
    loop {
        match conn.pragma_update(None, "journal_mode", "WAL") {
            Ok(()) => break,
            Err(err)
                if err.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                    && start.elapsed() < Duration::from_secs(4) =>
            {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) => return Err(map_sys_err(&err)),
        }
    }
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(|err| map_sys_err(&err))?;
    let sync_str = match sync_mode {
        SessionSyncMode::Normal => "NORMAL",
        SessionSyncMode::Full => "FULL",
    };
    conn.pragma_update(None, "synchronous", sync_str)
        .map_err(|err| map_sys_err(&err))?;
    Ok(())
}

impl SessionReadStore for SqliteReadStore {
    fn load_session(&mut self, cmd: &SessionLoad) -> Result<SessionLoadResult, SystemError> {
        self.drafts.load(&self.conn, cmd)
    }

    fn list_sessions(&mut self, cmd: &SessionList) -> Result<Vec<SessionMeta>, SystemError> {
        session_ops::list_sessions(&self.conn, cmd)
    }

    fn list_folders(&mut self, cmd: &FolderList) -> Result<Vec<SessionFolder>, SessionOpError> {
        folder_ops::list_folders(&self.conn, cmd)
    }
}

impl SessionStore for SqliteStore {
    fn recover_abandoned(&mut self) -> Result<(), SystemError> {
        reconcile::maintenance(self)
    }

    fn open_reader(&self) -> Option<Box<dyn SessionReadStore>> {
        let path = self.db_path.as_ref()?;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags).ok()?;
        let _ = conn.busy_timeout(Duration::from_secs(5));
        let _ = conn.pragma_update(None, "foreign_keys", "ON");
        self.instance.identify(&conn).ok()?;
        let _ = conn.pragma_update(None, "query_only", "ON");
        Some(Box::new(SqliteReadStore {
            conn,
            drafts: Arc::clone(&self.drafts),
        }))
    }

    fn collect_counts(&mut self) -> StoreCounts {
        let active_sessions = count_query(
            &self.conn,
            "SELECT COUNT(*) FROM sessions WHERE deleted_at_ns IS NULL",
        );
        let trashed_sessions = count_query(
            &self.conn,
            "SELECT COUNT(*) FROM sessions WHERE deleted_at_ns IS NOT NULL",
        );
        let active_folders = count_query(
            &self.conn,
            "SELECT COUNT(*) FROM folders WHERE deleted_at_ns IS NULL",
        );
        let total_history_items =
            count_query(&self.conn, "SELECT COUNT(*) FROM history_items") as u64;
        let wal_size_bytes = self.db_path.as_deref().map_or(0, wal_file_bytes);

        StoreCounts {
            active_sessions,
            trashed_sessions,
            active_folders,
            total_history_items,
            wal_size_bytes,
        }
    }

    fn create_session(&mut self, cmd: SessionCreate) -> Result<SessionMeta, SystemError> {
        self.drafts
            .create(&self.conn, &self.default_working_directory, cmd)
    }

    fn load_session(&mut self, cmd: &SessionLoad) -> Result<SessionLoadResult, SystemError> {
        self.drafts.load(&self.conn, cmd)
    }

    fn list_sessions(&mut self, cmd: &SessionList) -> Result<Vec<SessionMeta>, SystemError> {
        session_ops::list_sessions(&self.conn, cmd)
    }

    fn rename_session(&mut self, cmd: SessionRename) -> Result<SessionMeta, SessionOpError> {
        if let Some(meta) = self.drafts.rename(&cmd)? {
            return Ok(meta);
        }
        session_mutations::rename_session(&mut self.conn, &cmd)
    }

    fn move_session(&mut self, cmd: SessionMove) -> Result<SessionMeta, SessionOpError> {
        if let Some(meta) = self.drafts.move_session(&self.conn, &cmd)? {
            return Ok(meta);
        }
        session_mutations::move_session(&mut self.conn, &cmd)
    }

    fn delete_session(&mut self, cmd: SessionDelete) -> Result<SessionTrashResult, SessionOpError> {
        if let Some(deleted) = self.drafts.discard(&cmd.session_id)? {
            return Ok(deleted);
        }
        session_mutations::delete_session(&mut self.conn, cmd)
    }

    fn restore_session(&mut self, cmd: SessionRestore) -> Result<SessionMeta, SessionOpError> {
        session_mutations::restore_session(&mut self.conn, &cmd)
    }

    fn purge_session(&mut self, cmd: SessionPurge) -> Result<SessionTrashResult, SessionOpError> {
        session_mutations::purge_session(&mut self.conn, cmd)
    }

    fn append_user_message(&mut self, cmd: SessionAppendUserMessage) -> Result<u64, SystemError> {
        self.drafts
            .append_user_message(&mut self.conn, &self.instance, cmd)
    }

    fn commit_step(&mut self, cmd: SessionCommitStep) -> Result<CommitStepResult, SystemError> {
        history_ops::commit_step(&mut self.conn, &self.instance, &cmd)
    }

    fn finish_run(&mut self, cmd: SessionFinishRun) -> Result<(), SystemError> {
        let result = history_ops::finish_run(&mut self.conn, &self.instance, &cmd);
        if matches!(result, Err(SystemError::StorageError(_))) {
            // The orchestrator stops this run even when its final write failed.
            self.failed_finishes.insert(cmd.run_id);
        }
        result
    }

    fn save_prompt(
        &mut self,
        run: Option<&vela_protocol::RunId>,
        cmd: vela_protocol::contracts::session::SessionSavePrompt,
    ) -> Result<(), SystemError> {
        let data = serde_json::to_string(&cmd.prompt)
            .map_err(|err| SystemError::StorageError(err.to_string()))?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|err| map_sys_err(&err))?;
        self.instance.check(&tx, &cmd.session_id, run)?;
        let rows = tx
            .execute(
                "INSERT INTO session_prompts(session_id, payload_json)
             SELECT session_id, ?1 FROM sessions WHERE session_id = ?2
             AND next_seq - 1 = ?3 AND deleted_at_ns IS NULL
             ON CONFLICT(session_id) DO UPDATE SET payload_json = excluded.payload_json",
                rusqlite::params![
                    data,
                    cmd.session_id.as_str(),
                    i64::try_from(cmd.expected_seq)
                        .map_err(|err| SystemError::StorageError(err.to_string()))?
                ],
            )
            .map_err(|err| map_sys_err(&err))?;
        if rows != 1 {
            return Err(SystemError::StorageError("stale prompt checkpoint".into()));
        }
        tx.commit().map_err(|err| map_sys_err(&err))
    }

    fn save_mask(
        &mut self,
        run: Option<&vela_protocol::RunId>,
        cmd: SessionSaveMask,
    ) -> Result<u64, SystemError> {
        history_ops::save_mask(&mut self.conn, &self.instance, run, &cmd)
    }

    fn save_compaction(
        &mut self,
        run: Option<&vela_protocol::RunId>,
        cmd: SessionSaveCompaction,
    ) -> Result<u64, SystemError> {
        history_ops::save_compaction(&mut self.conn, &self.instance, run, cmd)
    }

    fn create_folder(&mut self, cmd: FolderCreate) -> Result<SessionFolder, SessionOpError> {
        folder_ops::create_folder(&mut self.conn, cmd)
    }

    fn rename_folder(&mut self, cmd: FolderRename) -> Result<SessionFolder, SessionOpError> {
        folder_ops::rename_folder(&mut self.conn, &cmd)
    }

    fn move_folder(&mut self, cmd: FolderMove) -> Result<SessionFolder, SessionOpError> {
        folder_ops::move_folder(&mut self.conn, &cmd)
    }

    fn list_folders(&mut self, cmd: &FolderList) -> Result<Vec<SessionFolder>, SessionOpError> {
        folder_ops::list_folders(&self.conn, cmd)
    }

    fn delete_folder(&mut self, cmd: FolderDelete) -> Result<TrashBatchId, SessionOpError> {
        folder_ops::delete_folder(&mut self.conn, &cmd)
    }

    fn restore_folder(&mut self, cmd: FolderRestore) -> Result<SessionFolder, SessionOpError> {
        folder_ops::restore_folder(&mut self.conn, &cmd)
    }

    fn purge_folder(&mut self, cmd: FolderPurge) -> Result<(), SessionOpError> {
        folder_ops::purge_folder(&mut self.conn, &cmd)
    }
}

fn count_query(conn: &Connection, sql: &str) -> usize {
    let raw: i64 = conn.query_row(sql, [], |row| row.get(0)).unwrap_or(0);
    usize::try_from(raw.max(0)).unwrap_or(0)
}

fn wal_file_bytes(db_path: &Path) -> u64 {
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_path = PathBuf::from(wal_os);
    std::fs::metadata(wal_path).map_or(0, |meta| meta.len())
}
