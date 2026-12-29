//! `OpenAI` Chat Completions (`/v1/chat/completions`) protocol adapter.

use serde_json::{Map, Value as JsonValue, json};
use vela_protocol::contracts::config::{ModelProtocol, ProtocolDialect};
use vela_protocol::contracts::model::ModelGenerate;
use vela_protocol::{
    ContentPart, ConversationMessage, MessageRole, SystemError, ThinkingEffort, ThinkingMode,
    ToolSchema,
};

use super::{
    AdapterRequestContext, EncodedRequest, NonStreamingResponse, ParsedStreamChunk,
    ProviderAdapter, build_bearer_json_headers, deepseek, encode_openai_reasoning_effort,
    format_tool_outcome_text, openai_chat_decode, replay_parts, serialize_tool_arguments_string,
};

pub(super) struct ChatAdapter {
    pub(super) dialect: ProtocolDialect,
    pub(super) hosted_search: bool,
}

impl ProviderAdapter for ChatAdapter {
    fn protocol(&self) -> ModelProtocol {
        ModelProtocol::ChatCompletions
    }

    fn encode_request(
        &self,
        ctx: &AdapterRequestContext<'_>,
        req: &ModelGenerate,
    ) -> Result<EncodedRequest, SystemError> {
        let stream = ctx.capabilities.streaming;
        let url = format!("{}/chat/completions", super::openai_base_url(ctx.base_url));
        Ok(EncodedRequest {
            url,
            headers: build_bearer_json_headers(ctx.api_key, stream),
            body: build_request_body(ctx, req, self.dialect, self.hosted_search),
            stream,
        })
    }

    fn decode_sse_frame(
        &self,
        _event_name: Option<&str>,
        data: &str,
        _state: &mut super::StreamDecodeState,
    ) -> Result<Vec<ParsedStreamChunk>, SystemError> {
        openai_chat_decode::decode_sse_frame(data, self.hosted_search)
    }

    fn decode_non_streaming(
        &self,
        body: &JsonValue,
        _request_seq: u64,
    ) -> Result<NonStreamingResponse, SystemError> {
        openai_chat_decode::decode_non_streaming(body, self.hosted_search)
    }
}

fn build_request_body(
    ctx: &AdapterRequestContext<'_>,
    req: &ModelGenerate,
    dialect: ProtocolDialect,
    hosted_search: bool,
) -> JsonValue {
    let deepseek = dialect == ProtocolDialect::DeepSeek;
    let stream = ctx.capabilities.streaming;
    let mut tools = encode_tools(&req.tools);
    if hosted_search {
        tools.push(json!({ "type": deepseek::CHAT_WEB_SEARCH }));
    }
    let system_prompt =
        super::web_search::system_prompt(req.system_prompt.as_deref(), hosted_search);
    let mut body = Map::new();
    body.insert(
        "model".to_owned(),
        JsonValue::String(ctx.wire_model_id.to_owned()),
    );
    body.insert(
        "messages".to_owned(),
        JsonValue::Array(encode_messages(
            system_prompt.as_deref(),
            &req.messages,
            deepseek
                && !tools.is_empty()
                && req.options.thinking_effort != Some(ThinkingEffort::Off),
            hosted_search.then_some(ctx),
        )),
    );

    if !tools.is_empty() {
        body.insert("tools".to_owned(), JsonValue::Array(tools));
    }
    if let Some(temp) = req.options.temperature {
        body.insert("temperature".to_owned(), json!(temp));
    }
    if let Some(max_tokens) = req.options.max_tokens {
        body.insert("max_tokens".to_owned(), json!(max_tokens));
    }
    if let Some(top_p) = req.options.top_p {
        body.insert("top_p".to_owned(), json!(top_p));
    }
    if !req.options.stop_sequences.is_empty() {
        body.insert("stop".to_owned(), json!(req.options.stop_sequences));
    }
    if let Some(effort) = req.options.thinking_effort {
        let (key, value) = match (effort, ctx.capabilities.thinking_mode) {
            (ThinkingEffort::Off, ThinkingMode::EnableThinking) => {
                ("enable_thinking", json!(false))
            }
            (ThinkingEffort::Off, ThinkingMode::ReasoningEnabled) => {
                ("reasoning", json!({"enabled": false}))
            }
            (ThinkingEffort::Off, ThinkingMode::ThinkingType) => {
                ("thinking", json!({"type": "disabled"}))
            }
            (ThinkingEffort::Off, _) if deepseek => ("thinking", json!({"type": "disabled"})),
            _ if deepseek => (
                "reasoning_effort",
                json!(deepseek::reasoning_effort(effort)),
            ),
            _ => (
                "reasoning_effort",
                json!(encode_openai_reasoning_effort(effort)),
            ),
        };
        body.insert(key.to_owned(), value);
    }

    body.insert("stream".to_owned(), JsonValue::Bool(stream));
    if stream {
        body.insert(
            "stream_options".to_owned(),
            json!({ "include_usage": true }),
        );
    }
    JsonValue::Object(body)
}

fn encode_messages(
    system_prompt: Option<&str>,
    messages: &[ConversationMessage],
    replay_thinking: bool,
    web_search_ctx: Option<&AdapterRequestContext<'_>>,
) -> Vec<JsonValue> {
    let mut encoded = Vec::with_capacity(messages.len().saturating_add(1));
    if let Some(prompt) = system_prompt.filter(|s| !s.trim().is_empty()) {
        encoded.push(json!({
            "role": "system",
            "content": prompt,
        }));
    }

    for msg in messages {
        match msg.role {
            MessageRole::User => {
                encoded.push(json!({
                    "role": "user",
                    "content": super::user::openai_content(msg, super::user::Format::Chat),
                }));
            }
            MessageRole::Assistant => {
                encoded.push(encode_assistant_message(
                    msg,
                    replay_thinking,
                    web_search_ctx,
                ));
            }
            MessageRole::Tool => {
                for result in &msg.tool_results {
                    encoded.push(json!({
                        "role": "tool",
                        "tool_call_id": result.tool_call_id.as_str(),
                        "content": format_tool_outcome_text(&result.outcome),
                    }));
                }
            }
        }
    }

    encoded
}

fn encode_assistant_message(
    msg: &ConversationMessage,
    replay_thinking: bool,
    web_search_ctx: Option<&AdapterRequestContext<'_>>,
) -> JsonValue {
    let text = msg.plain_text();
    let mut obj = Map::new();
    obj.insert("role".to_owned(), JsonValue::String("assistant".to_owned()));
    if replay_thinking {
        let reasoning: String = msg
            .parts
            .iter()
            .filter_map(|part| match part {
                ContentPart::Thinking { text, .. } => Some(text.as_str()),
                ContentPart::Text(_) | ContentPart::Image(_) => None,
            })
            .collect();
        obj.insert("reasoning_content".to_owned(), JsonValue::String(reasoning));
    }

    if text.is_empty() && !msg.tool_calls.is_empty() {
        obj.insert("content".to_owned(), JsonValue::Null);
    } else {
        obj.insert("content".to_owned(), JsonValue::String(text));
    }

    if !msg.tool_calls.is_empty() {
        let calls: Vec<JsonValue> = msg
            .tool_calls
            .iter()
            .map(|call| {
                json!({
                    "id": call.id.as_str(),
                    "type": "function",
                    "function": {
                        "name": call.name,
                        "arguments": serialize_tool_arguments_string(&call.arguments),
                    }
                })
            })
            .collect();
        obj.insert("tool_calls".to_owned(), JsonValue::Array(calls));
    }

    for native in web_search_ctx
        .and_then(|ctx| replay_parts(msg, ctx, ModelProtocol::ChatCompletions))
        .into_iter()
        .flatten()
        .filter(|part| part.get("type").is_none())
    {
        for field in ["server_tool_calls", "reasoning_content"] {
            if let Some(value) = native.get(field) {
                obj.insert(field.to_owned(), value.clone());
            }
        }
    }

    JsonValue::Object(obj)
}

fn encode_tools(tools: &[ToolSchema]) -> Vec<JsonValue> {
    tools
        .iter()
        .map(|schema| {
            json!({
                "type": "function",
                "function": {
                    "name": schema.name,
                    "description": schema.description,
                    "parameters": schema.parameters_schema.as_value(),
                }
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use tokio_util::sync::CancellationToken;
    use vela_protocol::{
        ContentPart, JsonSchema, ModelCapabilities, ModelOptions, ModelVisibility, SecretString,
        ThinkingCapability, ThinkingEffort, ToolCall, ToolCallId, ToolResult,
    };

    use super::*;
    use crate::adapter::adapter_for_request;
    use vela_protocol::ToolArguments;

    fn deepseek_tool_request() -> Result<ModelGenerate, Box<dyn std::error::Error>> {
        Ok(ModelGenerate {
            model_id: "future-chat".into(),
            expected_config_revision: 1,
            system_prompt: None,
            messages: vec![
                ConversationMessage::user_text("first question"),
                ConversationMessage::assistant(
                    vec![
                        ContentPart::Thinking {
                            text: "first reasoning".into(),
                            signature: None,
                        },
                        ContentPart::Text("answer".into()),
                    ],
                    vec![],
                ),
                ConversationMessage::user_text("use a tool"),
                ConversationMessage::assistant(
                    vec![ContentPart::Thinking {
                        text: "tool reasoning".into(),
                        signature: None,
                    }],
                    vec![ToolCall {
                        id: ToolCallId::new("call-1")?,
                        name: "files".into(),
                        arguments: ToolArguments::Valid(json!({})),
                    }],
                ),
                ConversationMessage::tool_results(vec![ToolResult::success(
                    ToolCallId::new("call-1")?,
                    "files",
                    "result",
                    None,
                )]),
            ],
            tools: vec![ToolSchema {
                name: "files".into(),
                description: "Read".into(),
                parameters_schema: JsonSchema::new(json!({})),
            }],
            cache_hints: None,
            allow_hosted_web_search: true,
            visibility: ModelVisibility::UserFacing,
            options: ModelOptions::default(),
            cancellation: CancellationToken::new(),
        })
    }

    fn deepseek_search_caps() -> ModelCapabilities {
        ModelCapabilities {
            thinking: ThinkingCapability {
                supported: true,
                ..ThinkingCapability::default()
            },
            hosted_web_search: true,
            ..ModelCapabilities::default()
        }
    }

    fn deepseek_context(caps: &ModelCapabilities) -> AdapterRequestContext<'_> {
        AdapterRequestContext {
            provider_name: "deepseek",
            wire_model_id: "future-chat",
            base_url: "https://api.deepseek.com",
            api_key: None,
            capabilities: caps,
        }
    }

    #[test]
    fn openai_xhigh_effort_is_encoded_verbatim() -> Result<(), Box<dyn std::error::Error>> {
        let mut req = deepseek_tool_request()?;
        req.options.thinking_effort = Some(ThinkingEffort::XHigh);
        let caps = ModelCapabilities::default();
        let ctx = AdapterRequestContext {
            provider_name: "openai",
            wire_model_id: "gpt-6.2-sol",
            base_url: "https://api.openai.com/v1",
            api_key: None,
            capabilities: &caps,
        };
        let chat = adapter_for_request(
            ProtocolDialect::Standard,
            ModelProtocol::ChatCompletions,
            &ctx,
            &req,
        )
        .encode_request(&ctx, &req)?;
        assert_eq!(chat.body["reasoning_effort"], "xhigh");
        let resp = adapter_for_request(
            ProtocolDialect::Standard,
            ModelProtocol::Responses,
            &ctx,
            &req,
        )
        .encode_request(&ctx, &req)?;
        assert_eq!(resp.body["reasoning"]["effort"], "xhigh");
        Ok(())
    }

    #[test]
    fn off_uses_only_the_selected_chat_switch() -> Result<(), Box<dyn std::error::Error>> {
        use ProtocolDialect::{DeepSeek, Standard};
        use ThinkingMode::{Default, EnableThinking, ReasoningEnabled, ThinkingType};
        let mut req = deepseek_tool_request()?;
        for (dialect, mode, key, value) in [
            (Standard, Default, "reasoning_effort", json!("none")),
            (DeepSeek, Default, "thinking", json!({"type":"disabled"})),
            (
                Standard,
                ThinkingType,
                "thinking",
                json!({"type":"disabled"}),
            ),
            (Standard, EnableThinking, "enable_thinking", json!(false)),
            (
                Standard,
                ReasoningEnabled,
                "reasoning",
                json!({"enabled":false}),
            ),
        ] {
            let mut caps = deepseek_search_caps();
            caps.thinking_mode = mode;
            let ctx = deepseek_context(&caps);
            req.options.thinking_effort = Some(ThinkingEffort::Off);
            let mut body = build_request_body(&ctx, &req, dialect, false);
            assert_eq!(
                body.as_object_mut().and_then(|obj| obj.remove(key)),
                Some(value)
            );
            assert!(body["messages"][3].get("reasoning_content").is_none());
            assert_eq!(body["messages"][3]["tool_calls"][0]["id"], "call-1");
            req.options.thinking_effort = None;
            let default = build_request_body(&ctx, &req, dialect, false);
            for field in [
                "thinking",
                "enable_thinking",
                "reasoning_effort",
                "reasoning",
            ] {
                assert!(body.get(field).is_none() && default.get(field).is_none());
            }
        }
        Ok(())
    }

    #[test]
    fn off_disables_native_reasoning_without_requesting_a_budget()
    -> Result<(), Box<dyn std::error::Error>> {
        use ModelProtocol::{GenerateContent, Messages, Responses};
        use ThinkingMode::{Budget, Default, InterleavedBudget};
        let mut req = deepseek_tool_request()?;
        req.options.thinking_effort = Some(ThinkingEffort::Off);
        req.options.max_tokens = Some(128);
        let encode = |protocol, mode, dialect| {
            let mut caps = deepseek_search_caps();
            caps.thinking_mode = mode;
            let ctx = deepseek_context(&caps);
            adapter_for_request(dialect, protocol, &ctx, &req).encode_request(&ctx, &req)
        };
        for dialect in [ProtocolDialect::Standard, ProtocolDialect::DeepSeek] {
            let body = encode(Responses, Default, dialect)?.body;
            assert_eq!(body["reasoning"], json!({"effort":"none"}));
        }
        for mode in [Default, Budget, InterleavedBudget] {
            let encoded = encode(Messages, mode, ProtocolDialect::Standard)?;
            assert_eq!(encoded.body["thinking"], json!({"type":"disabled"}));
            assert!(encoded.body.get("output_config").is_none());
            assert!(!encoded.headers.iter().any(|(k, _)| k == "anthropic-beta"));
        }
        for (mode, expected) in [
            (Budget, json!({"thinkingBudget":0})),
            (
                ThinkingMode::BinaryLevel,
                json!({"thinkingLevel":"MINIMAL"}),
            ),
        ] {
            let body = encode(GenerateContent, mode, ProtocolDialect::Standard)?.body;
            assert_eq!(body["generationConfig"]["thinkingConfig"], expected);
        }
        Ok(())
    }

    #[test]
    fn deepseek_native_prefix_is_stable_after_discovery_in_both_protocols()
    -> Result<(), Box<dyn std::error::Error>> {
        let caps = deepseek_search_caps();
        let ctx = deepseek_context(&caps);
        for protocol in [ModelProtocol::ChatCompletions, ModelProtocol::Responses] {
            let mut req = deepseek_tool_request()?;
            req.system_prompt = Some("Fixed system instructions".to_owned());
            for name in ["shell", "discover_tools", "invoke_tool"] {
                req.tools.push(ToolSchema {
                    name: name.to_owned(),
                    description: name.to_owned(),
                    parameters_schema: JsonSchema::new(json!({"type":"object"})),
                });
            }
            let encode = |req: &ModelGenerate| {
                adapter_for_request(ProtocolDialect::DeepSeek, protocol, &ctx, req)
                    .encode_request(&ctx, req)
            };
            let before = encode(&req)?.body;
            let id = ToolCallId::new("disc")?;
            req.messages.push(ConversationMessage::assistant(
                vec![],
                vec![ToolCall {
                    id: id.clone(),
                    name: "discover_tools".into(),
                    arguments: ToolArguments::Valid(json!({"query":"repo"})),
                }],
            ));
            req.messages.push(ConversationMessage::tool_results(vec![ToolResult::success(id,"discover_tools",
                r#"{"tools":[{"name":"mcp__repo__list","description":"find repos","parameters_schema":{"type":"object"}}]}"#,None)]));
            let after = encode(&req)?.body;
            let system = |body: &serde_json::Value| match protocol {
                ModelProtocol::Responses => body["instructions"].clone(),
                _ => body["messages"][0].clone(),
            };
            assert!(
                system(&before)
                    .to_string()
                    .contains("Fixed system instructions")
            );
            assert_eq!(system(&before), system(&after));
            assert_eq!(before["tools"], after["tools"]);
            assert!(after["tools"].to_string().contains("shell"));
            assert!(after["tools"].to_string().contains("files"));
            assert!(!after["tools"].to_string().contains("mcp__repo__list"));
            assert_eq!(after.to_string().matches("mcp__repo__list").count(), 1);
        }
        Ok(())
    }

    #[test]
    fn deepseek_replays_thinking_across_turns_and_preserves_max_effort()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut req = deepseek_tool_request()?;
        req.options.thinking_effort = Some(ThinkingEffort::Max);
        let caps = deepseek_search_caps();
        let ctx = deepseek_context(&caps);
        let body = adapter_for_request(
            ProtocolDialect::DeepSeek,
            ModelProtocol::ChatCompletions,
            &ctx,
            &req,
        )
        .encode_request(&ctx, &req)?
        .body;
        assert!(body.get("thinking").is_none());
        assert_eq!(body["reasoning_effort"], "max");
        assert_eq!(body["messages"][2]["reasoning_content"], "first reasoning");
        assert_eq!(body["messages"][4]["reasoning_content"], "tool reasoning");
        assert_eq!(body["messages"][4]["tool_calls"][0]["id"], "call-1");
        assert_eq!(body["messages"][5]["tool_call_id"], "call-1");
        assert_eq!(body["tools"][0]["function"]["name"], "files");
        assert_eq!(body["tools"][1], json!({ "type": "deepseek_web_search" }));
        let openai = ChatAdapter {
            dialect: ProtocolDialect::Standard,
            hosted_search: false,
        }
        .encode_request(&ctx, &req)?
        .body;
        assert!(openai["messages"][1].get("reasoning_content").is_none());
        assert_eq!(openai["reasoning_effort"], "max");
        assert_eq!(openai["tools"].as_array().map(Vec::len), Some(1));
        Ok(())
    }

    #[test]
    fn hosted_search_with_local_tools_leaves_thinking_to_provider_default()
    -> Result<(), Box<dyn std::error::Error>> {
        let req = deepseek_tool_request()?;
        let caps = deepseek_search_caps();
        let ctx = deepseek_context(&caps);
        let body = adapter_for_request(
            ProtocolDialect::DeepSeek,
            ModelProtocol::ChatCompletions,
            &ctx,
            &req,
        )
        .encode_request(&ctx, &req)?
        .body;
        assert_eq!(body["tools"][0]["function"]["name"], "files");
        assert_eq!(body["tools"][1], json!({ "type": "deepseek_web_search" }));
        assert!(body.get("thinking").is_none());
        assert!(body.get("reasoning_effort").is_none());
        Ok(())
    }

    #[test]
    fn hosted_search_requires_official_endpoint_and_capability() -> Result<(), SystemError> {
        let caps = ModelCapabilities {
            hosted_web_search: true,
            ..ModelCapabilities::default()
        };
        let ctx = deepseek_context(&caps);
        let req = ModelGenerate {
            model_id: "future-chat".to_owned(),
            expected_config_revision: 1,
            system_prompt: Some("Vela base prompt".to_owned()),
            messages: vec![ConversationMessage::user_text("Search the web")],
            tools: vec![],
            cache_hints: None,
            allow_hosted_web_search: true,
            visibility: ModelVisibility::UserFacing,
            options: ModelOptions::default(),
            cancellation: CancellationToken::new(),
        };
        for base_url in [
            "https://api.deepseek.com",
            "https://api.deepseek.com/v1/",
            "https://api.deepseek.com/chat/completions",
        ] {
            let ctx = AdapterRequestContext { base_url, ..ctx };
            let body = adapter_for_request(
                ProtocolDialect::DeepSeek,
                ModelProtocol::ChatCompletions,
                &ctx,
                &req,
            )
            .encode_request(&ctx, &req)?
            .body;
            assert_eq!(body["tools"], json!([{ "type": "deepseek_web_search" }]));
            let prompt = body["messages"][0]["content"].as_str().unwrap_or_default();
            assert!(prompt.starts_with("Vela base prompt\n\nHosted web search"));
            assert!(!prompt.contains(deepseek::CHAT_WEB_SEARCH));
            assert!(body.get("thinking").is_none());
            assert!(body.get("reasoning_effort").is_none());
        }
        for ctx in [
            AdapterRequestContext {
                base_url: "https://api.deepseek.com.example.com",
                ..ctx
            },
            AdapterRequestContext {
                base_url: "https://gateway.example.com",
                ..ctx
            },
            AdapterRequestContext {
                capabilities: &ModelCapabilities::default(),
                ..ctx
            },
        ] {
            let body = adapter_for_request(
                ProtocolDialect::DeepSeek,
                ModelProtocol::ChatCompletions,
                &ctx,
                &req,
            )
            .encode_request(&ctx, &req)?
            .body;
            assert!(body.get("tools").is_none());
            assert_eq!(body["messages"][0]["content"], "Vela base prompt");
        }
        Ok(())
    }

    #[test]
    fn encodes_system_split_tool_results_and_drops_incompatible_thinking_signature()
    -> Result<(), Box<dyn std::error::Error>> {
        let req = ModelGenerate {
            model_id: "gpt-4o".to_owned(),
            expected_config_revision: 1,
            system_prompt: Some("You are Vela.".to_owned()),
            messages: vec![
                ConversationMessage::user_text("files"),
                ConversationMessage::assistant(
                    vec![
                        ContentPart::Thinking {
                            text: "internal reasoning".to_owned(),
                            signature: Some("anthropic-sig-123".to_owned()),
                        },
                        ContentPart::Text(String::new()),
                    ],
                    vec![
                        ToolCall {
                            id: ToolCallId::new("c1")?,
                            name: "files".to_owned(),
                            arguments: ToolArguments::Valid(json!({"path": "a.txt"})),
                        },
                        ToolCall {
                            id: ToolCallId::new("c2")?,
                            name: "files".to_owned(),
                            arguments: ToolArguments::Valid(json!({"path": "b.txt"})),
                        },
                    ],
                ),
                ConversationMessage::tool_results(vec![
                    ToolResult::success(ToolCallId::new("c1")?, "files", "alpha", None),
                    ToolResult::success(ToolCallId::new("c2")?, "files", "beta", None),
                ]),
            ],
            tools: vec![ToolSchema {
                name: "files".to_owned(),
                description: "Read file".to_owned(),
                parameters_schema: JsonSchema::new(json!({"type": "object"})),
            }],
            cache_hints: None,
            allow_hosted_web_search: true,
            visibility: ModelVisibility::UserFacing,
            options: ModelOptions {
                thinking_effort: Some(ThinkingEffort::Medium),
                ..ModelOptions::default()
            },
            cancellation: CancellationToken::new(),
        };

        let secret = SecretString::new("sk-test");
        let caps = ModelCapabilities::default();
        let ctx = AdapterRequestContext {
            provider_name: "openai",
            wire_model_id: "gpt-4o",
            base_url: "https://api.openai.com/v1/",
            api_key: Some(&secret),
            capabilities: &caps,
        };

        let encoded = ChatAdapter {
            dialect: ProtocolDialect::Standard,
            hosted_search: false,
        }
        .encode_request(&ctx, &req)?;
        assert_eq!(encoded.url, "https://api.openai.com/v1/chat/completions");
        assert!(format!("{encoded:?}").contains("***"));
        assert!(!format!("{encoded:?}").contains("sk-test"));

        let msgs = encoded.body["messages"]
            .as_array()
            .ok_or("messages must be an array")?;
        assert_eq!(msgs.len(), 5);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[2]["role"], "assistant");
        assert!(msgs[2].get("signature").is_none());
        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[3]["tool_call_id"], "c1");
        assert_eq!(msgs[4]["role"], "tool");
        assert_eq!(msgs[4]["tool_call_id"], "c2");
        assert_eq!(encoded.body["reasoning_effort"], "medium");

        assert_eq!(encoded.body["stream_options"]["include_usage"], true);
        Ok(())
    }
}
