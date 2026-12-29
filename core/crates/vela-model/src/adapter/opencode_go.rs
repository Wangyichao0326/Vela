//! `OpenCode` Go routing and client identification headers.

const OPENCODE_HOST: &str = "opencode.ai";
const GO_PREFIX: &str = "/inference/go";
const SESSION_HEADER: &str = "x-opencode-session";
const USER_AGENT_HEADER: &str = "User-Agent";
const USER_AGENT_VALUE: &str = concat!("Vela/", env!("CARGO_PKG_VERSION"));

/// Returns whether `base_url` targets `OpenCode` Go's inference gateway.
pub(super) fn is_endpoint(base_url: &str) -> bool {
    let trimmed = base_url.trim().trim_end_matches('/');
    reqwest::Url::parse(trimmed).is_ok_and(|url| {
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.host_str() == Some(OPENCODE_HOST)
            && (url.path() == GO_PREFIX || url.path().starts_with("/inference/go/"))
    })
}

/// Attaches `OpenCode` Go's required `User-Agent` and `x-opencode-session` headers.
pub(super) fn apply_headers(
    base_url: &str,
    session_id: Option<&str>,
    headers: &mut Vec<(String, String)>,
) {
    if !is_endpoint(base_url) {
        return;
    }
    upsert_header(headers, USER_AGENT_HEADER, USER_AGENT_VALUE);
    if let Some(session_id) = session_id.map(str::trim).filter(|id| !id.is_empty()) {
        upsert_header(headers, SESSION_HEADER, session_id);
    }
}

fn upsert_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name)) {
        headers.push((name.to_owned(), value.to_owned()));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use http_body_util::{BodyExt, Full};
    use hyper::body::{Bytes, Incoming};
    use hyper::service::service_fn;
    use hyper::{Request, Response};
    use hyper_util::rt::TokioIo;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;
    use vela_bus::{BusHandle, BusRuntime};
    use vela_protocol::contracts::config::{
        ModelProtocol, ModelSpec, ProtocolDialect, ProviderConfig, ProviderProtocols,
        ProviderSnapshot, WebSearchConfig,
    };
    use vela_protocol::contracts::model::ModelGenerate;
    use vela_protocol::{
        ConversationMessage, Envelope, ModelCapabilities, ModelOptions, ModelVisibility,
        SecretString, SessionId, TraceContext,
    };

    use super::*;
    use crate::adapter::{AdapterRequestContext, ProviderAdapter, adapter_for_request};
    use crate::{ModelModuleConfig, spawn_model_module};

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn matches_only_official_opencode_go_endpoints() {
        assert!(is_endpoint("https://opencode.ai/inference/go/openai/v1"));
        assert!(is_endpoint("https://opencode.ai/inference/go/openai/v1/"));
        assert!(is_endpoint("https://opencode.ai/inference/go"));

        assert!(!is_endpoint("https://opencode.ai/zen/v1"));
        assert!(!is_endpoint("http://opencode.ai/inference/go/openai/v1"));
        assert!(!is_endpoint(
            "https://opencode.ai:8443/inference/go/openai/v1"
        ));
        assert!(!is_endpoint(
            "https://evil-opencode.ai/inference/go/openai/v1"
        ));
        assert!(!is_endpoint(
            "https://user:pass@opencode.ai/inference/go/openai/v1"
        ));
        assert!(!is_endpoint(
            "https://opencode.ai/inference/go/openai/v1?x=1"
        ));
        assert!(!is_endpoint("https://api.openai.com/v1"));
    }

    #[test]
    fn request_adapter_adds_opencode_go_headers_only_for_go_endpoint() -> TestResult {
        let caps = ModelCapabilities::default();
        let req = ModelGenerate {
            model_id: "deepseek-v4.1-flash".into(),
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

        let go_ctx = AdapterRequestContext {
            provider_name: "opencode-go",
            wire_model_id: "deepseek-v4.1-flash",
            base_url: "https://opencode.ai/inference/go/openai/v1",
            api_key: Some(&SecretString::new("sk-go")),
            capabilities: &caps,
        };
        let encoded = adapter_for_request(
            ProtocolDialect::Standard,
            ModelProtocol::ChatCompletions,
            &go_ctx,
            &req,
        )
        .with_session_id(Some("sess-abc".into()))
        .encode_request(&go_ctx, &req)?;

        assert!(
            encoded
                .headers
                .iter()
                .any(|(k, v)| k == SESSION_HEADER && v == "sess-abc")
        );
        assert!(
            encoded
                .headers
                .iter()
                .any(|(k, v)| k == USER_AGENT_HEADER && v == USER_AGENT_VALUE)
        );

        let other_ctx = AdapterRequestContext {
            base_url: "https://api.openai.com/v1",
            ..go_ctx
        };
        let other = adapter_for_request(
            ProtocolDialect::Standard,
            ModelProtocol::ChatCompletions,
            &other_ctx,
            &req,
        )
        .with_session_id(Some("sess-abc".into()))
        .encode_request(&other_ctx, &req)?;
        assert!(
            !other
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case(SESSION_HEADER))
        );
        Ok(())
    }

    struct CaptureServer {
        _rt: tokio::runtime::Runtime,
        config: ModelModuleConfig,
        rx: std::sync::mpsc::Receiver<Vec<(String, String)>>,
    }

    fn spawn_header_capture_server() -> TestResult<CaptureServer> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let config = ModelModuleConfig {
            mock_provider: Some(listener.local_addr()?),
            ..ModelModuleConfig::default()
        };
        let (tx, rx) = std::sync::mpsc::channel();
        rt.spawn(async move {
            for _ in 0..2 {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let tx = tx.clone();
                let service = service_fn(move |req: Request<Incoming>| {
                    let tx = tx.clone();
                    async move {
                        let headers: Vec<(String, String)> = req
                            .headers()
                            .iter()
                            .map(|(k, v)| {
                                (
                                    k.as_str().to_ascii_lowercase(),
                                    v.to_str().unwrap_or_default().to_owned(),
                                )
                            })
                            .collect();
                        let _ = req.into_body().collect().await?;
                        let _ = tx.send(headers);
                        let body = json!({
                            "id": "chatcmpl-1",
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
        Ok(CaptureServer {
            _rt: rt,
            config,
            rx,
        })
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn transport_sends_session_and_probe_headers_to_opencode_go() -> TestResult {
        let server = spawn_header_capture_server()?;
        let config = server.config;
        let rx = server.rx;

        let provider = ProviderConfig {
            protocols: ProviderProtocols::single(ModelProtocol::ChatCompletions),
            base_url: "https://opencode.ai/inference/go/openai/v1".into(),
            api_key: Some(SecretString::new("sk-go")),
            oauth: None,
            models: vec![ModelSpec {
                id: "deepseek-v4.1-flash".into(),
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
        let bus = BusHandle::new();
        let mut runtime = BusRuntime::new(bus.clone());
        let _handle = spawn_model_module(
            &mut runtime,
            config,
            ProviderSnapshot {
                web_search: WebSearchConfig::Hosted,
                revision: 1,
                providers: HashMap::from([("opencode-go".into(), provider)]),
            },
        )?;

        let make_req = |visibility| ModelGenerate {
            model_id: "deepseek-v4.1-flash:opencode-go".into(),
            expected_config_revision: 1,
            system_prompt: None,
            messages: vec![ConversationMessage::user_text("hi")],
            tools: Vec::new(),
            allow_hosted_web_search: false,
            cache_hints: None,
            visibility,
            options: ModelOptions::default(),
            cancellation: CancellationToken::new(),
        };

        let trace = TraceContext::new().with_session_id(SessionId::new("sess-opencode-42")?);
        let _ = bus.send_command_wait(
            Envelope::new(trace, make_req(ModelVisibility::UserFacing)),
            Duration::from_secs(3),
        )??;
        let _ = bus.send_command_wait(
            Envelope::new(
                TraceContext::new(),
                make_req(ModelVisibility::ConnectivityProbe),
            ),
            Duration::from_secs(3),
        )??;

        let first = rx.recv_timeout(Duration::from_secs(2))?;
        assert!(
            first
                .iter()
                .any(|(k, v)| k == SESSION_HEADER && v == "sess-opencode-42")
        );
        assert!(
            first
                .iter()
                .any(|(k, v)| k == "user-agent" && v == USER_AGENT_VALUE)
        );

        let second = rx.recv_timeout(Duration::from_secs(2))?;
        assert!(
            second
                .iter()
                .any(|(k, v)| k == SESSION_HEADER && v.starts_with("vela-probe-"))
        );
        assert!(
            second
                .iter()
                .any(|(k, v)| k == "user-agent" && v == USER_AGENT_VALUE)
        );

        let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
        Ok(())
    }
}
