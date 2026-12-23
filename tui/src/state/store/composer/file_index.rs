//! Cached `.gitignore`-aware working-directory file index backing `@` inline completion.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::state::config_sync::MAX_WORKING_DIRECTORY_FILE_RESULTS;
use crate::state::events::WorkingDirectoryFileEntry;
use crate::state::fuzzy::FileMatcher;

use super::completion::CompletionItem;

/// Reuse window for a cached index before a background refresh is requested.
pub const FILE_INDEX_TTL: Duration = Duration::from_secs(10);

/// File index cached for the active working directory.
///
/// Entries are immutable once built and shared through [`Arc`], so cloning the store (which
/// [`super::super::AppStore`] change tracking does per event) stays a refcount bump instead of a
/// deep copy of every path.
#[derive(Debug, Clone, Default)]
pub struct WorkingDirectoryFileIndex {
    root: Option<PathBuf>,
    entries: Arc<Vec<WorkingDirectoryFileEntry>>,
    scanned_at: Option<Instant>,
    refresh_in_flight: Option<PathBuf>,
}

impl WorkingDirectoryFileIndex {
    /// Returns `true` when a scan must run for `root` before `now`.
    ///
    /// A scan already in flight for the same root suppresses duplicate walks, so holding a key
    /// never stacks filesystem work.
    #[must_use]
    pub fn needs_refresh(&self, root: &Path, now: Instant) -> bool {
        if self.refresh_in_flight.as_deref() == Some(root) {
            return false;
        }
        match (self.root.as_deref(), self.scanned_at) {
            (Some(cached), Some(at)) if cached == root => {
                now.saturating_duration_since(at) >= FILE_INDEX_TTL
            }
            _ => true,
        }
    }

    /// Records that a scan for `root` is in flight.
    pub fn mark_refresh_in_flight(&mut self, root: &Path) {
        self.refresh_in_flight = Some(root.to_path_buf());
    }

    /// Clears the in-flight marker for `root` when its scan result is discarded.
    ///
    /// Without this, a scan that lands after the working directory changed would pin
    /// [`Self::needs_refresh`] to `false` forever, leaving the popup permanently empty once the
    /// user returns to that root.
    pub fn abandon_refresh(&mut self, root: &Path) {
        if self.refresh_in_flight.as_deref() == Some(root) {
            self.refresh_in_flight = None;
        }
    }

    /// Replaces the cache with a freshly scanned entry list for `root`.
    ///
    /// Entries are sorted once here so ranking ties break deterministically without re-sorting
    /// the whole set on every keystroke.
    pub fn store(
        &mut self,
        root: PathBuf,
        mut entries: Vec<WorkingDirectoryFileEntry>,
        now: Instant,
    ) {
        entries.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
        self.root = Some(root);
        self.entries = Arc::new(entries);
        self.scanned_at = Some(now);
        self.refresh_in_flight = None;
    }

    /// Returns the best `MAX_WORKING_DIRECTORY_FILE_RESULTS` candidates for `query` under `root`.
    ///
    /// Candidates cached for a different working directory are never surfaced, so a stale index can
    /// not leak paths from another project. Filtering and ranking are pure in-memory work, so a
    /// keystroke no longer pays for a filesystem walk.
    #[must_use]
    pub fn complete(&self, root: &Path, query: &str) -> Vec<CompletionItem> {
        if self.root.as_deref() != Some(root) {
            return Vec::new();
        }
        let query = query.trim();
        if query.is_empty() {
            // An empty query browses the stored path order rather than nucleo's uniform score.
            return self
                .entries
                .iter()
                .take(MAX_WORKING_DIRECTORY_FILE_RESULTS)
                .map(item_of)
                .collect();
        }
        let mut matcher = FileMatcher::new(query);
        let mut scored: Vec<(u32, &WorkingDirectoryFileEntry)> = self
            .entries
            .iter()
            .filter_map(|entry| {
                matcher
                    .score(&entry.relative_path)
                    .map(|score| (score, entry))
            })
            .collect();
        // nucleo ranks by score alone and leaves ties to the caller. fzf's default
        // `--tiebreak=length` is what keeps a popup from reshuffling on equal scores, so prefer
        // the shorter path and fall back to lexical order to make the ordering total.
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.relative_path.len().cmp(&b.1.relative_path.len()))
                .then_with(|| a.1.relative_path.cmp(&b.1.relative_path))
        });
        scored.truncate(MAX_WORKING_DIRECTORY_FILE_RESULTS);
        scored
            .into_iter()
            .map(|(_, entry)| item_of(entry))
            .collect()
    }
}

fn item_of(entry: &WorkingDirectoryFileEntry) -> CompletionItem {
    CompletionItem::FilePath {
        relative_path: entry.relative_path.clone(),
        is_dir: entry.is_dir,
    }
}

impl PartialEq for WorkingDirectoryFileIndex {
    fn eq(&self, other: &Self) -> bool {
        self.root == other.root
            && self.scanned_at == other.scanned_at
            && self.refresh_in_flight == other.refresh_in_flight
            && (Arc::ptr_eq(&self.entries, &other.entries) || self.entries == other.entries)
    }
}

impl Eq for WorkingDirectoryFileIndex {}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "/ws";

    fn entry(path: &str, is_dir: bool) -> WorkingDirectoryFileEntry {
        WorkingDirectoryFileEntry {
            relative_path: path.to_owned(),
            is_dir,
        }
    }

    fn index_of(paths: &[&str]) -> WorkingDirectoryFileIndex {
        let mut index = WorkingDirectoryFileIndex::default();
        index.store(
            PathBuf::from(ROOT),
            paths.iter().map(|path| entry(path, false)).collect(),
            Instant::now(),
        );
        index
    }

    /// Builds two indexes from the same timestamp so equality reflects entries, not clocks.
    fn index_pair(
        left: &[&str],
        right: &[&str],
    ) -> (WorkingDirectoryFileIndex, WorkingDirectoryFileIndex) {
        let now = Instant::now();
        let mut a = WorkingDirectoryFileIndex::default();
        a.store(
            PathBuf::from(ROOT),
            left.iter().map(|path| entry(path, false)).collect(),
            now,
        );
        let mut b = WorkingDirectoryFileIndex::default();
        b.store(
            PathBuf::from(ROOT),
            right.iter().map(|path| entry(path, false)).collect(),
            now,
        );
        (a, b)
    }

    fn paths(items: &[CompletionItem]) -> Vec<String> {
        items
            .iter()
            .map(|item| match item {
                CompletionItem::FilePath { relative_path, .. } => relative_path.clone(),
                _ => String::new(),
            })
            .collect()
    }

    #[test]
    fn empty_query_lists_entries_in_path_order() {
        let index = index_of(&["tui/Cargo.toml", "core/lib.rs"]);
        assert_eq!(
            paths(&index.complete(Path::new(ROOT), "")),
            ["core/lib.rs", "tui/Cargo.toml"]
        );
    }

    #[test]
    fn fuzzy_query_prefers_basename_over_scattered_matches() {
        let index = index_of(&[
            "core/src/marked/index.rs",
            "core/crates/vela-model/src/main.rs",
        ]);
        let items = index.complete(Path::new(ROOT), "main");
        assert_eq!(
            paths(&items).first().map(String::as_str),
            Some("core/crates/vela-model/src/main.rs")
        );
    }

    #[test]
    fn equal_scores_break_ties_toward_the_shorter_path() {
        // nucleo scores both basename matches identically; only the tie-break separates them.
        let index = index_of(&["core/crates/vela-model/src/main.rs", "main.rs"]);
        let items = index.complete(Path::new(ROOT), "main");
        assert_eq!(
            paths(&items),
            ["main.rs", "core/crates/vela-model/src/main.rs"]
        );
    }

    #[test]
    fn suppresses_entries_cached_for_another_working_directory() {
        let index = index_of(&["src/main.rs"]);
        assert_eq!(index.complete(Path::new(ROOT), "main").len(), 1);
        assert_eq!(index.complete(Path::new("/other"), "main").len(), 0);
    }

    #[test]
    fn refresh_policy_reuses_fresh_cache_and_dedupes_in_flight_scans() {
        let root = Path::new(ROOT);
        let now = Instant::now();
        let mut index = WorkingDirectoryFileIndex::default();
        assert!(index.needs_refresh(root, now));

        index.mark_refresh_in_flight(root);
        assert!(!index.needs_refresh(root, now));

        index.store(root.to_path_buf(), vec![entry("a.rs", false)], now);
        assert!(!index.needs_refresh(root, now));
        assert!(index.needs_refresh(Path::new("/other"), now));
        assert!(index.needs_refresh(root, now + FILE_INDEX_TTL));
    }

    #[test]
    fn abandoned_refresh_reallows_a_scan_for_that_root() {
        let root = Path::new(ROOT);
        let now = Instant::now();
        let mut index = WorkingDirectoryFileIndex::default();
        index.mark_refresh_in_flight(root);
        assert!(!index.needs_refresh(root, now));

        index.abandon_refresh(Path::new("/other"));
        assert!(
            !index.needs_refresh(root, now),
            "unrelated root must not clear"
        );

        index.abandon_refresh(root);
        assert!(index.needs_refresh(root, now));
    }

    #[test]
    fn equality_short_circuits_on_shared_entries() {
        let index = index_of(&["src/main.rs"]);
        let clone = index.clone();
        assert_eq!(index, clone);

        let (same, same_again) = index_pair(&["src/main.rs"], &["src/main.rs"]);
        assert_eq!(same, same_again);
        let (left, right) = index_pair(&["src/main.rs"], &["src/lib.rs"]);
        assert_ne!(left, right);
    }
}
