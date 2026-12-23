//! Local machine liveness and durable, per-session write ownership.
//!
//! A slot file stays locked for the whole writer lifetime. Slots are reusable, so
//! file count follows peak concurrency, not the number of sessions or launches.
//! Never unlink these files while live: two paths to different inodes would split a lock.

use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension, Transaction, params};
use uuid::Uuid;
use vela_protocol::{RunId, SessionId, SystemError};

use super::codec::map_sys_err;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS session_owners (
    session_id TEXT PRIMARY KEY REFERENCES sessions(session_id) ON DELETE RESTRICT,
    run_id TEXT NOT NULL UNIQUE REFERENCES runs(run_id) ON DELETE RESTRICT,
    instance_id TEXT NOT NULL,
    slot INTEGER NOT NULL,
    pid INTEGER NOT NULL
);
CREATE TRIGGER IF NOT EXISTS protect_running_session
BEFORE UPDATE OF deleted_at_ns ON sessions
WHEN NEW.deleted_at_ns IS NOT NULL
 AND EXISTS(SELECT 1 FROM session_owners WHERE session_id = NEW.session_id)
BEGIN
    SELECT RAISE(ABORT, 'session is busy');
END;
";

pub(super) struct Instance {
    id: String,
    db: Option<PathBuf>,
    slot: u32,
    lock: Option<File>,
}

fn try_slot(db: &Path, slot: u32) -> std::io::Result<Option<File>> {
    let mut name = db.as_os_str().to_os_string();
    name.push(format!(".owner.{slot}.lock"));
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(name)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

fn lock_error(err: &std::io::Error) -> SystemError {
    SystemError::StorageError(format!("session instance lock: {err}"))
}

impl Instance {
    /// Called while the database's immediate migration transaction is held.
    pub(super) fn acquire(path: Option<&Path>) -> Result<Self, SystemError> {
        let mut instance = Self {
            id: Uuid::new_v4().to_string(),
            db: path
                .map(Path::canonicalize)
                .transpose()
                .map_err(|e| lock_error(&e))?,
            slot: 0,
            lock: None,
        };
        if let Some(db) = &instance.db {
            loop {
                if let Some(file) = try_slot(db, instance.slot).map_err(|e| lock_error(&e))? {
                    instance.lock = Some(file);
                    break;
                }
                instance.slot = instance
                    .slot
                    .checked_add(1)
                    .ok_or_else(|| SystemError::StorageError("no instance slots".into()))?;
            }
        }
        tracing::info!(instance = %instance.id, slot = instance.slot, pid = std::process::id(), "session writer ready");
        Ok(instance)
    }

    /// Connection-local identity lets the reader exclude this process's own runs.
    pub(super) fn identify(&self, conn: &rusqlite::Connection) -> Result<(), SystemError> {
        conn.execute(
            "CREATE TEMP TABLE local_instance AS SELECT ?1 AS id",
            [&self.id],
        )
        .map_err(|err| map_sys_err(&err))?;
        Ok(())
    }

    /// Remove only proven abandoned claims. A reused slot has a new UUID.
    /// Any IO error aborts recovery instead of treating a live writer as dead.
    pub(super) fn reap(&self, tx: &Transaction<'_>) -> Result<bool, SystemError> {
        let mut stmt = tx
            .prepare(
                "SELECT DISTINCT instance_id, slot FROM session_owners WHERE instance_id <> ?1",
            )
            .map_err(|err| map_sys_err(&err))?;
        let peers = stmt
            .query_map([&self.id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?))
            })
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|err| map_sys_err(&err))?;
        let mut changed = false;
        for (id, slot) in peers {
            if slot != self.slot
                && let Some(db) = &self.db
                && try_slot(db, slot).map_err(|e| lock_error(&e))?.is_none()
            {
                continue;
            }
            tx.execute("DELETE FROM session_owners WHERE instance_id = ?1", [&id])
                .map_err(|err| map_sys_err(&err))?;
            changed = true;
        }
        Ok(changed)
    }

    pub(super) fn claim(
        &self,
        tx: &Transaction<'_>,
        session: &SessionId,
        run: &RunId,
    ) -> Result<(), SystemError> {
        let n = tx
            .execute(
                "INSERT INTO session_owners(session_id, run_id, instance_id, slot, pid)
             VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(session_id) DO NOTHING",
                params![
                    session.as_str(),
                    run.as_str(),
                    self.id,
                    self.slot,
                    std::process::id()
                ],
            )
            .map_err(|err| map_sys_err(&err))?;
        if n == 0 {
            return Err(busy(session));
        }
        Ok(())
    }

    /// A traced run must still hold the exact claim. Untraced maintenance
    /// operations are allowed on idle sessions, never on a peer's active run.
    pub(super) fn check(
        &self,
        tx: &Transaction<'_>,
        session: &SessionId,
        run: Option<&RunId>,
    ) -> Result<(), SystemError> {
        let owner = tx
            .query_row(
                "SELECT instance_id, run_id FROM session_owners WHERE session_id = ?1",
                [session.as_str()],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|err| map_sys_err(&err))?;
        match owner {
            Some((id, active)) if id == self.id && run.is_none_or(|r| r.as_str() == active) => {
                Ok(())
            }
            None if run.is_none() => Ok(()),
            _ => Err(busy(session)),
        }
    }
}

fn busy(session: &SessionId) -> SystemError {
    SystemError::SessionBusy(format!(
        "session {session} is busy or this run no longer owns it"
    ))
}
