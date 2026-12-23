//! `OpenAI` Responses (`/v1/responses`) protocol adapter.

use serde_json::{Map, Value as JsonValue, json};
use vela_protocol::contracts::config::{ModelProtocol, ProtocolDialect};
use vela_protocol::contracts::model::ModelGenerate;
use vela_protocol::{
    ContentPart, ConversationMessage, MessageRole, SystemError, ToolCall, ToolSchema,
};

use super::{
    AdapterRequestContext, EncodedRequest, NonStreamingResponse, ParsedStreamChunk,
    ProviderAdapter, build_bearer_json_headers, deepseek, encode_openai_reasoning_effort,
    format_tool_outcome_text, openai_resp_decode, replay_parts, serialize_tool_arguments_string,
    web_search,
};

pub(super) struct ResponsesAdapter {
    pub(super) dialect: ProtocolDialect,
    pub(super) hosted_search: bool,
}

impl ProviderAdapter for ResponsesAdapter {
    fn protocol(&self) -> ModelProtocol {
        ModelProtocol::Responses
    }

    fn encode_request(
        &self,
        ctx: &AdapterRequestContext<'_>,
        req: &ModelGenerate,
    ) -> Result<EncodedRequest, SystemError> {
        let url = build_responses_url(ctx.base_url, self.dialect);
        let stream = ctx.capabilities.streaming;
        let headers = build_bearer_json_headers(ctx.api_key, stream);
        let body = build_request_body(ctx, req, self.dialect, self.hosted_search);

        Ok(EncodedRequest {
            url,
            headers,
            body,
            stream,
        })
    }

    fn decode_sse_frame(
        &self,
        event_name: Option<&str>,
        data: &str,
        state: &mut super::StreamDecodeState,
    ) -> Result<Vec<ParsedStreamChunk>, SystemError> {
        openai_resp_decode::decode_sse_frame(
            event_name,
            data,
            self.dialect,
            self.hosted_search,
            &mut state.responses,
        )
    }

    fn decode_non_streaming(
        &self,
        body: &JsonValue,
        _request_seq: u64,
    ) -> Result<NonStreamingResponse, SystemError> {
        openai_resp_decode::decode_non_streaming(body, self.dialect, self.hosted_search)
    }
}

fn build_responses_url(base_url: &str, dialect: ProtocolDialect) -> String {
    let trimmed = super::openai_base_url(base_url);
    // DeepSeek serves Responses at the origin, including when Chat uses a /v1 base.
    if dialect == ProtocolDialect::DeepSeek
        && let Ok(mut url) = reqwest::Url::parse(trimmed)
        && url.host_str() == Some("api.deepseek.com")
        && matches!(url.path(), "/v1" | "/beta")
    {
        url.set_path("/responses");
        return url.into();
    }
    format!("{trimmed}/responses")
}

fn build_request_body(
    ctx: &AdapterRequestContext<'_>,
    req: &ModelGenerate,
    dialect: ProtocolDialect,
    hosted_search: bool,
) -> JsonValue {
    let deepseek = dialect == ProtocolDialect::DeepSeek;
    let mut body = Map::new();
    body.insert(
        "model".to_owned(),
        JsonValue::String(ctx.wire_model_id.to_owned()),
    );
    if let Some(prompt) = web_search::system_prompt(req.system_prompt.as_deref(), hosted_search) {
        body.insert(
            "instructions".to_owned(),
            JsonValue::String(prompt.into_owned()),
        );
    }
    body.insert(
        "input".to_owned(),
        JsonValue::Array(encode_input_items(
            &req.messages,
            deepseek.then_some(ctx),
            hosted_search,
        )),
    );

    let mut tools = encode_tools(&req.tools);
    if hosted_search {
        tools.push(json!({ "type": web_search::RESPONSES_WEB_SEARCH }));
    }
    if !tools.is_empty() {
        body.insert("tools".to_owned(), JsonValue::Array(tools));
    }
    if let Some(temp) = req.options.temperature {
        body.insert("temperature".to_owned(), json!(temp));
    }
    if let Some(max_tokens) = req.options.max_tokens {
        body.insert("max_output_tokens".to_owned(), json!(max_tokens));
    }
    if let Some(top_p) = req.options.top_p {
        body.insert("top_p".to_owned(), json!(top_p));
    }
    if let Some(effort) = req.options.thinking_effort {
        let effort = if deepseek {
            deepseek::reasoning_effort(effort)
        } else {
            encode_openai_reasoning_effort(effort)
        };
        body.insert("reasoning".to_owned(), json!({ "effort": effort }));
    }

    body.insert("store".to_owned(), JsonValue::Bool(false));
    body.insert(
        "stream".to_owned(),
        JsonValue::Bool(ctx.capabilities.streaming),
    );
    JsonValue::Object(body)
}

fn encode_input_items(
    messages: &[ConversationMessage],
    deepseek_ctx: Option<&AdapterRequestContext<'_>>,
    hosted_search: bool,
) -> Vec<JsonValue> {
    let mut items = Vec::with_capacity(messages.len());
    for msg in messages {
        match msg.role {
            MessageRole::User => {
                items.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": super::user::openai_content(msg, super::user::Format::Responses),
                }));
            }
            MessageRole::Assistant => {
                encode_assistant_items(msg, deepseek_ctx, hosted_search, &mut items);
            }
            MessageRole::Tool => {
                for result in &msg.tool_results {
                    items.push(json!({
                        "type": "function_call_output",
                        "call_id": result.tool_call_id.as_str(),
                        "output": format_tool_outcome_text(&result.outcome),
                    }));
                }
            }
        }
    }
    items
}

fn encode_assistant_items(
    msg: &ConversationMessage,
    deepseek_ctx: Option<&AdapterRequestContext<'_>>,
    hosted_search: bool,
    items: &mut Vec<JsonValue>,
) {
    let mut calls = msg.tool_calls.iter().map(encode_function_call);
    if let Some(native) = deepseek_ctx
        .and_then(|ctx| replay_parts(msg, ctx, ModelProtocol::Responses))
        .filter(|parts| parts.first().is_some_and(|part| part.get("type").is_some()))
    {
        for item in native {
            if item["type"] == "function_call" {
                // Context may have sanitized the function arguments since this item was stored.
                items.extend(calls.next());
            } else if hosted_search || item["type"] != "web_search_call" {
                items.push(item.clone());
            }
        }
    } else {
        if deepseek_ctx.is_some() {
            let reasoning: Vec<_> = msg
                .parts
                .iter()
                .filter_map(|part| match part {
                    ContentPart::Thinking { text, .. } => {
                        Some(json!({ "type": "reasoning_text", "text": text }))
                    }
                    ContentPart::Text(_) | ContentPart::Image(_) => None,
                })
                .collect();
            if !reasoning.is_empty() {
                items.push(json!({ "type": "reasoning", "content": reasoning }));
            }
        }
        let text = msg.plain_text();
        if !text.is_empty() {
            items.push(json!({ "type": "message", "role": "assistant", "content": text }));
        }
    }
    items.extend(calls);
}

fn encode_function_call(call: &ToolCall) -> JsonValue {
    json!({
        "type": "function_call",
        "call_id": call.id.as_str(),
        "name": call.name,
        "arguments": serialize_tool_arguments_string(&call.arguments),
    })
}

fn encode_tools(tools: &[ToolSchema]) -> Vec<JsonValue> {
    tools
        .iter()
        .map(|schema| {
            json!({
                "type": "function",
                "name": schema.name,
                "description": schema.description,
                "parameters": schema.parameters_schema.as_value(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use tokio_util::sync::CancellationToken;
    use vela_protocol::{
        ContentPart, JsonSchema, ModelCapabilities, ModelOptions, ModelVisibility, SecretString,
        ThinkingEffort, ToolArguments, ToolCall, ToolCallId, ToolResult,
    };

    use super::*;
    use crate::adapter::adapter_for_request;

    #[test]
    fn encodes_top_level_instructions_and_responses_input_items()
    -> Result<(), Box<dyn std::error::Error>> {
        let req = ModelGenerate {
            model_id: "o4-mini".to_owned(),
            expected_config_revision: 1,
            system_prompt: Some("Follow instructions.".to_owned()),
            messages: vec![
                ConversationMessage::user_text("check"),
                ConversationMessage::assistant(
                    vec![
                        ContentPart::Thinking {
                            text: "reason".to_owned(),
                            signature: Some("sig-other-provider".to_owned()),
                        },
                        ContentPart::Text("calling tool".to_owned()),
                    ],
                    vec![ToolCall {
                        id: ToolCallId::new("fc_1")?,
                        name: "files".to_owned(),
                        arguments: ToolArguments::Valid(json!({"path": "lib.rs"})),
                    }],
                ),
                ConversationMessage::tool_results(vec![ToolResult::success(
                    ToolCallId::new("fc_1")?,
                    "files",
                    "contents",
                    None,
                )]),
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
                max_tokens: Some(1024),
                thinking_effort: Some(ThinkingEffort::High),
                ..ModelOptions::default()
            },
            cancellation: CancellationToken::new(),
        };

        let secret = SecretString::new("sk-resp");
        let caps = ModelCapabilities::default();
        let ctx = AdapterRequestContext {
            provider_name: "openai-resp",
            wire_model_id: "o4-mini",
            base_url: "https://api.openai.com/v1",
            api_key: Some(&secret),
            capabilities: &caps,
        };

        let dialect = ProtocolDialect::Standard;
        let encoded = adapter_for_request(dialect, ModelProtocol::Responses, &ctx, &req)
            .encode_request(&ctx, &req)?;
        assert_eq!(encoded.url, "https://api.openai.com/v1/responses");
        assert_eq!(encoded.body["instructions"], "Follow instructions.");
        assert_eq!(encoded.body["max_output_tokens"], 1024);
        assert_eq!(encoded.body["reasoning"]["effort"], "high");
        assert_eq!(encoded.body["store"], false);

        let input = encoded.body["input"]
            .as_array()
            .ok_or("input must be an array")?;
        let types: Vec<&str> = input
            .iter()
            .filter_map(|item| item["type"].as_str())
            .collect();
        assert_eq!(
            types,
            vec![
                "message",
                "message",
                "function_call",
                "function_call_output"
            ]
        );
        assert_eq!(input[2]["call_id"], "fc_1");
        assert_eq!(input[3]["call_id"], "fc_1");
        assert_eq!(encoded.body["tools"][0]["name"], "files");
        Ok(())
    }

    #[test]
    fn official_deepseek_enables_responses_search() -> Result<(), SystemError> {
        let dialect = ProtocolDialect::DeepSeek;
        let caps = ModelCapabilities {
            hosted_web_search: true,
            ..ModelCapabilities::default()
        };
        let ctx = AdapterRequestContext {
            provider_name: "deepseek",
            wire_model_id: "future-responses",
            base_url: "https://api.deepseek.com/v1/",
            api_key: None,
            capabilities: &caps,
        };
        let mut req = ModelGenerate {
            model_id: ctx.wire_model_id.to_owned(),
            expected_config_revision: 1,
            system_prompt: Some("Vela base prompt".to_owned()),
            messages: vec![ConversationMessage::user_text("Search the web")],
            tools: vec![ToolSchema {
                name: "files".to_owned(),
                description: "Read file".to_owned(),
                parameters_schema: JsonSchema::new(json!({"type": "object"})),
            }],
            cache_hints: None,
            allow_hosted_web_search: true,
            visibility: ModelVisibility::UserFacing,
            options: ModelOptions {
                thinking_effort: Some(ThinkingEffort::Max),
                ..ModelOptions::default()
            },
            cancellation: CancellationToken::new(),
        };
        let adapter = adapter_for_request(dialect, ModelProtocol::Responses, &ctx, &req);
        let encoded = adapter.encode_request(&ctx, &req)?;
        assert_eq!(encoded.url, "https://api.deepseek.com/responses");
        assert_eq!(adapter.protocol(), ModelProtocol::Responses);
        assert_eq!(encoded.body["tools"][0]["name"], "files");
        assert_eq!(encoded.body["tools"][1]["type"], "web_search");
        assert_eq!(encoded.body["reasoning"]["effort"], "max");
        let prompt = encoded.body["instructions"].as_str().unwrap_or_default();
        assert!(prompt.starts_with("Vela base prompt\n\nHosted web search"));
        assert!(!prompt.contains(web_search::RESPONSES_WEB_SEARCH));

        req.tools.clear();
        let encoded = adapter.encode_request(&ctx, &req)?;
        assert_eq!(encoded.body["tools"], json!([{ "type": "web_search" }]));

        check_responses_endpoints(&ctx, &req)?;
        Ok(())
    }

    fn check_responses_endpoints(
        ctx: &AdapterRequestContext<'_>,
        req: &ModelGenerate,
    ) -> Result<(), SystemError> {
        for (dialect, base_url, endpoint, allowed) in [
            (
                ProtocolDialect::DeepSeek,
                "https://api.deepseek.com.example.com/v1",
                "https://api.deepseek.com.example.com/v1/responses",
                false,
            ),
            (
                ProtocolDialect::DeepSeek,
                "https://api.deepseek.com/v1/chat/completions",
                "https://api.deepseek.com/responses",
                true,
            ),
            (
                ProtocolDialect::Standard,
                "https://api.openai.com/v1/chat/completions/",
                "https://api.openai.com/v1/responses",
                true,
            ),
            (
                ProtocolDialect::Standard,
                "https://api.openai.com.example.org/v1",
                "https://api.openai.com.example.org/v1/responses",
                false,
            ),
            (
                ProtocolDialect::Standard,
                "https://api.openai.com/other",
                "https://api.openai.com/other/responses",
                false,
            ),
            (
                ProtocolDialect::Standard,
                "https://api.deepseek.com/v1",
                "https://api.deepseek.com/v1/responses",
                false,
            ),
        ] {
            let ctx = AdapterRequestContext { base_url, ..*ctx };
            let encoded = adapter_for_request(dialect, ModelProtocol::Responses, &ctx, req)
                .encode_request(&ctx, req)?;
            assert_eq!(encoded.url, endpoint);
            assert_eq!(encoded.body.get("tools").is_some(), allowed);
        }
        Ok(())
    }
}
