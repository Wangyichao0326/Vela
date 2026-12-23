//! Cached `git` work-tree status backing the workspace footer badge.

use std::path::{Path, PathBuf};

/// Branch and working-tree state of the repository containing a working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoStatus {
    /// Current branch name; `None` when `HEAD` is detached.
    pub branch: Option<String>,
    /// Abbreviated `HEAD` commit id, when the repository already has a commit.
    pub head: Option<String>,
    /// Files with staged, unstaged, unmerged, or untracked changes.
    pub changed: u32,
}

impl RepoStatus {
    /// Returns `true` when the work tree carries uncommitted changes.
    #[must_use]
    pub const fn is_dirty(&self) -> bool {
        self.changed > 0
    }

    /// Returns the footer label: the branch name, or `(short-head)` for a detached `HEAD`.
    #[must_use]
    pub fn label(&self) -> String {
        if let Some(branch) = &self.branch {
            return branch.clone();
        }
        self.head
            .as_ref()
            .map_or_else(|| "HEAD".to_owned(), |head| format!("({head})"))
    }
}

/// Probe cache for the `git` status of the effective working directory.
///
/// The cache is keyed by directory: a status probed for another root is never surfaced, so
/// switching workspaces or `cd`-ing through the inline shell cannot leak a stale branch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoStatusSlice {
    /// Directory the cached `status` was probed for.
    path: Option<PathBuf>,
    /// Probed status, if Git could read a work tree.
    status: Option<RepoStatus>,
    /// Directory and request ID of the most recently scheduled probe.
    in_flight: Option<(PathBuf, u64)>,
    next_probe_id: u64,
    /// The cached status may no longer match the work tree and must be re-probed.
    stale: bool,
}

impl RepoStatusSlice {
    /// Reserves a request ID when `root` needs a probe.
    ///
    /// A probe already running for the same root suppresses duplicates, so key repeat or a
    /// streaming run cannot stack `git` subprocesses.
    #[must_use]
    pub fn start_probe(&mut self, root: &Path) -> Option<u64> {
        match &self.in_flight {
            Some((pending_root, _)) if pending_root == root => return None,
            None if !self.stale && self.path.as_deref() == Some(root) => return None,
            _ => {}
        }
        let id = self.next_probe_id;
        self.next_probe_id = id.wrapping_add(1);
        self.in_flight = Some((root.to_path_buf(), id));
        self.stale = false;
        Some(id)
    }

    /// Applies the latest probe result for `root` unless it was invalidated in flight.
    pub fn finish_probe(&mut self, id: u64, root: PathBuf, status: Option<RepoStatus>) {
        if !matches!(&self.in_flight, Some((pending_root, pending_id)) if *pending_id == id && *pending_root == root)
        {
            return;
        }
        self.in_flight = None;
        if !self.stale {
            self.path = Some(root);
            self.status = status;
        }
    }

    /// Marks the cached status as outdated after a command that may mutate the repository.
    pub fn invalidate(&mut self) {
        self.stale = true;
    }

    /// Returns the cached status only when it was probed for `root`.
    #[must_use]
    pub fn status_for(&self, root: &Path) -> Option<&RepoStatus> {
        self.path
            .as_deref()
            .filter(|path| *path == root)
            .and(self.status.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "/repo";

    fn status(branch: &str, changed: u32) -> RepoStatus {
        RepoStatus {
            branch: Some(branch.to_owned()),
            head: Some("abc1234".to_owned()),
            changed,
        }
    }

    #[test]
    fn probes_uncached_roots_and_dedupes_the_in_flight_one() -> Result<(), &'static str> {
        let root = Path::new(ROOT);
        let mut slice = RepoStatusSlice::default();
        let id = slice
            .start_probe(root)
            .ok_or("uncached root needs a probe")?;
        assert_eq!(slice.start_probe(root), None);

        slice.finish_probe(id, root.to_path_buf(), Some(status("main", 2)));
        assert_eq!(slice.start_probe(root), None);
        assert!(slice.start_probe(Path::new("/other")).is_some());
        Ok(())
    }

    #[test]
    fn invalidation_during_flight_reprobes_and_keeps_the_displayed_status()
    -> Result<(), &'static str> {
        let root = Path::new(ROOT);
        let mut slice = RepoStatusSlice::default();
        let id = slice.start_probe(root).ok_or("initial probe")?;
        let displayed = status("main", 0);
        slice.finish_probe(id, root.to_path_buf(), Some(displayed.clone()));
        slice.invalidate();
        let refresh = slice
            .start_probe(root)
            .ok_or("refresh after invalidation")?;
        slice.invalidate();
        assert_eq!(slice.start_probe(root), None);
        slice.finish_probe(refresh, root.to_path_buf(), None);
        assert_eq!(slice.status_for(root), Some(&displayed));

        let retry = slice.start_probe(root).ok_or("follow-up probe")?;
        slice.finish_probe(retry, root.to_path_buf(), Some(status("main", 1)));
        assert_eq!(slice.start_probe(root), None);
        assert!(slice.status_for(root).is_some_and(RepoStatus::is_dirty));
        Ok(())
    }

    #[test]
    fn ignores_out_of_order_results_when_switching_back_to_the_same_root()
    -> Result<(), &'static str> {
        let root = Path::new(ROOT);
        let other = Path::new("/other");
        let mut slice = RepoStatusSlice::default();
        let first = slice.start_probe(root).ok_or("first root probe")?;
        let other_id = slice.start_probe(other).ok_or("other root probe")?;
        let latest = slice.start_probe(root).ok_or("new probe for first root")?;

        slice.finish_probe(other_id, other.to_path_buf(), Some(status("other", 0)));
        assert_eq!(slice.start_probe(root), None);
        let fresh = status("new", 1);
        slice.finish_probe(latest, root.to_path_buf(), Some(fresh.clone()));
        slice.finish_probe(first, root.to_path_buf(), Some(status("old", 0)));
        assert_eq!(slice.status_for(root), Some(&fresh));
        assert_eq!(slice.start_probe(root), None);
        Ok(())
    }

    #[test]
    fn cached_status_never_leaks_across_roots_or_not_repo_results() -> Result<(), &'static str> {
        let root = Path::new(ROOT);
        let other = Path::new("/other");
        let mut slice = RepoStatusSlice::default();
        let id = slice.start_probe(root).ok_or("initial probe")?;
        slice.finish_probe(id, root.to_path_buf(), Some(status("main", 0)));
        assert_eq!(
            slice.status_for(root).map(RepoStatus::label),
            Some("main".to_owned())
        );
        assert!(slice.status_for(other).is_none());

        let other_id = slice.start_probe(other).ok_or("other root probe")?;
        slice.finish_probe(other_id, other.to_path_buf(), None);
        assert!(slice.status_for(other).is_none());
        assert!(slice.status_for(root).is_none());
        assert_eq!(slice.start_probe(other), None);
        Ok(())
    }

    #[test]
    fn labels_fall_back_to_short_head_then_plain_head() {
        assert_eq!(status("main", 0).label(), "main");
        let detached = RepoStatus {
            branch: None,
            head: Some("abc1234".to_owned()),
            changed: 0,
        };
        assert_eq!(detached.label(), "(abc1234)");
        let unborn = RepoStatus {
            branch: None,
            head: None,
            changed: 0,
        };
        assert_eq!(unborn.label(), "HEAD");
        assert!(!unborn.is_dirty());
        assert!(status("main", 1).is_dirty());
    }
}
