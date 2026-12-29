//! Integration tests for Mode A entry validation, before any tool runs.

use std::error::Error;
use std::time::Duration;

use serde_json::json;
use vela_protocol::contracts::tool::ToolList;
use vela_protocol::{
    CancellationToken, Envelope, ModelErrorCode, ToolArguments, ToolFilter, ToolOutcome,
    TraceContext,
};
use vela_tool::ToolModuleConfig;

mod common;

use common::{TempDir, exec_cmd, start_tool_harness};

#[test]
fn entry_validation_fast_fails_without_tool_started_events() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("entry")?;
    let mut h = start_tool_harness(ToolModuleConfig::new(tmp.path()).with_web_search_hosted(true))?;

    let listed = h.bus.send_command_wait(
        Envelope::new(TraceContext::new(), ToolList { filter: None }),
        Duration::from_secs(2),
    )??;
    assert!(listed.iter().any(|t| t.schema.name == "shell"));
    assert!(listed.iter().any(|t| t.schema.name == "discover_tools"));
    assert!(listed.iter().any(|t| t.schema.name == "delegate_task"));
    assert!(listed.iter().any(|t| t.schema.name == "read_skill_page"));
    assert!(listed.iter().any(|t| t.schema.name == "web_search"));
    for name in [
        "workspace_search",
        "files",
        "edit",
        "delegate_task",
        "activate_skill",
        "discover_skills",
        "read_skill_page",
        "web_search",
    ] {
        let outcome = exec_cmd(
            &h.bus,
            name,
            ToolArguments::Valid(json!({})),
            ToolFilter::All,
            (None, CancellationToken::new()),
        )?;
        assert!(
            matches!(
                outcome,
                ToolOutcome::Error {
                    code: ModelErrorCode::ToolNotFound,
                    ..
                }
            ),
            "{name}"
        );
    }

    assert!(h.started_events.lock().is_ok_and(|g| g.is_empty()));
    let _ = h
        .runtime
        .shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}

#[test]
fn invalid_calls_do_not_start_work() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("invalid")?;
    let mut h = start_tool_harness(ToolModuleConfig::new(tmp.path()).with_web_search_hosted(true))?;
    // 1. Unknown tool
    let out1 = exec_cmd(
        &h.bus,
        "does_not_exist",
        ToolArguments::Valid(json!({})),
        ToolFilter::All,
        (None, CancellationToken::new()),
    )?;
    assert!(matches!(
        out1,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolNotFound,
            ..
        }
    ));

    // 2. Disallowed by allowlist
    let out2 = exec_cmd(
        &h.bus,
        "shell",
        ToolArguments::Valid(json!({ "command": "a.txt" })),
        ToolFilter::Deny(vec!["shell".to_owned()]),
        (None, CancellationToken::new()),
    )?;
    assert!(matches!(
        out2,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolNotFound,
            ..
        }
    ));

    // 3. Malformed arguments
    let out3 = exec_cmd(
        &h.bus,
        "shell",
        ToolArguments::Malformed {
            raw: "{bad".to_owned(),
            error: "expected value".to_owned(),
        },
        ToolFilter::All,
        (None, CancellationToken::new()),
    )?;
    assert!(matches!(
        out3,
        ToolOutcome::Error {
            code: ModelErrorCode::InvalidToolArgs,
            ..
        }
    ));

    // 4. Schema validation failure (wrong type for `command`)
    let out4 = exec_cmd(
        &h.bus,
        "shell",
        ToolArguments::Valid(json!({ "command": 1 })),
        ToolFilter::All,
        (None, CancellationToken::new()),
    )?;
    assert!(matches!(
        out4,
        ToolOutcome::Error {
            code: ModelErrorCode::InvalidToolArgs,
            ..
        }
    ));

    assert!(h.started_events.lock().is_ok_and(|g| g.is_empty()));
    let report = h
        .runtime
        .shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}

#[test]
fn invalid_arguments_report_the_constraint_without_echoing_input() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("private-args")?;
    let mut h = start_tool_harness(ToolModuleConfig::new(tmp.path()).with_web_search_hosted(true))?;
    for (args, constraint) in [
        (
            ToolArguments::Malformed {
                raw: "PRIVATE".into(),
                error: "PRIVATE".into(),
            },
            "malformed_json",
        ),
        (
            ToolArguments::Valid(json!({"command":"PRIVATE","timeout_ms":"PRIVATE"})),
            "timeout_ms",
        ),
        (
            ToolArguments::Valid(json!({"command":"file","PRIVATE":1})),
            "additionalProperties",
        ),
        (ToolArguments::Valid(json!({"command":1})), "command"),
    ] {
        let out = exec_cmd(
            &h.bus,
            "shell",
            args,
            ToolFilter::All,
            (None, CancellationToken::new()),
        )?;
        let ToolOutcome::Error {
            code: ModelErrorCode::InvalidToolArgs,
            message,
            ..
        } = out
        else {
            return Err("expected input rejection".into());
        };
        assert!(message.contains(constraint), "{message}");
        assert!(!message.contains("PRIVATE"));
    }
    assert!(h.started_events.lock().is_ok_and(|g| g.is_empty()));
    h.runtime
        .shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    Ok(())
}
