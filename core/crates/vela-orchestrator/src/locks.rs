//! Per-session concurrency gate (`PendingInit` / `Active` / `Deleting`) owned by the main loop.

use std::collections::HashMap;

use vela_protocol::{RunId, SessionId};

/// Exclusive lock state for a single session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SessionLockState {
    /// Validation in flight during `RunStart` before a `RunId` is allocated.
    PendingInit { generation: u64 },
    /// Active run currently driving this session.
    Active {
        run_id: RunId,
        root_session_id: SessionId,
        parent_session_id: Option<SessionId>,
    },
    /// Exclusive soft-delete gate held during `SessionTrash` or `FolderTrash`.
    Deleting,
}

/// Pure in-memory session lock table enforcing one active run or delete gate per session.
#[derive(Debug, Default)]
pub(crate) struct SessionLocks {
    entries: HashMap<SessionId, SessionLockState>,
}

impl SessionLocks {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Checks whether `session_id` is unlocked and reserves a `PendingInit` placeholder.
    pub(crate) fn try_acquire_pending(
        &mut self,
        session_id: &SessionId,
        generation: u64,
    ) -> Result<(), &'static str> {
        if let Some(existing) = self.entries.get(session_id) {
            return Err(lock_busy_label(existing));
        }
        self.entries.insert(
            session_id.clone(),
            SessionLockState::PendingInit { generation },
        );
        Ok(())
    }

    /// Transitions a `PendingInit` lock to `Active` once validation succeeds and a `RunId` is issued.
    pub(crate) fn promote_to_active(
        &mut self,
        session_id: &SessionId,
        run_id: RunId,
        root_session_id: SessionId,
        parent_session_id: Option<SessionId>,
    ) {
        self.entries.insert(
            session_id.clone(),
            SessionLockState::Active {
                run_id,
                root_session_id,
                parent_session_id,
            },
        );
    }

    /// Acquires an exclusive `Deleting` lock for `session_id` only if neither it nor any active
    /// child sub-session under the same `root_session_id` is currently busy.
    pub(crate) fn try_acquire_deleting_for_session(
        &mut self,
        session_id: &SessionId,
    ) -> Result<(), &'static str> {
        if let Some(existing) = self.entries.get(session_id) {
            return Err(lock_busy_label(existing));
        }
        for (locked_sid, state) in &self.entries {
            if let SessionLockState::Active {
                root_session_id,
                parent_session_id,
                ..
            } = state
                && (root_session_id == session_id || parent_session_id.as_ref() == Some(session_id))
            {
                let _ = locked_sid;
                return Err("active child sub-session");
            }
        }
        self.entries
            .insert(session_id.clone(), SessionLockState::Deleting);
        Ok(())
    }

    /// Atomically checks that none of `session_ids` are locked (nor have active child sub-sessions)
    /// and marks all of them `Deleting`.
    pub(crate) fn try_acquire_deleting_batch(
        &mut self,
        session_ids: &[SessionId],
    ) -> Result<(), &'static str> {
        for sid in session_ids {
            if let Some(existing) = self.entries.get(sid) {
                return Err(lock_busy_label(existing));
            }
            for state in self.entries.values() {
                if let SessionLockState::Active {
                    root_session_id,
                    parent_session_id,
                    ..
                } = state
                    && (root_session_id == sid || parent_session_id.as_ref() == Some(sid))
                {
                    return Err("active child sub-session");
                }
            }
        }
        for sid in session_ids {
            self.entries.insert(sid.clone(), SessionLockState::Deleting);
        }
        Ok(())
    }

    /// Releases the lock only if it still holds the expected `PendingInit` generation.
    pub(crate) fn release_pending_if_matches(
        &mut self,
        session_id: &SessionId,
        generation: u64,
    ) -> bool {
        let matches = matches!(
            self.entries.get(session_id),
            Some(SessionLockState::PendingInit { generation: g }) if *g == generation
        );
        if matches {
            self.entries.remove(session_id);
        }
        matches
    }

    /// Releases an `Active` lock only if it belongs to `run_id`.
    pub(crate) fn release_active_if_matches(&mut self, session_id: &SessionId, run_id: &RunId) {
        let matches = matches!(
            self.entries.get(session_id),
            Some(SessionLockState::Active { run_id: r, .. }) if r == run_id
        );
        if matches {
            self.entries.remove(session_id);
        }
    }

    /// Releases a `Deleting` lock for `session_id`.
    pub(crate) fn release_deleting(&mut self, session_id: &SessionId) {
        if matches!(
            self.entries.get(session_id),
            Some(SessionLockState::Deleting)
        ) {
            self.entries.remove(session_id);
        }
    }

    /// Releases a batch of `Deleting` locks.
    pub(crate) fn release_deleting_batch(&mut self, session_ids: &[SessionId]) {
        for sid in session_ids {
            self.release_deleting(sid);
        }
    }

    #[cfg(test)]
    pub(crate) fn is_locked(&self, session_id: &SessionId) -> bool {
        self.entries.contains_key(session_id)
    }
}

const fn lock_busy_label(state: &SessionLockState) -> &'static str {
    match state {
        SessionLockState::PendingInit { .. } => "pending initialization",
        SessionLockState::Active { .. } => "active run in progress",
        SessionLockState::Deleting => "session deletion in progress",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_promotion_and_release_enforce_ownership() {
        let mut locks = SessionLocks::new();
        let sid = |s: &str| SessionId::new(s).unwrap_or_else(|e| unreachable!("{e}"));
        let rid = |s: &str| RunId::new(s).unwrap_or_else(|e| unreachable!("{e}"));
        let s1 = sid("s-1");
        let r1 = rid("r-1");
        let r2 = rid("r-2");

        assert!(locks.try_acquire_pending(&s1, 1).is_ok());
        assert!(locks.try_acquire_pending(&s1, 2).is_err());
        assert!(!locks.release_pending_if_matches(&s1, 2));
        locks.promote_to_active(&s1, r1.clone(), s1.clone(), None);
        assert!(locks.try_acquire_deleting_for_session(&s1).is_err());

        locks.release_active_if_matches(&s1, &r2);
        assert!(locks.is_locked(&s1));
        locks.release_active_if_matches(&s1, &r1);
        assert!(!locks.is_locked(&s1));
    }

    #[test]
    fn deleting_root_blocked_by_active_child_session() {
        let mut locks = SessionLocks::new();
        let sid = |s: &str| SessionId::new(s).unwrap_or_else(|e| unreachable!("{e}"));
        let root = sid("root");
        let child = sid("child");
        let r_child = RunId::new("r-child").unwrap_or_else(|e| unreachable!("{e}"));

        locks.promote_to_active(&child, r_child.clone(), root.clone(), Some(root.clone()));
        assert!(locks.try_acquire_deleting_for_session(&root).is_err());

        locks.release_active_if_matches(&child, &r_child);
        assert!(locks.try_acquire_deleting_for_session(&root).is_ok());
        locks.release_deleting(&root);
        assert!(!locks.is_locked(&root));
    }
}
