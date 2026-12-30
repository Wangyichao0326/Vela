//! Inject changes at authorization boundaries without timing assumptions.
use super::*;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use vela_protocol::contracts::filesystem::{
    CompileFilesystem, FileStamp, FilesystemResources, FilesystemScope,
};
use vela_protocol::{
    PolicyMode, RunId, SessionId, StepIndex, ToolArguments, ToolCall, ToolCallId, ToolFilter,
    TraceContext,
};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const SALT: [u8; 16] = [42; 16];

fn lease(root: &Path, ops: &Value) -> TestResult<FilesystemLease> {
    let trace = TraceContext::new()
        .with_run_id(RunId::new("run")?)
        .with_session_id(SessionId::new("session")?)
        .with_step_index(StepIndex::FIRST);
    let plan = super::super::compile_filesystem(
        &trace,
        CompileFilesystem {
            call: ToolCall {
                id: ToolCallId::new("test")?,
                name: "edit".into(),
                arguments: ToolArguments::Valid(json!({"ops":ops})),
            },
            scope: FilesystemScope {
                working_directory: root.to_owned(),
                workspace_roots: vela_protocol::contracts::filesystem::WorkspaceRoots::single(
                    root.to_owned(),
                ),
                filter: ToolFilter::Allow(["edit", "files"].map(String::from).into()),
                mode: PolicyMode::Interactive,
                expected_revision: 1,
            },
            cancellation: CancellationToken::new(),
        },
    )?;
    let targets = (0..plan.steps().len())
        .map(|i| {
            if plan.issue(i).is_some() {
                None
            } else {
                FileStamp::at(&root.join(plan.access(i)?.path)).ok()
            }
        })
        .collect();
    Ok(FilesystemLease {
        plan,
        revoked: CancellationToken::new(),
        resources: FilesystemResources {
            root: Some(FileStamp::at(root)?),
            workspace_roots: [("workspace".into(), FileStamp::at(root)?)]
                .into_iter()
                .collect(),
            targets,
            allows_path: Box::new(|_| true),
        },
    })
}

fn fixture(root: &Path) -> TestResult<Value> {
    let mut ops = json!([]);
    for name in ["a", "b", "c"] {
        fs::write(root.join(name), "old and old")?;
        ops.as_array_mut().ok_or("array")?.push(json!({
            "path":name, "id":name, "version":"a".repeat(32), "line":1,
            "old_text":"old", "new_text":"PRIVATE"
        }));
    }
    let initial = lease(root, &ops)?;
    let access = Access::new(&initial, CancellationToken::new(), SALT).map_err(|_| "access")?;
    for i in 0..3 {
        let file = access.target(i).map_err(|_| "target")?;
        ops[i]["version"] = json!(access.version(&file, "old and old"));
    }
    Ok(ops)
}

fn execute_plan(lease: &FilesystemLease) -> ToolOutcome {
    run(
        lease,
        SALT,
        CancellationToken::new(),
        &AtomicBool::new(false),
        1024,
    )
}

fn receipt_version(content: &str) -> Option<String> {
    content
        .split_once("[version=")
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(tag, _)| tag.to_owned())
}

#[test]
fn committed_receipt_reports_a_version_that_authorizes_the_next_edit() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let result = execute_plan(&lease(root, &fixture(root)?)?);
    let ToolOutcome::Success { content, .. } = &result else {
        return Err(format!("expected commit, got {result:?}").into());
    };
    let version = receipt_version(content).ok_or("receipt has no version")?;
    let next = json!([{"id":"again","path":"a","version":version,
        "edits":[{"old_text":"PRIVATE","new_text":"second"}]}]);
    let result = execute_plan(&lease(root, &next)?);
    assert!(matches!(result, ToolOutcome::Success { .. }), "{result:?}");
    assert_eq!(fs::read_to_string(root.join("a"))?, "second and old");
    Ok(())
}

#[test]
fn creation_reports_a_version_usable_without_a_re_read() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let ops = json!([{"id":"new","path":"nested/new","content":"first\n"}]);
    let result = execute_plan(&lease(root, &ops)?);
    let ToolOutcome::Success { content, .. } = &result else {
        return Err(format!("expected commit, got {result:?}").into());
    };
    let version = receipt_version(content).ok_or("receipt has no version")?;
    // Nested creation resolves its parent while staging; the tag hashes that resolved path.
    let next = json!([{"id":"again","path":"nested/new","version":version,
        "edits":[{"old_text":"first","new_text":"second"}]}]);
    let result = execute_plan(&lease(root, &next)?);
    assert!(matches!(result, ToolOutcome::Success { .. }), "{result:?}");
    assert_eq!(fs::read_to_string(root.join("nested/new"))?, "second\n");
    Ok(())
}

#[test]
fn closed_edit_grammar_rejects_invalid_anchors_and_executable_fields() -> TestResult {
    let dir = tempfile::tempdir()?;
    let ops = fixture(dir.path())?;
    for (key, value) in [
        ("column", json!(0)),
        ("line", json!(0)),
        ("path", json!("../private")),
        ("version", json!("PRIVATE")),
        ("old_text", json!("")),
        ("new_text", json!("\u{0}")),
        ("op", json!("shell")),
        ("command", json!("PRIVATE")),
        ("id", json!("a")),
    ] {
        let mut batch = ops.clone();
        batch[1][key] = value;
        let Err(error) = lease(dir.path(), &batch) else {
            return Err("accepted invalid edit".into());
        };
        assert!(error.to_string().contains("ops[1]") && !error.to_string().contains("PRIVATE"));
    }
    Ok(())
}

#[test]
fn whole_batch_preflight_rejects_misses_overlaps_and_foreign_epoch_before_staging() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let ops = fixture(root)?;
    let original = FileStamp::at(root)?;
    let mut miss = ops.clone();
    miss[2]["column"] = json!(2);
    let mut overlap = ops.clone();
    overlap[2] = ops[0].clone();
    overlap[2]["id"] = json!("c");
    for (batch, reason) in [(miss, "anchor_mismatch"), (overlap, "overlap")] {
        let result = execute_plan(&lease(root, &batch)?);
        assert!(matches!(result, ToolOutcome::Error{message,..}
            if message.contains(reason) && message.contains("ops[2]") && message.contains("all uncommitted") && !message.contains("PRIVATE")));
    }
    // A tag minted under another session or policy epoch must not authorize this edit.
    let foreign_epoch = run(
        &lease(root, &ops)?,
        [0; 16],
        CancellationToken::new(),
        &AtomicBool::new(false),
        1024,
    );
    assert!(
        matches!(foreign_epoch, ToolOutcome::Error{message,..} if message.contains("stale_version"))
    );
    assert_eq!(original, FileStamp::at(root)?);
    assert_eq!(fs::read_to_string(root.join("a"))?, "old and old");
    Ok(())
}

#[test]
fn stale_file_with_unchanged_match_and_link_aliases_are_rejected() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let ops = fixture(root)?;
    fs::write(root.join("b"), "old and NEW")?;
    let stale = execute_plan(&lease(root, &ops)?);
    assert!(matches!(stale, ToolOutcome::Error{message,..} if message.contains("stale_version")));
    fs::hard_link(root.join("a"), root.join("alias"))?;
    assert!(matches!(
        execute_plan(&lease(root, &ops)?),
        ToolOutcome::Error { .. }
    ));
    fs::rename(root.join("a"), root.join("moved"))?;
    #[cfg(unix)]
    std::os::unix::fs::symlink("c", root.join("a"))?;
    assert!(matches!(
        execute_plan(&lease(root, &ops)?),
        ToolOutcome::Error { .. }
    ));
    assert_eq!(fs::read_to_string(root.join("c"))?, "old and old");
    Ok(())
}

#[test]
fn metadata_only_changes_keep_versions_valid_within_a_run() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let ops = fixture(root)?;
    // Rewriting identical bytes in place bumps mtime and ctime only.
    fs::write(root.join("a"), "old and old")?;
    // An editor's atomic save swaps the inode while keeping the same bytes.
    fs::write(root.join("swap"), "old and old")?;
    fs::rename(root.join("swap"), root.join("c"))?;
    let result = execute_plan(&lease(root, &ops)?);
    assert!(matches!(result, ToolOutcome::Success { .. }), "{result:?}");
    for name in ["a", "b", "c"] {
        assert_eq!(fs::read_to_string(root.join(name))?, "PRIVATE and old");
    }
    Ok(())
}

#[test]
fn content_changes_fail_as_stale_version_with_a_recovery_hint() -> TestResult {
    for atomic in [false, true] {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let ops = fixture(root)?;
        if atomic {
            fs::write(root.join("swap"), "old and NEW")?;
            fs::rename(root.join("swap"), root.join("b"))?;
        } else {
            fs::write(root.join("b"), "old and NEW")?;
        }
        let result = execute_plan(&lease(root, &ops)?);
        let ToolOutcome::Error { message, .. } = &result else {
            return Err("expected stale_version".into());
        };
        assert!(
            message.contains("stale_version")
                && message.contains("re-read and retry")
                && message.contains("All uncommitted")
                && message.len() <= 128,
            "{message}"
        );
        assert_eq!(fs::read_to_string(root.join("a"))?, "old and old");
        assert_eq!(fs::read_to_string(root.join("c"))?, "old and old");
    }
    Ok(())
}

#[test]
fn revoking_after_first_rename_keeps_only_committed_ops_and_cleans_temps() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let mut ops = fixture(root)?;
    ops[2] = ops[0].clone();
    ops[2]["id"] = json!("later");
    ops[2]["column"] = json!(9);
    let mut edit = lease(root, &ops)?;
    let revoke = edit.revoked.clone();
    let first = root.join("a");
    edit.resources.allows_path = Box::new(move |path| {
        if path.ends_with("b") && fs::read_to_string(&first).is_ok_and(|s| s.starts_with("PRIVATE"))
        {
            revoke.cancel();
        }
        true
    });
    let result = execute_plan(&edit);
    assert!(
        matches!(&result, ToolOutcome::Error{message, retryable:false,..}
        if message.contains("ops=CNC") && message.contains("Do not replay") && !message.contains("PRIVATE")),
        "{result:?}"
    );
    let Some(FilesystemReport::Edit {
        ops,
        files,
        failed_at,
    }) = result.report().map(AsRef::as_ref)
    else {
        return Err("missing partial edit".into());
    };
    assert_eq!(*failed_at, Some(1));
    assert_eq!(
        ops.iter().map(|op| op.status).collect::<Vec<_>>(),
        [
            CommitState::Committed,
            CommitState::Uncommitted,
            CommitState::Committed
        ]
    );
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].first_op, 0);
    assert_eq!(fs::read_to_string(root.join("a"))?, "PRIVATE and PRIVATE");
    assert_eq!(fs::read_to_string(root.join("b"))?, "old and old");
    assert_eq!(fs::read_dir(root)?.count(), 3);
    Ok(())
}

#[test]
fn interrupted_status_fits_minimum_budget_and_never_suggests_replay() {
    let mut states = [CommitState::Uncommitted; 16];
    states[0] = CommitState::Committed;
    states[1] = CommitState::Unknown;
    for reason in ["rename_failed", "stale_version", "cancelled"] {
        let result = failure(15, reason, &states, true);
        assert!(
            matches!(&result, ToolOutcome::Error{message,retryable:false,..}
            if message.contains("ops=CUN") && message.len() <= 128 && message.contains("Do not replay")),
            "{result:?}"
        );
    }
}

#[test]
fn file_change_during_staging_invalidates_the_batch() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let mut edit = lease(root, &fixture(root)?)?;
    let first = root.join("a");
    let test_root = root.to_owned();
    edit.resources.allows_path = Box::new(move |path| {
        if path.ends_with("b") && fs::read_dir(&test_root).is_ok_and(|entries| entries.count() > 3)
        {
            assert!(fs::write(&first, "old and concurrent edit").is_ok());
        }
        true
    });
    let result = execute_plan(&edit);
    assert!(
        matches!(&result, ToolOutcome::Error{message,..}
        if message.contains("stale_edit") && message.contains("all uncommitted")),
        "{result:?}"
    );
    assert_eq!(
        fs::read_to_string(root.join("a"))?,
        "old and concurrent edit"
    );
    assert_eq!(fs::read_to_string(root.join("b"))?, "old and old");
    assert_eq!(fs::read_dir(root)?.count(), 3);
    Ok(())
}

#[test]
fn creation_on_an_existing_path_names_the_overwrite_route() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::write(root.join("a"), "old")?;
    let ops = json!([{"id":"c","path":"a","content":"PRIVATE"}]);
    let result = execute_plan(&lease(root, &ops)?);
    let ToolOutcome::Error {
        message, retryable, ..
    } = &result
    else {
        return Err("expected a refusal".into());
    };
    // The create form can never overwrite, so the error has to point at the form that can:
    // the same arguments resent would fail the same way.
    assert!(message.contains("target_exists"), "{message}");
    assert!(message.contains("version"), "{message}");
    assert!(message.contains("ops[0]"), "{message}");
    assert!(!message.contains("PRIVATE"), "{message}");
    assert!(message.len() <= 128, "{}: {message}", message.len());
    assert!(*retryable);
    assert_eq!(fs::read_to_string(root.join("a"))?, "old");
    Ok(())
}

#[test]
fn exclusive_creation_rechecks_after_staging_and_refuses_symlink_parents() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let ops = json!([{"id":"create","path":"new","content":"PRIVATE"}]);
    let mut edit = lease(root, &ops)?;
    let path = root.join("new");
    let target = fs::canonicalize(root)?.join("new");
    let parent = root.to_owned();
    edit.resources.allows_path = Box::new(move |p| {
        if p == target
            && !target.exists()
            && fs::read_dir(&parent).is_ok_and(|mut d| d.next().is_some())
        {
            assert!(fs::write(&target, "concurrent").is_ok());
        }
        true
    });
    assert!(matches!(execute_plan(&edit), ToolOutcome::Error { .. }));
    assert_eq!(fs::read_to_string(&path)?, "concurrent");
    assert_eq!(fs::read_dir(root)?.count(), 1);
    let outside = tempfile::tempdir()?;
    #[cfg(windows)]
    junction::create(outside.path(), root.join("link"))?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), root.join("link"))?;
    let edit = lease(
        root,
        &json!([{"id":"x","path":"link/new","content":"PRIVATE"}]),
    )?;
    assert!(matches!(execute_plan(&edit), ToolOutcome::Error { .. }));
    assert!(!outside.path().join("new").exists());
    Ok(())
}

#[test]
fn a_locked_target_is_never_published_over() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let ops = fixture(root)?;
    let file = fs::File::open(root.join("a"))?;
    file.try_lock()?;
    let result = execute_plan(&lease(root, &ops)?);
    assert!(matches!(result, ToolOutcome::Error { .. }));
    drop(file);
    for name in ["a", "b", "c"] {
        assert_eq!(fs::read_to_string(root.join(name))?, "old and old");
    }
    Ok(())
}
