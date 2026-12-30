use serde_json::{Value, json};
use vela_protocol::{
    CacheHints, JsonSchema, ThinkingCapability, ThinkingEffort, ToolResult, ToolSchema,
};

use super::*;

fn native_runtime(
    server: &ScriptedServer,
    protocol: ModelProtocol,
    model: &str,
    streaming: bool,
    max_retries: u32,
) -> Result<(BusHandle, BusRuntime), Box<dyn Error>> {
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    spawn_model_module(
        &mut runtime,
        ModelModuleConfig::new().with_worker_threads(1),
        ProviderSnapshot {
            web_search: vela_protocol::contracts::config::WebSearchConfig::Hosted,
            revision: 1,
            providers: HashMap::from([(
                "native".to_owned(),
                ProviderConfig {
                    protocols: ProviderProtocols::single(protocol),
                    base_url: server.base_url.trim_end_matches("/v1").to_owned(),
                    api_key: Some(SecretString::new("test-native-key")),
                    oauth: None,
                    models: vec![ModelSpec {
                        id: model.to_owned(),
                        protocol,
                        display_name: None,
                        capabilities: ModelCapabilities {
                            streaming,
                            thinking: ThinkingCapability {
                                supported: true,
                                supported_efforts: vec![ThinkingEffort::Low],
                                default_effort: None,
                            },
                            ..ModelCapabilities::default()
                        },
                    }],
                    timeout_secs: 5,
                    max_retries,
                    max_concurrent_requests: Some(1),
                    max_queued_requests: Some(2),
                },
            )]),
        },
    )?;
    Ok((bus, runtime))
}

fn native_request(model: &str) -> ModelGenerate {
    let mut req = make_generate(model, ModelVisibility::UserFacing, CancellationToken::new());
    req.tools.push(ToolSchema {
        name: "lookup".to_owned(),
        description: "Look up an item".to_owned(),
        parameters_schema: JsonSchema::new(json!({
            "type": "object", "properties": {"item": {"type": "string"}}, "additionalProperties": false
        })),
    });
    req.options.thinking_effort = Some(ThinkingEffort::Low);
    req
}

fn sse(frames: &[Value]) -> ScriptedResponse {
    ScriptedResponse::SseChunks {
        chunks: frames
            .iter()
            .map(|frame| format!("data: {frame}\n\n"))
            .collect(),
        drop_mid_stream: false,
    }
}

fn generate(bus: &BusHandle, req: ModelGenerate) -> Result<ModelGenerateReply, Box<dyn Error>> {
    Ok(bus.send_command_wait(Envelope::new(user_trace()?, req), Duration::from_secs(4))??)
}

fn append_tool_results(
    req: &mut ModelGenerate,
    reply: ModelGenerateReply,
) -> Result<(), Box<dyn Error>> {
    let assistant = reply.assistant_message;
    let results = assistant
        .tool_calls
        .iter()
        .map(|call| ToolResult::success(call.id.clone(), &call.name, "found", None))
        .collect();
    let stored = serde_json::to_string(&assistant)?;
    req.messages.push(serde_json::from_str(&stored)?);
    req.messages
        .push(ConversationMessage::tool_results(results));
    Ok(())
}

fn anthropic_response(attempt: usize) -> ScriptedResponse {
    match attempt {
        1 => sse(&[
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"discard"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
        ]),
        2 => sse(&[
            json!({"type":"message_start","message":{"id":"msg_native","content":[],"usage":{
                "input_tokens":10,"cache_creation_input_tokens":5,"cache_read_input_tokens":20,"output_tokens":1
            }}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"signed"}}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"opaque"}}),
            json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_a","name":"lookup","input":{}}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"item\":"}}),
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"a\"}"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}}),
            json!({"type":"message_stop"}),
        ]),
        _ => sse(&[
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"done"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
            json!({"type":"message_stop"}),
        ]),
    }
}

#[test]
fn anthropic_stream_retries_without_message_stop_and_replays_signed_blocks()
-> Result<(), Box<dyn Error>> {
    let server = spawn_scripted_server(anthropic_response)?;
    let model = "claude-sonnet-4-6";
    let (bus, mut runtime) = native_runtime(&server, ModelProtocol::Messages, model, true, 1)?;
    let mut req = native_request(model);
    req.cache_hints = Some(CacheHints {
        cache_static_prefix: true,
        history_anchor_msg_index: Some(0),
    });
    let reply = generate(&bus, req.clone())?;
    assert_eq!(reply.response_id.as_deref(), Some("msg_native"));
    assert_eq!(reply.finish_reason, FinishReason::ToolCalls);
    assert_eq!(
        (reply.usage.input_tokens, reply.usage.output_tokens),
        (35, 9)
    );
    assert_eq!(reply.usage.cached_tokens, Some(20));
    assert_eq!(reply.usage.cache_write_tokens, Some(5));
    assert_eq!(
        reply.assistant_message.tool_calls[0].arguments,
        ToolArguments::Valid(json!({"item":"a"}))
    );
    assert_eq!(server.attempts.load(Ordering::SeqCst), 2);
    append_tool_results(&mut req, reply)?;
    assert_eq!(generate(&bus, req)?.assistant_message.plain_text(), "done");

    let requests = server
        .requests
        .lock()
        .map_err(|_| "request lock poisoned")?;
    assert_anthropic_follow_up(&requests[2])?;
    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

fn assert_anthropic_follow_up(request: &HttpRequest) -> Result<(), Box<dyn Error>> {
    assert!(request.headers.starts_with("POST /v1/messages HTTP/1.1"));
    let headers = request.headers.to_ascii_lowercase();
    assert!(headers.contains("x-api-key: test-native-key"));
    assert!(headers.contains("anthropic-version: 2023-06-01"));
    let body: Value = serde_json::from_slice(&request.body)?;
    assert_eq!(body["thinking"]["type"], "adaptive");
    assert_eq!(body["output_config"]["effort"], "low");
    assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(
        body["messages"][0]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );
    assert_eq!(
        body["messages"][1]["content"],
        json!([
            {"type":"thinking","thinking":"plan","signature":"signed"},
            {"type":"redacted_thinking","data":"opaque"},
            {"type":"tool_use","id":"toolu_a","name":"lookup","input":{"item":"a"}}
        ])
    );
    assert_eq!(body["messages"][2]["content"][0]["tool_use_id"], "toolu_a");
    assert_eq!(
        body["messages"][2]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );
    Ok(())
}

fn gemini_response(attempt: usize) -> ScriptedResponse {
    if attempt == 1 {
        sse(&[
            json!({"responseId":"response-a","candidates":[{"content":{"parts":[{"text":"plan","thought":true}]}}],
                "usageMetadata":{"promptTokenCount":12,"cachedContentTokenCount":8}}),
            json!({"candidates":[{"content":{"parts":[
                {"functionCall":{"name":"lookup","args":{"item":"a"}},"thoughtSignature":"signed-call"}
            ]}}]}),
            json!({"candidates":[{"content":{"parts":[
                {"functionCall":{"name":"lookup","args":{"item":"b"},"id":"wire-b"}}
            ]},"finishReason":"STOP"}]}),
            json!({"usageMetadata":{"candidatesTokenCount":5,"thoughtsTokenCount":3}}),
        ])
    } else {
        sse(&[
            json!({"candidates":[{"content":{"parts":[{"text":"done"}]}}]}),
            json!({"candidates":[{"content":{"parts":[{"text":"","thoughtSignature":"signed-text"}]},
                "finishReason":"STOP"}]}),
        ])
    }
}

#[test]
fn gemini_stream_preserves_parallel_calls_and_attaches_signatures_to_original_parts()
-> Result<(), Box<dyn Error>> {
    let server = spawn_scripted_server(gemini_response)?;
    let model = "gemini-3.5-flash-lite";
    let (bus, mut runtime) =
        native_runtime(&server, ModelProtocol::GenerateContent, model, true, 0)?;
    let mut req = native_request(model);
    let reply = generate(&bus, req.clone())?;
    assert_eq!(reply.response_id.as_deref(), Some("response-a"));
    assert_eq!(reply.finish_reason, FinishReason::ToolCalls);
    assert_eq!(
        (reply.usage.input_tokens, reply.usage.output_tokens),
        (12, 8)
    );
    assert_eq!(reply.usage.cached_tokens, Some(8));
    let calls = &reply.assistant_message.tool_calls;
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].id.as_str(), "gemini_call_1_0");
    assert_eq!(calls[1].id.as_str(), "wire-b");
    append_tool_results(&mut req, reply)?;
    let reply = generate(&bus, req)?;
    assert_eq!(reply.assistant_message.plain_text(), "done");
    let signed_content = reply
        .assistant_message
        .provider_replay
        .ok_or("missing signed text")?;
    assert_eq!(
        signed_content.parts[1],
        json!({"text":"","thoughtSignature":"signed-text"})
    );

    let requests = server
        .requests
        .lock()
        .map_err(|_| "request lock poisoned")?;
    assert_gemini_follow_up(&requests[1])?;
    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}

fn assert_gemini_follow_up(request: &HttpRequest) -> Result<(), Box<dyn Error>> {
    assert!(request.headers.starts_with(
        "POST /v1beta/models/gemini-3.5-flash-lite:streamGenerateContent?alt=sse HTTP/1.1"
    ));
    assert!(
        request
            .headers
            .to_ascii_lowercase()
            .contains("x-goog-api-key: test-native-key")
    );
    let body: Value = serde_json::from_slice(&request.body)?;
    assert_eq!(body["systemInstruction"]["parts"][0]["text"], "sys");
    assert_eq!(
        body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "LOW"
    );
    assert_eq!(
        body["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"]["additionalProperties"],
        false
    );
    assert_eq!(
        body["contents"][1]["parts"],
        json!([
            {"text":"plan","thought":true},
            {"functionCall":{"name":"lookup","args":{"item":"a"}},"thoughtSignature":"signed-call"},
            {"functionCall":{"name":"lookup","args":{"item":"b"},"id":"wire-b"}}
        ])
    );
    assert_eq!(
        body["contents"][2]["parts"],
        json!([
            {"functionResponse":{"name":"lookup","response":{"output":"found"}}},
            {"functionResponse":{"id":"wire-b","name":"lookup","response":{"output":"found"}}}
        ])
    );
    Ok(())
}

#[test]
fn native_protocols_accept_non_streaming_responses() -> Result<(), Box<dyn Error>> {
    for (protocol, path, body) in [
        (
            ModelProtocol::Messages,
            "/v1/messages",
            json!({
                "id":"single","content":[{"type":"text","text":"done"}],
                "stop_reason":"max_tokens","usage":{"input_tokens":4,"output_tokens":2},
            }),
        ),
        (
            ModelProtocol::GenerateContent,
            "/v1beta/models/test-model:generateContent",
            json!({
                "responseId":"single","candidates":[{"content":{"parts":[{"text":"done"}]},"finishReason":"MAX_TOKENS"}],
                "usageMetadata":{"promptTokenCount":4,"candidatesTokenCount":2},
            }),
        ),
    ] {
        let server = spawn_scripted_server(move |_| ScriptedResponse::Json(body.clone()))?;
        let (bus, mut runtime) = native_runtime(&server, protocol, "test-model", false, 0)?;
        let reply = generate(
            &bus,
            make_generate(
                "test-model",
                ModelVisibility::InternalSilent,
                CancellationToken::new(),
            ),
        )?;
        assert_eq!(reply.response_id.as_deref(), Some("single"));
        assert_eq!(reply.finish_reason, FinishReason::Length);
        assert_eq!(reply.assistant_message.plain_text(), "done");
        assert_eq!(
            (reply.usage.input_tokens, reply.usage.output_tokens),
            (4, 2)
        );
        let requests = server
            .requests
            .lock()
            .map_err(|_| "request lock poisoned")?;
        assert!(
            requests[0]
                .headers
                .starts_with(&format!("POST {path} HTTP/1.1"))
        );
        let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    }
    Ok(())
}

#[test]
fn one_gateway_uses_the_models_protocol_for_auth_path_and_body() -> Result<(), Box<dyn Error>> {
    let server = spawn_scripted_server(|attempt| {
        ScriptedResponse::Json(if attempt == 1 {
            json!({"choices":[{"message":{"role":"assistant","content":"chat"},"finish_reason":"stop"}]})
        } else {
            json!({"id":"msg","content":[{"type":"text","text":"native"}],"stop_reason":"end_turn"})
        })
    })?;
    let mut snapshot = provider_snapshot(&server.base_url, 0, 1, 1);
    let provider = snapshot.providers.get_mut("openai").ok_or("provider")?;
    provider
        .protocols
        .supported_protocols
        .push(ModelProtocol::Messages);
    provider.models[0].capabilities.streaming = false;
    provider.models.push(ModelSpec {
        id: "custom-native".into(),
        protocol: ModelProtocol::Messages,
        display_name: None,
        capabilities: ModelCapabilities {
            streaming: false,
            thinking_mode: vela_protocol::ThinkingMode::InterleavedBudget,
            thinking: ThinkingCapability {
                supported: true,
                ..ThinkingCapability::default()
            },
            ..ModelCapabilities::default()
        },
    });
    let bus = BusHandle::new();
    let mut runtime = BusRuntime::new(bus.clone());
    spawn_model_module(
        &mut runtime,
        ModelModuleConfig::new().with_worker_threads(1),
        snapshot,
    )?;
    let first = generate(
        &bus,
        make_generate(
            "gpt-4o",
            ModelVisibility::InternalSilent,
            CancellationToken::new(),
        ),
    )?;
    let second = generate(&bus, native_request("custom-native"))?;
    assert_eq!(first.assistant_message.plain_text(), "chat");
    assert_eq!(second.assistant_message.plain_text(), "native");
    let requests = server
        .requests
        .lock()
        .map_err(|_| "request lock poisoned")?;
    let chat = requests[0].headers.to_ascii_lowercase();
    let messages = requests[1].headers.to_ascii_lowercase();
    assert!(chat.starts_with("post /v1/chat/completions "));
    assert!(chat.contains("authorization: bearer sk-test"));
    assert!(!chat.contains("x-api-key:"));
    assert!(messages.starts_with("post /v1/messages "));
    assert!(messages.contains("x-api-key: sk-test"));
    assert!(!messages.contains("authorization:"));
    assert!(messages.contains("anthropic-beta: interleaved-thinking-"));
    let body: Value = serde_json::from_slice(&requests[1].body)?;
    assert_eq!(body["model"], "custom-native");
    assert_eq!(body["thinking"]["budget_tokens"], 2048);
    let _ = runtime.shutdown_graceful(Duration::from_secs(2), Duration::from_secs(1));
    Ok(())
}
