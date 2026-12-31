//! Black-box integration tests for `vela-gateway` over `InProcessCliTransport`.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use tokio::time::timeout;
use vela_bus::{BusHandle, BusRuntime, DeliveryLane, ModuleId, ModuleSpec};
use vela_gateway::{
    CliOutbound, GatewayErrorCode, GatewayEventKind, GatewayModuleConfig, GatewayRequest,
    GatewayResult, spawn_gateway_module,
};
use vela_protocol::contracts::control::{ShutdownPhase, ShutdownSignal};
use vela_protocol::contracts::model::ModelTextDelta;
use vela_protocol::contracts::orchestrator::{
    RunCancel, RunCancelAck, RunFinished, RunStart, RunStartReply, RunStarted,
};
use vela_protocol::contracts::policy::{ApprovalRequired, ApprovalSubmit, ApprovalSubmitAck};
use vela_protocol::contracts::session::{SessionCreate, SessionMeta};
use vela_protocol::contracts::tool::{ToolFinished, ToolStarted};
use vela_protocol::{
    ApprovalDecision, ApprovalId, CancelReason, ConversationMessage, Envelope, FinishReason,
    ParentRunId, ProfileId, RunId, RunOutcome, SessionId, TokenUsage, ToolCallId, ToolRiskLevel,
    TraceContext,
};

fn sid(raw: &str) -> SessionId {
    SessionId::new(raw).unwrap_or_else(|_| unreachable!())
}

fn rid(raw: &str) -> RunId {
    RunId::new(raw).unwrap_or_else(|_| unreachable!())
}

fn mount_mock_core(runtime: &mut BusRuntime) -> Result<(), Box<dyn std::error::Error>> {
    let ses_id = ModuleId::new("mock-session")?;
    runtime.spawn_module(
        ModuleSpec::new(ses_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table| {
            if let Ok(op) = bus.register_command::<SessionCreate>(
                &ses_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_command::<SessionCreate>(op, |ctx, env, reply| {
                    let s_id = sid("ses-root-1");
                    let now = SystemTime::now();
                    let meta = SessionMeta {
                        busy_elsewhere: false,
                        session_id: s_id.clone(),
                        title: env.payload.title,
                        folder_id: None,
                        root_session_id: s_id,
                        parent_session_id: None,
                        parent_run_id: None,
                        working_directory: PathBuf::from("."),
                        default_profile_id: env.payload.default_profile_id,
                        next_seq: 1,
                        created_at: now,
                        updated_at: now,
                        deleted_at: None,
                        trash_batch_id: None,
                    };
                    let _ = ctx;
                    reply.reply(Ok(meta));
                });
            }
        },
    )?;

    let orc_id = ModuleId::new("mock-orchestrator")?;
    runtime.spawn_module(
        ModuleSpec::new(orc_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table| {
            if let Ok(op) =
                bus.register_command::<RunStart>(&orc_id, mailbox.clone(), DeliveryLane::Normal)
            {
                table.on_command::<RunStart>(op, |_ctx, env, reply| {
                    reply.reply(Ok(RunStartReply {
                        run_id: rid("run-1"),
                        session_id: env.payload.session_id.clone(),
                        root_session_id: env.payload.session_id,
                        resolved_profile_id: env.payload.profile_id.unwrap_or_default(),
                    }));
                });
            }
            if let Ok(op) =
                bus.register_command::<RunCancel>(&orc_id, mailbox.clone(), DeliveryLane::High)
            {
                table.on_command::<RunCancel>(op, |_ctx, _env, reply| {
                    reply.reply(Ok(RunCancelAck { accepted: true }));
                });
            }
        },
    )?;

    let pol_id = ModuleId::new("mock-policy")?;
    runtime.spawn_module(
        ModuleSpec::new(pol_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table| {
            if let Ok(op) = bus.register_command::<ApprovalSubmit>(
                &pol_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_command::<ApprovalSubmit>(op, |_ctx, env, reply| {
                    reply.reply(Ok(ApprovalSubmitAck {
                        approval_id: env.payload.approval_id,
                    }));
                });
            }
        },
    )?;

    Ok(())
}

async fn recv_cli(
    client: &mut vela_gateway::CliTransportClient,
) -> Result<CliOutbound, Box<dyn std::error::Error>> {
    let item = timeout(Duration::from_secs(2), client.recv())
        .await?
        .ok_or("cli channel closed unexpectedly")?;
    Ok(item)
}

#[tokio::test]
async fn cli_session_run_tree_events_approval_and_cancel() -> Result<(), Box<dyn std::error::Error>>
{
    let mut runtime = BusRuntime::new(BusHandle::default());
    mount_mock_core(&mut runtime)?;
    let gw = spawn_gateway_module(&mut runtime, GatewayModuleConfig::cli_only())?;
    let mut client = gw.open_cli_connection()?;

    client.send_request(
        "req-create",
        GatewayRequest::SessionCreate(SessionCreate::default()),
    )?;
    assert!(matches!(
        recv_cli(&mut client).await?,
        CliOutbound::Response(r)
            if r.request_id == "req-create" && matches!(r.outcome, Ok(GatewayResult::SessionCreated(_)))
    ));

    client.send_request(
        "req-run",
        GatewayRequest::RunStart(RunStart {
            session_id: sid("ses-root-1"),
            input: ConversationMessage::user_text("inspect repo"),
            profile_id: None,
            policy_mode: None,
            root_session_id: None,
            parent_run_id: None,
        }),
    )?;
    assert!(matches!(
        recv_cli(&mut client).await?,
        CliOutbound::Response(r)
            if r.request_id == "req-run" && matches!(r.outcome, Ok(GatewayResult::RunStarted(_)))
    ));

    let appr_id = ApprovalId::new("appr-1")?;
    publish_sample_run_tree(&runtime.bus(), &appr_id)?;
    verify_sample_run_tree(&mut client).await?;

    client.send_request(
        "req-appr",
        GatewayRequest::ApprovalSubmit(ApprovalSubmit {
            approval_id: appr_id,
            decision: ApprovalDecision::AllowOnce,
        }),
    )?;
    assert!(matches!(
        recv_cli(&mut client).await?,
        CliOutbound::Response(r) if matches!(r.outcome, Ok(GatewayResult::ApprovalSubmitted(_)))
    ));

    client.send_request(
        "req-cancel",
        GatewayRequest::RunCancel(RunCancel {
            run_id: rid("run-1"),
            reason: CancelReason::UserRequested,
        }),
    )?;
    assert!(matches!(
        recv_cli(&mut client).await?,
        CliOutbound::Response(r) if matches!(r.outcome, Ok(GatewayResult::RunCancelled(ack)) if ack.accepted)
    ));

    let snap = gw.metrics();
    assert_eq!(snap.active_connections, 1);
    assert_eq!(snap.cli_connections, 1);
    assert_eq!(snap.subscribed_sessions, 1);

    client.close();
    runtime.shutdown_graceful(Duration::from_millis(200), Duration::from_millis(200));
    Ok(())
}

fn sample_report() -> vela_protocol::FilesystemReport {
    vela_protocol::FilesystemReport::Edit {
        ops: vec![vela_protocol::EditResult {
            path: "sample.txt".into(),
            op: vela_protocol::EditKind::Create,
            status: vela_protocol::CommitState::Committed,
        }],
        files: vec![vela_protocol::FileChange {
            first_op: 0,
            bytes: 7,
            lines: Some(vela_protocol::LineChanges {
                added: 1,
                removed: 0,
            }),
            diff: Some("@@ -0,0 +1 @@\n+sample\n".into()),
            truncated: false,
        }],
        failed_at: None,
    }
}

fn publish_sample_run_tree(
    bus: &BusHandle,
    appr_id: &ApprovalId,
) -> Result<(), Box<dyn std::error::Error>> {
    let root_trace = TraceContext::new()
        .with_session_id(sid("ses-root-1"))
        .with_root_session_id(sid("ses-root-1"))
        .with_run_id(rid("run-1"));
    bus.publish_event(&Envelope::new(
        root_trace.clone(),
        RunStarted {
            session_id: sid("ses-root-1"),
            root_session_id: sid("ses-root-1"),
            run_id: rid("run-1"),
            parent_run_id: None,
            parent_tool_call_id: None,
            profile_id: ProfileId::default(),
        },
    ));

    bus.publish_event(&Envelope::new(root_trace.clone(), sample_web_search()));
    bus.publish_event(&Envelope::new(root_trace.clone(), sample_citations()));
    let child_trace = TraceContext::new()
        .with_session_id(sid("ses-child-1"))
        .with_root_session_id(sid("ses-root-1"))
        .with_run_id(rid("run-child-1"))
        .with_parent_run_id(ParentRunId::new("run-1")?);
    bus.publish_event(&Envelope::new(
        child_trace,
        ModelTextDelta {
            delta: "subagent chunk".to_owned(),
            attempt: 1,
        },
    ));

    let call_id = ToolCallId::new("call-1")?;
    bus.publish_event(&Envelope::new(
        root_trace.clone(),
        ApprovalRequired {
            approval_id: appr_id.clone(),
            tool_call_id: call_id.clone(),
            tool_name: "shell".to_owned(),
            risk_level: ToolRiskLevel::Destructive,
            reason: "execute command".to_owned(),
            args_summary: "ls".to_owned(),
            suggested_scopes: Vec::new(),
        },
    ));
    bus.publish_event(&Envelope::new(
        root_trace.clone(),
        ToolStarted {
            tool_call_id: call_id.clone(),
            tool_name: "edit".to_owned(),
            risk_level: ToolRiskLevel::Mutating,
            args_summary: "sample.txt".to_owned(),
            command: None,
            task: None,
        },
    ));
    bus.publish_event(&Envelope::new(
        root_trace.clone(),
        ToolFinished {
            tool_call_id: call_id,
            tool_name: "edit".to_owned(),
            success: true,
            report: Some(sample_report().into()),
            output_summary: "ok".to_owned(),
            error_code: None,
            advisory: None,
        },
    ));
    bus.publish_event(&Envelope::new(
        root_trace,
        RunFinished {
            outcome: RunOutcome::Completed {
                total_steps: 1,
                total_usage: TokenUsage::default(),
                finish_reason: FinishReason::Stop,
                truncated: false,
            },
        },
    ));
    Ok(())
}

fn sample_citations() -> vela_protocol::contracts::model::ModelCitations {
    vela_protocol::contracts::model::ModelCitations {
        attempt: 1,
        citations: vec![vela_protocol::WebCitation {
            url: "https://example.org/".into(),
            title: Some("Docs".into()),
            spans: Vec::new(),
        }],
    }
}

fn sample_web_search() -> vela_protocol::contracts::model::ModelWebSearch {
    vela_protocol::contracts::model::ModelWebSearch {
        attempt: 1,
        call: vela_protocol::WebSearchCall {
            id: "web-1".into(),
            action: vela_protocol::WebSearchAction::Search(vec!["rust".into()]),
            status: vela_protocol::WebSearchStatus::Running,
        },
    }
}

async fn verify_sample_run_tree(
    client: &mut vela_gateway::CliTransportClient,
) -> Result<(), Box<dyn std::error::Error>> {
    for expected in [
        "run_started",
        "web_search",
        "citations",
        "delta",
        "approval",
        "tool_start",
        "tool_end",
        "run_fin",
    ] {
        match recv_cli(client).await? {
            CliOutbound::Event(evt) => match (expected, &evt.kind) {
                ("run_started", GatewayEventKind::RunStarted(_))
                | ("approval", GatewayEventKind::ApprovalRequired(_))
                | ("tool_start", GatewayEventKind::ToolStarted(_))
                | ("run_fin", GatewayEventKind::RunFinished(_)) => {}
                ("tool_end", GatewayEventKind::ToolFinished(tool)) => {
                    assert!(
                        matches!(tool.report.as_deref(),Some(vela_protocol::FilesystemReport::Edit {files,..}) if files[0].diff.as_deref()==Some("@@ -0,0 +1 @@\n+sample\n"))
                    );
                }
                ("citations", GatewayEventKind::ModelCitations(event)) => {
                    assert_eq!(*event, sample_citations());
                }
                ("web_search", GatewayEventKind::ModelWebSearch(event)) => {
                    assert_eq!(*event, sample_web_search());
                }
                ("delta", GatewayEventKind::ModelTextDelta(d)) => {
                    assert_eq!(d.delta, "subagent chunk");
                    assert_eq!(
                        evt.trace.parent_run_id.as_ref().map(RunId::as_str),
                        Some("run-1")
                    );
                }
                _ => return Err(format!("unexpected event for {expected}").into()),
            },
            CliOutbound::Response(_) => return Err("unexpected response frame".into()),
        }
    }
    Ok(())
}

#[tokio::test]
async fn cli_shutdown_rejects_new_run_start() -> Result<(), Box<dyn std::error::Error>> {
    let mut runtime = BusRuntime::new(BusHandle::default());
    mount_mock_core(&mut runtime)?;
    let cfg = GatewayModuleConfig {
        shutdown_drain_ms: 150,
        ..GatewayModuleConfig::cli_only()
    };
    let gw = spawn_gateway_module(&mut runtime, cfg)?;
    let mut client = gw.open_cli_connection()?;

    // Ensure ConnectionOpened is processed before sending ShutdownSignal.
    client.send_request(
        "req-create",
        GatewayRequest::SessionCreate(SessionCreate::default()),
    )?;
    let _ = recv_cli(&mut client).await?;

    runtime.bus().send_control(
        gw.mailbox(),
        Envelope::new(
            TraceContext::new(),
            ShutdownSignal {
                phase: ShutdownPhase::Active,
                grace_period_ms: Some(150),
            },
        ),
    )?;

    tokio::time::sleep(Duration::from_millis(20)).await;
    client.send_request(
        "req-run-during-shutdown",
        GatewayRequest::RunStart(RunStart {
            session_id: sid("ses-root-1"),
            input: ConversationMessage::user_text("late"),
            profile_id: None,
            policy_mode: None,
            root_session_id: None,
            parent_run_id: None,
        }),
    )?;

    match recv_cli(&mut client).await? {
        CliOutbound::Response(resp) => {
            assert_eq!(resp.request_id, "req-run-during-shutdown");
            assert_eq!(
                resp.outcome.err().map(|e| e.code),
                Some(GatewayErrorCode::ShuttingDown)
            );
        }
        CliOutbound::Event(_) => return Err("expected ShuttingDown error response".into()),
    }

    runtime.shutdown_graceful(Duration::from_millis(250), Duration::from_millis(200));
    Ok(())
}
