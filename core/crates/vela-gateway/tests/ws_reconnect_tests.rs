//! Black-box integration tests for `LocalWebSocketTransport`, auth, and `Syncing` reconnect.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use futures_util::{SinkExt, StreamExt};
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use vela_bus::{BusHandle, BusRuntime, DeliveryLane, ModuleId, ModuleSpec};
use vela_gateway::{
    GatewayErrorCode, GatewayModuleConfig, PROTOCOL_VERSION_V1, ServerEvent, ServerResponse,
    spawn_gateway_module,
};
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::contracts::model::ModelTextDelta;
use vela_protocol::contracts::orchestrator::{
    ActiveRunInfo, RunListActive, StepFinished, StepPhaseSummary,
};
use vela_protocol::contracts::policy::{PendingApprovalItem, PolicyListPending};
use vela_protocol::contracts::session::{SessionLoad, SessionLoadResult, SessionMeta};
use vela_protocol::{
    ApprovalId, BusError, Envelope, RunId, SessionId, StepIndex, StepStatus, SystemError,
    TokenUsage, ToolCallId, ToolRiskLevel, TraceContext,
};

fn sid(raw: &str) -> SessionId {
    SessionId::new(raw).unwrap_or_else(|_| unreachable!())
}

fn mount_ws_mocks(runtime: &mut BusRuntime) -> Result<(), Box<dyn std::error::Error>> {
    mount_mock_ws_session(runtime)?;
    mount_mock_ws_orchestrator(runtime)?;
    mount_mock_ws_policy(runtime)?;
    Ok(())
}

fn mount_mock_ws_session(runtime: &mut BusRuntime) -> Result<(), Box<dyn std::error::Error>> {
    let ses_id = ModuleId::new("mock-ws-session")?;
    runtime.spawn_module(
        ModuleSpec::new(ses_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table| {
            if let Ok(op) =
                bus.register_command::<SessionLoad>(&ses_id, mailbox.clone(), DeliveryLane::Normal)
            {
                table.on_command::<SessionLoad>(op, |ctx, env, reply| {
                    let req_sid = env.payload.session_id;
                    if req_sid.as_str() == "ses-bus-err" {
                        reply.reply(Err(SystemError::StorageError("disk corrupt".to_owned())));
                        return;
                    }
                    let trace = TraceContext::new()
                        .with_session_id(req_sid.clone())
                        .with_root_session_id(req_sid.clone())
                        .with_run_id(RunId::new("run-sync-1").unwrap_or_else(|_| unreachable!()));
                    ctx.bus.publish_event(&Envelope::new(
                        trace.clone(),
                        ModelTextDelta {
                            delta: "during-sync".to_owned(),
                            attempt: 1,
                        },
                    ));
                    ctx.bus.publish_event(&Envelope::new(
                        trace,
                        StepFinished {
                            step_index: StepIndex::FIRST,
                            has_tool_calls: false,
                            usage: TokenUsage::default(),
                            status: StepStatus::Complete,
                        },
                    ));

                    let now = SystemTime::now();
                    reply.reply(Ok(SessionLoadResult {
                        prompt: None,
                        meta: SessionMeta {
                            busy_elsewhere: false,
                            session_id: req_sid.clone(),
                            title: Some("Reconnect".to_owned()),
                            folder_id: None,
                            root_session_id: req_sid,
                            parent_session_id: None,
                            parent_run_id: None,
                            working_directory: PathBuf::from("."),
                            default_profile_id: None,
                            next_seq: 3,
                            created_at: now,
                            updated_at: now,
                            deleted_at: None,
                            trash_batch_id: None,
                        },
                        latest_seq: 2,
                        latest_run: None,
                        entries: Vec::new(),
                    }));
                });
            }
        },
    )?;
    Ok(())
}

fn mount_mock_ws_orchestrator(runtime: &mut BusRuntime) -> Result<(), Box<dyn std::error::Error>> {
    let orc_id = ModuleId::new("mock-ws-orchestrator")?;
    runtime.spawn_module(
        ModuleSpec::new(orc_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table| {
            if let Ok(op) = bus.register_command::<RunListActive>(
                &orc_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_command::<RunListActive>(op, |_ctx, env, reply| {
                    reply.reply(Ok(vec![ActiveRunInfo {
                        run_id: RunId::new("run-sync-1").unwrap_or_else(|_| unreachable!()),
                        session_id: env.payload.session_id.clone(),
                        root_session_id: env.payload.session_id,
                        parent_run_id: None,
                        step_index: StepIndex::FIRST,
                        phase: StepPhaseSummary::GeneratingModel,
                        policy_mode: vela_protocol::PolicyMode::Interactive,
                    }]));
                });
            }
        },
    )?;
    Ok(())
}

fn mount_mock_ws_policy(runtime: &mut BusRuntime) -> Result<(), Box<dyn std::error::Error>> {
    let pol_id = ModuleId::new("mock-ws-policy")?;
    runtime.spawn_module(
        ModuleSpec::new(pol_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table| {
            if let Ok(op) = bus.register_command::<PolicyListPending>(
                &pol_id,
                mailbox.clone(),
                DeliveryLane::Normal,
            ) {
                table.on_command::<PolicyListPending>(op, |_ctx, env, reply| {
                    let appr = ApprovalId::new("appr-pending").unwrap_or_else(|_| unreachable!());
                    let call = ToolCallId::new("call-pending").unwrap_or_else(|_| unreachable!());
                    reply.reply(Ok(vec![PendingApprovalItem {
                        approval_id: appr,
                        session_id: env.payload.root_session_id,
                        run_id: RunId::new("run-sync-1").unwrap_or_else(|_| unreachable!()),
                        tool_call_id: call,
                        tool_name: "edit".to_owned(),
                        risk_level: ToolRiskLevel::Mutating,
                        reason: "needs approval".to_owned(),
                        args_summary: "a.txt".to_owned(),
                        suggested_scopes: Vec::new(),
                    }]));
                });
            }
        },
    )?;
    Ok(())
}

async fn next_ws_text<S>(stream: &mut S) -> Result<String, Box<dyn std::error::Error>>
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let frame = timeout(Duration::from_secs(2), stream.next())
        .await?
        .ok_or("ws stream closed")??;
    match frame {
        Message::Text(text) => Ok(text.as_str().to_owned()),
        other => Err(format!("unexpected ws frame: {other:?}").into()),
    }
}

#[tokio::test]
async fn ws_auth_session_get_syncing_and_error_redaction() -> Result<(), Box<dyn std::error::Error>>
{
    let mut runtime = BusRuntime::new(BusHandle::default());
    mount_ws_mocks(&mut runtime)?;
    let gw = spawn_gateway_module(&mut runtime, GatewayModuleConfig::default())?;

    let addr = gw.ws_addr().ok_or("missing ws_addr")?;
    let token = gw.ws_token().ok_or("missing ws_token")?.expose().to_owned();
    assert!(addr.ip().is_loopback());

    // 1. Wrong token must fail handshake with 401.
    let bad_url = format!("ws://{addr}/?token=wrong-token");
    assert!(connect_async(bad_url).await.is_err());

    // 2. Valid Bearer token connects cleanly.
    let mut req = format!("ws://{addr}/").into_client_request()?;
    req.headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse()?);
    let (ws_stream, _) = connect_async(req).await?;
    let (mut sink, mut reader) = ws_stream.split();

    // 3. session.get triggers Syncing buffering: snapshot Response arrives BEFORE buffered events.
    let get_req = serde_json::json!({
        "version": PROTOCOL_VERSION_V1,
        "id": "get-1",
        "method": "session.get",
        "params": { "session_id": "ses-sync-1" }
    });
    sink.send(Message::text(get_req.to_string())).await?;

    let resp_raw = next_ws_text(&mut reader).await?;
    let resp: ServerResponse = serde_json::from_str(&resp_raw)?;
    assert_eq!(resp.id, "get-1");
    assert!(resp.ok);
    let result = resp.result.ok_or("missing result")?;
    assert_eq!(result["latest_seq"], 2);
    assert_eq!(result["active_runs"][0]["run_id"], "run-sync-1");
    assert_eq!(
        result["pending_approvals"][0]["approval_id"],
        "appr-pending"
    );

    let evt1: ServerEvent = serde_json::from_str(&next_ws_text(&mut reader).await?)?;
    assert_eq!(evt1.topic, "model.text_delta");
    assert_eq!(evt1.payload["delta"], "during-sync");

    let evt2: ServerEvent = serde_json::from_str(&next_ws_text(&mut reader).await?)?;
    assert_eq!(evt2.topic, "step.finished");

    // 4. Subsequent live event passes straight through.
    let live_trace = TraceContext::new().with_root_session_id(sid("ses-sync-1"));
    runtime.bus().publish_event(&Envelope::new(
        live_trace,
        ModelTextDelta {
            delta: "after-sync".to_owned(),
            attempt: 1,
        },
    ));
    let evt3: ServerEvent = serde_json::from_str(&next_ws_text(&mut reader).await?)?;
    assert_eq!(evt3.topic, "model.text_delta");
    assert_eq!(evt3.payload["delta"], "after-sync");

    // 5. StorageError / BusError is sanitized as InternalError without leaking internal text.
    let err_req = serde_json::json!({
        "version": PROTOCOL_VERSION_V1,
        "id": "get-err",
        "method": "session.get",
        "params": { "session_id": "ses-bus-err" }
    });
    sink.send(Message::text(err_req.to_string())).await?;
    let err_resp: ServerResponse = serde_json::from_str(&next_ws_text(&mut reader).await?)?;
    assert!(!err_resp.ok);
    let gw_err = err_resp.error.ok_or("missing error")?;
    assert_eq!(gw_err.code, GatewayErrorCode::InternalError);
    assert!(!gw_err.message.contains("disk corrupt"));

    // 6. Malformed JSON yields InvalidRequest and increments protocol_errors metric.
    sink.send(Message::text("{not-json")).await?;
    let bad_resp: ServerResponse = serde_json::from_str(&next_ws_text(&mut reader).await?)?;
    assert!(!bad_resp.ok);
    assert_eq!(
        bad_resp.error.map(|e| e.code),
        Some(GatewayErrorCode::InvalidRequest)
    );

    let snap = gw.metrics();
    assert!(snap.auth_rejections >= 1);
    assert!(snap.protocol_errors >= 1);
    let _ = BusError::NoHandler {
        opcode_name: String::new(),
    };

    let _ = sink.close().await;
    runtime.shutdown_graceful(Duration::from_millis(200), Duration::from_millis(200));
    Ok(())
}
