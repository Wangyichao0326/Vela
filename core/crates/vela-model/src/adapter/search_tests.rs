//! Native hosted-search fixtures exercise the same decode and replay paths as HTTP attempts.

use serde_json::{Value, json};
use vela_protocol::contracts::config::{ModelProtocol, ProtocolDialect};
use vela_protocol::contracts::model::{ModelGenerate, ModelGenerateReply};
use vela_protocol::{
    CancellationToken, ConversationMessage, FinishReason, JsonSchema, ModelCapabilities,
    ModelOptions, ModelVisibility, ToolSchema, WebSearchAction, WebSearchStatus,
};

use super::accumulator::CollectSink;
use super::{
    AdapterRequestContext, AnthropicAdapter, GeminiAdapter, ParsedStreamChunk, ProviderAdapter,
    StreamAccumulator, StreamDecodeState, adapter_for_request,
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const CLAUDE: &str = "https://api.anthropic.com/v1/messages";
const GOOGLE: &str = "https://generativelanguage.googleapis.com/v1beta/models";

fn request() -> ModelGenerate {
    ModelGenerate {
        model_id: "future".into(),
        expected_config_revision: 1,
        system_prompt: Some("Be accurate".into()),
        messages: vec![ConversationMessage::user_text("question")],
        tools: vec![ToolSchema {
            name: "local".into(),
            description: "local tool".into(),
            parameters_schema: JsonSchema::new(json!({"type": "object"})),
        }],
        cache_hints: None,
        allow_hosted_web_search: true,
        visibility: ModelVisibility::UserFacing,
        options: ModelOptions::default(),
        cancellation: CancellationToken::new(),
    }
}

fn encode(protocol: ModelProtocol, url: &str, enabled: bool, req: &ModelGenerate) -> Result<Value> {
    let ctx = AdapterRequestContext {
        provider_name: "work",
        wire_model_id: "future",
        base_url: url,
        api_key: None,
        capabilities: &ModelCapabilities {
            hosted_web_search: enabled,
            ..ModelCapabilities::default()
        },
    };
    let adapter = adapter_for_request(ProtocolDialect::Standard, protocol, &ctx, req);
    Ok(adapter.encode_request(&ctx, req)?.body)
}

#[test]
fn hosted_search_requires_an_official_route_capability_and_visible_request() -> Result {
    for (protocol, url, tool) in [
        (
            ModelProtocol::Messages,
            CLAUDE,
            json!({"type":"web_search_20250305","name":"web_search"}),
        ),
        (
            ModelProtocol::GenerateContent,
            GOOGLE,
            json!({"googleSearch":{}}),
        ),
    ] {
        let mut req = request();
        let body = encode(protocol, url, true, &req)?;
        assert_eq!(body["tools"][1], tool);
        assert!(body["tools"][0].to_string().contains("local"));
        assert!(body.to_string().contains("Be accurate"));
        assert!(!body.to_string().contains("thinking"));
        if protocol == ModelProtocol::GenerateContent {
            assert_eq!(body["toolConfig"]["includeServerSideToolInvocations"], true);
        }
        for base in [
            "https://proxy.test",
            &url.replace("https:", "http:"),
            &format!("{url}?q=1"),
            &format!("{url}/responses"),
        ] {
            let body = encode(protocol, base, true, &req)?;
            assert_eq!(body["tools"].as_array().map(Vec::len), Some(1));
            assert!(body.get("toolConfig").is_none());
        }
        req.tools.clear();
        assert_eq!(encode(protocol, url, true, &req)?["tools"], json!([tool]));
        assert!(encode(protocol, url, false, &req)?.get("tools").is_none());
        req.allow_hosted_web_search = false;
        assert!(encode(protocol, url, true, &req)?.get("tools").is_none());
        req.allow_hosted_web_search = true;
        req.visibility = ModelVisibility::InternalSilent;
        assert!(encode(protocol, url, true, &req)?.get("tools").is_none());
    }
    Ok(())
}

fn decode(
    adapter: &dyn ProviderAdapter,
    chunks: Vec<ParsedStreamChunk>,
) -> Result<ModelGenerateReply> {
    let mut acc = StreamAccumulator::new(1);
    let mut sink = CollectSink::default();
    for chunk in chunks {
        acc.apply_chunk(chunk, 2, &mut sink);
    }
    let reply = acc.finalize("work".into(), "future", adapter.protocol())?;
    let msg = &reply.assistant_message;
    assert_eq!(sink.texts.concat(), msg.plain_text());
    assert!(sink.searches.iter().all(|e| e.attempt == 2));
    assert!(
        sink.tools
            .iter()
            .all(|(_, name, _)| name.as_deref().is_none_or(|n| n == "local"))
    );
    assert_eq!(
        serde_json::from_value::<ConversationMessage>(serde_json::to_value(msg)?)?,
        *msg
    );
    Ok(reply)
}

fn stream(adapter: &dyn ProviderAdapter, frames: &[Value]) -> Result<ModelGenerateReply> {
    let mut state = StreamDecodeState::default();
    let mut chunks = Vec::new();
    for frame in frames {
        chunks.extend(adapter.decode_sse_frame(None, &frame.to_string(), &mut state)?);
    }
    decode(adapter, chunks)
}

#[test]
fn anthropic_separates_server_fragments_from_local_tools_and_replays_citations() -> Result {
    let adapter = AnthropicAdapter {
        hosted_search: true,
    };
    let search =
        json!({"type":"server_tool_use","name":"web_search","id":"s","input":{"query":"rust"}});
    let result = json!({"type":"web_search_tool_result","tool_use_id":"s",
        "content":[{"type":"web_search_result","encrypted_content":"opaque","url":"https://example.org/a"}]});
    let citation = json!({"type":"web_search_result_location","title":"Rust","url":"https://example.org/a","encrypted_index":"index"});
    let local = json!({"type":"tool_use","name":"local","id":"l","input":{"x":1}});
    let body = json!({"content":[search,result,{"type":"text","text":"中文","citations":[citation]},local],"stop_reason":"tool_use"});
    let start = |i: usize, block: &Value| json!({"type":"content_block_start","index":i,"content_block":block});
    let stop = |i: usize| json!({"type":"content_block_stop","index":i});
    let delta =
        |i: usize, value: Value| json!({"type":"content_block_delta","index":i,"delta":value});
    let mut initial = search.clone();
    initial["input"] = json!({});
    let frames = [
        start(0, &initial),
        delta(
            0,
            json!({"type":"input_json_delta","partial_json":"{\"query\":"}),
        ),
        delta(
            0,
            json!({"type":"input_json_delta","partial_json":"\"rust\"}"}),
        ),
        stop(0),
        start(1, &result),
        stop(1),
        start(2, &json!({"type":"text","text":""})),
        delta(2, json!({"type":"citations_delta","citation":citation})),
        delta(2, json!({"type":"text_delta","text":"中文"})),
        stop(2),
        start(3, &local),
        stop(3),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
        json!({"type":"message_stop"}),
    ];
    let reply = stream(&adapter, &frames)?;
    let msg = reply.assistant_message;
    assert_eq!(
        msg,
        decode(&adapter, adapter.decode_non_streaming(&body, 1)?.chunks)?.assistant_message
    );
    assert_eq!(msg.web_searches.len(), 1);
    assert_eq!(
        msg.web_searches[0].action,
        WebSearchAction::Search(vec!["rust".into()])
    );
    assert_eq!(msg.web_searches[0].status, WebSearchStatus::Completed);
    assert_eq!(msg.tool_calls.len(), 1);
    assert_eq!(msg.citations[0].spans.first(), Some(&(0..6)));
    let mut req = request();
    req.messages.push(msg);
    let proxy = encode(ModelProtocol::Messages, "https://proxy.test", true, &req)?.to_string();
    assert!(!proxy.contains("encrypted_"));
    assert!(!proxy.contains("server_tool_use"));
    assert_eq!(
        encode(ModelProtocol::Messages, CLAUDE, true, &req)?["messages"][1]["content"],
        body["content"]
    );
    let disabled = stream(
        &AnthropicAdapter {
            hosted_search: false,
        },
        &frames,
    )?
    .assistant_message;
    assert_eq!(disabled.tool_calls.len(), 1);
    assert!(disabled.web_searches.is_empty() && disabled.citations.is_empty());
    Ok(())
}

#[test]
fn anthropic_search_error_is_an_action_failure_and_pause_is_resumable() -> Result {
    let adapter = AnthropicAdapter {
        hosted_search: true,
    };
    let body = json!({"content":[
        {"type":"server_tool_use","name":"web_search","id":"s","input":{"query":"rust"}},
        {"type":"web_search_tool_result","tool_use_id":"s","content":{"type":"web_search_tool_result_error","error_code":"unavailable"}}
    ],"stop_reason":"pause_turn"});
    let reply = decode(&adapter, adapter.decode_non_streaming(&body, 1)?.chunks)?;
    assert_eq!(reply.finish_reason, FinishReason::PauseTurn);
    assert_eq!(reply.assistant_message.tool_calls, []);
    assert_eq!(
        reply.assistant_message.web_searches[0].status,
        WebSearchStatus::Failed
    );
    assert!(reply.assistant_message.provider_replay.is_some());
    Ok(())
}

#[test]
fn gemini_merges_grounding_with_native_calls_and_preserves_signed_parts() -> Result {
    let adapter = GeminiAdapter {
        hosted_search: true,
    };
    let parts = json!([
        {"toolCall":{"id":"g","toolType":"GOOGLE_SEARCH_WEB","args":{"query":"rust"}},"thoughtSignature":"opaque"},
        {"toolResponse":{"id":"g","toolType":"GOOGLE_SEARCH_WEB","response":{}}},
        {"text":"前言"},{"text":"中文"},
        {"functionCall":{"id":"f","name":"local","args":{}}}
    ]);
    let metadata = json!({"webSearchQueries":["rust","docs"],"groundingChunks":[
        {"web":{"uri":"javascript:alert(1)"}},
        {"web":{"uri":"https://example.org","title":"Rust"}},
        {"web":{"uri":"https://uncited.example.org"}}
    ],"groundingSupports":[
        {"segment":{"partIndex":3,"endIndex":6},"groundingChunkIndices":[0,1,1,99]},
        {"segment":{"partIndex":2,"endIndex":3},"groundingChunkIndices":[1]},
        {"segment":{"partIndex":3,"endIndex":1},"groundingChunkIndices":[1]}
    ]});
    let body = json!({"candidates":[{"content":{"parts":parts},"groundingMetadata":metadata,"finishReason":"STOP"}]});
    let mut frames: Vec<_> = parts
        .as_array()
        .ok_or("parts")?
        .iter()
        .map(|part| json!({"candidates":[{"content":{"parts":[part]}}]}))
        .collect();
    frames.push(json!({"candidates":[{"groundingMetadata":metadata,"finishReason":"STOP"}]}));
    let reply = stream(&adapter, &frames)?;
    assert_eq!(reply.finish_reason, FinishReason::ToolCalls);
    let msg = reply.assistant_message;
    assert_eq!(
        msg,
        decode(&adapter, adapter.decode_non_streaming(&body, 1)?.chunks)?.assistant_message
    );
    assert_eq!(msg.plain_text(), "前言中文");
    assert_eq!(msg.tool_calls.len(), 1);
    assert_eq!(msg.web_searches.len(), 1);
    assert_eq!(
        msg.web_searches[0].action,
        WebSearchAction::Search(vec!["rust".into(), "docs".into()])
    );
    assert_eq!(msg.web_searches[0].status, WebSearchStatus::Completed);
    assert_eq!(msg.citations.len(), 1);
    assert_eq!(msg.citations[0].url, "https://example.org/");
    assert_eq!(msg.citations[0].spans, [0..3, 6..12]);
    let mut req = request();
    req.messages.push(msg);
    let proxy = encode(
        ModelProtocol::GenerateContent,
        "https://proxy.test",
        true,
        &req,
    )?
    .to_string();
    assert!(!proxy.contains("GOOGLE_SEARCH_WEB"));
    let encoded = encode(ModelProtocol::GenerateContent, GOOGLE, true, &req)?;
    assert_eq!(encoded["contents"][1]["parts"][0], parts[0]);
    assert_eq!(encoded["contents"][1]["parts"][1], parts[1]);
    let disabled = stream(
        &GeminiAdapter {
            hosted_search: false,
        },
        &frames,
    )?
    .assistant_message;
    assert!(disabled.web_searches.is_empty() && disabled.citations.is_empty());
    Ok(())
}

#[test]
fn gemini_grounding_only_resolves_across_frames() -> Result {
    let adapter = GeminiAdapter {
        hosted_search: true,
    };
    let reply = stream(
        &adapter,
        &[
            json!({"candidates":[{"content":{"parts":[{"text":"中文"}]}}]}),
            json!({"candidates":[{"groundingMetadata":{"webSearchQueries":["one"],"groundingChunks":[{"web":{"uri":"https://example.org"}},{"web":{"uri":"https://unused.test"}}]}}]}),
            json!({"candidates":[{"groundingMetadata":{"groundingSupports":[{"segment":{"endIndex":6},"groundingChunkIndices":[0]}]},"finishReason":"STOP"}]}),
        ],
    )?;
    assert_eq!(reply.assistant_message.citations.len(), 1);
    assert_eq!(
        reply.assistant_message.citations[0].spans.first(),
        Some(&(0..6))
    );
    assert_eq!(reply.assistant_message.web_searches.len(), 1);
    assert_eq!(
        reply.assistant_message.web_searches[0].action,
        WebSearchAction::Search(vec!["one".into()])
    );
    Ok(())
}

#[test]
fn responses_annotations_can_precede_text_and_use_part_relative_character_offsets() -> Result {
    let adapter = super::ResponsesAdapter {
        dialect: ProtocolDialect::Standard,
        hosted_search: true,
    };
    let annotation =
        json!({"type":"url_citation","url":"https://example.com","start_index":0,"end_index":2});
    let reply = stream(
        &adapter,
        &[
            json!({"type":"response.output_text.delta","delta":"🦀"}),
            json!({"type":"response.output_text.annotation.added","content_index":1,"annotation":annotation}),
            json!({"type":"response.output_text.delta","content_index":1,"delta":"中文"}),
            json!({"type":"response.output_text.annotation.added","content_index":1,"annotation":annotation}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ],
    )?;
    assert_eq!(reply.assistant_message.plain_text(), "🦀中文");
    assert_eq!(reply.assistant_message.citations.len(), 1);
    assert_eq!(
        reply.assistant_message.citations[0].spans.first(),
        Some(&(4..10))
    );
    Ok(())
}
