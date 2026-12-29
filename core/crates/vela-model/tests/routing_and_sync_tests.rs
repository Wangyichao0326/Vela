//! Black-box integration tests for `vela-model` routing, capability validation,
//! `ConfigUpdated` hot reload, and stale-revision reconciliation.

use std::collections::HashMap;
use std::error::Error;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value as JsonValue;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use vela_bus::{BusHandle, BusRuntime, DeliveryLane, ModuleId, ModuleSpec};
use vela_protocol::contracts::config::{
    ConfigGetProviders, ConfigSection, ConfigUpdated, ModelProtocol, ModelSpec, ProviderConfig,
    ProviderProtocols, ProviderSnapshot,
};
use vela_protocol::contracts::control::ShutdownPhase;
use vela_protocol::contracts::model::{ModelGenerate, ModelList};
use vela_protocol::{
    Envelope, JsonSchema, ModelCapabilities, ModelOptions, ModelVisibility, SecretString,
    SystemError, ThinkingCapability, ThinkingEffort, ToolSchema, TraceContext,
};

use vela_model::{ModelModuleConfig, spawn_model_module};

struct MockEndpoint {
    base_url: String,
    received_models: Arc<Mutex<Vec<String>>>,
    _rt: tokio::runtime::Runtime,
}

fn spawn_mock_openai_server() -> Result<MockEndpoint, Box<dyn Error>> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let listener = rt.block_on(TcpListener::bind("127.0.0.1:0"))?;
    let addr = listener.local_addr()?;
    let received_models = Arc::new(Mutex::new(Vec::new()));
    let models_ref = Arc::clone(&received_models);

    rt.spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let models_ref = Arc::clone(&models_ref);
            tokio::spawn(async move {
                let Some(body_str) = read_http_body(&mut stream).await else {
                    return;
                };
                let model = serde_json::from_str::<JsonValue>(&body_str)
                    .ok()
                    .and_then(|v| v["model"].as_str().map(str::to_owned))
                    .unwrap_or_default();
                if let Ok(mut guard) = models_ref.lock() {
                    guard.push(model.clone());
                }
                let sse = format!(
                    "data: {{\"id\":\"resp-1\",\"choices\":[{{\"delta\":{{\"content\":\"ok:{model}\"}}}}]}}\n\n\
                     data: {{\"id\":\"resp-1\",\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":3,\"completion_tokens\":2}}}}\n\n\
                     data: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    Ok(MockEndpoint {
        base_url: format!("http://{addr}/v1"),
        received_models,
        _rt: rt,
    })
}

async fn read_http_body(stream: &mut tokio::net::TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0_u8; 1024];
    loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_header_end(&buf) {
            let headers_str = String::from_utf8_lossy(&buf[..pos]);
            let content_len = parse_content_length(&headers_str);
            let body_start = pos + 4;
            while buf.len() < body_start + content_len {
                let m = stream.read(&mut tmp).await.ok()?;
                if m == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..m]);
            }
            let end = (body_start + content_len).min(buf.len());
            return Some(String::from_utf8_lossy(&buf[body_start..end]).into_owned());
        }
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_content_length(headers: &str) -> usize {
    for line in headers.lines() {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            return value.trim().parse::<usize>().unwrap_or(0);
        }
    }
    0
}

fn openai_provider(base_url: &str, models: Vec<ModelSpec>) -> ProviderConfig {
    ProviderConfig {
        protocols: ProviderProtocols::single(ModelProtocol::ChatCompletions),
        base_url: base_url.to_owned(),
        api_key: Some(SecretString::new("sk-test")),
        oauth: None,
        models,
        timeout_secs: 5,
        max_retries: 0,
        max_concurrent_requests: Some(4),
        max_queued_requests: Some(8),
    }
}

fn model_spec(id: &str) -> ModelSpec {
    ModelSpec {
        id: id.to_owned(),
        protocol: ModelProtocol::ChatCompletions,
        display_name: None,
        capabilities: ModelCapabilities::default(),
    }
}

fn make_generate(model_id: &str, expected_revision: u64) -> ModelGenerate {
    ModelGenerate {
        model_id: model_id.to_owned(),
        expected_config_revision: expected_revision,
        system_prompt: None,
        messages: vec![vela_protocol::ConversationMessage::user_text("hi")],
        tools: Vec::new(),
        cache_hints: None,
        allow_hosted_web_search: false,
        visibility: ModelVisibility::InternalSilent,
        options: ModelOptions::default(),
        cancellation: CancellationToken::new(),
    }
}

#[test]
fn model_list_and_routing_disambiguation() -> Result<(), Box<dyn Error>> {
    let mock_a = spawn_mock_openai_server()?;
    let mock_b = spawn_mock_openai_server()?;

    let mut providers = HashMap::new();
    providers.insert(
        "alpha".to_owned(),
        openai_provider(&mock_a.base_url, vec![model_spec("gpt-4o")]),
    );
    providers.insert(
        "beta".to_owned(),
        openai_provider(
            &mock_b.base_url,
            vec![model_spec("gpt-4o"), model_spec("qwen2.5:7b")],
        ),
    );

    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _handle = spawn_model_module(
        &mut runtime,
        ModelModuleConfig::new().with_worker_threads(1),
        ProviderSnapshot {
            web_search: vela_protocol::contracts::config::WebSearchConfig::Hosted,
            revision: 1,
            providers,
        },
    )?;

    let list = bus.send_command_wait(
        Envelope::new(TraceContext::new(), ModelList),
        Duration::from_secs(2),
    )??;
    assert_eq!(list.len(), 3);
    assert_eq!(list[0].provider, "alpha");
    assert_eq!(list[1].provider, "beta");

    let local_reply = bus.send_command_wait(
        Envelope::new(TraceContext::new(), make_generate("qwen2.5:7b", 1)),
        Duration::from_secs(3),
    )??;
    assert_eq!(local_reply.resolved_provider, "beta");
    assert_eq!(local_reply.assistant_message.plain_text(), "ok:qwen2.5:7b");

    let explicit_reply = bus.send_command_wait(
        Envelope::new(TraceContext::new(), make_generate("gpt-4o:alpha", 1)),
        Duration::from_secs(3),
    )??;
    assert_eq!(explicit_reply.resolved_provider, "alpha");
    assert_eq!(explicit_reply.assistant_message.plain_text(), "ok:gpt-4o");

    let ambiguous = bus.send_command_wait(
        Envelope::new(TraceContext::new(), make_generate("gpt-4o", 1)),
        Duration::from_secs(2),
    )?;
    assert!(matches!(
        ambiguous,
        Err(SystemError::ModelProviderError { .. })
    ));

    let sent_alpha = mock_a
        .received_models
        .lock()
        .map_err(|_| "lock poisoned")?
        .clone();
    assert_eq!(sent_alpha, vec!["gpt-4o"]);

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

#[test]
fn capability_pre_validation_rejects_unsupported_requests() -> Result<(), Box<dyn Error>> {
    let mock = spawn_mock_openai_server()?;
    let restricted = ModelSpec {
        id: "restricted-model".to_owned(),
        protocol: ModelProtocol::ChatCompletions,
        display_name: None,
        capabilities: ModelCapabilities {
            tool_calling: false,
            thinking: ThinkingCapability {
                supported: false,
                supported_efforts: Vec::new(),
                default_effort: None,
            },
            ..ModelCapabilities::default()
        },
    };
    let mut providers = HashMap::new();
    providers.insert(
        "openai".to_owned(),
        openai_provider(&mock.base_url, vec![restricted]),
    );

    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _handle = spawn_model_module(
        &mut runtime,
        ModelModuleConfig::new().with_worker_threads(1),
        ProviderSnapshot {
            web_search: vela_protocol::contracts::config::WebSearchConfig::Hosted,
            revision: 1,
            providers,
        },
    )?;

    let mut with_tools = make_generate("restricted-model", 1);
    with_tools.tools.push(ToolSchema {
        name: "files".to_owned(),
        description: "files".to_owned(),
        parameters_schema: JsonSchema::new(serde_json::json!({"type": "object"})),
    });
    let err_tools = bus.send_command_wait(
        Envelope::new(TraceContext::new(), with_tools),
        Duration::from_secs(2),
    )?;
    assert!(matches!(
        err_tools,
        Err(SystemError::ModelProviderError { .. })
    ));

    let mut with_thinking = make_generate("restricted-model", 1);
    with_thinking.options.thinking_effort = Some(ThinkingEffort::High);
    let err_think = bus.send_command_wait(
        Envelope::new(TraceContext::new(), with_thinking),
        Duration::from_secs(2),
    )?;
    assert!(matches!(
        err_think,
        Err(SystemError::ModelProviderError { .. })
    ));

    let hits = mock.received_models.lock().map_err(|_| "lock")?.len();
    assert_eq!(hits, 0);

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

fn spawn_fake_config_module(
    runtime: &mut BusRuntime,
    shared_snap: Arc<Mutex<ProviderSnapshot>>,
    fetch_count: Arc<AtomicUsize>,
) -> Result<(), Box<dyn Error>> {
    let cfg_id = ModuleId::new("fake-config")?;
    runtime.spawn_module(
        ModuleSpec::new(cfg_id.clone(), ShutdownPhase::Passive),
        move |b, mb, table| {
            let op =
                b.register_command::<ConfigGetProviders>(&cfg_id, mb.clone(), DeliveryLane::Normal);
            if let Ok(opcode) = op {
                table.on_command::<ConfigGetProviders>(
                    opcode,
                    move |ctx: &mut vela_bus::ModuleContext<(
                        Arc<Mutex<ProviderSnapshot>>,
                        Arc<AtomicUsize>,
                    )>,
                          _env,
                          reply| {
                        ctx.state.1.fetch_add(1, Ordering::SeqCst);
                        let snap = ctx.state.0.lock().map_or_else(
                            |_| ProviderSnapshot {
                                web_search:
                                    vela_protocol::contracts::config::WebSearchConfig::Hosted,
                                revision: 1,
                                providers: HashMap::new(),
                            },
                            |g| g.clone(),
                        );
                        reply.reply(Ok(snap));
                    },
                );
            }
            (shared_snap, fetch_count)
        },
    )?;
    Ok(())
}

#[test]
fn config_updated_hot_reload_and_stale_revision_reconciliation() -> Result<(), Box<dyn Error>> {
    let mock = spawn_mock_openai_server()?;
    let shared_snap = Arc::new(Mutex::new(ProviderSnapshot {
        web_search: vela_protocol::contracts::config::WebSearchConfig::Hosted,
        revision: 1,
        providers: HashMap::new(),
    }));
    let fetch_count = Arc::new(AtomicUsize::new(0));

    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    spawn_fake_config_module(
        &mut runtime,
        Arc::clone(&shared_snap),
        Arc::clone(&fetch_count),
    )?;

    let model_handle = spawn_model_module(
        &mut runtime,
        ModelModuleConfig::new().with_worker_threads(1),
        ProviderSnapshot {
            web_search: vela_protocol::contracts::config::WebSearchConfig::Hosted,
            revision: 1,
            providers: HashMap::new(),
        },
    )?;

    // 1. Hot reload via ConfigUpdated event.
    {
        let mut guard = shared_snap.lock().map_err(|_| "lock")?;
        guard.revision = 2;
        guard.providers.insert(
            "openai".to_owned(),
            openai_provider(&mock.base_url, vec![model_spec("gpt-4o-mini")]),
        );
    }
    bus.publish_event(&Envelope::new(
        TraceContext::new(),
        ConfigUpdated {
            revision: 2,
            changed_sections: vec![ConfigSection::Providers],
        },
    ));

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while model_handle.metrics().config_revision < 2 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(model_handle.metrics().config_revision, 2);

    let list = bus.send_command_wait(
        Envelope::new(TraceContext::new(), ModelList),
        Duration::from_secs(2),
    )??;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].model_id, "gpt-4o-mini");

    // 2. Missed ConfigUpdated: ModelGenerate carries expected_config_revision = 3.
    {
        let mut guard = shared_snap.lock().map_err(|_| "lock")?;
        guard.revision = 3;
        guard.providers.insert(
            "openai".to_owned(),
            openai_provider(&mock.base_url, vec![model_spec("gpt-4.1")]),
        );
    }
    let reply = bus.send_command_wait(
        Envelope::new(TraceContext::new(), make_generate("gpt-4.1", 3)),
        Duration::from_secs(3),
    )??;
    assert_eq!(reply.assistant_message.plain_text(), "ok:gpt-4.1");
    assert_eq!(model_handle.metrics().config_revision, 3);
    assert!(fetch_count.load(Ordering::SeqCst) >= 2);

    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}
