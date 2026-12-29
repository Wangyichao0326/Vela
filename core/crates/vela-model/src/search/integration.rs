//! Offline Tool -> Model -> scripted Anthropic Messages provider.

use std::collections::HashMap;
use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use vela_bus::{BusHandle, BusRuntime};
use vela_protocol::contracts::config::{
    ModelProtocol, ModelSpec, ProviderConfig, ProviderProtocols, ProviderSnapshot, WebSearchConfig,
};
use vela_protocol::contracts::tool::{ToolExecute, WEB_SEARCH, WebSearchMetadata};
use vela_protocol::{
    CancellationToken, Envelope, ModelCapabilities, ModelErrorCode, SecretString, ToolArguments,
    ToolCall, ToolCallId, ToolFilter, ToolOutcome, TraceContext,
};
use vela_tool::{ToolModuleConfig, spawn_tool_module};

use crate::{ModelModuleConfig, spawn_model_module};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn providers() -> ProviderSnapshot {
    let provider = ProviderConfig {
        protocols: ProviderProtocols::single(ModelProtocol::Messages),
        base_url: "https://api.anthropic.com".into(),
        api_key: Some(SecretString::new("test-key")),
        oauth: None,
        models: vec![ModelSpec {
            id: "research".into(),
            protocol: ModelProtocol::Messages,
            display_name: None,
            capabilities: ModelCapabilities {
                streaming: false,
                hosted_web_search: true,
                ..ModelCapabilities::default()
            },
        }],
        timeout_secs: 3,
        max_retries: 0,
        max_concurrent_requests: Some(1),
        max_queued_requests: Some(1),
    };
    ProviderSnapshot {
        web_search: WebSearchConfig::Tool {
            model: Some("research:cloud".into()),
            timeout_ms: 5_000,
        },
        revision: 1,
        providers: HashMap::from([("cloud".into(), provider)]),
    }
}

fn run_search(responses: Vec<Value>) -> Result<(ToolOutcome, Vec<Value>)> {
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
        for response in responses {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let service = service_fn(|req: Request<Incoming>| async {
                let body = req.into_body().collect().await?.to_bytes();
                let _ = tx.send(body);
                Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from(response.to_string()))))
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(TokioIo::new(stream), service)
                .await;
        }
    });

    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    let _tool = spawn_tool_module(
        &mut runtime,
        ToolModuleConfig::new(std::env::temp_dir()),
        vec![],
    )?;
    let _model = spawn_model_module(&mut runtime, config, providers())?;
    let call = ToolExecute {
        expected_extension: None,
        tool_call: ToolCall {
            id: ToolCallId::new("search-test")?,
            name: WEB_SEARCH.into(),
            arguments: ToolArguments::Valid(json!({"query":"Rust"})),
        },
        tool_allowlist: ToolFilter::All,
        timeout_override_ms: None,
        caller_model_id: None,
        cancellation: CancellationToken::new(),
    };
    let reply = bus.send_command_wait(
        Envelope::new(TraceContext::new(), call),
        Duration::from_secs(6),
    )??;
    runtime.shutdown_graceful(Duration::from_secs(1), Duration::from_secs(1));
    let requests = rx
        .try_iter()
        .map(|body| serde_json::from_slice(&body))
        .collect::<serde_json::Result<_>>()?;
    Ok((reply.outcome, requests))
}

fn paused(id: &str) -> Value {
    json!({
        "content":[
            {"type":"server_tool_use","name":"web_search","id":id,"input":{"query":"Rust"}},
            {"type":"web_search_tool_result","tool_use_id":id,"content":[
                {"type":"web_search_result","url":"https://example.org/a","encrypted_content":"opaque"}
            ]}
        ],
        "stop_reason":"pause_turn",
        "usage":{"input_tokens":10,"output_tokens":3}
    })
}

fn cited_turn(reason: &str) -> Value {
    json!({
        "content":[{"type":"text","text":"Found it","citations":[
            {"type":"web_search_result_location","title":"Rust","url":"https://example.org/a","encrypted_index":"index"}
        ]}],
        "stop_reason":reason,
        "usage":{"input_tokens":21,"output_tokens":7}
    })
}

#[test]
fn search_replays_native_blocks_and_accumulates_usage() -> Result {
    let first = paused("s1");
    let (outcome, requests) = run_search(vec![first.clone(), cited_turn("end_turn")])?;
    assert_eq!(requests.len(), 2, "{outcome:?}");
    for request in &requests {
        assert_eq!(request["model"], "research");
        assert_eq!(
            request["tools"],
            json!([{"type":"web_search_20250305","name":"web_search"}])
        );
    }
    assert_eq!(requests[0]["messages"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        requests[1]["messages"],
        json!([
            requests[0]["messages"][0],
            {"role":"assistant", "content":first["content"]}
        ])
    );
    let ToolOutcome::Success {
        content,
        metadata: Some(metadata),
        ..
    } = outcome
    else {
        return Err(format!("unexpected outcome: {outcome:?}").into());
    };
    let meta: WebSearchMetadata = serde_json::from_value(metadata)?;
    assert_eq!(meta.model, "research:cloud");
    assert_eq!(meta.usage.input_tokens, 31);
    assert_eq!(meta.usage.output_tokens, 10);
    assert!(!meta.truncated);
    assert_eq!(meta.sources.len(), 1);
    assert_eq!(meta.sources[0].url, "https://example.org/a");
    assert!(content.contains("Found it"));
    assert!(content.contains(&meta.sources[0].url));
    Ok(())
}

#[test]
fn max_tokens_returns_only_citations_even_after_completed_search() -> Result {
    let (outcome, _) = run_search(vec![paused("s1"), cited_turn("max_tokens")])?;
    let ToolOutcome::Success {
        content,
        metadata: Some(metadata),
        ..
    } = outcome
    else {
        return Err(format!("unexpected outcome: {outcome:?}").into());
    };
    let meta: WebSearchMetadata = serde_json::from_value(metadata)?;
    assert!(meta.truncated);
    assert_eq!(meta.usage.output_tokens, 10);
    assert!(content.contains("https://example.org/a"));
    assert!(!content.contains("Found it"));

    let mut no_citations = cited_turn("max_tokens");
    no_citations["content"][0]["citations"] = json!([]);
    let (outcome, _) = run_search(vec![paused("s1"), no_citations])?;
    assert!(matches!(
        outcome,
        ToolOutcome::Error {
            code: ModelErrorCode::ToolExecFailed,
            ..
        }
    ));
    Ok(())
}

#[test]
fn repeated_pauses_stop_after_three_generations() -> Result {
    let (outcome, requests) =
        run_search(vec![paused("s1"), paused("s2"), paused("s3"), paused("s4")])?;
    assert_eq!(requests.len(), 3, "{outcome:?}");
    assert!(
        matches!(&outcome, ToolOutcome::Error {
        code: ModelErrorCode::ToolExecFailed, message, retryable: false, ..
    } if message.contains("continuation limit")),
        "{outcome:?}"
    );
    Ok(())
}
