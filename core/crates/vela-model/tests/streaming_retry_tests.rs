//! Black-box integration tests for streaming events, `InternalSilent` isolation,
//! transient retries, mid-stream `ModelStreamReset`, bounded queue limits, and cancellation.

use std::collections::HashMap;
use std::error::Error;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use vela_bus::{BusHandle, BusRuntime, ModuleContext, ModuleId, ModuleSpec};
use vela_protocol::contracts::config::{
    ModelProtocol, ModelSpec, ProviderConfig, ProviderProtocols, ProviderSnapshot,
};
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::contracts::model::{
    ModelGenerate, ModelGenerateReply, ModelRequestFinished, ModelRequestStarted, ModelStreamReset,
    ModelTextDelta, ModelThinkingDelta, ModelToolCallDelta,
};
use vela_protocol::{
    BusError, ContentPart, ConversationMessage, Envelope, FinishReason, ModelCapabilities,
    ModelOptions, ModelVisibility, RunId, SecretString, SessionId, StepIndex, SystemError,
    ToolArguments, TraceContext,
};

use vela_model::{ModelModuleConfig, ProviderErrorKind, spawn_model_module};

#[path = "streaming_retry_tests/native_protocols.rs"]
mod native_protocols;

#[derive(Clone)]
enum ScriptedResponse {
    Json(serde_json::Value),
    SseChunks {
        chunks: Vec<String>,
        drop_mid_stream: bool,
    },
    HttpError {
        status: u16,
        retry_after: Option<&'static str>,
        body: &'static str,
    },
    HoldUntilNotified {
        notify: Arc<Notify>,
        started: Arc<AtomicBool>,
        sse: String,
    },
}

struct ScriptedServer {
    base_url: String,
    attempts: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<HttpRequest>>>,
    _rt: tokio::runtime::Runtime,
}

struct HttpRequest {
    headers: String,
    body: Vec<u8>,
}

fn spawn_scripted_server(
    handler: impl Fn(usize) -> ScriptedResponse + Send + Sync + 'static,
) -> Result<ScriptedServer, Box<dyn Error>> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let listener = rt.block_on(TcpListener::bind("127.0.0.1:0"))?;
    let addr = listener.local_addr()?;
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_ref = Arc::clone(&attempts);
    let requests = Arc::new(Mutex::new(Vec::new()));
    let requests_ref = Arc::clone(&requests);
    let handler = Arc::new(handler);

    rt.spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let attempt = attempts_ref.fetch_add(1, Ordering::SeqCst) + 1;
            let handler = Arc::clone(&handler);
            let requests = Arc::clone(&requests_ref);
            tokio::spawn(async move {
                let Some(request) = consume_http_request(&mut stream).await else {
                    return;
                };
                if let Ok(mut requests) = requests.lock() {
                    requests.push(request);
                }
                write_scripted_response(&mut stream, handler(attempt)).await;
            });
        }
    });

    Ok(ScriptedServer {
        base_url: format!("http://{addr}/v1"),
        attempts,
        requests,
        _rt: rt,
    })
}

async fn write_scripted_response(stream: &mut TcpStream, resp: ScriptedResponse) {
    match resp {
        ScriptedResponse::Json(body) => {
            let body = body.to_string();
            let raw = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(raw.as_bytes()).await;
        }
        ScriptedResponse::SseChunks {
            chunks,
            drop_mid_stream,
        } => {
            let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            if stream.write_all(header.as_bytes()).await.is_err() {
                return;
            }
            for chunk in chunks {
                let frame = format!("{:x}\r\n{chunk}\r\n", chunk.len());
                if stream.write_all(frame.as_bytes()).await.is_err() {
                    return;
                }
                let _ = stream.flush().await;
            }
            if !drop_mid_stream {
                let _ = stream.write_all(b"0\r\n\r\n").await;
            }
        }
        ScriptedResponse::HttpError {
            status,
            retry_after,
            body,
        } => {
            let retry_hdr = retry_after.map_or_default(|val| format!("Retry-After: {val}\r\n"));
            let raw = format!(
                "HTTP/1.1 {status} Error\r\nContent-Type: application/json\r\n{retry_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(raw.as_bytes()).await;
        }
        ScriptedResponse::HoldUntilNotified {
            notify,
            started,
            sse,
        } => {
            started.store(true, Ordering::SeqCst);
            notify.notified().await;
            let raw = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            );
            let _ = stream.write_all(raw.as_bytes()).await;
        }
    }
}

async fn consume_http_request(stream: &mut TcpStream) -> Option<HttpRequest> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0_u8; 1024];
    loop {
        let Ok(n) = stream.read(&mut tmp).await else {
            return None;
        };
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&buf[..pos]).into_owned();
            let content_len = headers
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().unwrap_or(0))
                })
                .unwrap_or(0);
            let body_start = pos + 4;
            while buf.len() < body_start + content_len {
                let Ok(m) = stream.read(&mut tmp).await else {
                    return None;
                };
                if m == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..m]);
            }
            return (buf.len() >= body_start + content_len).then(|| HttpRequest {
                headers,
                body: buf[body_start..body_start + content_len].to_vec(),
            });
        }
    }
}

#[derive(Default)]
struct CapturedEvents {
    started: Vec<(ModelRequestStarted, TraceContext)>,
    thinking: Vec<String>,
    text: Vec<String>,
    tool_deltas: Vec<(usize, String)>,
    resets: Vec<ModelStreamReset>,
    finished: Vec<ModelRequestFinished>,
}

fn spawn_event_collector(
    runtime: &mut BusRuntime,
) -> Result<Arc<Mutex<CapturedEvents>>, Box<dyn Error>> {
    let collector_id = ModuleId::new("test-collector")?;
    let captured = Arc::new(Mutex::new(CapturedEvents::default()));
    let captured_ref = Arc::clone(&captured);

    runtime.spawn_module(
        ModuleSpec::new(collector_id.clone(), ShutdownPhase::Active),
        move |bus, mailbox, table| {
            let op_started =
                bus.subscribe_event::<ModelRequestStarted>(&collector_id, mailbox.clone());
            table.on_event::<ModelRequestStarted>(
                op_started,
                |ctx: &mut ModuleContext<Arc<Mutex<CapturedEvents>>>, env| {
                    if let Ok(mut g) = ctx.state.lock() {
                        g.started.push((env.payload, env.meta.trace));
                    }
                },
            );
            let op_think =
                bus.subscribe_event::<ModelThinkingDelta>(&collector_id, mailbox.clone());
            table.on_event::<ModelThinkingDelta>(
                op_think,
                |ctx: &mut ModuleContext<Arc<Mutex<CapturedEvents>>>, env| {
                    if let Ok(mut g) = ctx.state.lock() {
                        g.thinking.push(env.payload.delta);
                    }
                },
            );
            let op_text = bus.subscribe_event::<ModelTextDelta>(&collector_id, mailbox.clone());
            table.on_event::<ModelTextDelta>(
                op_text,
                |ctx: &mut ModuleContext<Arc<Mutex<CapturedEvents>>>, env| {
                    if let Ok(mut g) = ctx.state.lock() {
                        g.text.push(env.payload.delta);
                    }
                },
            );
            let op_tool = bus.subscribe_event::<ModelToolCallDelta>(&collector_id, mailbox.clone());
            table.on_event::<ModelToolCallDelta>(
                op_tool,
                |ctx: &mut ModuleContext<Arc<Mutex<CapturedEvents>>>, env| {
                    if let Ok(mut g) = ctx.state.lock() {
                        g.tool_deltas
                            .push((env.payload.index, env.payload.arguments_delta));
                    }
                },
            );
            let op_reset = bus.subscribe_event::<ModelStreamReset>(&collector_id, mailbox.clone());
            table.on_event::<ModelStreamReset>(
                op_reset,
                |ctx: &mut ModuleContext<Arc<Mutex<CapturedEvents>>>, env| {
                    if let Ok(mut g) = ctx.state.lock() {
                        g.resets.push(env.payload);
                    }
                },
            );
            let op_fin =
                bus.subscribe_event::<ModelRequestFinished>(&collector_id, mailbox.clone());
            table.on_event::<ModelRequestFinished>(
                op_fin,
                |ctx: &mut ModuleContext<Arc<Mutex<CapturedEvents>>>, env| {
                    if let Ok(mut g) = ctx.state.lock() {
                        g.finished.push(env.payload);
                    }
                },
            );
            captured_ref
        },
    )?;

    Ok(captured)
}

fn provider_snapshot(
    base_url: &str,
    max_retries: u32,
    max_concurrent: u32,
    max_queued: u32,
) -> ProviderSnapshot {
    let mut providers = HashMap::new();
    providers.insert(
        "openai".to_owned(),
        ProviderConfig {
            protocols: ProviderProtocols::single(ModelProtocol::ChatCompletions),
            base_url: base_url.to_owned(),
            api_key: Some(SecretString::new("sk-test")),
            oauth: None,
            models: vec![ModelSpec {
                id: "gpt-4o".to_owned(),
                protocol: ModelProtocol::ChatCompletions,
                display_name: None,
                capabilities: ModelCapabilities::default(),
            }],
            timeout_secs: 5,
            max_retries,
            max_concurrent_requests: Some(max_concurrent),
            max_queued_requests: Some(max_queued),
        },
    );
    ProviderSnapshot {
        web_search: vela_protocol::contracts::config::WebSearchConfig::Hosted,
        revision: 1,
        providers,
    }
}

fn user_trace() -> Result<TraceContext, Box<dyn Error>> {
    Ok(TraceContext::new()
        .with_session_id(SessionId::new("sess-1")?)
        .with_root_session_id(SessionId::new("root-1")?)
        .with_run_id(RunId::new("run-1")?)
        .with_step_index(StepIndex::FIRST))
}

fn assert_streaming_reply_and_events(
    reply: &ModelGenerateReply,
    evts: &CapturedEvents,
    trace: &TraceContext,
) -> Result<(), Box<dyn Error>> {
    assert_eq!(reply.finish_reason, FinishReason::ToolCalls);
    assert_eq!(reply.usage.input_tokens, 12);
    assert_eq!(reply.usage.cached_tokens, Some(5));
    assert_eq!(
        reply.assistant_message.parts,
        vec![
            ContentPart::Thinking {
                text: "plan ".to_owned(),
                signature: None
            },
            ContentPart::Text("answer".to_owned())
        ]
    );
    assert_eq!(reply.assistant_message.tool_calls.len(), 2);
    let ToolArguments::Valid(valid_val) = &reply.assistant_message.tool_calls[0].arguments else {
        return Err("expected valid tool arguments for call 0".into());
    };
    assert_eq!(valid_val["path"], "a.rs");
    let ToolArguments::Malformed { raw, .. } = &reply.assistant_message.tool_calls[1].arguments
    else {
        return Err("expected malformed tool arguments for call 1".into());
    };
    assert_eq!(raw, "{\"cmd\":");

    assert_eq!(evts.started.len(), 1);
    assert_eq!(evts.started[0].1.root_session_id, trace.root_session_id);
    assert_eq!(evts.thinking, vec!["plan "]);
    assert_eq!(evts.text, vec!["answer"]);
    assert_eq!(evts.tool_deltas.len(), 2);
    assert_eq!(evts.finished.len(), 1);
    assert!(evts.finished[0].success);
    assert!(evts.finished[0].timing.is_some());
    assert!(
        evts.finished[0]
            .timing
            .is_some_and(|t| t.ttft_ms.is_some() && t.decode_ms.is_some())
    );
    Ok(())
}

#[test]
fn streaming_user_facing_emits_events_and_preserves_malformed_args() -> Result<(), Box<dyn Error>> {
    let server = spawn_scripted_server(|_| {
        ScriptedResponse::SseChunks {
        chunks: vec![
            "data: {\"id\":\"cmpl-1\",\"choices\":[{\"delta\":{\"reasoning_content\":\"plan \"}}]}\n\n".to_owned(),
            "data: {\"id\":\"cmpl-1\",\"choices\":[{\"delta\":{\"content\":\"answer\"}}]}\n\n".to_owned(),
            "data: {\"id\":\"cmpl-1\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_ok\",\"function\":{\"name\":\"files\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}]}}]}\n\n".to_owned(),
            "data: {\"id\":\"cmpl-1\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_bad\",\"function\":{\"name\":\"shell\",\"arguments\":\"{\\\"cmd\\\":\"}}]}}]}\n\n".to_owned(),
            "data: {\"id\":\"cmpl-1\",\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":8,\"prompt_tokens_details\":{\"cached_tokens\":5}}}\n\n".to_owned(),
            "data: [DONE]\n\n".to_owned(),
        ],
        drop_mid_stream: false,
    }
    })?;

    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let captured = spawn_event_collector(&mut runtime)?;
    let handle = spawn_model_module(
        &mut runtime,
        ModelModuleConfig::new().with_worker_threads(1),
        provider_snapshot(&server.base_url, 0, 4, 8),
    )?;

    let req = make_generate(
        "gpt-4o",
        ModelVisibility::UserFacing,
        CancellationToken::new(),
    );
    let trace = user_trace()?;
    let reply =
        bus.send_command_wait(Envelope::new(trace.clone(), req), Duration::from_secs(3))??;

    std::thread::sleep(Duration::from_millis(50));
    {
        let evts = captured.lock().map_err(|_| "lock")?;
        assert_streaming_reply_and_events(&reply, &evts, &trace)?;
    }

    let metrics = handle.metrics();
    assert_eq!(metrics.per_provider["openai"].requests, 1);
    assert_eq!(metrics.per_model_usage["openai:gpt-4o"].input_tokens, 12);

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

#[test]
#[allow(clippy::too_many_lines)]
fn deepseek_streamed_tool_call_replays_reasoning_on_next_request() -> Result<(), Box<dyn Error>> {
    let server_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let listener = server_rt.block_on(TcpListener::bind("127.0.0.1:0"))?;
    let addr = listener.local_addr()?;
    let (sender, receiver) = std::sync::mpsc::channel();
    server_rt.spawn(async move {
        for index in 0..2 {
            let Ok((mut stream, _)) = listener.accept().await else { return };
            let Some(request) = consume_http_request(&mut stream).await else { return };
            let Ok(json) = serde_json::from_slice::<serde_json::Value>(&request.body) else { return };
            if sender.send(json).is_err() { return }
            let chunks = if index == 0 {
                vec![
                    "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"look up \"}}]}\n\n".into(),
                    "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"the file\"}}]}\n\n".into(),
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"files\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n".into(),
                    "data: [DONE]\n\n".into(),
                ]
            } else {
                vec!["data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n".into(), "data: [DONE]\n\n".into()]
            };
            write_scripted_response(&mut stream, ScriptedResponse::SseChunks { chunks, drop_mid_stream: false }).await;
        }
    });
    let mut snapshot = provider_snapshot(&format!("http://{addr}"), 0, 4, 8);
    let provider = snapshot
        .providers
        .get_mut("openai")
        .ok_or("missing provider")?;
    provider.protocols.dialect = vela_protocol::contracts::config::ProtocolDialect::DeepSeek;
    provider.models[0].capabilities.thinking.supported = true;
    provider.models[0].capabilities.thinking.supported_efforts =
        vec![vela_protocol::ThinkingEffort::Max];
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _handle = spawn_model_module(
        &mut runtime,
        ModelModuleConfig::new().with_worker_threads(1),
        snapshot,
    )?;
    let mut request = make_generate(
        "gpt-4o",
        ModelVisibility::InternalSilent,
        CancellationToken::new(),
    );
    request.tools = vec![vela_protocol::ToolSchema {
        name: "files".into(),
        description: "Read".into(),
        parameters_schema: vela_protocol::JsonSchema::new(serde_json::json!({})),
    }];
    request.options.thinking_effort = Some(vela_protocol::ThinkingEffort::Max);
    let response = bus.send_command_wait(
        Envelope::new(user_trace()?, request.clone()),
        Duration::from_secs(3),
    )??;
    assert!(
        matches!(&response.assistant_message.parts[0], ContentPart::Thinking { text, .. } if text == "look up the file")
    );
    request.messages.push(response.assistant_message);
    request
        .messages
        .push(ConversationMessage::tool_results(vec![
            vela_protocol::ToolResult::success(
                vela_protocol::ToolCallId::new("c1")?,
                "files",
                "file contents",
                None,
            ),
        ]));
    let response = bus.send_command_wait(
        Envelope::new(user_trace()?, request),
        Duration::from_secs(3),
    )??;
    assert_eq!(response.assistant_message.plain_text(), "done");
    let _first = receiver.recv_timeout(Duration::from_secs(1))?;
    let second = receiver.recv_timeout(Duration::from_secs(1))?;
    assert_eq!(second["reasoning_effort"], "max");
    assert_eq!(
        second["messages"][2]["reasoning_content"],
        "look up the file"
    );
    assert_eq!(second["messages"][3]["tool_call_id"], "c1");
    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

#[test]
fn internal_silent_suppresses_all_streaming_events() -> Result<(), Box<dyn Error>> {
    let server = spawn_scripted_server(|_| ScriptedResponse::SseChunks {
        chunks: vec![
            "data: {\"id\":\"cmpl-2\",\"choices\":[{\"delta\":{\"content\":\"summary\"}}]}\n\n"
                .to_owned(),
            "data: {\"id\":\"cmpl-2\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n"
                .to_owned(),
            "data: [DONE]\n\n".to_owned(),
        ],
        drop_mid_stream: false,
    })?;

    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let captured = spawn_event_collector(&mut runtime)?;
    let _handle = spawn_model_module(
        &mut runtime,
        ModelModuleConfig::new().with_worker_threads(1),
        provider_snapshot(&server.base_url, 0, 4, 8),
    )?;

    let req = ModelGenerate {
        model_id: "gpt-4o".to_owned(),
        expected_config_revision: 1,
        system_prompt: None,
        messages: vec![ConversationMessage::user_text("summarize")],
        tools: Vec::new(),
        cache_hints: None,
        allow_hosted_web_search: false,
        visibility: ModelVisibility::InternalSilent,
        options: ModelOptions::default(),
        cancellation: CancellationToken::new(),
    };
    let reply =
        bus.send_command_wait(Envelope::new(user_trace()?, req), Duration::from_secs(3))??;
    assert_eq!(reply.assistant_message.plain_text(), "summary");

    std::thread::sleep(Duration::from_millis(50));
    let evts = captured.lock().map_err(|_| "lock")?;
    assert_eq!(evts.started.len(), 0);
    assert_eq!(evts.text.len(), 0);
    assert_eq!(evts.thinking.len(), 0);
    assert_eq!(evts.tool_deltas.len(), 0);
    assert_eq!(evts.resets.len(), 0);
    assert_eq!(evts.finished.len(), 0);

    drop(evts);
    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

#[test]
fn connectivity_probe_does_not_retry_or_emit_events() -> Result<(), Box<dyn Error>> {
    let server = spawn_scripted_server(|_| ScriptedResponse::HttpError {
        status: 500,
        retry_after: None,
        body: "temporary failure",
    })?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let captured = spawn_event_collector(&mut runtime)?;
    let handle = spawn_model_module(
        &mut runtime,
        ModelModuleConfig::new()
            .with_worker_threads(1)
            .with_retry_delays_ms(10, 50),
        provider_snapshot(&server.base_url, 3, 4, 8),
    )?;
    let request = make_generate(
        "gpt-4o",
        ModelVisibility::ConnectivityProbe,
        CancellationToken::new(),
    );
    let result = bus.send_command_wait(
        Envelope::new(user_trace()?, request),
        Duration::from_secs(3),
    )?;
    assert!(result.is_err());
    assert_eq!(server.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(handle.metrics().per_provider["openai"].retries, 0);
    std::thread::sleep(Duration::from_millis(50));
    let events = captured.lock().map_err(|_| "lock")?;
    assert_eq!(events.started.len(), 0);
    assert_eq!(events.text.len(), 0);
    assert_eq!(events.thinking.len(), 0);
    assert_eq!(events.tool_deltas.len(), 0);
    assert_eq!(events.resets.len(), 0);
    assert_eq!(events.finished.len(), 0);
    drop(events);
    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

#[test]
fn mid_stream_disconnect_emits_stream_reset_and_retries() -> Result<(), Box<dyn Error>> {
    let server = spawn_scripted_server(|attempt| {
        if attempt == 1 {
            ScriptedResponse::SseChunks {
                chunks: vec![
                    "data: {\"id\":\"cmpl-fail\",\"choices\":[{\"delta\":{\"content\":\"partial \"}}]}\n\n".to_owned(),
                ],
                drop_mid_stream: true,
            }
        } else {
            ScriptedResponse::SseChunks {
                chunks: vec![
                    "data: {\"id\":\"cmpl-ok\",\"choices\":[{\"delta\":{\"content\":\"clean\"}}]}\n\n".to_owned(),
                    "data: {\"id\":\"cmpl-ok\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_owned(),
                    "data: [DONE]\n\n".to_owned(),
                ],
                drop_mid_stream: false,
            }
        }
    })?;

    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let captured = spawn_event_collector(&mut runtime)?;
    let handle = spawn_model_module(
        &mut runtime,
        ModelModuleConfig::new()
            .with_worker_threads(1)
            .with_retry_delays_ms(10, 50),
        provider_snapshot(&server.base_url, 2, 4, 8),
    )?;

    let req = ModelGenerate {
        model_id: "gpt-4o".to_owned(),
        expected_config_revision: 1,
        system_prompt: None,
        messages: vec![ConversationMessage::user_text("hello")],
        tools: Vec::new(),
        cache_hints: None,
        allow_hosted_web_search: true,
        visibility: ModelVisibility::UserFacing,
        options: ModelOptions::default(),
        cancellation: CancellationToken::new(),
    };
    let reply =
        bus.send_command_wait(Envelope::new(user_trace()?, req), Duration::from_secs(5))??;

    assert_eq!(reply.assistant_message.plain_text(), "clean");
    assert_eq!(server.attempts.load(Ordering::SeqCst), 2);

    std::thread::sleep(Duration::from_millis(50));
    let evts = captured.lock().map_err(|_| "lock")?;
    assert_eq!(evts.resets.len(), 1);
    assert_eq!(evts.resets[0].failed_attempt, 1);
    assert_eq!(evts.resets[0].next_attempt, 2);
    assert_eq!(evts.text, vec!["partial ", "clean"]);

    let pm = &handle.metrics().per_provider["openai"];
    assert_eq!(pm.retries, 1);
    assert_eq!(pm.stream_resets, 1);

    drop(evts);
    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

fn make_generate(
    model_id: &str,
    visibility: ModelVisibility,
    cancellation: CancellationToken,
) -> ModelGenerate {
    ModelGenerate {
        model_id: model_id.to_owned(),
        expected_config_revision: 1,
        system_prompt: Some("sys".to_owned()),
        messages: vec![ConversationMessage::user_text("run")],
        tools: Vec::new(),
        cache_hints: None,
        allow_hosted_web_search: visibility == ModelVisibility::UserFacing,
        visibility,
        options: ModelOptions::default(),
        cancellation,
    }
}

fn bad_auth_provider(base_url: String) -> ProviderConfig {
    ProviderConfig {
        protocols: ProviderProtocols::single(ModelProtocol::ChatCompletions),
        base_url,
        api_key: Some(SecretString::new("sk-bad")),
        oauth: None,
        models: vec![ModelSpec {
            id: "gpt-4o-bad".to_owned(),
            protocol: ModelProtocol::ChatCompletions,
            display_name: None,
            capabilities: ModelCapabilities::default(),
        }],
        timeout_secs: 5,
        max_retries: 3,
        max_concurrent_requests: Some(4),
        max_queued_requests: Some(8),
    }
}

#[test]
fn transient_429_retries_while_401_fails_immediately() -> Result<(), Box<dyn Error>> {
    let rate_limited = spawn_scripted_server(|attempt| {
        if attempt == 1 {
            ScriptedResponse::HttpError {
                status: 429,
                retry_after: Some("0"),
                body: r#"{"error":"rate limit"}"#,
            }
        } else {
            ScriptedResponse::SseChunks {
                chunks: vec![
                    "data: {\"id\":\"cmpl-r\",\"choices\":[{\"delta\":{\"content\":\"after-429\"}}]}\n\n".to_owned(),
                    "data: {\"id\":\"cmpl-r\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_owned(),
                    "data: [DONE]\n\n".to_owned(),
                ],
                drop_mid_stream: false,
            }
        }
    })?;
    let unauth = spawn_scripted_server(|_| ScriptedResponse::HttpError {
        status: 401,
        retry_after: None,
        body: r#"{"error":"invalid api key"}"#,
    })?;

    let mut snap = provider_snapshot(&rate_limited.base_url, 2, 4, 8);
    snap.providers.insert(
        "bad-auth".to_owned(),
        bad_auth_provider(unauth.base_url.clone()),
    );

    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let handle = spawn_model_module(
        &mut runtime,
        ModelModuleConfig::new()
            .with_worker_threads(1)
            .with_retry_delays_ms(10, 50),
        snap,
    )?;

    let ok_req = make_generate(
        "gpt-4o",
        ModelVisibility::InternalSilent,
        CancellationToken::new(),
    );
    let ok_reply = bus.send_command_wait(
        Envelope::new(TraceContext::new(), ok_req),
        Duration::from_secs(3),
    )??;
    assert_eq!(ok_reply.assistant_message.plain_text(), "after-429");
    assert_eq!(rate_limited.attempts.load(Ordering::SeqCst), 2);

    let auth_req = make_generate(
        "gpt-4o-bad",
        ModelVisibility::InternalSilent,
        CancellationToken::new(),
    );
    let auth_outcome = bus.send_command_wait(
        Envelope::new(TraceContext::new(), auth_req),
        Duration::from_secs(3),
    )?;
    assert!(matches!(
        auth_outcome,
        Err(SystemError::ModelProviderError { .. })
    ));
    assert_eq!(unauth.attempts.load(Ordering::SeqCst), 1);

    let metrics = handle.metrics();
    assert_eq!(metrics.per_provider["bad-auth"].retries, 0);
    assert_eq!(
        metrics.per_provider["bad-auth"].failures_by_kind[&ProviderErrorKind::Rejected],
        1
    );

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

type ReplyList = Arc<Mutex<Vec<Result<Result<ModelGenerateReply, SystemError>, BusError>>>>;

fn spawn_reply_collector(
    runtime: &mut BusRuntime,
) -> Result<(vela_bus::MailboxSender, ReplyList), Box<dyn Error>> {
    let replies: ReplyList = Arc::new(Mutex::new(Vec::new()));
    let replies_ref = Arc::clone(&replies);
    let caller_id = ModuleId::new("test-caller")?;
    let caller_mb = runtime.spawn_module(
        ModuleSpec::new(caller_id, ShutdownPhase::Active),
        move |b, _mb, table| {
            let reply_op = b.registry().reply_opcode::<ModelGenerate>();
            table.on_reply::<ModelGenerate>(reply_op, |ctx: &mut ModuleContext<ReplyList>, env| {
                if let Ok(mut g) = ctx.state.lock() {
                    g.push(env.payload);
                }
            });
            replies_ref
        },
    )?;
    Ok((caller_mb, replies))
}

#[test]
fn bounded_queue_full_and_cancellation() -> Result<(), Box<dyn Error>> {
    let gate = Arc::new(Notify::new());
    let first_started = Arc::new(AtomicBool::new(false));
    let gate_ref = Arc::clone(&gate);
    let started_ref = Arc::clone(&first_started);

    let server = spawn_scripted_server(move |_| {
        ScriptedResponse::HoldUntilNotified {
        notify: Arc::clone(&gate_ref),
        started: Arc::clone(&started_ref),
        sse: "data: {\"id\":\"h1\",\"choices\":[{\"delta\":{\"content\":\"done\"}}]}\n\ndata: {\"id\":\"h1\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_owned(),
    }
    })?;

    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let handle = spawn_model_module(
        &mut runtime,
        ModelModuleConfig::new().with_worker_threads(1),
        provider_snapshot(&server.base_url, 0, 1, 1),
    )?;
    let (caller_mb, replies) = spawn_reply_collector(&mut runtime)?;

    let (tok1, tok2, tok3) = (
        CancellationToken::new(),
        CancellationToken::new(),
        CancellationToken::new(),
    );
    let wrap_req =
        |run: &str, tok: CancellationToken| -> Result<Envelope<ModelGenerate>, Box<dyn Error>> {
            let req = make_generate("gpt-4o", ModelVisibility::InternalSilent, tok);
            Ok(Envelope::new(
                TraceContext::new().with_run_id(RunId::new(run)?),
                req,
            ))
        };

    bus.send_command(&caller_mb, wrap_req("run-hold", tok1.clone())?)?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while !first_started.load(Ordering::SeqCst) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(first_started.load(Ordering::SeqCst));

    bus.send_command(&caller_mb, wrap_req("run-queued", tok2.clone())?)?;
    std::thread::sleep(Duration::from_millis(30));

    let overflow_res =
        bus.send_command_wait(wrap_req("run-overflow", tok3)?, Duration::from_secs(2))?;
    assert!(matches!(
        overflow_res,
        Err(SystemError::ModelProviderError { .. })
    ));

    tok1.cancel();
    tok2.cancel();
    wait_for_replies(&replies, 2, Duration::from_secs(2))?;

    let metrics = handle.metrics();
    let pm = &metrics.per_provider["openai"];
    assert_eq!(pm.failures_by_kind[&ProviderErrorKind::QueueFull], 1);
    assert_eq!(pm.failures_by_kind[&ProviderErrorKind::Cancelled], 2);

    gate.notify_waiters();
    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

fn wait_for_replies(
    replies: &ReplyList,
    expected: usize,
    timeout: Duration,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + timeout;
    loop {
        let count = replies.lock().map_err(|_| "lock")?.len();
        if count >= expected || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let guard = replies.lock().map_err(|_| "lock")?;
    assert_eq!(guard.len(), expected);
    for item in guard.iter() {
        assert!(matches!(
            item,
            Ok(Err(SystemError::ModelProviderError { .. }))
        ));
    }
    Ok(())
}

#[test]
fn openai_responses_streaming_without_done_and_tool_call() -> Result<(), Box<dyn Error>> {
    let server = spawn_scripted_server(|_| {
        ScriptedResponse::SseChunks {
        chunks: vec![
            "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_xyz\"}}\n\n".to_owned(),
            "event: response.reasoning_summary_text.delta\ndata: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"delta\":\"pondering \"}\n\n".to_owned(),
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":1,\"delta\":\"calling\"}\n\n".to_owned(),
            "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":2,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_resp_1\",\"name\":\"files\",\"arguments\":\"\"}}\n\n".to_owned(),
            "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":2,\"item_id\":\"fc_1\",\"delta\":\"{\\\"path\\\":\\\"Cargo.toml\\\"}\"}\n\n".to_owned(),
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_xyz\",\"status\":\"completed\",\"output\":[{\"type\":\"function_call\",\"call_id\":\"call_resp_1\"}],\"usage\":{\"input_tokens\":18,\"output_tokens\":9,\"input_tokens_details\":{\"cached_tokens\":6},\"output_tokens_details\":{\"reasoning_tokens\":4}}}}\n\n".to_owned(),
        ],
        drop_mid_stream: false,
    }
    })?;

    let mut providers = HashMap::new();
    providers.insert(
        "openai-resp".to_owned(),
        ProviderConfig {
            protocols: ProviderProtocols::single(ModelProtocol::Responses),
            base_url: server.base_url.clone(),
            api_key: Some(SecretString::new("sk-resp")),
            oauth: None,
            models: vec![ModelSpec {
                id: "o4-mini".to_owned(),
                protocol: ModelProtocol::Responses,
                display_name: None,
                capabilities: ModelCapabilities::default(),
            }],
            timeout_secs: 5,
            max_retries: 0,
            max_concurrent_requests: Some(4),
            max_queued_requests: Some(8),
        },
    );

    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let captured = spawn_event_collector(&mut runtime)?;
    let _handle = spawn_model_module(
        &mut runtime,
        ModelModuleConfig::new().with_worker_threads(1),
        ProviderSnapshot {
            web_search: vela_protocol::contracts::config::WebSearchConfig::Hosted,
            revision: 1,
            providers,
        },
    )?;

    let req = make_generate(
        "o4-mini:openai-resp",
        ModelVisibility::UserFacing,
        CancellationToken::new(),
    );
    let reply =
        bus.send_command_wait(Envelope::new(user_trace()?, req), Duration::from_secs(3))??;

    assert_eq!(reply.resolved_provider, "openai-resp");
    assert_eq!(reply.response_id.as_deref(), Some("resp_xyz"));
    assert_eq!(reply.finish_reason, FinishReason::ToolCalls);
    assert_eq!(reply.usage.input_tokens, 18);
    assert_eq!(reply.usage.cached_tokens, Some(6));
    assert_eq!(reply.usage.reasoning_tokens, Some(4));
    assert_eq!(reply.assistant_message.tool_calls.len(), 1);
    assert_eq!(
        reply.assistant_message.tool_calls[0].id.as_str(),
        "call_resp_1"
    );

    std::thread::sleep(Duration::from_millis(50));
    {
        let evts = captured.lock().map_err(|_| "lock")?;
        assert_eq!(evts.thinking, vec!["pondering "]);
        assert_eq!(evts.text, vec!["calling"]);
        assert_eq!(evts.finished.len(), 1);
        assert!(evts.finished[0].success);
        assert!(evts.finished[0].timing.is_some());
    }

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}
