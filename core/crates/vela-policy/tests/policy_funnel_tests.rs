//! Black-box integration tests for `vela-policy` four-layer funnel, bypasses,
//! boundary checks, lazy `ToolList` refresh, and `ConfigUpdated` / revision reconciliation.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde_json::json;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;
use vela_bus::{
    BusHandle, BusRuntime, DeliveryLane, DispatchTable, ModuleContext, ModuleId, ModuleSpec,
};
use vela_protocol::contracts::config::{
    ConfigGetPolicyRules, ConfigSection, ConfigUpdated, PolicyStaticConfig,
};
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::contracts::policy::{ApprovalRequired, PolicyCheck, ToolCallVerdict};
use vela_protocol::contracts::tool::{ToolDescriptorSummary, ToolExecutionMode, ToolList};
use vela_protocol::{
    Envelope, JsonSchema, PolicyMode, RunId, SessionId, ToolArguments, ToolCall, ToolCallId,
    ToolExposure, ToolRiskLevel, ToolSchema, TraceContext,
};

// Only the `#[cfg(unix)]` symlink test cancels a run, so the two control types are unix-only.
#[cfg(unix)]
use vela_protocol::CancelReason;
#[cfg(unix)]
use vela_protocol::contracts::control::RunCancelNotice;

use vela_policy::{PolicyModuleConfig, spawn_policy_module};

fn make_descriptor(name: &str, risk: ToolRiskLevel) -> ToolDescriptorSummary {
    ToolDescriptorSummary {
        registration_id: 0,
        schema: ToolSchema {
            name: name.to_owned(),
            description: format!("mock {name}"),
            parameters_schema: JsonSchema::new(json!({})),
        },
        risk_level: risk,
        exposure: ToolExposure::Core,
        mode: ToolExecutionMode::ModeA,
        main_session_only: false,
    }
}

fn default_descriptors() -> Vec<ToolDescriptorSummary> {
    vec![
        make_descriptor("files", ToolRiskLevel::ReadOnly),
        make_descriptor("edit", ToolRiskLevel::Mutating),
        make_descriptor("shell", ToolRiskLevel::Destructive),
    ]
}

fn spawn_mock_tool_module(
    runtime: &mut BusRuntime,
    tools: Arc<Mutex<Vec<ToolDescriptorSummary>>>,
    list_calls: Arc<AtomicUsize>,
) -> Result<(), Box<dyn Error>> {
    let mod_id = ModuleId::new("mock-tool")?;
    let spec = ModuleSpec::new(mod_id.clone(), ShutdownPhase::Passive);
    runtime.spawn_module(
        spec,
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) =
                bus.register_command::<ToolList>(&mod_id, mailbox.clone(), DeliveryLane::Normal)
            {
                let tools_ref = Arc::clone(&tools);
                let calls_ref = Arc::clone(&list_calls);
                table.on_command::<ToolList>(op, move |_ctx, _env, reply| {
                    calls_ref.fetch_add(1, Ordering::Relaxed);
                    let list = tools_ref.lock().map_or_else(|_| Vec::new(), |g| g.clone());
                    reply.reply(Ok(list));
                });
            }
        },
    )?;
    Ok(())
}

fn spawn_mock_config_module(
    runtime: &mut BusRuntime,
    policy_cfg: Arc<Mutex<PolicyStaticConfig>>,
    get_calls: Arc<AtomicUsize>,
) -> Result<(), Box<dyn Error>> {
    let mod_id = ModuleId::new("mock-config")?;
    let spec = ModuleSpec::new(mod_id.clone(), ShutdownPhase::Passive);
    runtime.spawn_module(
        spec,
        move |bus, mailbox, table: &mut DispatchTable<ModuleContext<()>>| {
            if let Ok(op) = bus.register_command::<ConfigGetPolicyRules>(
                &mod_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                let cfg_ref = Arc::clone(&policy_cfg);
                let calls_ref = Arc::clone(&get_calls);
                table.on_command::<ConfigGetPolicyRules>(op, move |_ctx, _env, reply| {
                    calls_ref.fetch_add(1, Ordering::Relaxed);
                    let cfg = cfg_ref
                        .lock()
                        .map_or_else(|_| PolicyStaticConfig::default(), |g| g.clone());
                    reply.reply(Ok(cfg));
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

fn make_call(id: &str, name: &str, args: serde_json::Value) -> Result<ToolCall, Box<dyn Error>> {
    Ok(ToolCall {
        id: ToolCallId::new(id)?,
        name: name.to_owned(),
        arguments: ToolArguments::Valid(args),
    })
}

fn base_trace(sess: &str, run: &str) -> Result<TraceContext, Box<dyn Error>> {
    Ok(TraceContext::new()
        .with_session_id(SessionId::new(sess)?)
        .with_root_session_id(SessionId::new(sess)?)
        .with_run_id(RunId::new(run)?))
}

fn check_single(
    bus: &BusHandle,
    mode: PolicyMode,
    revision: u64,
    ws: &Path,
    call: ToolCall,
) -> Result<ToolCallVerdict, Box<dyn Error>> {
    let env = Envelope::new(
        base_trace("sess-1", "run-1")?,
        PolicyCheck {
            policy_mode: mode,
            expected_config_revision: revision,
            working_directory: ws.to_path_buf(),
            tool_calls: vec![call],
            cancellation: CancellationToken::new(),
        },
    );
    let reply = bus.send_command_wait(env, Duration::from_secs(2))??;
    Ok(reply.verdicts.into_iter().next().ok_or("missing verdict")?)
}

#[test]
fn bypasses_malformed_and_unknown_tools_without_prompt() -> Result<(), Box<dyn Error>> {
    let ws = tempdir()?;
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    let tools = Arc::new(Mutex::new(default_descriptors()));
    let tool_calls_cnt = Arc::new(AtomicUsize::new(0));
    spawn_mock_tool_module(&mut rt, Arc::clone(&tools), Arc::clone(&tool_calls_cnt))?;
    let obs = spawn_approval_observer(&mut rt, "obs-bypass")?;

    let handle = spawn_policy_module(
        &mut rt,
        PolicyModuleConfig {
            warmup_tool_cache_on_start: false,
            ..PolicyModuleConfig::default()
        },
        PolicyStaticConfig {
            revision: 1,
            ..PolicyStaticConfig::default()
        },
    )?;

    let malformed = ToolCall {
        id: ToolCallId::new("call-mal")?,
        name: "shell".to_owned(),
        arguments: ToolArguments::Malformed {
            raw: "{bad".to_owned(),
            error: "eof".to_owned(),
        },
    };
    let unknown = make_call("call-unk", "nonexistent_tool", json!({}))?;

    let env = Envelope::new(
        base_trace("sess-1", "run-1")?,
        PolicyCheck {
            policy_mode: PolicyMode::Interactive,
            expected_config_revision: 1,
            working_directory: ws.path().to_path_buf(),
            tool_calls: vec![malformed, unknown],
            cancellation: CancellationToken::new(),
        },
    );
    let reply = bus.send_command_wait(env, Duration::from_secs(2))??;
    assert_eq!(reply.verdicts.len(), 2);
    assert!(matches!(reply.verdicts[0], ToolCallVerdict::Allow { .. }));
    assert!(matches!(reply.verdicts[1], ToolCallVerdict::Allow { .. }));
    assert_eq!(tool_calls_cnt.load(Ordering::Relaxed), 1);
    assert!(obs.try_recv().is_err());

    if let Ok(mut guard) = tools.lock() {
        guard.push(make_descriptor("mcp_deploy", ToolRiskLevel::Mutating));
    }
    let mcp_call = make_call("call-mcp", "mcp_deploy", json!({ "env": "staging" }))?;
    let verdict = check_single(&bus, PolicyMode::WorkspaceAuto, 1, ws.path(), mcp_call)?;
    assert!(matches!(verdict, ToolCallVerdict::Allow { .. }));
    assert_eq!(tool_calls_cnt.load(Ordering::Relaxed), 2);
    assert!(handle.metrics().cached_tool_count >= 4);

    let _ = rt.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

#[test]
fn static_deny_cannot_be_bypassed_by_full_auto_or_allow_rules() -> Result<(), Box<dyn Error>> {
    let ws = tempdir()?;
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    let tools = Arc::new(Mutex::new(default_descriptors()));
    spawn_mock_tool_module(&mut rt, tools, Arc::new(AtomicUsize::new(0)))?;

    let policy_cfg = PolicyStaticConfig {
        revision: 1,
        allow: vec!["files".to_owned(), "shell".to_owned()],
        deny: vec!["sudo".to_owned(), "rm -rf".to_owned()],
        protected_paths: vec![PathBuf::from(".env")],
    };
    let _handle = spawn_policy_module(&mut rt, PolicyModuleConfig::default(), policy_cfg)?;

    let env_read = make_call("c1", "files", json!({ "path": ".env" }))?;
    assert!(matches!(
        check_single(&bus, PolicyMode::FullAuto, 1, ws.path(), env_read)?,
        ToolCallVerdict::Deny { .. }
    ));

    let shadow_read = make_call("c2", "files", json!({ "path": "/etc/shadow" }))?;
    assert!(matches!(
        check_single(&bus, PolicyMode::FullAuto, 1, ws.path(), shadow_read)?,
        ToolCallVerdict::Deny { .. }
    ));

    let sudo_shell = make_call("c3", "shell", json!({ "command": "sudo ls" }))?;
    assert!(matches!(
        check_single(&bus, PolicyMode::FullAuto, 1, ws.path(), sudo_shell)?,
        ToolCallVerdict::Deny { .. }
    ));

    let cat_rm = make_call("c4", "shell", json!({ "command": "rm -rf /" }))?;
    assert!(matches!(
        check_single(&bus, PolicyMode::FullAuto, 1, ws.path(), cat_rm)?,
        ToolCallVerdict::Deny { .. }
    ));

    let protected_redirect = make_call("c5", "shell", json!({ "command": "echo example > .env" }))?;
    assert!(matches!(
        check_single(
            &bus,
            PolicyMode::WorkspaceAuto,
            1,
            ws.path(),
            protected_redirect
        )?,
        ToolCallVerdict::Deny { .. }
    ));

    let _ = rt.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

#[cfg(unix)]
#[test]
fn symlink_escape_requires_approval_in_workspace_auto() -> Result<(), Box<dyn Error>> {
    let ws = tempdir()?;
    let outside = tempdir()?;
    std::fs::write(outside.path().join("secret.txt"), "secret")?;
    std::os::unix::fs::symlink(outside.path(), ws.path().join("escape_link"))?;

    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    let tools = Arc::new(Mutex::new(default_descriptors()));
    spawn_mock_tool_module(&mut rt, tools, Arc::new(AtomicUsize::new(0)))?;
    let obs = spawn_approval_observer(&mut rt, "obs-symlink")?;

    let handle = spawn_policy_module(
        &mut rt,
        PolicyModuleConfig::default(),
        PolicyStaticConfig {
            revision: 1,
            ..PolicyStaticConfig::default()
        },
    )?;

    let escape_write = make_call(
        "c-sym",
        "edit",
        json!({ "path": "escape_link/new.txt", "content": "x" }),
    )?;
    assert!(matches!(
        check_single(
            &bus,
            PolicyMode::FullAuto,
            1,
            ws.path(),
            escape_write.clone()
        )?,
        ToolCallVerdict::Allow { .. }
    ));
    let env = Envelope::new(
        base_trace("sess-sym", "run-sym")?,
        PolicyCheck {
            policy_mode: PolicyMode::WorkspaceAuto,
            expected_config_revision: 1,
            working_directory: ws.path().to_path_buf(),
            tool_calls: vec![escape_write],
            cancellation: CancellationToken::new(),
        },
    );

    let bus_clone = bus.clone();
    let join = std::thread::spawn(move || bus_clone.send_command_wait(env, Duration::from_secs(2)));

    let approval = obs.recv_timeout(Duration::from_secs(2))?;
    assert_eq!(approval.tool_name, "edit");

    bus.send_control(
        handle.mailbox(),
        Envelope::new(
            TraceContext::new(),
            RunCancelNotice {
                run_id: RunId::new("run-sym")?,
                reason: CancelReason::UserRequested,
            },
        ),
    )?;
    let _ = join.join();
    let _ = rt.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

#[test]
fn config_hot_reload_and_revision_reconciliation_apply_immediately() -> Result<(), Box<dyn Error>> {
    let ws = tempdir()?;
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    let tools = Arc::new(Mutex::new(default_descriptors()));
    spawn_mock_tool_module(&mut rt, tools, Arc::new(AtomicUsize::new(0)))?;

    let shared_cfg = Arc::new(Mutex::new(PolicyStaticConfig {
        revision: 1,
        ..PolicyStaticConfig::default()
    }));
    let cfg_calls = Arc::new(AtomicUsize::new(0));
    spawn_mock_config_module(&mut rt, Arc::clone(&shared_cfg), Arc::clone(&cfg_calls))?;

    let handle = spawn_policy_module(
        &mut rt,
        PolicyModuleConfig::default(),
        PolicyStaticConfig {
            revision: 1,
            ..PolicyStaticConfig::default()
        },
    )?;

    if let Ok(mut guard) = shared_cfg.lock() {
        *guard = PolicyStaticConfig {
            revision: 2,
            allow: Vec::new(),
            deny: vec!["edit".to_owned()],
            protected_paths: Vec::new(),
        };
    }

    let write_call = make_call("c-w", "edit", json!({ "path": "a.txt", "content": "hi" }))?;
    let verdict = check_single(&bus, PolicyMode::FullAuto, 2, ws.path(), write_call)?;
    assert!(matches!(verdict, ToolCallVerdict::Deny { .. }));
    assert_eq!(cfg_calls.load(Ordering::Relaxed), 1);
    assert_eq!(handle.metrics().config_revision, 2);

    if let Ok(mut guard) = shared_cfg.lock() {
        *guard = PolicyStaticConfig {
            revision: 3,
            allow: vec!["edit".to_owned()],
            deny: Vec::new(),
            protected_paths: Vec::new(),
        };
    }
    bus.publish_event(&Envelope::new(
        TraceContext::new(),
        ConfigUpdated {
            revision: 3,
            changed_sections: vec![ConfigSection::Policy],
        },
    ));

    for _ in 0..40 {
        if handle.metrics().config_revision == 3 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(handle.metrics().config_revision, 3);

    let write_call_2 = make_call("c-w2", "edit", json!({ "path": "a.txt", "content": "hi" }))?;
    let verdict_2 = check_single(&bus, PolicyMode::Interactive, 3, ws.path(), write_call_2)?;
    assert!(matches!(verdict_2, ToolCallVerdict::Allow { .. }));

    let _ = rt.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}
