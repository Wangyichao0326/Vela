//! Local loopback WebSocket transport (`ws://127.0.0.1`) with handshake token auth.

use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::accept_hdr_async_with_config;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use vela_bus::{BusHandle, MailboxSender};
use vela_protocol::{BusError, Envelope, SecretString, TraceContext};

use crate::codec::{
    ClientRequest, GatewayError, decode_v1_request, encode_v1_event, encode_v1_response,
};
use crate::config::GatewayModuleConfig;
use crate::metrics::GatewayMetrics;
use crate::routing::{ConnId, OutboundFrame, TransportKind};
use crate::transport::{allocate_conn_id, create_connection_channel};
use crate::worker::{ConnectionClosed, ConnectionInbound, ConnectionOpened, GatewayWorkerEndpoint};

pub(crate) struct BoundWsListener {
    pub(crate) listener: StdTcpListener,
    pub(crate) addr: SocketAddr,
}

pub(crate) struct AcceptLoopParams {
    pub(crate) worker: GatewayWorkerEndpoint,
    pub(crate) listener: StdTcpListener,
    pub(crate) token: SecretString,
    pub(crate) bus: BusHandle,
    pub(crate) gateway_mailbox: MailboxSender,
    pub(crate) config: GatewayModuleConfig,
    pub(crate) metrics: Arc<GatewayMetrics>,
}

struct ConnRuntimeContext {
    conn_id: ConnId,
    bus: BusHandle,
    gateway_mailbox: MailboxSender,
    metrics: Arc<GatewayMetrics>,
    max_frame_bytes: usize,
    close_token: CancellationToken,
}

pub(crate) fn bind_loopback_listener(addr_str: &str) -> Result<BoundWsListener, BusError> {
    let std_listener = StdTcpListener::bind(addr_str).map_err(|err| BusError::MailboxClosed {
        target: format!("gateway-ws-bind:{err}"),
    })?;
    std_listener
        .set_nonblocking(true)
        .map_err(|err| BusError::MailboxClosed {
            target: format!("gateway-ws-nonblocking:{err}"),
        })?;
    let addr = std_listener
        .local_addr()
        .map_err(|err| BusError::MailboxClosed {
            target: format!("gateway-ws-local-addr:{err}"),
        })?;
    Ok(BoundWsListener {
        listener: std_listener,
        addr,
    })
}

#[derive(Clone)]
struct WsAcceptContext {
    token: SecretString,
    bus: BusHandle,
    gateway_mailbox: MailboxSender,
    config: GatewayModuleConfig,
    metrics: Arc<GatewayMetrics>,
}

pub(crate) fn spawn_accept_loop(params: AcceptLoopParams) -> Result<(), BusError> {
    let handle = params.worker.tokio_handle().clone();
    let listener =
        TcpListener::from_std(params.listener).map_err(|err| BusError::MailboxClosed {
            target: format!("gateway-ws-tokio-listener:{err}"),
        })?;
    let accept_stop = params.worker.accept_stop_token();
    let transport_stop = params.worker.transport_stop_token();
    let worker_handle = handle.clone();
    let accept_ctx = WsAcceptContext {
        token: params.token,
        bus: params.bus,
        gateway_mailbox: params.gateway_mailbox,
        config: params.config,
        metrics: params.metrics,
    };

    handle.spawn(async move {
        loop {
            tokio::select! {
                biased;
                () = accept_stop.cancelled() => {
                    debug!("gateway websocket accept loop stopped");
                    break;
                }
                accepted = listener.accept() => {
                    let Ok((stream, peer)) = accepted else {
                        break;
                    };
                    debug!(%peer, "accepted loopback tcp connection");
                    spawn_ws_connection(&worker_handle, stream, &accept_ctx, &transport_stop);
                }
            }
        }
    });

    Ok(())
}

fn spawn_ws_connection(
    handle: &tokio::runtime::Handle,
    stream: TcpStream,
    ctx: &WsAcceptContext,
    transport_stop: &CancellationToken,
) {
    let token = ctx.token.clone();
    let bus = ctx.bus.clone();
    let mailbox = ctx.gateway_mailbox.clone();
    let metrics = Arc::clone(&ctx.metrics);
    let config = ctx.config.clone();
    let stop = transport_stop.clone();

    handle.spawn(async move {
        run_ws_connection(stream, token, bus, mailbox, metrics, config, stop).await;
    });
}

#[allow(clippy::too_many_arguments)]
async fn run_ws_connection(
    stream: TcpStream,
    token: SecretString,
    bus: BusHandle,
    gateway_mailbox: MailboxSender,
    metrics: Arc<GatewayMetrics>,
    config: GatewayModuleConfig,
    transport_stop: CancellationToken,
) {
    let mut ws_config = WebSocketConfig::default();
    ws_config.max_message_size = Some(config.max_frame_bytes);
    ws_config.max_frame_size = Some(config.max_frame_bytes);

    let auth_metrics = Arc::clone(&metrics);
    let ws_stream = match accept_hdr_async_with_config(
        stream,
        move |req: &Request, resp: Response| {
            verify_handshake_token(req, resp, &token, &auth_metrics)
        },
        Some(ws_config),
    )
    .await
    {
        Ok(ws) => ws,
        Err(err) => {
            debug!(error = %err, "websocket handshake rejected or failed");
            return;
        }
    };

    let conn_id = allocate_conn_id();
    let (sender, outbound_rx, close_token) =
        create_connection_channel(config.connection_queue_capacity, &transport_stop);
    if bus
        .send_control(
            &gateway_mailbox,
            Envelope::new(
                TraceContext::new(),
                ConnectionOpened {
                    conn_id,
                    kind: TransportKind::WebSocket,
                    sender,
                },
            ),
        )
        .is_err()
    {
        return;
    }

    let (mut sink, mut reader) = ws_stream.split();
    let writer_close = close_token.clone();
    let writer_task = tokio::spawn(async move {
        run_ws_writer(&mut sink, outbound_rx, writer_close).await;
    });

    let ctx = ConnRuntimeContext {
        conn_id,
        bus: bus.clone(),
        gateway_mailbox: gateway_mailbox.clone(),
        metrics,
        max_frame_bytes: config.max_frame_bytes,
        close_token: close_token.clone(),
    };
    run_ws_reader(&mut reader, &ctx).await;

    close_token.cancel();
    let _ = writer_task.await;
    let _ = bus.send_control(
        &gateway_mailbox,
        Envelope::new(TraceContext::new(), ConnectionClosed { conn_id }),
    );
}

#[allow(clippy::result_large_err)]
fn verify_handshake_token(
    req: &Request,
    resp: Response,
    expected: &SecretString,
    metrics: &GatewayMetrics,
) -> Result<Response, ErrorResponse> {
    if extract_bearer_token(req).as_deref() == Some(expected.expose())
        || extract_query_token(req).as_deref() == Some(expected.expose())
    {
        return Ok(resp);
    }
    metrics.inc_auth_rejections();
    let mut err_resp = ErrorResponse::new(Some("unauthorized".to_owned()));
    *err_resp.status_mut() = StatusCode::UNAUTHORIZED;
    Err(err_resp)
}

fn extract_bearer_token(req: &Request) -> Option<String> {
    let raw = req.headers().get("authorization")?.to_str().ok()?;
    let trimmed = raw.trim();
    trimmed
        .strip_prefix("Bearer ")
        .or_else(|| trimmed.strip_prefix("bearer "))
        .map(str::trim)
        .map(str::to_owned)
}

fn extract_query_token(req: &Request) -> Option<String> {
    let query = req.uri().query()?;
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if k == "token" {
            return Some(v.to_owned());
        }
    }
    None
}

async fn run_ws_writer<S>(
    sink: &mut S,
    mut outbound_rx: mpsc::Receiver<OutboundFrame>,
    close_token: CancellationToken,
) where
    S: futures_util::Sink<Message> + Unpin,
{
    loop {
        tokio::select! {
            biased;
            () = close_token.cancelled() => {
                let _ = sink.close().await;
                break;
            }
            maybe_frame = outbound_rx.recv() => {
                let Some(frame) = maybe_frame else {
                    let _ = sink.close().await;
                    break;
                };
                let json = match frame {
                    OutboundFrame::Response(resp) => {
                        serde_json::to_string(&encode_v1_response(&resp))
                    }
                    OutboundFrame::Event(evt) => {
                        serde_json::to_string(&encode_v1_event(&evt))
                    }
                };
                let Ok(text) = json else { continue };
                if sink.send(Message::text(text)).await.is_err() {
                    break;
                }
            }
        }
    }
}

async fn run_ws_reader<R>(reader: &mut R, ctx: &ConnRuntimeContext)
where
    R: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        tokio::select! {
            biased;
            () = ctx.close_token.cancelled() => break,
            next_msg = reader.next() => {
                let Some(msg_res) = next_msg else { break };
                match msg_res {
                    Ok(Message::Text(text)) => {
                        if !handle_text_frame(text.as_str(), ctx) {
                            break;
                        }
                    }
                    Ok(Message::Binary(_)) => {
                        ctx.metrics.inc_protocol_errors();
                        send_malformed_notice(ctx, "", "binary frames are not supported");
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => {}
                }
            }
        }
    }
}

fn handle_text_frame(raw: &str, ctx: &ConnRuntimeContext) -> bool {
    if raw.len() > ctx.max_frame_bytes {
        ctx.metrics.inc_protocol_errors();
        warn!(
            conn_id = ctx.conn_id.as_u64(),
            "rejected oversized ws frame"
        );
        return false;
    }

    let req: ClientRequest = match serde_json::from_str(raw) {
        Ok(parsed) => parsed,
        Err(err) => {
            ctx.metrics.inc_protocol_errors();
            send_malformed_notice(ctx, "", &format!("invalid json frame: {err}"));
            return true;
        }
    };

    let req_id = req.id.clone();
    let action = decode_v1_request(&req);
    if action.is_err() {
        ctx.metrics.inc_protocol_errors();
    }
    let cmd = ConnectionInbound {
        conn_id: ctx.conn_id,
        request_id: req_id,
        action,
    };
    ctx.bus
        .send_command(
            &ctx.gateway_mailbox,
            Envelope::new(TraceContext::new(), cmd),
        )
        .is_ok()
}

fn send_malformed_notice(ctx: &ConnRuntimeContext, request_id: &str, message: &str) {
    let cmd = ConnectionInbound {
        conn_id: ctx.conn_id,
        request_id: request_id.to_owned(),
        action: Err(GatewayError::invalid_request(message)),
    };
    let _ = ctx.bus.send_command(
        &ctx.gateway_mailbox,
        Envelope::new(TraceContext::new(), cmd),
    );
}
