//! Integration tests for the built-in `shell` tool.

use std::error::Error;
use std::time::{Duration, Instant};

use serde_json::json;
use vela_protocol::contracts::tool::ToolExecute;
use vela_protocol::{
    CancellationToken, Envelope, ModelErrorCode, RunId, ToolArguments, ToolCall, ToolCallId,
    ToolFilter, ToolOutcome, TraceContext,
};
use vela_tool::ToolModuleConfig;

mod common;

use common::{TempDir, exec_cmd, start_tool_harness};

#[test]
fn shell_executes_and_handles_nonzero_exit() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("shell-ok")?;
    let mut h = start_tool_harness(ToolModuleConfig::new(tmp.path()))?;

    let ok_cmd = if cfg!(windows) {
        "Write-Output vela-ok"
    } else {
        "echo vela-ok"
    };
    let ok_out = exec_cmd(
        &h.bus,
        "shell",
        ToolArguments::Valid(json!({ "command": ok_cmd })),
        ToolFilter::All,
        (None, CancellationToken::new()),
    )?;
    let ToolOutcome::Success { content, .. } = ok_out else {
        return Err("expected shell success".into());
    };
    assert!(content.contains("vela-ok"));
    let _ = h.finished_events.recv_timeout(Duration::from_secs(1))?;
    let started = h
        .started_events
        .lock()
        .map_err(|_| "tool observer lock poisoned")?
        .first()
        .cloned()
        .ok_or("missing shell start event")?;
    assert_eq!(started.args_summary, ok_cmd);
    assert_eq!(started.command.as_deref(), Some(ok_cmd));

    let fail_cmd = if cfg!(windows) {
        "[Console]::Error.WriteLine('fail-msg'); exit 7"
    } else {
        "echo fail-msg >&2 && exit 7"
    };
    let fail_out = exec_cmd(
        &h.bus,
        "shell",
        ToolArguments::Valid(json!({ "command": fail_cmd })),
        ToolFilter::All,
        (None, CancellationToken::new()),
    )?;
    let ToolOutcome::Error { code, message, .. } = fail_out else {
        return Err("expected nonzero exit failure".into());
    };
    assert_eq!(code, ModelErrorCode::ToolExecFailed);
    assert!(message.contains("exited with code 7"));
    assert!(message.contains("fail-msg"));

    let report = h
        .runtime
        .shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}

#[test]
#[cfg(windows)]
fn shell_runs_powershell_7_with_quoted_paths() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("shell-quotes")?;
    tmp.write_bytes(
        "工作目录 with spaces/输入 [1].txt",
        "路径读取成功\r\n".as_bytes(),
    )?;
    let mut h = start_tool_harness(ToolModuleConfig::new(tmp.path()))?;

    let outcome = exec_cmd(
        &h.bus,
        "shell",
        ToolArguments::Valid(json!({
            "command": concat!(
                "if ($PSVersionTable.PSVersion.Major -ne 7) { exit 8 }; ",
                r#"Get-Content -LiteralPath "输入 [1].txt" && Write-Output 'literal $value and "quotes"'"#
            ),
            "working_dir": "工作目录 with spaces",
        })),
        ToolFilter::All,
        (None, CancellationToken::new()),
    )?;
    let ToolOutcome::Success { content, .. } = outcome else {
        return Err(format!("expected quoted command to succeed, got {outcome:?}").into());
    };
    assert!(content.contains("路径读取成功"), "{content}");
    assert!(
        content.contains(r#"literal $value and "quotes""#),
        "{content}"
    );

    let report = h
        .runtime
        .shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out, []);
    Ok(())
}

#[test]
fn shell_handles_timeout_and_cancellation() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("shell-abort")?;
    let mut h = start_tool_harness(ToolModuleConfig::new(tmp.path()))?;
    let sleep_cmd = if cfg!(windows) {
        "Start-Sleep -Seconds 10"
    } else {
        "sleep 10"
    };

    let timeout_out = exec_cmd(
        &h.bus,
        "shell",
        ToolArguments::Valid(json!({ "command": sleep_cmd })),
        ToolFilter::All,
        (Some(120), CancellationToken::new()),
    )?;
    assert!(matches!(
        timeout_out,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolTimedOut,
            ..
        }
    ));

    let run_id = RunId::new("run-cancel-shell")?;
    let tok = CancellationToken::new();
    let tok_cancel = tok.clone();
    let killer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        tok_cancel.cancel();
    });

    let cancel_res = h.bus.send_command_wait(
        Envelope::new(
            TraceContext::new().with_run_id(run_id),
            ToolExecute {
                expected_extension: None,
                caller_model_id: None,
                tool_call: ToolCall {
                    id: ToolCallId::new("call-cancel")?,
                    name: "shell".to_owned(),
                    arguments: ToolArguments::Valid(json!({ "command": sleep_cmd })),
                },
                tool_allowlist: ToolFilter::All,
                timeout_override_ms: Some(5_000),
                cancellation: tok,
            },
        ),
        Duration::from_secs(3),
    )??;
    let _ = killer.join();
    assert!(matches!(
        cancel_res.outcome,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolCancelled,
            ..
        }
    ));

    for code in [ModelErrorCode::ToolTimedOut, ModelErrorCode::ToolCancelled] {
        let event = h.finished_events.recv_timeout(Duration::from_secs(1))?;
        assert_eq!(event.error_code, Some(code));
    }
    assert!(h.handle.metrics().per_tool.contains_key("shell"));

    let report = h
        .runtime
        .shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}

#[test]
fn shell_reports_exit_code_and_honours_allow_nonzero() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("shell-nonzero")?;
    let mut h = start_tool_harness(ToolModuleConfig::new(tmp.path()))?;

    let strict = exec_cmd(
        &h.bus,
        "shell",
        ToolArguments::Valid(json!({ "command": "exit 3" })),
        ToolFilter::All,
        (None, CancellationToken::new()),
    )?;
    let ToolOutcome::Error { code, message, .. } = strict else {
        return Err("expected a nonzero exit to fail by default".into());
    };
    assert_eq!(code, ModelErrorCode::ToolExecFailed);
    assert!(message.contains("exited with code 3"), "{message}");
    assert!(message.contains("allow_nonzero"), "{message}");

    let lenient = exec_cmd(
        &h.bus,
        "shell",
        ToolArguments::Valid(json!({ "command": "exit 3", "allow_nonzero": true })),
        ToolFilter::All,
        (None, CancellationToken::new()),
    )?;
    let ToolOutcome::Success {
        content, metadata, ..
    } = lenient
    else {
        return Err(format!("expected allow_nonzero to succeed, got {lenient:?}").into());
    };
    assert!(content.contains("exit_code: 3"), "{content}");
    assert_eq!(
        metadata.and_then(|meta| meta.get("exit_code").and_then(serde_json::Value::as_i64)),
        Some(3)
    );

    let report = h
        .runtime
        .shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}

#[test]
fn shell_args_timeout_bounds_a_single_call() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("shell-budget")?;
    let mut h = start_tool_harness(ToolModuleConfig::new(tmp.path()))?;
    let sleep_cmd = if cfg!(windows) {
        "Start-Sleep -Seconds 10"
    } else {
        "sleep 10"
    };

    let started = Instant::now();
    let outcome = exec_cmd(
        &h.bus,
        "shell",
        ToolArguments::Valid(json!({ "command": sleep_cmd, "timeout_ms": 150 })),
        ToolFilter::All,
        (None, CancellationToken::new()),
    )?;
    let elapsed = started.elapsed();

    let ToolOutcome::Error { code, message, .. } = outcome else {
        return Err(format!("expected `timeout_ms` to abort the call, got {outcome:?}").into());
    };
    assert_eq!(code, ModelErrorCode::ToolTimedOut);
    assert!(message.contains("timed out after"), "{message}");
    assert!(message.contains("timeout_ms"), "{message}");
    assert!(
        elapsed < Duration::from_secs(5),
        "the per-call budget was ignored: {elapsed:?}"
    );

    let report = h
        .runtime
        .shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}

#[test]
fn shell_timeout_keeps_the_output_produced_before_the_abort() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("shell-partial")?;
    let mut h = start_tool_harness(ToolModuleConfig::new(tmp.path()))?;
    let cmd = if cfg!(windows) {
        "Write-Output 'early-output'; Start-Sleep -Seconds 10"
    } else {
        "printf 'early-output\\n'; sleep 10"
    };

    let outcome = exec_cmd(
        &h.bus,
        "shell",
        ToolArguments::Valid(json!({ "command": cmd, "timeout_ms": 2000 })),
        ToolFilter::All,
        (None, CancellationToken::new()),
    )?;
    let ToolOutcome::Error { code, message, .. } = outcome else {
        return Err(format!("expected a timeout, got {outcome:?}").into());
    };
    assert_eq!(code, ModelErrorCode::ToolTimedOut);
    assert!(message.contains("early-output"), "{message}");
    assert!(message.contains("no controlling terminal"), "{message}");

    let report = h
        .runtime
        .shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}

#[test]
fn shell_keeps_bounded_output_in_memory() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("shell-spill")?;
    let mut h = start_tool_harness(ToolModuleConfig::new(tmp.path()))?;
    let cmd = if cfg!(windows) {
        "1..20000 | ForEach-Object { \"line $_\" }"
    } else {
        "seq 1 20000 | sed 's/^/line /'"
    };

    let outcome = exec_cmd(
        &h.bus,
        "shell",
        ToolArguments::Valid(json!({ "command": cmd })),
        ToolFilter::All,
        (None, CancellationToken::new()),
    )?;
    let ToolOutcome::Success { content, .. } = outcome else {
        return Err(format!("expected the large output to succeed, got {outcome:?}").into());
    };
    assert!(content.contains("bytes omitted"), "{content}");

    if vela_protocol::contracts::filesystem::FILESYSTEM_SUPPORTED {
        assert!(
            content.contains("capture_limit")
                && content.contains("tail_lines")
                && !content.contains("saved to "),
            "{content}"
        );
    }
    let report = h
        .runtime
        .shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}

fn invoke_shell(
    h: &common::ToolHarness,
    args: serde_json::Value,
) -> Result<ToolOutcome, Box<dyn Error>> {
    exec_cmd(
        &h.bus,
        "shell",
        ToolArguments::Valid(args),
        ToolFilter::All,
        (None, CancellationToken::new()),
    )
}

#[test]
fn shell_output_controls_bound_output_and_preserve_exit_code() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("shell-output-controls")?;
    let mut h = start_tool_harness(ToolModuleConfig::new(tmp.path()))?;
    let seq_fail = if cfg!(windows) {
        "1..40 | ForEach-Object { \"row $_\" }; exit 7"
    } else {
        "seq 1 40 | sed 's/^/row /'; exit 7"
    };

    let head = invoke_shell(
        &h,
        json!({ "command": seq_fail, "allow_nonzero": true, "head_lines": 3 }),
    )?;
    let ToolOutcome::Success {
        content, metadata, ..
    } = head
    else {
        return Err(format!("expected head_lines success, got {head:?}").into());
    };
    assert_eq!(
        metadata.and_then(|m| m.get("exit_code").and_then(serde_json::Value::as_i64)),
        Some(7)
    );
    let content = content.replace("\r\n", "\n");
    assert!(
        content.contains("exit_code: 7")
            && content.contains("row 1\nrow 2\nrow 3")
            && !content.contains("row 4\n"),
        "{content}"
    );

    let tail = invoke_shell(
        &h,
        json!({ "command": seq_fail, "allow_nonzero": true, "tail_lines": 3 }),
    )?;
    let ToolOutcome::Success { content, .. } = tail else {
        return Err(format!("expected tail_lines success, got {tail:?}").into());
    };
    let content = content.replace("\r\n", "\n");
    assert!(
        content.contains("exit_code: 7")
            && content.contains("row 38\nrow 39\nrow 40")
            && !content.contains("row 37\n"),
        "{content}"
    );

    let budgeted = invoke_shell(
        &h,
        json!({ "command": seq_fail, "allow_nonzero": true, "max_output_bytes": 160 }),
    )?;
    let ToolOutcome::Success { content, .. } = budgeted else {
        return Err(format!("expected max_output_bytes success, got {budgeted:?}").into());
    };
    let body = content
        .strip_prefix("exit_code: 7\n")
        .ok_or("missing exit_code header")?;
    assert!(body.len() <= 160, "body exceeded 160 bytes: {}", body.len());

    let invalid = invoke_shell(&h, json!({ "command": "true", "head_lines": 0 }))?;
    assert!(matches!(
        invalid,
        ToolOutcome::Error {
            code: ModelErrorCode::InvalidToolArgs,
            ..
        }
    ));

    let report = h
        .runtime
        .shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn shell_runs_plain_reads_and_attaches_a_prefer_files_advisory() -> Result<(), Box<dyn Error>> {
    let tmp = TempDir::new("shell-guard")?;
    tmp.write_bytes("src/lib.rs", b"pub fn hello_guard() {}\n")?;
    let mut h = start_tool_harness(ToolModuleConfig::new(tmp.path()))?;

    // The command still runs, so the model gets its answer plus the hint that steers
    // the next call instead of paying a round trip for the correction.
    for (command, expected) in [
        ("cat src/lib.rs", "hello_guard"),
        ("ls src", "lib.rs"),
        ("grep -rn hello_guard src", "hello_guard"),
    ] {
        let outcome = exec_cmd(
            &h.bus,
            "shell",
            ToolArguments::Valid(json!({ "command": command })),
            ToolFilter::All,
            (None, CancellationToken::new()),
        )?;
        let ToolOutcome::Success {
            content, metadata, ..
        } = outcome
        else {
            return Err(format!("expected `{command}` to run, got {outcome:?}").into());
        };
        assert!(content.contains(expected), "{command}: {content}");
        assert!(content.contains("prefer_files"), "{command}: {content}");
        assert_eq!(
            metadata.and_then(|m| {
                m.get("advisory")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
            }),
            Some("prefer_files".to_owned()),
            "{command}"
        );
    }

    let piped = exec_cmd(
        &h.bus,
        "shell",
        ToolArguments::Valid(json!({ "command": "cat src/lib.rs | wc -l" })),
        ToolFilter::All,
        (None, CancellationToken::new()),
    )?;
    let ToolOutcome::Success { content, .. } = piped else {
        return Err(format!("expected piped read to run, got {piped:?}").into());
    };
    assert!(content.contains("stdout:\n1"), "{content}");
    assert!(content.contains("prefer_files"), "{content}");

    let deny_files = exec_cmd(
        &h.bus,
        "shell",
        ToolArguments::Valid(json!({ "command": "cat src/lib.rs" })),
        ToolFilter::Deny(vec!["files".to_owned()]),
        (None, CancellationToken::new()),
    )?;
    let ToolOutcome::Success {
        content, metadata, ..
    } = deny_files
    else {
        return Err(format!("expected cat to run when files is denied, got {deny_files:?}").into());
    };
    assert!(content.contains("hello_guard"), "{content}");
    assert!(!content.contains("prefer_files"), "{content}");
    assert_eq!(metadata.and_then(|m| m.get("advisory").cloned()), None);

    let report = h
        .runtime
        .shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    assert_eq!(report.timed_out.len(), 0);
    Ok(())
}
