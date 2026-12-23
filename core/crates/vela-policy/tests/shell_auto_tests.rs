//! Black-box integration tests for `WorkspaceAuto` smart `shell` static analysis
//! and `ApprovalScope::CommandPrefix` anti-bypass protections.

use std::error::Error;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use serde_json::json;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;
use vela_bus::{
    BusHandle, BusRuntime, DeliveryLane, DispatchTable, ModuleContext, ModuleId, ModuleSpec,
};
use vela_protocol::contracts::config::PolicyStaticConfig;
use vela_protocol::contracts::control::{RunCancelNotice, ShutdownPhase};
use vela_protocol::contracts::policy::{
    ApprovalRequired, ApprovalSubmit, ApprovalSubmitError, PolicyCheck, ToolCallVerdict,
};
use vela_protocol::contracts::tool::{ToolDescriptorSummary, ToolExecutionMode, ToolList};
use vela_protocol::{
    ApprovalDecision, ApprovalScope, CancelReason, Envelope, JsonSchema, PolicyMode, RunId,
    SessionId, ToolArguments, ToolCall, ToolCallId, ToolExposure, ToolRiskLevel, ToolSchema,
    TraceContext,
};

use vela_policy::{PolicyHandle, PolicyModuleConfig, spawn_policy_module};

fn setup_shell_tool(rt: &mut BusRuntime) -> Result<(), Box<dyn Error>> {
    let mod_id = ModuleId::new("mock-tool-shell")?;
    let spec = ModuleSpec::new(mod_id.clone(), ShutdownPhase::Passive);
    let list = vec![ToolDescriptorSummary {
        registration_id: 0,
        schema: ToolSchema {
            name: "shell".to_owned(),
            description: "shell".to_owned(),
            parameters_schema: JsonSchema::new(json!({})),
        },
        risk_level: ToolRiskLevel::Destructive,
        exposure: ToolExposure::Core,
        mode: ToolExecutionMode::ModeA,
        main_session_only: false,
    }];
    rt.spawn_module(
        spec,
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) =
                bus.register_command::<ToolList>(&mod_id, mailbox.clone(), DeliveryLane::Normal)
            {
                table.on_command::<ToolList>(op, move |_ctx, _env, reply| {
                    reply.reply(Ok(list.clone()));
                });
            }
        },
    )?;
    Ok(())
}

fn spawn_approval_observer(
    runtime: &mut BusRuntime,
    name: &str,
) -> Result<mpsc::Receiver<ApprovalRequired>, Box<dyn Error>> {
    let (tx, rx) = mpsc::channel();
    let mod_id = ModuleId::new(name)?;
    let spec = ModuleSpec::new(mod_id.clone(), ShutdownPhase::Passive);
    runtime.spawn_module(
        spec,
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            let op = bus.subscribe_event::<ApprovalRequired>(&mod_id, mailbox.clone());
            table.on_event::<ApprovalRequired>(op, move |_ctx, env| {
                let _ = tx.send(env.payload);
            });
        },
    )?;
    Ok(rx)
}

fn shell_call(id: &str, command: &str) -> Result<ToolCall, Box<dyn Error>> {
    Ok(ToolCall {
        id: ToolCallId::new(id)?,
        name: "shell".to_owned(),
        arguments: ToolArguments::Valid(json!({ "command": command })),
    })
}

fn try_shell_auto(
    bus: &BusHandle,
    handle: &PolicyHandle,
    obs: &mpsc::Receiver<ApprovalRequired>,
    ws: &Path,
    command: &str,
) -> Result<bool, Box<dyn Error>> {
    let run_id = RunId::new("run-sh")?;
    let trace = TraceContext::new()
        .with_session_id(SessionId::new("sess-sh")?)
        .with_root_session_id(SessionId::new("sess-sh")?)
        .with_run_id(run_id.clone());
    let env = Envelope::new(
        trace,
        PolicyCheck {
            policy_mode: PolicyMode::WorkspaceAuto,
            expected_config_revision: 1,
            working_directory: ws.to_path_buf(),
            tool_calls: vec![shell_call("c", command)?],
            cancellation: CancellationToken::new(),
        },
    );

    let bus_bg = bus.clone();
    let worker = std::thread::spawn(move || bus_bg.send_command_wait(env, Duration::from_secs(2)));

    if let Ok(_approval) = obs.recv_timeout(Duration::from_millis(30)) {
        bus.send_control(
            handle.mailbox(),
            Envelope::new(
                TraceContext::new(),
                RunCancelNotice {
                    run_id,
                    reason: CancelReason::UserRequested,
                },
            ),
        )?;
        let _ = worker.join();
        return Ok(false);
    }

    let reply = worker.join().map_err(|_| "join")???;
    Ok(matches!(reply.verdicts[0], ToolCallVerdict::Allow { .. }))
}

#[test]
#[allow(clippy::too_many_lines)]
fn workspace_auto_allows_development_and_prompts_for_elevated_operations()
-> Result<(), Box<dyn Error>> {
    let ws = tempdir()?;
    std::fs::create_dir_all(ws.path().join("src"))?;
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    setup_shell_tool(&mut rt)?;
    let obs = spawn_approval_observer(&mut rt, "obs-auto")?;
    let handle = spawn_policy_module(
        &mut rt,
        PolicyModuleConfig::default(),
        PolicyStaticConfig {
            revision: 1,
            ..PolicyStaticConfig::default()
        },
    )?;

    let allowed_cmds = [
        "git -C src fetch",
        "cargo fetch",
        "go mod download",
        "curl https://example.com",
        "project-tool files | unknown-filter > result.txt",
        "echo first\necho second > result.txt",
        "cargo clean",
        "rm temp.txt",
        "sed -i 's/a/b/' file.txt",
        "curl --version",
        "echo https://example.com",
        "rg 'invoke-webrequest' src",
        #[cfg(windows)]
        "Remove-Item sample.txt",
        #[cfg(windows)]
        "Get-ChildItem -File | Select-String 'note'",
        #[cfg(windows)]
        "Select-String -Path file.txt -Pattern 'note'",
        "project-tool inspect --format=json",
        "./tools/project-tool inspect src/ | another-local-tool summarize",
        "cmake --build build && ninja -C build",
        "cargo fmt --check",
        "npm run lint",
        "go build ./cmd/vela",
        #[cfg(windows)]
        r"Set-Location src; Get-ChildItem . | Format-Table Name",
        #[cfg(windows)]
        r".\tools\project-tool.exe inspect --input=src\lib.rs",
        #[cfg(windows)]
        "git diff -- tui/src/ui/widgets/markdown/adapter.rs | Select-Object -First 120",
        #[cfg(windows)]
        "cargo check -p vela-tui --all-targets --offline 2>&1 | select-object -first 120",
        #[cfg(windows)]
        r#"git diff --stat -- tui/src tui/tests core/crates/vela-core core/e2e; echo "=== untracked ==="; git status --porcelain --untracked-files=all | Select-String '^\?\?'"#,
        #[cfg(windows)]
        "cargo check --offline 2>&1 | SELECT-STRING -Pattern '(warning|error)' -CaseSensitive",
        #[cfg(windows)]
        r"git status --porcelain | Select-Object -First 120 | Select-String '^\?\?'",
        #[cfg(windows)]
        "git diff --stat | Select-String -Raw 'src' | Select-String -SimpleMatch 'test'",
        "cargo test -q",
        "RUST_LOG=debug cargo test",
        "CACHE_DIR=./cache cargo check",
        "cargo check && cargo clippy",
        "git status && git diff --stat",
        "git branch --show-current",
        "cd src && rg 'fn main' .",
        "find src -name '*.rs'",
        "awk '{print $1}' Cargo.toml",
        #[cfg(not(windows))]
        "cargo test 2>&1 >/dev/null",
        #[cfg(windows)]
        "cargo test 2>&1 > $null",
    ];
    for cmd in allowed_cmds {
        assert!(
            try_shell_auto(&bus, &handle, &obs, ws.path(), cmd)?,
            "expected safe command to be auto-allowed: {cmd}"
        );
    }

    let ask_cmds = [
        "git branch -D local-topic",
        "bash -c 'printf sample'",
        "echo $(whoami)",
        "echo `id`",
        "cat <(ls)",
        "find . -delete",
        "find . -exec rm {} +",
        "awk '{system(\"id\")}' file.txt",
        "git -c core.fsmonitor=evil status",
        #[cfg(windows)]
        "CMD.EXE /c echo sample",
        "project-tool inspect --input=../outside.txt",
        "../outside-tool inspect",
        "project-tool inspect --endpoint=https://example.com",
        "project-tool files | unknown-filter > ../result.txt",
        "echo sample > '../folder with spaces/result.txt'",
        "echo first\necho second > ../result.txt",
        "curl example.com",
        "CACHE_DIR=../cache cargo check",
        "bash -c 'curl example.com'",
        "bash -c 'cat ../outside.txt'",
        "python -c \"open('../outside.txt')\"",
        "node -e \"fetch('https://example.com')\"",
        "cargo install example",
        "npm publish",
        #[cfg(windows)]
        r"project-tool inspect --input=..\outside.txt",
        #[cfg(windows)]
        r"project-tool inspect -InputPath:C:\Windows\win.ini",
        #[cfg(windows)]
        r"Set-Location ..\; project-tool inspect",
        #[cfg(windows)]
        "Set-Location HKLM:; project-tool inspect",
        "Select-String -Path ../file.txt -Pattern 'note'",
        "git push origin main",
        "cd .. && ls",
    ];
    for cmd in ask_cmds {
        assert!(
            !try_shell_auto(&bus, &handle, &obs, ws.path(), cmd)?,
            "expected risky command to require user approval: {cmd}"
        );
    }

    let _ = rt.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

fn assert_prompts_for_approval(
    bus: &BusHandle,
    handle: &PolicyHandle,
    obs: &mpsc::Receiver<ApprovalRequired>,
    ws: &Path,
    call: ToolCall,
) -> Result<(), Box<dyn Error>> {
    let expected_id = call.id.clone();
    let run_id = RunId::new("run-p")?;
    let trace = TraceContext::new()
        .with_session_id(SessionId::new("sess-p")?)
        .with_root_session_id(SessionId::new("sess-p")?)
        .with_run_id(run_id.clone());
    let env = Envelope::new(
        trace,
        PolicyCheck {
            policy_mode: PolicyMode::Interactive,
            expected_config_revision: 1,
            working_directory: ws.to_path_buf(),
            tool_calls: vec![call],
            cancellation: CancellationToken::new(),
        },
    );
    let bus_bg = bus.clone();
    let worker = std::thread::spawn(move || bus_bg.send_command_wait(env, Duration::from_secs(2)));
    let appr = obs.recv_timeout(Duration::from_secs(2))?;
    assert_eq!(appr.tool_call_id, expected_id);
    bus.send_control(
        handle.mailbox(),
        Envelope::new(
            TraceContext::new(),
            RunCancelNotice {
                run_id,
                reason: CancelReason::UserRequested,
            },
        ),
    )?;
    let _ = worker.join();
    Ok(())
}

fn submit_cmd_prefix(
    bus: &BusHandle,
    approval_id: vela_protocol::ApprovalId,
    tokens: Vec<String>,
) -> Result<
    Result<vela_protocol::contracts::policy::ApprovalSubmitAck, ApprovalSubmitError>,
    Box<dyn Error>,
> {
    Ok(bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            ApprovalSubmit {
                approval_id,
                decision: ApprovalDecision::AllowForSession {
                    scope: ApprovalScope::CommandPrefix { tokens },
                },
            },
        ),
        Duration::from_secs(2),
    )?)
}

#[test]
fn command_prefix_grant_prevents_token_prefix_and_compound_bypass() -> Result<(), Box<dyn Error>> {
    let ws = tempdir()?;
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    setup_shell_tool(&mut rt)?;
    let obs = spawn_approval_observer(&mut rt, "obs-cmd-prefix")?;
    let cfg = PolicyStaticConfig {
        revision: 1,
        ..PolicyStaticConfig::default()
    };
    let handle = spawn_policy_module(&mut rt, PolicyModuleConfig::default(), cfg)?;

    let trace = TraceContext::new()
        .with_session_id(SessionId::new("sess-p")?)
        .with_root_session_id(SessionId::new("sess-p")?)
        .with_run_id(RunId::new("run-p")?);
    let env = Envelope::new(
        trace.clone(),
        PolicyCheck {
            policy_mode: PolicyMode::Interactive,
            expected_config_revision: 1,
            working_directory: ws.path().to_path_buf(),
            tool_calls: vec![shell_call("c1", "cargo test -q")?],
            cancellation: CancellationToken::new(),
        },
    );
    let bus_bg = bus.clone();
    let worker = std::thread::spawn(move || bus_bg.send_command_wait(env, Duration::from_secs(3)));
    let approval = obs.recv_timeout(Duration::from_secs(2))?;

    let bad = submit_cmd_prefix(&bus, approval.approval_id.clone(), vec!["rm".to_owned()])?;
    assert!(matches!(bad, Err(ApprovalSubmitError::InvalidScope(_))));
    let ok = submit_cmd_prefix(
        &bus,
        approval.approval_id,
        vec!["cargo".to_owned(), "test".to_owned()],
    )?;
    assert!(ok.is_ok());
    let _ = worker.join();

    let ls_res = bus.send_command_wait(
        Envelope::new(
            trace.clone(),
            PolicyCheck {
                policy_mode: PolicyMode::Interactive,
                expected_config_revision: 1,
                working_directory: ws.path().to_path_buf(),
                tool_calls: vec![shell_call("c2", "cargo test --offline")?],
                cancellation: CancellationToken::new(),
            },
        ),
        Duration::from_secs(2),
    )??;
    assert!(matches!(ls_res.verdicts[0], ToolCallVerdict::Allow { .. }));

    assert_prompts_for_approval(
        &bus,
        &handle,
        &obs,
        ws.path(),
        shell_call("c3", "cargo testing")?,
    )?;
    assert_prompts_for_approval(
        &bus,
        &handle,
        &obs,
        ws.path(),
        shell_call("c4", "cargo test && rm foo")?,
    )?;

    let _ = rt.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}
