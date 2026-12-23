//! Ignored performance measurement for `search` over a large tree.
#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use std::error::Error;
use std::time::Duration;

use serde_json::json;
use vela_protocol::ToolOutcome;
use vela_tool::{ToolLimits, ToolModuleConfig};

mod common;

use common::{TempDir, plan, start_tool_harness};

#[test]
#[ignore = "performance measurement; run with --ignored --nocapture"]
fn perf_search_over_a_large_tree() -> Result<(), Box<dyn Error>> {
    const FILES: usize = 5_000;
    const PKGS: usize = 20;

    let tmp = TempDir::new("search-perf")?;
    let lines = "fn handler() { let needle_value = 42; }\n".repeat(20);
    for pkg in 0..PKGS {
        let dir = tmp.path().join(format!("pkg{pkg}"));
        std::fs::create_dir_all(&dir)?;
        for file in 0..FILES / PKGS {
            std::fs::write(dir.join(format!("mod{file}.rs")), lines.as_bytes())?;
        }
    }

    // Allow one output row per file, while retaining the global hit ceiling.
    let limits = ToolLimits {
        search_max_matches: FILES,
        ..ToolLimits::default()
    };
    let mut h = start_tool_harness(ToolModuleConfig::new(tmp.path()).with_limits(limits))?;

    let cases = [
        ("glob-only", json!({ "glob": "**/*.rs" })),
        (
            "count",
            json!({ "query": "needle_value", "output": "count" }),
        ),
        (
            "files",
            json!({ "query": "needle_value", "output": "files" }),
        ),
        (
            "matches",
            json!({ "query": "needle_value", "output": "matches", "max_matches": 500 }),
        ),
        (
            "first-hit",
            json!({ "query": "needle_value", "output": "matches", "max_matches": 1 }),
        ),
        (
            "multiline",
            json!({ "query": "42; }\nfn handler", "multiline":true, "output":"count" }),
        ),
        (
            "multiline-limit",
            json!({ "query": "42; }\nfn handler", "multiline":true }),
        ),
    ];

    println!("\nfixture: {FILES} files x 20 lines");
    if cfg!(debug_assertions) {
        println!(
            "warning: debug build — timings are far slower than release; rerun with --release"
        );
    }
    for (label, args) in cases {
        let started = std::time::Instant::now();
        let mut op = args;
        op["op"] = json!("search");
        op["id"] = json!("q");
        let out = plan(&h.bus, tmp.path(), "files", json!([op]))?;
        let elapsed = started.elapsed();
        let ToolOutcome::Success { content, .. } = out else {
            return Err(format!("{out:?}").into());
        };
        let expected = if label == "multiline-limit" {
            "q] incomplete scan_limit"
        } else {
            "q] ok"
        };
        assert!(
            content.contains(expected) && content.contains("mod"),
            "{label}: {}",
            content.lines().next().unwrap_or_default()
        );
        let summary = format!("{} bytes", content.len());
        println!(
            "{label:>10}: {:>8.1} ms  {summary}",
            elapsed.as_secs_f64() * 1000.0
        );
    }

    let report = h
        .runtime
        .shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}
