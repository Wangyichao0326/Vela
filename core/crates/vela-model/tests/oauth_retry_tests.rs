//! End-to-end tests for dynamic OAuth bearer injection, caching, and single 401 refresh retry.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use vela_bus::{BusHandle, BusRuntime, DeliveryLane, ModuleId, ModuleSpec};
use vela_model::{ModelModuleConfig, spawn_model_module};
use vela_protocol::contracts::config::{
    AuthResolveToken, ModelProtocol, ModelSpec, OAuthBinding, OAuthScheme, ProviderConfig,
    ProviderProtocols, ProviderSnapshot, ResolvedBearerToken, WebSearchConfig,
};
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::contracts::model::ModelGenerate;
use vela_protocol::{
    ConversationMessage, Envelope, ModelCapabilities, ModelOptions, ModelVisibility, SecretString,
    TraceContext,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
type AuthLog = Arc<std::sync::Mutex<Vec<String>>>;

fn spawn_mock_upstream(rt: &tokio::runtime::Runtime) -> TestResult<(SocketAddr, AuthLog)> {
    let http_hits = Arc::new(AtomicUsize::new(0));
    let seen_auth: AuthLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let listener = rt.block_on(TcpListener::bind("127.0.0.1:0"))?;
    let addr = listener.local_addr()?;

    let server_hits = Arc::clone(&http_hits);
    let server_auth = Arc::clone(&seen_auth);
    rt.spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&server_hits);
            let auth_log = Arc::clone(&server_auth);
            let service = service_fn(move |req: Request<Incoming>| {
                let hits = Arc::clone(&hits);
                let auth_log = Arc::clone(&auth_log);
                async move {
                    let header = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    let _ = req.into_body().collect().await?;
                    let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                    if let Ok(mut guard) = auth_log.lock() {
                        guard.push(header.clone());
                    }
                    if header == "Bearer tok-stale" || header == "Bearer tok-always-bad" {
                        return Ok::<_, hyper::Error>(
                            Response::builder()
                                .status(StatusCode::UNAUTHORIZED)
                                .body(Full::new(Bytes::from_static(
                                    br#"{"error":"unauthorized"}"#,
                                )))
                                .unwrap_or_else(|_| Response::new(Full::new(Bytes::new()))),
                        );
                    }
                    let body = json!({
                        "id": format!("chatcmpl-{n}"),
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": "ok" },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 1, "completion_tokens": 1 }
                    })
                    .to_string();
                    Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from(body))))
                }
            });
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    Ok((addr, seen_auth))
}

fn spawn_config_auth_stub(runtime: &mut BusRuntime, auth_calls: Arc<AtomicUsize>) -> TestResult {
    let stub_id = ModuleId::new("config")?;
    runtime.spawn_module(
        ModuleSpec::new(stub_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table| {
            if let Ok(op) = bus.register_command::<AuthResolveToken>(
                &stub_id,
                mailbox.clone(),
                DeliveryLane::High,
            ) {
                let calls = Arc::clone(&auth_calls);
                table.on_command::<AuthResolveToken>(op, move |_ctx, env, reply| {
                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    let future_exp = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs())
                        .saturating_add(3600);
                    let tok = match (n, env.payload.force_refresh) {
                        (1, false) => "tok-stale",
                        (_, true) => {
                            assert!(env.payload.rejected_fingerprint.is_some());
                            "tok-fresh"
                        }
                        _ => "tok-fresh",
                    };
                    reply.reply(Ok(ResolvedBearerToken::bearer(
                        SecretString::new(tok),
                        Some(future_exp),
                    )));
                });
            }
        },
    )?;
    Ok(())
}

fn oauth_snapshot() -> ProviderSnapshot {
    let provider = ProviderConfig {
        protocols: ProviderProtocols::single(ModelProtocol::ChatCompletions),
        base_url: "https://api.openai.com/v1".into(),
        api_key: None,
        oauth: Some(OAuthBinding {
            scheme: OAuthScheme::OpenAiChatGpt,
            account: "default".into(),
        }),
        models: vec![ModelSpec {
            id: "gpt-test".into(),
            protocol: ModelProtocol::ChatCompletions,
            display_name: None,
            capabilities: ModelCapabilities {
                streaming: false,
                ..ModelCapabilities::default()
            },
        }],
        timeout_secs: 5,
        max_retries: 0,
        max_concurrent_requests: Some(2),
        max_queued_requests: Some(4),
    };
    ProviderSnapshot {
        web_search: WebSearchConfig::Hosted,
        revision: 1,
        providers: HashMap::from([("openai-sub".into(), provider)]),
    }
}

fn oauth_request(visibility: ModelVisibility) -> ModelGenerate {
    ModelGenerate {
        model_id: "gpt-test:openai-sub".into(),
        expected_config_revision: 1,
        system_prompt: None,
        messages: vec![ConversationMessage::user_text("hi")],
        tools: Vec::new(),
        allow_hosted_web_search: false,
        cache_hints: None,
        visibility,
        options: ModelOptions::default(),
        cancellation: CancellationToken::new(),
    }
}

#[test]
fn oauth_resolves_each_request_and_refreshes_once_on_401() -> TestResult {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let (addr, seen_auth) = spawn_mock_upstream(&rt)?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let auth_calls = Arc::new(AtomicUsize::new(0));
    spawn_config_auth_stub(&mut runtime, Arc::clone(&auth_calls))?;
    let _model = spawn_model_module(
        &mut runtime,
        ModelModuleConfig::default().with_mock_provider(addr),
        oauth_snapshot(),
    )?;

    let make_req = || oauth_request(ModelVisibility::UserFacing);

    let res1 = bus.send_command_wait(
        Envelope::new(TraceContext::new(), make_req()),
        Duration::from_secs(5),
    )??;
    assert_eq!(res1.resolved_provider, "openai-sub");
    assert_eq!(auth_calls.load(Ordering::SeqCst), 2);

    let _res2 = bus.send_command_wait(
        Envelope::new(TraceContext::new(), make_req()),
        Duration::from_secs(5),
    )??;
    assert_eq!(auth_calls.load(Ordering::SeqCst), 3);

    let auths = seen_auth.lock().map_err(|_| "mutex poisoned")?.clone();
    assert_eq!(
        auths,
        vec![
            "Bearer tok-stale".to_owned(),
            "Bearer tok-fresh".to_owned(),
            "Bearer tok-fresh".to_owned(),
        ]
    );
    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

fn spawn_logout_auth_stub(runtime: &mut BusRuntime, auth_calls: Arc<AtomicUsize>) -> TestResult {
    let stub_id = ModuleId::new("config")?;
    runtime.spawn_module(
        ModuleSpec::new(stub_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table| {
            if let Ok(op) = bus.register_command::<AuthResolveToken>(
                &stub_id,
                mailbox.clone(),
                DeliveryLane::High,
            ) {
                let calls = Arc::clone(&auth_calls);
                table.on_command::<AuthResolveToken>(op, move |_ctx, _env, reply| {
                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        reply.reply(Ok(ResolvedBearerToken::bearer(
                            SecretString::new("tok-first"),
                            None,
                        )));
                    } else {
                        reply.reply(Err(vela_protocol::SystemError::model_provider(
                            "no OAuth credentials found; logged out",
                        )));
                    }
                });
            }
        },
    )?;
    Ok(())
}

#[test]
fn oauth_logout_takes_effect_on_next_request() -> TestResult {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let (addr, seen_auth) = spawn_mock_upstream(&rt)?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let auth_calls = Arc::new(AtomicUsize::new(0));
    spawn_logout_auth_stub(&mut runtime, Arc::clone(&auth_calls))?;
    let _model = spawn_model_module(
        &mut runtime,
        ModelModuleConfig::default().with_mock_provider(addr),
        oauth_snapshot(),
    )?;

    let first = bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            oauth_request(ModelVisibility::UserFacing),
        ),
        Duration::from_secs(5),
    )??;
    assert_eq!(first.resolved_provider, "openai-sub");
    let second = bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            oauth_request(ModelVisibility::UserFacing),
        ),
        Duration::from_secs(5),
    )?;
    assert!(second.is_err());
    assert_eq!(auth_calls.load(Ordering::SeqCst), 2);
    let auths = seen_auth.lock().map_err(|_| "mutex poisoned")?.clone();
    assert_eq!(auths, vec!["Bearer tok-first".to_owned()]);
    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

#[test]
fn connectivity_probe_does_not_retry_oauth_401() -> TestResult {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let (addr, seen_auth) = spawn_mock_upstream(&rt)?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let auth_calls = Arc::new(AtomicUsize::new(0));
    spawn_config_auth_stub(&mut runtime, Arc::clone(&auth_calls))?;
    let _model = spawn_model_module(
        &mut runtime,
        ModelModuleConfig::default().with_mock_provider(addr),
        oauth_snapshot(),
    )?;

    let result = bus.send_command_wait(
        Envelope::new(
            TraceContext::new(),
            oauth_request(ModelVisibility::ConnectivityProbe),
        ),
        Duration::from_secs(5),
    )?;
    assert!(result.is_err());
    assert_eq!(auth_calls.load(Ordering::SeqCst), 1);
    let auths = seen_auth.lock().map_err(|_| "mutex poisoned")?.clone();
    assert_eq!(auths, vec!["Bearer tok-stale".to_owned()]);
    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

type HeaderLog = Arc<std::sync::Mutex<Vec<(String, String)>>>;

fn spawn_header_upstream(rt: &tokio::runtime::Runtime) -> TestResult<(SocketAddr, HeaderLog)> {
    let listener = rt.block_on(TcpListener::bind("127.0.0.1:0"))?;
    let addr = listener.local_addr()?;
    let captured_headers: HeaderLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let cap_ref = Arc::clone(&captured_headers);
    rt.spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let service = service_fn(move |req: Request<Incoming>| {
                let cap = Arc::clone(&cap_ref);
                async move {
                    let headers = req
                        .headers()
                        .iter()
                        .map(|(k, v)| {
                            (
                                k.as_str().to_ascii_lowercase(),
                                v.to_str().unwrap_or_default().to_owned(),
                            )
                        })
                        .collect::<Vec<_>>();
                    if let Ok(mut guard) = cap.lock() {
                        *guard = headers;
                    }
                    let _ = req.into_body().collect().await?;
                    let body = json!({
                        "id": "chatcmpl-copilot",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": "ok" },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 1, "completion_tokens": 1 }
                    })
                    .to_string();
                    Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from(body))))
                }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        }
    });
    Ok((addr, captured_headers))
}

fn spawn_copilot_auth_stub(runtime: &mut BusRuntime) -> TestResult {
    let call_count = Arc::new(AtomicUsize::new(0));
    let stub_id = ModuleId::new("config")?;
    runtime.spawn_module(
        ModuleSpec::new(stub_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table| {
            if let Ok(op) = bus.register_command::<AuthResolveToken>(
                &stub_id,
                mailbox.clone(),
                DeliveryLane::High,
            ) {
                let count = Arc::clone(&call_count);
                table.on_command::<AuthResolveToken>(op, move |_ctx, _env, reply| {
                    let n = count.fetch_add(1, Ordering::SeqCst);
                    let dynamic = if n == 0 {
                        "https://api.business.githubcopilot.com"
                    } else {
                        "https://evil.example.com"
                    };
                    reply.reply(Ok(ResolvedBearerToken {
                        token: SecretString::new("tid=copilot"),
                        expires_at_secs: None,
                        base_url: Some(dynamic.to_owned()),
                        extra_headers: vec![(
                            "Copilot-Integration-Id".to_owned(),
                            "vscode-chat".to_owned(),
                        )],
                    }));
                });
            }
        },
    )?;
    Ok(())
}

fn copilot_snapshot() -> ProviderSnapshot {
    let provider = ProviderConfig {
        protocols: ProviderProtocols::single(ModelProtocol::ChatCompletions),
        base_url: "https://api.individual.githubcopilot.com".into(),
        api_key: None,
        oauth: Some(OAuthBinding {
            scheme: OAuthScheme::GitHubCopilot,
            account: "default".into(),
        }),
        models: vec![ModelSpec {
            id: "gpt-4.1".into(),
            protocol: ModelProtocol::ChatCompletions,
            display_name: None,
            capabilities: ModelCapabilities {
                streaming: false,
                ..ModelCapabilities::default()
            },
        }],
        timeout_secs: 5,
        max_retries: 0,
        max_concurrent_requests: Some(2),
        max_queued_requests: Some(4),
    };
    ProviderSnapshot {
        web_search: WebSearchConfig::Hosted,
        revision: 1,
        providers: HashMap::from([("github-copilot".into(), provider)]),
    }
}

#[test]
fn oauth_injects_extra_headers_and_rejects_unapproved_dynamic_base_url() -> TestResult {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let (addr, captured_headers) = spawn_header_upstream(&rt)?;
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    spawn_copilot_auth_stub(&mut runtime)?;
    let _model = spawn_model_module(
        &mut runtime,
        ModelModuleConfig::default().with_mock_provider(addr),
        copilot_snapshot(),
    )?;
    let req = || ModelGenerate {
        model_id: "gpt-4.1:github-copilot".into(),
        expected_config_revision: 1,
        system_prompt: None,
        messages: vec![ConversationMessage::user_text("hi")],
        tools: Vec::new(),
        allow_hosted_web_search: false,
        cache_hints: None,
        visibility: ModelVisibility::UserFacing,
        options: ModelOptions::default(),
        cancellation: CancellationToken::new(),
    };

    let ok = bus.send_command_wait(
        Envelope::new(TraceContext::new(), req()),
        Duration::from_secs(5),
    )??;
    assert_eq!(ok.resolved_provider, "github-copilot");
    let headers = captured_headers
        .lock()
        .map_err(|_| "mutex poisoned")?
        .clone();
    assert!(
        headers
            .iter()
            .any(|(k, v)| k == "authorization" && v == "Bearer tid=copilot")
    );
    assert!(
        headers
            .iter()
            .any(|(k, v)| k == "copilot-integration-id" && v == "vscode-chat")
    );

    let rejected = bus.send_command_wait(
        Envelope::new(TraceContext::new(), req()),
        Duration::from_secs(5),
    )?;
    assert!(rejected.is_err());
    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

type HeaderBatchLog = Arc<std::sync::Mutex<Vec<Vec<(String, String)>>>>;

fn spawn_multi_header_upstream(
    rt: &tokio::runtime::Runtime,
    expected_requests: usize,
) -> TestResult<(SocketAddr, HeaderBatchLog)> {
    let listener = rt.block_on(TcpListener::bind("127.0.0.1:0"))?;
    let addr = listener.local_addr()?;
    let captured: HeaderBatchLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let cap_ref = Arc::clone(&captured);
    rt.spawn(async move {
        for _ in 0..expected_requests {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let cap = Arc::clone(&cap_ref);
            let service = service_fn(move |req: Request<Incoming>| {
                let cap = Arc::clone(&cap);
                async move {
                    let headers = req
                        .headers()
                        .iter()
                        .map(|(k, v)| {
                            (
                                k.as_str().to_ascii_lowercase(),
                                v.to_str().unwrap_or_default().to_owned(),
                            )
                        })
                        .collect::<Vec<_>>();
                    if let Ok(mut guard) = cap.lock() {
                        guard.push(headers);
                    }
                    let _ = req.into_body().collect().await?;
                    let body = json!({
                        "id": "chatcmpl-copilot",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": "ok" },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 1, "completion_tokens": 1 }
                    })
                    .to_string();
                    Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from(body))))
                }
            });
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    Ok((addr, captured))
}

fn spawn_static_copilot_auth_stub(runtime: &mut BusRuntime) -> TestResult {
    let stub_id = ModuleId::new("config")?;
    runtime.spawn_module(
        ModuleSpec::new(stub_id.clone(), ShutdownPhase::Passive),
        move |bus, mailbox, table| {
            if let Ok(op) = bus.register_command::<AuthResolveToken>(
                &stub_id,
                mailbox.clone(),
                DeliveryLane::High,
            ) {
                table.on_command::<AuthResolveToken>(op, move |_ctx, _env, reply| {
                    reply.reply(Ok(ResolvedBearerToken {
                        token: SecretString::new("tid=copilot"),
                        expires_at_secs: None,
                        base_url: Some("https://api.business.githubcopilot.com".to_owned()),
                        extra_headers: vec![(
                            "Copilot-Integration-Id".to_owned(),
                            "vscode-chat".to_owned(),
                        )],
                    }));
                });
            }
        },
    )?;
    Ok(())
}

fn copilot_message_request(messages: Vec<ConversationMessage>) -> ModelGenerate {
    ModelGenerate {
        model_id: "gpt-4.1:github-copilot".into(),
        expected_config_revision: 1,
        system_prompt: None,
        messages,
        tools: Vec::new(),
        allow_hosted_web_search: false,
        cache_hints: None,
        visibility: ModelVisibility::UserFacing,
        options: ModelOptions::default(),
        cancellation: CancellationToken::new(),
    }
}

#[test]
fn copilot_sets_initiator_and_vision_headers_per_request() -> TestResult {
    use vela_protocol::{ContentPart, ImageInput, Modality, ToolCallId, ToolResult};

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let (addr, captured) = spawn_multi_header_upstream(&rt, 2)?;
    let mut snap = copilot_snapshot();
    if let Some(cfg) = snap.providers.get_mut("github-copilot") {
        cfg.models[0].capabilities.input_modalities = vec![Modality::Text, Modality::Image];
    }
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    spawn_static_copilot_auth_stub(&mut runtime)?;
    let _model = spawn_model_module(
        &mut runtime,
        ModelModuleConfig::default().with_mock_provider(addr),
        snap,
    )?;

    let user_img_req = copilot_message_request(vec![ConversationMessage::user_parts(vec![
        ContentPart::Image(ImageInput {
            media_type: "image/png".to_owned(),
            data: Arc::from("AA=="),
            width: 1,
            height: 1,
        }),
    ])]);
    bus.send_command_wait(
        Envelope::new(TraceContext::new(), user_img_req),
        Duration::from_secs(5),
    )??;

    let agent_req = copilot_message_request(vec![
        ConversationMessage::user_text("check"),
        ConversationMessage::tool_results(vec![ToolResult::success(
            ToolCallId::new("c1")?,
            "files",
            "done",
            None,
        )]),
    ]);
    bus.send_command_wait(
        Envelope::new(TraceContext::new(), agent_req),
        Duration::from_secs(5),
    )??;

    let seen = captured.lock().map_err(|_| "mutex poisoned")?.clone();
    assert_eq!(seen.len(), 2);
    assert!(
        seen[0]
            .iter()
            .any(|(k, v)| k == "x-initiator" && v == "user")
    );
    assert!(
        seen[0]
            .iter()
            .any(|(k, v)| k == "copilot-vision-request" && v == "true")
    );
    assert!(
        seen[1]
            .iter()
            .any(|(k, v)| k == "x-initiator" && v == "agent")
    );
    assert!(!seen[1].iter().any(|(k, _)| k == "copilot-vision-request"));
    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}
