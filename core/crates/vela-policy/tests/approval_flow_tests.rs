//! Black-box integration tests for sequential batch approvals, same-batch grant reuse,
//! `root_session_id` sub-agent inheritance, `PolicyListPending`, and `RunCancelNotice`.

use std::error::Error;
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
    ApprovalRequired, ApprovalSubmit, ApprovalSubmitError, PolicyCheck, PolicyListPending,
    PolicyUpdateModes, ToolCallVerdict,
};
use vela_protocol::contracts::tool::{ToolDescriptorSummary, ToolExecutionMode, ToolList};
use vela_protocol::{
    ApprovalDecision, ApprovalId, ApprovalScope, CancelReason, Envelope, JsonSchema, PolicyMode,
    RunId, SessionId, ToolArguments, ToolCall, ToolCallId, ToolExposure, ToolRiskLevel, ToolSchema,
    TraceContext,
};

use vela_policy::{PolicyModuleConfig, spawn_policy_module};

fn setup_tool_mock(rt: &mut BusRuntime) -> Result<(), Box<dyn Error>> {
    let mod_id = ModuleId::new("mock-tool-app")?;
    let spec = ModuleSpec::new(mod_id.clone(), ShutdownPhase::Passive);
    let list = vec![
        ToolDescriptorSummary {
            registration_id: 0,
            schema: ToolSchema {
                name: "files".to_owned(),
                description: "read".to_owned(),
                parameters_schema: JsonSchema::new(json!({})),
            },
            risk_level: ToolRiskLevel::ReadOnly,
            exposure: ToolExposure::Core,
            mode: ToolExecutionMode::FilesystemPlan,
            main_session_only: false,
        },
        ToolDescriptorSummary {
            registration_id: 0,
            schema: ToolSchema {
                name: "edit".to_owned(),
                description: "write".to_owned(),
                parameters_schema: JsonSchema::new(json!({})),
            },
            risk_level: ToolRiskLevel::Mutating,
            exposure: ToolExposure::Core,
            mode: ToolExecutionMode::FilesystemPlan,
            main_session_only: true,
        },
        ToolDescriptorSummary {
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
        },
    ];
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

fn call(id: &str, name: &str, args: serde_json::Value) -> Result<ToolCall, Box<dyn Error>> {
    Ok(ToolCall {
        id: ToolCallId::new(id)?,
        name: name.to_owned(),
        arguments: ToolArguments::Valid(args),
    })
}

#[test]
fn sequential_batch_approval_and_single_deny_isolation() -> Result<(), Box<dyn Error>> {
    let ws = tempdir()?;
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    setup_tool_mock(&mut rt)?;
    let obs = spawn_approval_observer(&mut rt, "obs-seq")?;
    let _handle = spawn_policy_module(
        &mut rt,
        PolicyModuleConfig::default(),
        PolicyStaticConfig {
            revision: 1,
            ..PolicyStaticConfig::default()
        },
    )?;

    let trace = TraceContext::new()
        .with_session_id(SessionId::new("root-1")?)
        .with_root_session_id(SessionId::new("root-1")?)
        .with_run_id(RunId::new("run-1")?);

    let env = Envelope::new(
        trace,
        PolicyCheck {
            policy_mode: PolicyMode::Interactive,
            expected_config_revision: 1,
            working_directory: ws.path().to_path_buf(),
            tool_calls: vec![
                call("c1", "files", json!({ "path": "a.txt" }))?,
                call("c2", "edit", json!({ "path": "b.txt", "content": "1" }))?,
                call("c3", "shell", json!({ "command": "cargo build" }))?,
            ],
            cancellation: CancellationToken::new(),
        },
    );

    let bus_bg = bus.clone();
    let worker = std::thread::spawn(move || bus_bg.send_command_wait(env, Duration::from_secs(3)));

    let req1 = obs.recv_timeout(Duration::from_secs(2))?;
    assert_eq!(req1.tool_call_id.as_str(), "c2");
    assert!(obs.try_recv().is_err());

    let ack1 = bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            ApprovalSubmit {
                approval_id: req1.approval_id,
                decision: ApprovalDecision::Deny {
                    reason: Some("nope".to_owned()),
                },
            },
        ),
        Duration::from_secs(2),
    )?;
    assert!(ack1.is_ok());

    let req2 = obs.recv_timeout(Duration::from_secs(2))?;
    assert_eq!(req2.tool_call_id.as_str(), "c3");

    let ack2 = bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            ApprovalSubmit {
                approval_id: req2.approval_id,
                decision: ApprovalDecision::AllowOnce,
            },
        ),
        Duration::from_secs(2),
    )?;
    assert!(ack2.is_ok());

    let reply = worker.join().map_err(|_| "join failed")???;
    assert_eq!(reply.verdicts.len(), 3);
    assert!(matches!(reply.verdicts[0], ToolCallVerdict::Allow { .. }));
    assert!(matches!(
        &reply.verdicts[1],
        ToolCallVerdict::Deny { reason } if reason == "nope"
    ));
    assert!(matches!(reply.verdicts[2], ToolCallVerdict::Allow { .. }));

    let _ = rt.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

fn submit_decision(
    bus: &BusHandle,
    approval_id: ApprovalId,
    decision: ApprovalDecision,
) -> Result<
    Result<vela_protocol::contracts::policy::ApprovalSubmitAck, ApprovalSubmitError>,
    Box<dyn Error>,
> {
    Ok(bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            ApprovalSubmit {
                approval_id,
                decision,
            },
        ),
        Duration::from_secs(2),
    )?)
}

fn list_pending(
    bus: &BusHandle,
    root_session_id: SessionId,
) -> Result<Vec<vela_protocol::contracts::policy::PendingApprovalItem>, Box<dyn Error>> {
    Ok(bus.send_command_wait(
        Envelope::new(TraceContext::new(), PolicyListPending { root_session_id }),
        Duration::from_secs(2),
    )??)
}

fn trace_for(session: &str, root: &str, run: &str) -> Result<TraceContext, Box<dyn Error>> {
    Ok(TraceContext::new()
        .with_session_id(SessionId::new(session)?)
        .with_root_session_id(SessionId::new(root)?)
        .with_run_id(RunId::new(run)?))
}

#[test]
fn changing_mode_rechecks_unresolved_calls_and_keeps_human_denials() -> Result<(), Box<dyn Error>> {
    let ws = tempdir()?;
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    setup_tool_mock(&mut rt)?;
    let obs = spawn_approval_observer(&mut rt, "obs-live-mode")?;
    let _handle = spawn_policy_module(
        &mut rt,
        PolicyModuleConfig::default(),
        PolicyStaticConfig {
            revision: 1,
            ..PolicyStaticConfig::default()
        },
    )?;
    let trace = trace_for("root-mode", "root-mode", "run-mode")?;
    let run_id = RunId::new("run-mode")?;
    let env = Envelope::new(
        trace,
        PolicyCheck {
            policy_mode: PolicyMode::WorkspaceAuto,
            expected_config_revision: 1,
            working_directory: ws.path().to_path_buf(),
            tool_calls: vec![
                call(
                    "write",
                    "edit",
                    json!({ "path": "a.txt", "content": "test" }),
                )?,
                call(
                    "push",
                    "shell",
                    json!({ "command": "git push origin main" }),
                )?,
            ],
            cancellation: CancellationToken::new(),
        },
    );
    let deadline = Duration::from_secs(3);
    let bus_bg = bus.clone();
    let worker = std::thread::spawn(move || bus_bg.send_command_wait(env, deadline));
    let set_mode = |mode| {
        bus.send_command_wait(
            Envelope::new(
                TraceContext::new(),
                PolicyUpdateModes {
                    modes: vec![(run_id.clone(), mode)],
                },
            ),
            deadline,
        )
    };

    let old = obs.recv_timeout(deadline)?;
    assert_eq!(old.tool_call_id.as_str(), "push");
    set_mode(PolicyMode::Interactive)?;
    let write = obs.recv_timeout(deadline)?;
    assert_eq!(write.tool_call_id.as_str(), "write");
    assert!(matches!(
        submit_decision(&bus, old.approval_id, ApprovalDecision::AllowOnce)?,
        Err(ApprovalSubmitError::NotFoundOrExpired(_))
    ));
    submit_decision(
        &bus,
        write.approval_id,
        ApprovalDecision::Deny {
            reason: Some("keep file".into()),
        },
    )??;
    assert_eq!(obs.recv_timeout(deadline)?.tool_call_id.as_str(), "push");
    set_mode(PolicyMode::FullAuto)?;

    let reply = worker.join().map_err(|_| "join failed")???;
    assert!(matches!(&reply.verdicts[..], [
        ToolCallVerdict::Deny { reason },
        ToolCallVerdict::Allow { matched_rule: Some(rule) },
    ] if reason == "keep file" && rule == "matrix:FullAuto:Elevated"));
    assert_eq!(list_pending(&bus, SessionId::new("root-mode")?)?.len(), 0);

    let _ = rt.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

#[test]
fn allow_for_session_reuses_same_batch_and_inherits_in_child_session() -> Result<(), Box<dyn Error>>
{
    let ws = tempdir()?;
    std::fs::create_dir_all(ws.path().join("src"))?;
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    setup_tool_mock(&mut rt)?;
    let obs = spawn_approval_observer(&mut rt, "obs-reuse")?;
    let cfg = PolicyStaticConfig {
        revision: 1,
        ..PolicyStaticConfig::default()
    };
    let _handle = spawn_policy_module(&mut rt, PolicyModuleConfig::default(), cfg)?;

    let env = Envelope::new(
        trace_for("root-main", "root-main", "run-main")?,
        PolicyCheck {
            policy_mode: PolicyMode::Interactive,
            expected_config_revision: 1,
            working_directory: ws.path().to_path_buf(),
            tool_calls: vec![
                call("c1", "edit", json!({ "path": "src/a.rs", "content": "a" }))?,
                call("c2", "edit", json!({ "path": "src/b.rs", "content": "b" }))?,
            ],
            cancellation: CancellationToken::new(),
        },
    );

    let bus_bg = bus.clone();
    let worker = std::thread::spawn(move || bus_bg.send_command_wait(env, Duration::from_secs(3)));
    let req1 = obs.recv_timeout(Duration::from_secs(2))?;
    assert_eq!(req1.tool_call_id.as_str(), "c1");

    let ack = submit_decision(
        &bus,
        req1.approval_id,
        ApprovalDecision::AllowForSession {
            scope: ApprovalScope::PathPrefix {
                tool_name: "edit".to_owned(),
                root_path: ws.path().join("src"),
            },
        },
    )?;
    assert!(ack.is_ok());

    let reply = worker.join().map_err(|_| "join failed")???;
    assert!(matches!(reply.verdicts[0], ToolCallVerdict::Allow { .. }));
    assert!(matches!(reply.verdicts[1], ToolCallVerdict::Allow { .. }));
    assert!(obs.try_recv().is_err());

    let child_reply = bus.send_command_wait(
        Envelope::new(
            trace_for("child-1", "root-main", "run-child")?,
            PolicyCheck {
                policy_mode: PolicyMode::Interactive,
                expected_config_revision: 1,
                working_directory: ws.path().to_path_buf(),
                tool_calls: vec![call(
                    "c3",
                    "edit",
                    json!({ "path": "src/c.rs", "content": "c" }),
                )?],
                cancellation: CancellationToken::new(),
            },
        ),
        Duration::from_secs(2),
    )??;
    assert!(matches!(
        child_reply.verdicts[0],
        ToolCallVerdict::Allow { .. }
    ));

    let _ = rt.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

#[test]
fn invalid_scope_rejected_list_pending_and_run_cancel_cleans_up() -> Result<(), Box<dyn Error>> {
    let ws = tempdir()?;
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    setup_tool_mock(&mut rt)?;
    let obs = spawn_approval_observer(&mut rt, "obs-cancel")?;
    let handle = spawn_policy_module(
        &mut rt,
        PolicyModuleConfig::default(),
        PolicyStaticConfig {
            revision: 1,
            ..PolicyStaticConfig::default()
        },
    )?;

    let root_id = SessionId::new("root-c")?;
    let run_id = RunId::new("run-c")?;
    let trace = TraceContext::new()
        .with_session_id(SessionId::new("child-c")?)
        .with_root_session_id(root_id.clone())
        .with_run_id(run_id.clone());
    let env = Envelope::new(
        trace,
        PolicyCheck {
            policy_mode: PolicyMode::Interactive,
            expected_config_revision: 1,
            working_directory: ws.path().to_path_buf(),
            tool_calls: vec![call(
                "c-shell",
                "shell",
                json!({ "command": "git push origin main", "api_key": "secret123" }),
            )?],
            cancellation: CancellationToken::new(),
        },
    );

    let bus_bg = bus.clone();
    let worker = std::thread::spawn(move || bus_bg.send_command_wait(env, Duration::from_secs(3)));
    let req = obs.recv_timeout(Duration::from_secs(2))?;

    let pending = list_pending(&bus, root_id.clone())?;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].approval_id, req.approval_id);
    assert_eq!(pending[0].session_id.as_str(), "child-c");

    let bad_scope = submit_decision(
        &bus,
        req.approval_id.clone(),
        ApprovalDecision::AllowForSession {
            scope: ApprovalScope::Tool {
                tool_name: "shell".to_owned(),
            },
        },
    )?;
    assert!(matches!(
        bad_scope,
        Err(ApprovalSubmitError::InvalidScope(_))
    ));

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
    let check_res = worker.join().map_err(|_| "join failed")?;
    assert!(check_res.is_err() || matches!(check_res, Ok(Err(_))));
    assert_eq!(list_pending(&bus, root_id)?.len(), 0);

    let stale = submit_decision(
        &bus,
        ApprovalId::new(req.approval_id.as_str())?,
        ApprovalDecision::AllowOnce,
    )?;
    assert!(matches!(
        stale,
        Err(ApprovalSubmitError::NotFoundOrExpired(_))
    ));

    let _ = rt.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

#[test]
fn external_mcp_call_without_paths_still_requires_approval() -> Result<(), Box<dyn Error>> {
    let ws = tempdir()?;
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    setup_tool_mock(&mut rt)?;
    let obs = spawn_approval_observer(&mut rt, "obs-mcp")?;
    let _handle = spawn_policy_module(
        &mut rt,
        PolicyModuleConfig::default(),
        PolicyStaticConfig {
            revision: 1,
            ..PolicyStaticConfig::default()
        },
    )?;
    let env = Envelope::new(
        trace_for("session", "session", "run")?,
        PolicyCheck {
            policy_mode: PolicyMode::FullAuto,
            expected_config_revision: 1,
            working_directory: ws.path().to_path_buf(),
            tool_calls: vec![call(
                "external",
                "mcp__local__send",
                json!({"text":"draft"}),
            )?],
            cancellation: CancellationToken::new(),
        },
    );
    let bg = bus.clone();
    let worker = std::thread::spawn(move || bg.send_command_wait(env, Duration::from_secs(3)));
    let req = obs.recv_timeout(Duration::from_secs(2))?;
    assert_eq!(req.tool_call_id.as_str(), "external");
    submit_decision(
        &bus,
        req.approval_id,
        ApprovalDecision::Deny { reason: None },
    )??;
    let reply = worker.join().map_err(|_| "join failed")???;
    assert!(matches!(reply.verdicts[0], ToolCallVerdict::Deny { .. }));
    let _ = rt.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
    Ok(())
}

#[test]
fn mcp_server_allow_still_obeys_tool_deny() -> Result<(), Box<dyn Error>> {
    let ws = tempdir()?;
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    setup_tool_mock(&mut rt)?;
    let _handle = spawn_policy_module(
        &mut rt,
        PolicyModuleConfig::default(),
        PolicyStaticConfig {
            revision: 1,
            allow: vec!["mcp:local".into()],
            deny: vec!["tool:mcp__local__send".into()],
            ..PolicyStaticConfig::default()
        },
    )?;
    let reply = bus.send_command_wait(
        Envelope::new(
            trace_for("session", "session", "run")?,
            PolicyCheck {
                policy_mode: PolicyMode::FullAuto,
                expected_config_revision: 1,
                working_directory: ws.path().to_owned(),
                tool_calls: vec![
                    call("lookup", "mcp__local__lookup", json!({}))?,
                    call("send", "mcp__local__send", json!({}))?,
                ],
                cancellation: CancellationToken::new(),
            },
        ),
        Duration::from_secs(2),
    )??;
    assert!(matches!(
        reply.verdicts.as_slice(),
        [ToolCallVerdict::Allow { .. }, ToolCallVerdict::Deny { .. }]
    ));
    let _ = rt.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(2));
    Ok(())
}

fn answer_push_prompts(
    bus: &BusHandle,
    obs: &mpsc::Receiver<ApprovalRequired>,
    push: &str,
) -> Result<(), Box<dyn Error>> {
    let first = obs.recv_timeout(Duration::from_secs(2))?;
    let grant = ApprovalScope::CommandPrefix {
        tokens: push.split_whitespace().map(str::to_owned).collect(),
    };
    assert_eq!(first.suggested_scopes, vec![grant.clone()]);
    let too_broad = ApprovalScope::CommandPrefix {
        tokens: vec!["git".into(), "push".into()],
    };
    assert!(matches!(
        submit_decision(
            bus,
            first.approval_id.clone(),
            ApprovalDecision::AllowForSession { scope: too_broad }
        )?,
        Err(ApprovalSubmitError::InvalidScope(_))
    ));
    submit_decision(
        bus,
        first.approval_id,
        ApprovalDecision::AllowForSession {
            scope: grant.clone(),
        },
    )??;
    let next = obs.recv_timeout(Duration::from_secs(2))?;
    assert_eq!(next.tool_call_id.as_str(), "c2");
    submit_decision(
        bus,
        next.approval_id,
        ApprovalDecision::Deny { reason: None },
    )??;
    let critical = obs.recv_timeout(Duration::from_secs(2))?;
    assert_eq!(critical.tool_call_id.as_str(), "c3");
    assert_eq!(critical.suggested_scopes.len(), 0);
    assert!(matches!(
        submit_decision(
            bus,
            critical.approval_id.clone(),
            ApprovalDecision::AllowForSession { scope: grant }
        )?,
        Err(ApprovalSubmitError::InvalidScope(_))
    ));
    submit_decision(
        bus,
        critical.approval_id,
        ApprovalDecision::Deny { reason: None },
    )??;
    Ok(())
}

#[test]
fn session_push_consent_is_limited_to_the_same_target_mode_and_workspace()
-> Result<(), Box<dyn Error>> {
    let ws = tempdir()?;
    let other = tempdir()?;
    let bus = BusHandle::new();
    let mut rt = BusRuntime::new(bus.clone());
    setup_tool_mock(&mut rt)?;
    let obs = spawn_approval_observer(&mut rt, "obs-push")?;
    let handle = spawn_policy_module(
        &mut rt,
        PolicyModuleConfig::default(),
        PolicyStaticConfig {
            revision: 1,
            ..PolicyStaticConfig::default()
        },
    )?;
    let start = |mode, root: &std::path::Path, commands: &[&str]| -> Result<_, Box<dyn Error>> {
        let env = Envelope::new(
            trace_for("push", "push", "run-push")?,
            PolicyCheck {
                policy_mode: mode,
                expected_config_revision: 1,
                working_directory: root.to_owned(),
                tool_calls: commands
                    .iter()
                    .enumerate()
                    .map(|(idx, command)| {
                        call(&format!("c{idx}"), "shell", json!({"command":command}))
                    })
                    .collect::<Result<_, _>>()?,
                cancellation: CancellationToken::new(),
            },
        );
        let bg = bus.clone();
        Ok(std::thread::spawn(move || {
            bg.send_command_wait(env, Duration::from_secs(4))
        }))
    };
    let push = "git push origin feature";
    let worker = start(
        PolicyMode::WorkspaceAuto,
        ws.path(),
        &[
            push,
            push,
            "git push origin main",
            "git push --force origin feature",
        ],
    )?;
    answer_push_prompts(&bus, &obs, push)?;
    let result = worker.join().map_err(|_| "join")???;
    let allowed = result
        .verdicts
        .iter()
        .map(|v| matches!(v, ToolCallVerdict::Allow { .. }))
        .collect::<Vec<_>>();
    assert_eq!(allowed, [true, true, false, false]);
    let metrics = handle.metrics();
    assert_eq!(metrics.workspace_auto.elevated, 3);
    assert_eq!(metrics.workspace_auto.critical, 1);
    assert_eq!(metrics.prompts_sent, 3);
    let reused = start(PolicyMode::WorkspaceAuto, ws.path(), &[push])?
        .join()
        .map_err(|_| "join")???;
    assert!(
        matches!(&reused.verdicts[0],ToolCallVerdict::Allow{matched_rule:Some(label)} if label.starts_with("session_grant:"))
    );
    for (mode, path) in [
        (PolicyMode::Interactive, ws.path()),
        (PolicyMode::WorkspaceAuto, other.path()),
    ] {
        let worker = start(mode, path, &[push])?;
        let pending = obs.recv_timeout(Duration::from_secs(2))?;
        submit_decision(
            &bus,
            pending.approval_id,
            ApprovalDecision::Deny { reason: None },
        )??;
        worker.join().map_err(|_| "join")???;
    }
    let _ = rt.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}
