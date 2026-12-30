//! Approved plan integration tests, from the compiler through worker and events.
#![cfg(any(target_os = "linux", target_os = "macos", windows))]
mod common;
use common::{ToolHarness, plan, start_tool_harness};
use serde_json::{Value, json};
use std::{fs, path::Path, time::Duration};
use vela_protocol::{ModelErrorCode, ToolOutcome};
use vela_tool::{ToolLimits, ToolModuleConfig};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
struct Workspace {
    tools: ToolHarness,
    dir: tempfile::TempDir,
}
impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = self
            .tools
            .runtime
            .shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    }
}
impl Workspace {
    fn new(limits: ToolLimits) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let tools = start_tool_harness(ToolModuleConfig::new(dir.path()).with_limits(limits))?;
        Ok(Self { tools, dir })
    }
    fn root(&self) -> &Path {
        self.dir.path()
    }
    fn put(&self, path: &str, text: &str) -> Result {
        let file = self.root().join(path);
        fs::create_dir_all(file.parent().ok_or("no parent")?)?;
        fs::write(file, text)?;
        Ok(())
    }
    fn call(&self, name: &str, ops: Value) -> Result<ToolOutcome> {
        plan(&self.tools.bus, self.root(), name, ops)
    }
    fn files(&self, ops: Value) -> Result<String> {
        match self.call("files", ops)? {
            ToolOutcome::Success { content, .. } => Ok(content),
            e @ ToolOutcome::Error { .. } => Err(format!("{e:?}").into()),
        }
    }
    fn version(&self, path: &str) -> Result<String> {
        let page = self.files(json!([{"id":"r","op":"read","path":path,"max_lines":1}]))?;
        Ok(page
            .split_once("[version=")
            .and_then(|(_, rest)| rest.split_once(']'))
            .ok_or("missing version")?
            .0
            .to_owned())
    }
    fn edit(&self, ops: Value) -> Result<String> {
        match self.call("edit", ops)? {
            ToolOutcome::Success {
                content,
                report: Some(report),
                ..
            } => {
                assert!(!content.contains("PRIVATE"));
                let vela_protocol::FilesystemReport::Edit { files, .. } = report.as_ref() else {
                    return Err("missing edit report".into());
                };
                Ok(files.iter().filter_map(|f| f.diff.as_deref()).collect())
            }
            e => Err(format!("{e:?}").into()),
        }
    }
    fn rejected(&self, tool: &str, ops: Value, reason: &str) -> Result {
        let result = self.call(tool, ops)?;
        assert!(
            matches!(&result,ToolOutcome::Error{message,..} if message.contains(reason)&&!message.contains("PRIVATE")),
            "{result:?}"
        );
        Ok(())
    }
}

#[test]
fn tree_reports_authorized_children_or_descendants_and_respects_ignores() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    fs::create_dir(w.root().join("empty"))?;
    w.put("src/nested/x", "x")?;
    w.put("src/a", "a")?;
    w.put(".gitignore", "hidden\n")?;
    w.put("hidden", "h")?;
    w.put("target/x", "generated")?;
    #[cfg(windows)]
    junction::create(w.root().join("src"), w.root().join("alias"))?;
    #[cfg(unix)]
    std::os::unix::fs::symlink("src", w.root().join("alias"))?;
    let text=w.files(json!([{"id":"shallow","op":"list","max_depth":1},{"id":"total","op":"list","max_depth":1,"subtree_counts":true}]))?;
    assert!(
        text.contains("src/ (2 children)") && text.contains("src/ (3 entries total)"),
        "{text}"
    );
    assert!(text.contains("empty/ (empty)"));
    for name in ["nested", "alias", "hidden", "target"] {
        assert!(!text.contains(name));
    }
    let text = w.files(json!([{"id":"all","op":"list","include_ignored":true}]))?;
    assert!(text.contains("hidden") && text.contains("target/x") && !text.contains("alias"));
    Ok(())
}

#[test]
fn search_shares_globs_smart_case_regex_and_context() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    w.put("src/one.rs", "before\nNeedle\nneedle02\nafter\n")?;
    w.put("src/two.rs", "NEEDLE\n")?;
    w.put("src/a.txt", "needle")?;
    w.put("src/hidden.rs", "PRIVATE")?;
    w.put(".gitignore", "hidden.rs\n")?;
    fs::write(w.root().join("src/bin.rs"), b"\0PRIVATE")?;
    let text=w.files(json!([
 {"id":"paths","op":"search","glob":"src/*.rs","path":"src"},
 {"id":"s","op":"search","path":"src","query":"needle","glob":"*.rs","output":"count","max_matches":1},
 {"id":"explicit","op":"search","path":"src","query":"Needle","output":"files"},
 {"id":"pattern","op":"search","path":"src","query":"needle[0-9]+","regex":true,"context_before":1,"context_after":1},
 {"id":"context","op":"context","from":"pattern","context":2}
 ]))?;
    assert!(text.contains("src/one.rs: 2\ntotal: 3"), "{text}");
    assert!(text.contains("explicit] ok\nsrc/one.rs\n[ops"), "{text}");
    assert!(text.contains("src/one.rs\n2: Needle\n3: needle02\n4: after"));
    assert!(text.contains("src/one.rs\n1: before"));
    assert!(!text.contains("PRIVATE") && !text.contains("hidden.rs"));
    Ok(())
}

#[test]
fn search_distinguishes_name_filters_content_filters_and_empty_results() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    w.put("guide.md", "instructions")?;
    w.put("notes.txt", "list *.md files")?;
    let text = w.files(json!([
        {"id":"names","op":"search","glob":"*.md"},
        {"id":"text","op":"search","query":"*.md","output":"files"},
        {"id":"both","op":"search","glob":"*.md","query":"*.md","output":"files"},
        {"id":"none","op":"search","glob":"*.rs"},
        {"id":"lines","op":"search","query":"absent"},
        {"id":"count","op":"search","query":"absent","output":"count"}
    ]))?;
    assert_eq!(
        text,
        concat!(
            "[ops[0] names] ok\nguide.md\n",
            "[ops[1] text] ok\nnotes.txt\n",
            "[ops[2] both] ok (0 files with matching content)\n",
            "[ops[3] none] ok (0 files)\n",
            "[ops[4] lines] ok (0 matches)\n",
            "[ops[5] count] ok\ntotal: 0\n"
        )
    );
    Ok(())
}

#[test]
fn batch_errors_identify_excess_ops_and_only_echo_valid_labels() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    let ops: Vec<_> = (0..17)
        .map(|i| json!({"op":"list","id":format!("dir_{i}")}))
        .collect();
    w.rejected("files", json!([]), "invalid_count: ops is empty")?;
    w.rejected(
        "files",
        json!(ops),
        "ops[16] id=dir_16 invalid_count: got 17 operations",
    )?;
    w.rejected(
        "files",
        json!([{"op":"list"},{"id":"later","op":"list"}]),
        "ops[0] missing_field",
    )?;
    w.rejected(
        "files",
        json!([{"id":"PRIVATE\ninvalid","op":"list"}]),
        "ops[0] invalid_id",
    )?;
    w.rejected(
        "edit",
        json!([{"path":"a","content":""},{"path":"b","id":"patch","content":null}]),
        "ops[1] id=patch invalid_operation",
    )?;
    w.rejected(
        "files",
        json!([{"id":"find","op":"search","query":"PRIVATE","output":"content"}]),
        "ops[0] id=find invalid_value: expected one of `matches`, `files`, `count`",
    )?;
    w.rejected(
        "files",
        json!([{"id":"find","op":"search","query":"PRIVATE","pattern":"PRIVATE"}]),
        "ops[0] id=find unknown_field: expected one of `id`, `path`, `query`",
    )?;
    assert!(w.tools.started_events.lock().is_ok_and(|e| e.is_empty()));
    Ok(())
}

#[test]
fn fourth_op_explains_search_conflicts_before_execution() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    for (mut search, reason) in [
        (
            json!({"query":"PRIVATE","output":"files","context_before":1,"context_after":1}),
            "conflicting_context: context_before/context_after require output=matches",
        ),
        (
            json!({"output":"count","query":"PRIVATE","context_after":1}),
            "conflicting_context: context_before/context_after require output=matches",
        ),
        (
            json!({"output":"count","glob":"PRIVATE*"}),
            "missing_query: output=count requires query to count content matches",
        ),
        (
            json!({"output":"matches","glob":"PRIVATE*"}),
            "missing_query: output=matches requires query",
        ),
        (
            json!({"glob":"PRIVATE*","regex":true}),
            "missing_query: regex and multiline apply only to query",
        ),
    ] {
        search["op"] = json!("search");
        search["id"] = json!("find");
        w.rejected(
            "files",
            json!([
                {"id":"a","op":"list"},
                {"id":"b","op":"read","path":"PRIVATE"},
                {"id":"c","op":"search","glob":"*.md"},
                search
            ]),
            &format!("ops[3] id=find {reason}"),
        )?;
    }
    assert!(w.tools.started_events.lock().is_ok_and(|e| e.is_empty()));
    Ok(())
}

#[test]
fn multiline_matches_retain_both_ends_and_skip_binary() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    w.put("a", "abc\nXYZ\nz\n")?;
    fs::write(w.root().join("bin"), b"abc\nXYZ\0PRIVATE")?;
    let text = w.files(json!([
    {"id":"pat","op":"search","query":"^abc\\nXYZ$","regex":true,"multiline":true},
    {"id":"ctx","op":"context","from":"pat"},
    {"id":"sensitive","op":"search","query":"xyz","case_sensitive":true}
    ]))?;
    assert_eq!(text.matches("a\n1: abc\n2: XYZ").count(), 2, "{text}");
    assert!(!text.contains("PRIVATE") && !text.contains("3: z"));
    Ok(())
}

#[test]
fn a_short_read_budget_suggests_enough_bytes_for_one_complete_line() -> Result {
    use vela_protocol::{FilesystemReport, FilesystemStats};
    let w = Workspace::new(ToolLimits::default())?;
    let first = format!("# Vela {}", "文".repeat(20));
    w.put("README.md", &format!("{first}\r\nnext\n"))?;
    let read = |bytes| json!([{"id":"m","op":"read","path":"README.md","max_bytes":bytes}]);
    let required = format!("[version={}] README.md\n1: {first}\n", "0".repeat(32)).len();
    for bytes in [10, 50, required - 1] {
        let outcome = w.call("files", read(bytes))?;
        let ToolOutcome::Success {
            content,
            report: Some(report),
            ..
        } = outcome
        else {
            return Err(format!("expected a limited read, got {outcome:?}").into());
        };
        assert!(
            content.contains(&format!("max_bytes={required}")),
            "{content}"
        );
        assert!(!content.contains("start_line="), "{content}");
        assert!(
            content
                .split_once('\n')
                .is_some_and(|(_, body)| body.len() <= bytes)
        );
        assert!(
            matches!(report.as_ref(), FilesystemReport::Operations { ops }
            if ops[0].capture_limit && ops[0].next_start_line.is_none()
                && matches!(ops[0].stats, FilesystemStats::Read { lines: 0 }))
        );
    }
    let full = w.files(read(required))?;
    assert!(full.contains(&format!("README.md\n1: {first}\n")), "{full}");
    assert!(full.contains("continue read with start_line=2"), "{full}");
    Ok(())
}

#[test]
fn reads_merge_ranges_honor_local_limits_and_keep_utf8_line_numbers() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    w.put(
        "a",
        &format!("one\nskip\n三\r\nfour\n{}\n", "文".repeat(200)),
    )?;
    let text = w.files(json!([
    {"id":"merged","op":"read","path":"a","ranges":[[4,4],[1,1],[3,4]]},
    {"id":"slice","op":"read","path":"a","start_line":3,"end_line":4,"max_lines":1},
    {"id":"bytes","op":"read","path":"a","start_line":5,"max_bytes":80},
    {"id":"eof","op":"read","path":"a","start_line":99}
    ]))?;
    assert!(!text.contains("skip"));
    assert_eq!(text.matches("3: 三").count(), 2);
    assert_eq!(text.matches("4: four").count(), 1);
    assert!(
        text.contains("5: 文") && text.contains("…") && text.contains("EOF (5 lines)"),
        "{text}"
    );
    assert_eq!(text.matches("capture_limit").count(), 2);
    assert!(
        text.contains("continue read with start_line=4")
            && text.contains("capture_limit line 5: retry alone, max_bytes=649")
            && !text.contains("start_line=5"),
        "{text}"
    );
    Ok(())
}

#[test]
fn plan_budget_is_shared_and_failures_are_scoped() -> Result {
    let w = Workspace::new(ToolLimits {
        list_dir_max_entries: 1,
        read_max_bytes: 1024,
        ..ToolLimits::default()
    })?;
    w.put("a", "one")?;
    w.put("b", "two")?;
    fs::write(w.root().join("nontext"), [0xff])?;
    let text=w.files(json!([{"id":"listing","op":"list"},{"id":"bin","op":"read","path":"nontext"},{"id":"good","op":"read","path":"b"},{"id":"absent","op":"read","path":"none"}]))?;
    assert!(
        text.contains("incomplete scan_limit")
            && text.contains("failed non_text")
            && text.contains("b\n1: two")
            && text.contains("failed missing"),
        "{text}"
    );
    assert!(text.len() <= 1024);
    Ok(())
}

#[test]
fn invalid_queries_and_ranges_fail_before_open_without_reflecting_data() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    for item in [
        json!({"op":"search","regex":true,"query":"[PRIVATE"}),
        json!({"op":"search","glob":"[PRIVATE"}),
        json!({"op":"search","output":"count"}),
        json!({"op":"search","query":"x","max_matches":0}),
        json!({"op":"search","query":"x","output":"files","context_before":3}),
        json!({"op":"list","max_depth":0}),
        json!({"op":"read","path":"PRIVATE","start_line":0}),
        json!({"op":"read","path":"PRIVATE","start_line":1,"ranges":[[1,2]]}),
        json!({"op":"read","path":"PRIVATE","max_bytes":0}),
        json!({"op":"read","path":"PRIVATE","ranges":[]}),
    ] {
        let mut invalid = item;
        invalid["id"] = json!("bad");
        w.rejected(
            "files",
            json!([{"op":"read","id":"a","path":"absent"},invalid]),
            "ops[1]",
        )?;
    }
    assert!(w.tools.started_events.lock().is_ok_and(|e| e.is_empty()));
    w.rejected(
        "files",
        json!([{"op":"read","id":"a","path":"absent"},
            {"op":"read","id":"bad","path":"../PRIVATE"}]),
        "failed invalid_path",
    )?;
    Ok(())
}

#[test]
fn create_parents_publish_diff_and_never_clobber() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    let ops = json!([{"id":"a","path":"dir/sub/a","content":"PRIVATE"},{"id":"b","path":"dir/sub/b","content":""}]);
    let outcome = w.call("edit", ops.clone())?;
    let Some(vela_protocol::FilesystemReport::Edit { files, .. }) =
        outcome.report().map(AsRef::as_ref)
    else {
        return Err("missing reports".into());
    };
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].bytes, 7);
    assert!(files[0].lines.is_some_and(|l| l.added == 1));
    assert!(
        files[0]
            .diff
            .as_deref()
            .is_some_and(|d| d.contains("+PRIVATE"))
    );
    assert_eq!(fs::read_to_string(w.root().join("dir/sub/b"))?, "");
    w.rejected("edit", ops, "target_exists")?;
    assert_eq!(fs::read_to_string(w.root().join("dir/sub/a"))?, "PRIVATE");
    Ok(())
}

#[test]
fn ordered_edits_and_full_rewrite_preserve_mode_and_line_endings() -> Result {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let w = Workspace::new(ToolLimits::default())?;
    w.put("file", "one  \r\ntwo\r\ntwo\r\n")?;
    let path = w.root().join("file");
    #[cfg(unix)]
    fs::set_permissions(&path, fs::Permissions::from_mode(0o750))?;
    let v = w.version("file")?;
    w.edit(json!([{"id":"seq","path":"file","version":v,"edits":[
    {"old_text":"two","new_text":"three","occurrence":2},
    {"old_text":"one\ntwo","new_text":"x\ny\nz","ignore_trailing_whitespace":true},
    {"start_line":2,"end_line":3,"new_text":"two"},
    {"old_text":"three","new_text":"last"}
    ]}]))?;
    assert_eq!(fs::read_to_string(&path)?, "x\r\ntwo\r\nlast\r\n");
    w.rejected(
        "edit",
        json!([{"id":"a","path":"file","version":v,"content":"PRIVATE"}]),
        "stale_version",
    )?;
    w.edit(json!([{"id":"a","path":"file","version":w.version("file")?,"content":"a\nb\n"}]))?;
    assert_eq!(fs::read_to_string(&path)?, "a\r\nb\r\n");
    #[cfg(unix)]
    assert_eq!(common::mode_of(&path)?, 0o750);
    Ok(())
}

#[test]
fn failed_preflight_leaves_every_file_and_missing_directory_untouched() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    w.put("existing", "same\nsame\n")?;
    let v = w.version("existing")?;
    for (part, why) in [
        (
            json!({"old_text":"same","new_text":"PRIVATE"}),
            "edits[1] ambiguous_snippet lines=1,2",
        ),
        (
            json!({"old_text":"same","new_text":"PRIVATE","occurrence":3}),
            "edits[1] occurrence_out_of_range count=2",
        ),
        (
            json!({"old_text":"missing","new_text":"PRIVATE"}),
            "snippet_not_found",
        ),
        (
            json!({"start_line":3,"new_text":"PRIVATE"}),
            "range_past_eof",
        ),
    ] {
        w.rejected("edit",json!([{"id":"new","path":"missing/a","content":"PRIVATE"},{"id":"patch","path":"existing","version":v,"edits":[{"start_line":1,"new_text":"same"},part]}]),why)?;
        assert!(!w.root().join("missing").exists());
        assert_eq!(
            fs::read_to_string(w.root().join("existing"))?,
            "same\nsame\n"
        );
    }
    Ok(())
}

#[test]
fn mutually_exclusive_modes_and_ordered_entry_constraints() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    for mut item in [
        json!({"content":"x","edits":[]}),
        json!({"content":"x","new_text":"y"}),
        json!({"start_line":1,"end_line":0,"new_text":""}),
        json!({"start_line":1,"old_text":"x","new_text":"y"}),
        json!({"old_text":"","new_text":"x"}),
        json!({"old_text":"x","new_text":"","occurrence":0}),
        json!({"column":2,"old_text":"x","new_text":"y"}),
        json!({"edits":[{"start_line":1,"end_line":null,"new_text":"x"}]}),
        json!({"edits":[]}),
        json!({"edits":[{"start_line":1,"new_text":"y","path":"PRIVATE"}]}),
        json!({"content":"PRIVATE\0"}),
    ] {
        item["id"] = json!("x");
        item["path"] = json!("file");
        item["version"] = json!("a".repeat(32));
        let result = w.call("edit", json!([item]))?;
        assert!(matches!(
            result,
            ToolOutcome::Error {
                code: ModelErrorCode::InvalidToolArgs,
                ..
            }
        ));
    }
    Ok(())
}

#[test]
fn search_keeps_the_prefix_and_counts_beyond_display_limits() -> Result {
    let w = Workspace::new(ToolLimits {
        search_max_matches: 2,
        ..ToolLimits::default()
    })?;
    w.put("a", &"hit\n".repeat(600))?;
    w.put("b", "hit")?;
    w.put("c", "hit")?;
    let text = w.files(json!([
        {"id":"q","op":"search","path":"a","query":"hit"},
        {"id":"ctx","op":"context","from":"q"},
        {"id":"n","op":"search","query":"hit","output":"count"}
    ]))?;
    assert!(
        text.contains("2: hit") && !text.contains("3: hit"),
        "{text}"
    );
    assert!(
        text.contains("incomplete scan_limit") && text.contains("skipped dependency_failed"),
        "{text}"
    );
    assert!(text.contains("total: 602"), "{text}");
    Ok(())
}

#[test]
fn edit_reports_sizes_ordered_line_ranges_and_diff_preview() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    w.put("a", "first\nnext\n")?;
    let version = w.version("a")?;
    let result = w.call(
        "edit",
        json!([{"id":"file","path":"a","version":version,
        "edits":[{"old_text":"next","new_text":"PRIVATE"},{"start_line":1,"new_text":"x"}]}]),
    )?;
    let ToolOutcome::Success { content, .. } = result else {
        return Err("expected success".into());
    };
    assert!(content.contains("wrote 10 bytes lines 2-2 lines 1-1 (added a trailing newline)"));
    assert!(
        content.contains("--- a\n+++ a\n") && content.contains("+PRIVATE"),
        "{content}"
    );
    Ok(())
}

fn receipt_version(content: &str) -> Result<String> {
    Ok(content
        .split_once("[version=")
        .and_then(|(_, rest)| rest.split_once(']'))
        .ok_or("receipt has no version")?
        .0
        .to_owned())
}

#[test]
fn edit_receipt_version_chains_without_a_re_read() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    w.put("a", "first\nnext\n")?;
    let version = w.version("a")?;
    let ToolOutcome::Success { content, .. } = w.call(
        "edit",
        json!([{"id":"file","path":"a","version":version,
        "edits":[{"old_text":"next","new_text":"changed"}]}]),
    )?
    else {
        return Err("expected success".into());
    };
    let tag = receipt_version(&content)?;
    // The reported tag is exactly what a fresh read would hand back.
    assert_eq!(tag, w.version("a")?, "{content}");
    // So a second edit of the same file needs no intermediate read.
    let second = w.edit(json!([{"id":"file","path":"a","version":tag,
        "edits":[{"old_text":"changed","new_text":"final"}]}]))?;
    assert!(second.contains("+final"), "{second}");
    assert_eq!(fs::read_to_string(w.root().join("a"))?, "first\nfinal\n");
    Ok(())
}

#[test]
fn creation_receipt_version_chains_without_a_re_read() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    let ToolOutcome::Success { content, .. } = w.call(
        "edit",
        json!([{"id":"new","path":"nested/new.txt","content":"first\n"}]),
    )?
    else {
        return Err("expected creation".into());
    };
    let tag = receipt_version(&content)?;
    assert_eq!(tag, w.version("nested/new.txt")?, "{content}");
    let after = fs::read_to_string(w.root().join("nested/new.txt"))?;
    assert_eq!(after, "first\n");
    let second = w.edit(json!([{"id":"file","path":"nested/new.txt","version":tag,
        "edits":[{"old_text":"first","new_text":"second"}]}]))?;
    assert!(second.contains("+second"), "{second}");
    Ok(())
}

#[test]
fn snippet_misses_point_at_the_line_instead_of_only_failing() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    w.put("f", "line one\n    indented line\ntail\n")?;
    let version = w.version("f")?;
    w.rejected(
        "edit",
        json!([{"id":"a","path":"f","version":version,
            "edits":[{"old_text":"      indented line","new_text":"x"}]}]),
        "snippet_not_found (whitespace differs at line 2)",
    )?;
    w.rejected(
        "edit",
        json!([{"id":"a","path":"f","version":version,
            "edits":[{"old_text":"line one\nwrong tail","new_text":"x"}]}]),
        "snippet_not_found (first line at 1, rest differs)",
    )?;
    Ok(())
}

#[test]
fn search_include_ignored_and_read_tail_lines() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    w.put(".gitignore", "ignored/\n")?;
    w.put("src/live.rs", "needle live\n")?;
    w.put("ignored/hit.txt", "needle ignored\n")?;
    w.put("target/gen.txt", "needle generated\n")?;
    w.put("lines.txt", "l1\nl2\nl3\nl4\nl5\n")?;
    w.put("empty.txt", "")?;

    let text = w.files(json!([
        {"id":"def","op":"search","path":".","query":"needle"},
        {"id":"all","op":"search","path":".","query":"needle","include_ignored":true},
        {"id":"tail2","op":"read","path":"lines.txt","tail_lines":2},
        {"id":"tail_over","op":"read","path":"lines.txt","tail_lines":20},
        {"id":"tail_cap","op":"read","path":"lines.txt","tail_lines":4,"max_lines":2},
        {"id":"tail_empty","op":"read","path":"empty.txt","tail_lines":3}
    ]))?;

    let (def_sec, all_sec) = text
        .split_once("[ops[1] all]")
        .ok_or("missing second search section")?;
    assert!(
        def_sec.contains("src/live.rs\n1: needle live")
            && !def_sec.contains("ignored/hit.txt")
            && !def_sec.contains("target/gen.txt"),
        "{def_sec}"
    );
    assert!(
        all_sec.contains("src/live.rs\n1: needle live")
            && all_sec.contains("ignored/hit.txt\n1: needle ignored")
            && all_sec.contains("target/gen.txt\n1: needle generated"),
        "{all_sec}"
    );

    let (tail_sec, _) = text
        .split_once("[ops[2] tail2]")
        .and_then(|(_, rest)| rest.split_once("[ops[3] tail_over]"))
        .ok_or("missing tail2 section")?;
    assert!(
        tail_sec.contains("[version=")
            && tail_sec.contains("lines.txt\n4: l4\n5: l5")
            && !tail_sec.contains("3: l3"),
        "{tail_sec}"
    );

    assert!(text.contains("lines.txt\n1: l1\n2: l2"), "{text}");
    assert!(
        text.contains("continue read with start_line=4") && text.contains("empty.txt: empty file"),
        "{text}"
    );
    Ok(())
}

#[test]
fn batch_truncation_separates_per_op_remainders_without_contradicting_start_line() -> Result {
    use std::fmt::Write as _;
    let w = Workspace::new(ToolLimits {
        read_max_bytes: 768,
        read_max_lines: 10,
        ..ToolLimits::default()
    })?;
    let mut big_a = String::new();
    let mut big_b = String::new();
    for i in 1..=30 {
        let _ = writeln!(big_a, "alpha line {i:02} {}", "a".repeat(45));
        let _ = writeln!(big_b, "beta line {i:02} {}", "b".repeat(45));
    }
    w.put("a.txt", &big_a)?;
    w.put("b.txt", &big_b)?;

    let text = w.files(json!([
        {"id":"first","op":"read","path":"a.txt","max_lines":6},
        {"id":"second","op":"read","path":"b.txt"}
    ]))?;
    assert!(text.contains("truncated ("), "{text}");
    assert!(text.contains("B in resume]"), "{text}");
    assert!(
        text.contains("continue read with start_line=7")
            && !text.contains("Do not use resume for this limit"),
        "contradictory start_line/resume guidance: {text}"
    );
    Ok(())
}

#[test]
fn shared_line_limit_only_suggests_a_start_after_a_complete_line() -> Result {
    use vela_protocol::FilesystemReport;
    let w = Workspace::new(ToolLimits {
        read_max_bytes: 768,
        read_max_lines: 1,
        ..ToolLimits::default()
    })?;
    w.put("a", &format!("{}\nsecond\n", "a".repeat(1024)))?;
    let outcome = w.call(
        "files",
        json!([
            {"id":"x".repeat(32),"op":"read","path":"a"},
            {"id":"later","op":"read","path":"a"}
        ]),
    )?;
    let ToolOutcome::Success {
        content,
        report: Some(report),
        ..
    } = outcome
    else {
        return Err(format!("expected two limited reads, got {outcome:?}").into());
    };
    assert_eq!(
        content.matches("incomplete scan_limit").count(),
        2,
        "{content}"
    );
    assert!(
        content.contains("start_line=2") && !content.contains("start_line=1"),
        "{content}"
    );
    assert!(
        matches!(report.as_ref(), FilesystemReport::Operations { ops }
        if ops[0].next_start_line == Some(2) && ops[1].next_start_line.is_none())
    );
    Ok(())
}

#[test]
fn lf_snippets_and_anchors_match_the_crlf_text_rendered_by_files() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    w.put("source", "one\r\ntwo\r\nthree\r\n")?;
    w.edit(json!([{
        "path":"source", "version":w.version("source")?,
        "old_text":"one\ntwo", "new_text":"a\nb"
    }]))?;
    w.edit(json!([{
        "path":"source", "version":w.version("source")?, "line":2,
        "old_text":"b\nthree", "new_text":"x\ny"
    }]))?;
    assert_eq!(
        fs::read_to_string(w.root().join("source"))?,
        "a\r\nx\r\ny\r\n"
    );
    Ok(())
}

#[cfg(windows)]
#[test]
fn windows_separators_share_one_version_and_results_use_slashes() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    w.edit(json!([{"path":r"目录\笔记.txt", "content":"one\r\ntwo\r\n"}]))?;
    let tag = w.version(r".\目录\笔记.txt")?;
    assert_eq!(tag, w.version("目录/笔记.txt")?);
    let results = w.files(json!([
        {"id":"s","op":"search","path":".","glob":"目录/*.txt","query":"two"},
        {"id":"r","op":"context","from":"s","context":1}
    ]))?;
    assert!(results.contains("目录/笔记.txt\n2: two"), "{results}");
    w.edit(json!([{"path":"目录/笔记.txt","version":tag,"old_text":"one","new_text":"three"}]))?;
    assert_eq!(
        fs::read_to_string(w.root().join("目录/笔记.txt"))?,
        "three\r\ntwo\r\n"
    );
    Ok(())
}

#[cfg(windows)]
#[test]
fn windows_devices_streams_and_non_relative_names_are_rejected_before_access() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    w.put("plain", "unchanged")?;
    for path in [
        r"C:\file",
        r"C:relative",
        r"\\server\share\x",
        r"\\?\C:\file",
        r"\rooted",
        r"dir\..\file",
        "plain:stream",
        "plain::$DATA",
        "NUL",
        "con.TXT",
        "dir/PrN.txt",
        "Lpt¹.txt",
        "COM1 .log",
        "plain.",
        "dir /file",
        "dir./file",
    ] {
        w.rejected(
            "edit",
            json!([{"path":path, "content":"PRIVATE"}]),
            "invalid_path",
        )?;
        w.rejected(
            "files",
            json!([{"id":"r","op":"read","path":path}]),
            "invalid_path",
        )?;
    }
    assert_eq!(fs::read_to_string(w.root().join("plain"))?, "unchanged");
    assert_eq!(fs::read_dir(w.root())?.count(), 1);
    Ok(())
}

#[cfg(any(windows, target_os = "macos"))]
#[test]
fn conflicting_case_or_unicode_aliases_never_partially_commit() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    for (first, second) in [("Note", "NOTE"), ("dir", "Dir/child"), ("é", "e\u{301}")] {
        w.rejected(
            "edit",
            json!([
                {"path":first, "content":"first"}, {"path":second, "content":"second"}
            ]),
            "conflicting_paths",
        )?;
    }
    assert_eq!(fs::read_dir(w.root())?.count(), 0);
    Ok(())
}

#[cfg(windows)]
#[test]
fn normalizing_a_workspace_does_not_hide_a_junction_in_its_ancestors() -> Result {
    let dirs = tempfile::tempdir()?;
    let actual = dirs.path().join("actual");
    let alias = dirs.path().join("alias");
    fs::create_dir_all(actual.join("project"))?;
    fs::write(actual.join("project/file"), "PRIVATE")?;
    junction::create(&actual, &alias)?;

    let root = alias.join("project");
    let mut tools = start_tool_harness(ToolModuleConfig::new(&root))?;
    let outcome = plan(
        &tools.bus,
        &root,
        "files",
        json!([{"op":"read","id":"file","path":"file"}]),
    )?;
    assert!(matches!(outcome, ToolOutcome::Error { message, .. }
        if message.contains("stale_filesystem") && !message.contains("PRIVATE")));
    let _ = tools
        .runtime
        .shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[cfg(windows)]
#[test]
fn junction_never_grants_access_to_an_external_tree() -> Result {
    let w = Workspace::new(ToolLimits::default())?;
    let outside = tempfile::tempdir()?;
    fs::write(outside.path().join("secret"), "PRIVATE")?;
    junction::create(outside.path(), w.root().join("redirect"))?;
    for path in ["redirect/secret", r"redirect\secret"] {
        let read = w.call("files", json!([{"id":"r","op":"read","path":path}]))?;
        assert!(matches!(read, ToolOutcome::Error {message, ..} if !message.contains("PRIVATE")));
    }
    let listing = w.files(json!([{"id":"l","op":"list","path":".","include_ignored":true}]))?;
    assert!(
        !listing.contains("redirect") && !listing.contains("secret"),
        "{listing}"
    );
    assert!(matches!(
        w.call("edit", json!([{"path":"redirect/new","content":"text"}]))?,
        ToolOutcome::Error { .. }
    ));
    assert!(!outside.path().join("new").exists());
    Ok(())
}
