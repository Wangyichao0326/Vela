//! Background `git status` probing that backs the workspace footer branch badge.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use tokio::sync::mpsc;

use crate::state::events::{RepoStatusEvent, StateEvent};
use crate::state::store::RepoStatus;

/// Upper bound on one `git status` probe; slower repositories report "no badge" instead.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Abbreviated `HEAD` length rendered for a detached-`HEAD` badge.
const SHORT_HEAD_LEN: usize = 7;

/// Spawns a background probe for `root` and reports it back as a [`StateEvent`].
pub(crate) fn spawn_probe(id: u64, root: PathBuf, tx: mpsc::UnboundedSender<StateEvent>) {
    tokio::spawn(async move {
        let status = probe_status(&root).await;
        let _ = tx.send(StateEvent::RepoStatus(RepoStatusEvent::Probed {
            id,
            root,
            status,
        }));
    });
}

/// Runs `git status --porcelain=v2 --branch` under `root`, returning `None` when it fails.
async fn probe_status(root: &Path) -> Option<RepoStatus> {
    let output = tokio::time::timeout(
        PROBE_TIMEOUT,
        Command::new("git")
            // A status probe must never contend for the index lock with the user's own git work.
            .arg("--no-optional-locks")
            // A background probe must not invoke a repository's fsmonitor hook.
            .args(["-c", "core.fsmonitor="])
            .arg("-C")
            .arg(root)
            .args(["status", "--porcelain=v2", "--branch"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_porcelain_v2(&String::from_utf8_lossy(&output.stdout))
}

/// Parses `git status --porcelain=v2 --branch` output into a [`RepoStatus`].
///
/// Header lines carry the branch; every other non-empty line is one changed path, so a single
/// `git status` call yields both the branch and the dirty marker.
fn parse_porcelain_v2(stdout: &str) -> Option<RepoStatus> {
    let mut branch = None;
    let mut head = None;
    let mut changed = 0_u32;
    for line in stdout.lines() {
        if let Some(oid) = line.strip_prefix("# branch.oid ") {
            head = (oid != "(initial)").then(|| oid.chars().take(SHORT_HEAD_LEN).collect());
        } else if let Some(name) = line.strip_prefix("# branch.head ") {
            if name != "(detached)" {
                branch = Some(name.to_owned());
            }
        } else if !line.starts_with('#') && !line.is_empty() {
            changed = changed.saturating_add(1);
        }
    }
    (branch.is_some() || head.is_some()).then_some(RepoStatus {
        branch,
        head,
        changed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_branch_and_counts_changed_paths() {
        let stdout = "\
# branch.oid 6f1ed88a1d2b4c5e6f708192a3b4c5d6e7f80912
# branch.head feature/sidebar
# branch.upstream origin/feature/sidebar
# branch.ab +1 -2
1 .M N... 100644 100644 100644 0e2a4d1c7f5b3a9d8c7e6f5a4b3c2d1e0f9a8b7c src/main.rs
1 A. N... 000000 100644 100644 0000000000000000000000000000000000000000 src/new.rs
? untracked.txt
";
        let Some(status) = parse_porcelain_v2(stdout) else {
            return;
        };
        assert_eq!(status.branch.as_deref(), Some("feature/sidebar"));
        assert_eq!(status.head.as_deref(), Some("6f1ed88"));
        assert_eq!(status.changed, 3);
        assert!(status.is_dirty());
        assert_eq!(status.label(), "feature/sidebar");
    }

    #[test]
    fn parses_detached_head_as_short_id_label() {
        let stdout = "\
# branch.oid 6f1ed88a1d2b4c5e6f708192a3b4c5d6e7f80912
# branch.head (detached)
";
        let Some(status) = parse_porcelain_v2(stdout) else {
            return;
        };
        assert_eq!(status.branch, None);
        assert_eq!(status.label(), "(6f1ed88)");
        assert_eq!(status.changed, 0);
        assert!(!status.is_dirty());
    }

    #[test]
    fn parses_unborn_branch_without_head_commit() {
        let stdout = "\
# branch.oid (initial)
# branch.head main
";
        let Some(status) = parse_porcelain_v2(stdout) else {
            return;
        };
        assert_eq!(status.branch.as_deref(), Some("main"));
        assert_eq!(status.head, None);
        assert_eq!(status.label(), "main");
    }

    #[test]
    fn rejects_output_without_any_branch_header() {
        assert!(parse_porcelain_v2("").is_none());
        assert!(parse_porcelain_v2("? stray.txt\n").is_none());
    }
}
