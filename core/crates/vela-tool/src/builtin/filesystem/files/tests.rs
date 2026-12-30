//! Inject mutations at deterministic resource checks rather than relying on sleeps.
use super::*;
use serde_json::json;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use vela_protocol::contracts::filesystem::{
    CompileFilesystem, FileStamp, FilesystemResources, FilesystemScope,
};
use vela_protocol::{
    JsonValue, PolicyMode, RunId, SessionId, StepIndex, ToolArguments, ToolCall, ToolCallId,
    ToolFilter, TraceContext,
};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn fixture(root: &Path, ops: &JsonValue) -> TestResult<FilesystemLease> {
    let trace = TraceContext::new()
        .with_run_id(RunId::new("r")?)
        .with_session_id(SessionId::new("s")?)
        .with_step_index(StepIndex::FIRST);
    let plan = super::super::compile_filesystem(
        &trace,
        CompileFilesystem {
            call: ToolCall {
                id: ToolCallId::new("test")?,
                name: "files".into(),
                arguments: ToolArguments::Valid(json!({"ops":ops})),
            },
            scope: FilesystemScope {
                working_directory: root.to_path_buf(),
                workspace_roots: vela_protocol::contracts::filesystem::WorkspaceRoots::single(
                    root.to_path_buf(),
                ),
                filter: ToolFilter::Allow(["files"].map(String::from).into()),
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

#[test]
fn changed_hit_aborts_context_and_discards_earlier_text() -> TestResult {
    let temp = tempfile::tempdir()?;
    let file = fs::canonicalize(temp.path())?.join("a");
    fs::write(&file, "needle")?;
    let mut lease = fixture(
        temp.path(),
        &json!([
            {"op":"search","id":"q","path":".","query":"needle"},
            {"op":"context","id":"ctx","from":"q","context":1}
        ]),
    )?;
    let checks = AtomicUsize::new(0);
    lease.resources.allows_path = Box::new(move |path| {
        // Dynamic pin and open belong to search. The next pin belongs to matches.
        if path == file && checks.fetch_add(1, Ordering::SeqCst) == 2 {
            assert!(fs::write(path, "changed data").is_ok());
        }
        true
    });
    assert!(matches!(
        run(&lease, ToolLimits::default(), CancellationToken::new()),
        Err(Fault::Stale)
    ));
    Ok(())
}

#[test]
fn multiple_ranges_share_one_file_read() -> TestResult {
    let temp = tempfile::tempdir()?;
    fs::write(temp.path().join("a"), "line\nskip\n".repeat(16))?;
    let ranges: Vec<_> = (1..32).step_by(2).map(|n| [n, n]).collect();
    let mut lease = fixture(
        temp.path(),
        &json!([{"op":"read","id":"r","path":"a","ranges":ranges}]),
    )?;
    let checks = Arc::new(AtomicUsize::new(0));
    let calls = checks.clone();
    lease.resources.allows_path = Box::new(move |path| {
        if path.ends_with("a") {
            calls.fetch_add(1, Ordering::SeqCst);
        }
        true
    });
    let Ok(ToolOutcome::Success { content, .. }) =
        run(&lease, ToolLimits::default(), CancellationToken::new())
    else {
        return Err("expected one read of all 16 ranges".into());
    };
    assert_eq!(content.matches(": line\n").count(), 16);
    assert!(!content.contains("skip"));
    assert_eq!(checks.load(Ordering::SeqCst), 2); // One pin and one open.
    Ok(())
}

#[test]
fn revocation_at_open_stops_before_data_delivery() -> TestResult {
    let temp = tempfile::tempdir()?;
    fs::write(temp.path().join("a"), "text")?;
    let mut lease = fixture(
        temp.path(),
        &json!([
            {"op":"read","id":"r","path":"a","ranges":[[1,1]]}
        ]),
    )?;
    let revoke = lease.revoked.clone();
    let checks = AtomicUsize::new(0);
    lease.resources.allows_path = Box::new(move |_| {
        if checks.fetch_add(1, Ordering::SeqCst) == 1 {
            revoke.cancel();
        }
        true
    });
    assert!(matches!(
        run(&lease, ToolLimits::default(), CancellationToken::new()),
        Err(Fault::Stale)
    ));
    Ok(())
}

#[test]
fn shared_scan_and_output_limits_preserve_later_diagnostics() -> TestResult {
    let temp = tempfile::tempdir()?;
    fs::write(
        temp.path().join("a"),
        format!("first {}\nsecond\n", "文".repeat(1000)),
    )?;
    let mut lease = fixture(
        temp.path(),
        &json!([
            {"op":"search","id":"q","path":".","query":"first"},
            {"op":"search","id":"other","path":".","query":"second"},
            {"op":"context","id":"ctx","from":"other","context":0},
            {"op":"read","id":"missing","path":"missing","ranges":[[1,1]]}
        ]),
    )?;
    let calls = Arc::new(AtomicUsize::new(0));
    let checks = calls.clone();
    lease.resources.allows_path = Box::new(move |p| {
        if p.ends_with("a") {
            checks.fetch_add(1, Ordering::SeqCst);
        }
        true
    });
    let limits = ToolLimits {
        read_max_bytes: 1024,
        ..ToolLimits::default()
    };
    let Ok(ToolOutcome::Success {
        content,
        report: Some(report),
        ..
    }) = run(&lease, limits, CancellationToken::new())
    else {
        return Err("expected partial success".into());
    };
    assert!(content.len() <= 1024 && content.contains("…") && content.contains("failed missing"));
    assert!(
        matches!(report.as_ref(), vela_protocol::FilesystemReport::Operations {ops} if ops[0].continued || ops[0].capture_limit)
    );
    assert_eq!(content.matches("2: second").count(), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 4); // one scan and one context read
    let limits = ToolLimits {
        search_max_matches: 1,
        ..limits
    };
    let Ok(ToolOutcome::Success { content, .. }) = run(&lease, limits, CancellationToken::new())
    else {
        return Err("expected partial scan".into());
    };
    assert!(
        content.contains("incomplete scan_limit") && content.contains("skipped dependency_failed")
    );
    Ok(())
}

#[test]
fn defers_escaping_locations_and_does_not_follow_ignore_symlinks() -> TestResult {
    let temp = tempfile::tempdir()?;
    for path in ["/outside", "../outside", "inner/../other"] {
        let lease = fixture(temp.path(), &json!([{"op":"list","id":"a","path":path}]))?;
        assert!(
            lease
                .plan
                .issue(0)
                .is_some_and(|issue| issue.starts_with("invalid_path")),
            "expected a deferred issue for {path}"
        );
        let message = match run(&lease, ToolLimits::default(), CancellationToken::new()) {
            Ok(ToolOutcome::Error { message, .. }) => message,
            other => return Err(format!("expected an unavailable step, got {other:?}").into()),
        };
        assert!(
            message.contains("failed invalid_path") && !message.contains("outside"),
            "unexpected message: {message}"
        );
    }
    fs::write(temp.path().join("a"), "needle")?;
    #[cfg(windows)]
    fs::hard_link(temp.path().join("a"), temp.path().join(".gitignore"))?;
    #[cfg(unix)]
    std::os::unix::fs::symlink("a", temp.path().join(".gitignore"))?;
    let lease = fixture(
        temp.path(),
        &json!([{"op":"search","id":"q","path":".","query":"needle"}]),
    )?;
    let message = match run(&lease, ToolLimits::default(), CancellationToken::new()) {
        Ok(ToolOutcome::Error { message, .. }) => message,
        other => return Err(format!("expected a hard failure, got {other:?}").into()),
    };
    assert!(
        message.contains("filtered") && !message.contains("needle"),
        "unexpected message: {message}"
    );
    Ok(())
}

fn run(
    lease: &FilesystemLease,
    limits: ToolLimits,
    cancel: CancellationToken,
) -> Result<ToolOutcome> {
    run_page(
        lease,
        limits,
        cancel,
        &FilesystemPage {
            version_salt: [1; 16],
            limit: 32768,
            remainder: std::sync::OnceLock::new(),
        },
    )
}

#[test]
fn long_json_line_can_be_retried_and_paged_without_skipping_bytes() -> TestResult {
    let dir = tempfile::tempdir()?;
    let json_line = json!({"data":"x".repeat(20 * 1024)}).to_string();
    fs::write(dir.path().join("a.json"), format!("skip\n{json_line}"))?;
    let row = format!("2: {json_line}\n");
    let header_len = "a.json\n".len();
    let read = |bytes| {
        fixture(
            dir.path(),
            &json!([{
                "id":"r","op":"read","path":"a.json","tail_lines":1,"max_lines":1,"max_bytes":bytes
            }]),
        )
    };
    let Ok(ToolOutcome::Success { content, .. }) =
        run(&read(50)?, ToolLimits::default(), CancellationToken::new())
    else {
        return Err("expected a byte limit".into());
    };
    assert!(content.contains(&format!(
        "capture_limit line 2: retry alone, max_bytes={}",
        header_len + row.len()
    )));
    assert!(!content.contains("start_line="));

    let page = FilesystemPage {
        version_salt: [1; 16],
        limit: 512,
        remainder: std::sync::OnceLock::new(),
    };
    let Ok(ToolOutcome::Success {
        content,
        report: Some(report),
        ..
    }) = run_page(
        &read(header_len + row.len())?,
        ToolLimits::default(),
        CancellationToken::new(),
        &page,
    )
    else {
        return Err("expected the first page".into());
    };
    assert!(
        matches!(report.as_ref(), vela_protocol::FilesystemReport::Operations {ops}
        if ops[0].continued && !ops[0].capture_limit && ops[0].next_start_line.is_none())
    );
    let first = content
        .split_once("a.json\n")
        .and_then(|(_, s)| s.split_once("\n… ["))
        .ok_or("missing preview")?
        .0;
    let tail = page
        .remainder
        .get()
        .ok_or("missing next page")?
        .text
        .split_once('\n')
        .ok_or("missing continued row")?
        .1;
    assert_eq!(format!("{first}{tail}"), row);
    Ok(())
}

#[test]
fn capture_ceiling_and_page_ceiling_are_distinct() -> TestResult {
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("file"),
        format!("{}PRIVATE_TAIL", "a".repeat(600 * 1024)),
    )?;
    let lease = fixture(
        dir.path(),
        &json!([{"op":"read","id":"large","path":"file","ranges":[[1,1]]}]),
    )?;
    let page = FilesystemPage {
        version_salt: [1; 16],
        limit: 512,
        remainder: std::sync::OnceLock::new(),
    };
    let Ok(ToolOutcome::Success {
        content,
        report: Some(report),
        ..
    }) = run_page(
        &lease,
        ToolLimits::default(),
        CancellationToken::new(),
        &page,
    )
    else {
        return Err("no first page".into());
    };
    assert!(content.len() + RESUME_FOOTER <= page.limit);
    assert!(content.contains("capture_limit line 1 exceeds the 512 KiB limit"));
    assert!(
        !content.contains("scan_limit")
            && !content.contains("start_line=")
            && !content.contains("max_bytes=")
    );
    assert!(
        matches!(report.as_ref(), vela_protocol::FilesystemReport::Operations {ops}
        if ops[0].capture_limit && ops[0].continued && ops[0].next_start_line.is_none())
    );
    let snapshot = page.remainder.get().ok_or("missing continuation")?;
    assert!(snapshot.text.len() <= 512 * 1024 && !snapshot.text.contains("PRIVATE_TAIL"));
    let small = FilesystemPage {
        version_salt: [1; 16],
        limit: 200,
        remainder: std::sync::OnceLock::new(),
    };
    assert!(
        matches!(run_page(&lease,ToolLimits::default(),CancellationToken::new(),&small),
        Ok(ToolOutcome::Error{message,..}) if message.contains("output_limit"))
    );
    assert!(small.remainder.get().is_none());
    Ok(())
}
