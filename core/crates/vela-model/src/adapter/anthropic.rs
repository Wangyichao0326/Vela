//! Anthropic Messages request encoding.

use serde_json::{Value, json};
use vela_protocol::contracts::config::ModelProtocol;
use vela_protocol::contracts::model::ModelGenerate;
use vela_protocol::{
    MessageRole, ModelVisibility, SystemError, ThinkingEffort, ThinkingMode, ToolOutcome,
};

use super::{
    AdapterRequestContext, EncodedRequest, NonStreamingResponse, ParsedStreamChunk,
    ProviderAdapter, anthropic_decode, format_tool_outcome_text, json_headers, replay_parts,
    tool_arguments_object,
};

pub(super) struct AnthropicAdapter {
    pub(super) hosted_search: bool,
}

impl ProviderAdapter for AnthropicAdapter {
    fn protocol(&self) -> ModelProtocol {
        ModelProtocol::Messages
    }

    fn encode_request(
        &self,
        ctx: &AdapterRequestContext<'_>,
        req: &ModelGenerate,
    ) -> Result<EncodedRequest, SystemError> {
        let stream = ctx.capabilities.streaming;
        let max_tokens = req
            .options
            .max_tokens
            .unwrap_or_else(|| default_max_tokens(ctx, req));
        let mut headers = json_headers(stream);
        headers.push(("anthropic-version".into(), "2023-06-01".into()));
        if let Some(key) = ctx.api_key {
            headers.push(("x-api-key".into(), key.expose().to_owned()));
        }

        let mut body = json!({
            "model": ctx.wire_model_id,
            "messages": encode_messages(ctx, req, self.hosted_search),
            "max_tokens": max_tokens,
            "stream": stream,
        });
        let mut tools: Vec<_> = req
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": tool.parameters_schema.as_value(),
                })
            })
            .collect();
        if self.hosted_search {
            tools.push(json!({"type":"web_search_20250305", "name":"web_search"}));
        }
        let cache_static = req
            .cache_hints
            .is_some_and(|hints| hints.cache_static_prefix);
        if let Some(prompt) =
            super::web_search::system_prompt(req.system_prompt.as_deref(), self.hosted_search)
        {
            let mut system = json!({ "type": "text", "text": prompt });
            if cache_static {
                cache_breakpoint(&mut system);
            }
            body["system"] = json!([system]);
        } else if cache_static && let Some(tool) = tools.last_mut() {
            cache_breakpoint(tool);
        }
        if !tools.is_empty() {
            body["tools"] = Value::Array(tools);
        }
        if let Some(temperature) = req.options.temperature {
            body["temperature"] = json!(temperature);
        } else if let Some(top_p) = req.options.top_p {
            body["top_p"] = json!(top_p);
        }
        if !req.options.stop_sequences.is_empty() {
            body["stop_sequences"] = json!(req.options.stop_sequences);
        }
        encode_thinking(ctx, req, max_tokens, &mut body, &mut headers)?;
        Ok(EncodedRequest {
            url: messages_url(ctx.base_url),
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
        anthropic_decode::decode_sse_frame(
            event_name,
            data,
            self.hosted_search,
            &mut state.anthropic,
        )
    }

    fn decode_non_streaming(
        &self,
        body: &Value,
        _request_seq: u64,
    ) -> Result<NonStreamingResponse, SystemError> {
        anthropic_decode::decode_non_streaming(body, self.hosted_search)
    }
}

fn messages_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/messages") {
        base.to_owned()
    } else if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    }
}

fn encode_messages(
    ctx: &AdapterRequestContext<'_>,
    req: &ModelGenerate,
    hosted: bool,
) -> Vec<Value> {
    let anchor = req
        .cache_hints
        .and_then(|hints| hints.history_anchor_msg_index);
    let mut messages = Vec::with_capacity(req.messages.len());
    for (index, msg) in req.messages.iter().enumerate() {
        let (role, mut content) = match msg.role {
            MessageRole::User => (
                "user",
                super::user::blocks(msg, super::user::Format::Anthropic),
            ),
            MessageRole::Assistant => {
                let content = replay_parts(msg, ctx, ModelProtocol::Messages).map_or_else(
                    || {
                        let mut content = text_block(&msg.plain_text());
                        content.extend(msg.tool_calls.iter().map(|call| {
                            json!({
                                "type": "tool_use",
                                "id": call.id.as_str(),
                                "name": call.name,
                                "input": tool_arguments_object(&call.arguments),
                            })
                        }));
                        content
                    },
                    |parts| {
                        let mut blocks = parts.to_vec();
                        if !hosted {
                            blocks.retain_mut(|block| match block["type"].as_str() {
                                Some("server_tool_use" | "web_search_tool_result") => false,
                                Some("text") => {
                                    if let Some(obj) = block.as_object_mut() {
                                        obj.remove("citations");
                                    }
                                    true
                                }
                                _ => true,
                            });
                        }
                        blocks
                    },
                );
                ("assistant", content)
            }
            MessageRole::Tool => (
                "user",
                msg.tool_results
                    .iter()
                    .map(|result| {
                        json!({
                            "type": "tool_result",
                            "tool_use_id": result.tool_call_id.as_str(),
                            "content": format_tool_outcome_text(&result.outcome),
                            "is_error": matches!(result.outcome, ToolOutcome::Error { .. }),
                        })
                    })
                    .collect(),
            ),
        };
        if content.is_empty() {
            continue;
        }
        if Some(index) == anchor {
            mark_last_cacheable_block(&mut content);
        }
        messages.push(json!({ "role": role, "content": content }));
    }
    if req
        .cache_hints
        .is_some_and(|hints| hints.cache_static_prefix)
        && req.visibility == ModelVisibility::UserFacing
    {
        mark_rolling_tail_breakpoint(&mut messages);
    }
    messages
}

fn mark_rolling_tail_breakpoint(messages: &mut [Value]) {
    if let Some(last) = messages.iter_mut().rev().find(|msg| {
        msg["content"]
            .as_array()
            .is_some_and(|blocks| blocks.iter().any(is_cacheable_block))
    }) && let Some(blocks) = last["content"].as_array_mut()
    {
        mark_last_cacheable_block(blocks);
    }
}

fn is_cacheable_block(block: &Value) -> bool {
    matches!(
        block["type"].as_str(),
        Some("text" | "tool_use" | "tool_result")
    )
}

fn mark_last_cacheable_block(content: &mut [Value]) {
    if let Some(block) = content
        .iter_mut()
        .rev()
        .find(|block| is_cacheable_block(block))
        && block.get("cache_control").is_none()
    {
        cache_breakpoint(block);
    }
}

fn text_block(text: &str) -> Vec<Value> {
    if text.is_empty() {
        Vec::new()
    } else {
        vec![json!({ "type": "text", "text": text })]
    }
}

fn cache_breakpoint(block: &mut Value) {
    block["cache_control"] = json!({ "type": "ephemeral" });
}

const DEFAULT_MAX_TOKENS: u32 = 8192;
const MIN_THINKING_BUDGET: u32 = 1024;
const MAX_OUTPUT_HEADROOM: u32 = 4096;

const fn thinking_params(effort: ThinkingEffort) -> (&'static str, u32) {
    match effort {
        ThinkingEffort::Off => ("off", 0),
        ThinkingEffort::Minimal => ("low", 1024),
        ThinkingEffort::Low => ("low", 2048),
        ThinkingEffort::Medium => ("medium", 8192),
        ThinkingEffort::High => ("high", 16384),
        ThinkingEffort::XHigh => ("xhigh", 24576),
        ThinkingEffort::Max => ("max", 32768),
    }
}

fn default_max_tokens(ctx: &AdapterRequestContext<'_>, req: &ModelGenerate) -> u32 {
    let target = match (ctx.capabilities.thinking_mode, req.options.thinking_effort) {
        (ThinkingMode::Budget | ThinkingMode::InterleavedBudget, Some(effort))
            if effort != ThinkingEffort::Off =>
        {
            thinking_params(effort).1.saturating_add(DEFAULT_MAX_TOKENS)
        }
        _ => DEFAULT_MAX_TOKENS,
    };
    ctx.capabilities
        .max_output_tokens
        .map_or(target, |limit| limit.min(target))
}

fn encode_thinking(
    ctx: &AdapterRequestContext<'_>,
    req: &ModelGenerate,
    max_tokens: u32,
    body: &mut Value,
    headers: &mut Vec<(String, String)>,
) -> Result<(), SystemError> {
    let Some(effort) = req.options.thinking_effort else {
        return Ok(());
    };
    if effort == ThinkingEffort::Off {
        body["thinking"] = json!({ "type": "disabled" });
        return Ok(());
    }
    let (level, budget) = thinking_params(effort);
    let mode = ctx.capabilities.thinking_mode;
    if matches!(mode, ThinkingMode::Budget | ThinkingMode::InterleavedBudget) {
        if max_tokens <= MIN_THINKING_BUDGET {
            return Err(SystemError::model_provider_for(
                ctx.provider_name,
                "Claude extended thinking requires max_tokens greater than 1024",
            ));
        }
        let headroom = MAX_OUTPUT_HEADROOM.min(max_tokens / 4);
        let budget = budget
            .min(max_tokens.saturating_sub(headroom))
            .max(MIN_THINKING_BUDGET);
        body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
        if !req.tools.is_empty() && mode == ThinkingMode::InterleavedBudget {
            headers.push((
                "anthropic-beta".into(),
                "interleaved-thinking-2025-05-14".into(),
            ));
        }
    } else {
        body["thinking"] = json!({ "type": "adaptive", "display": "summarized" });
        body["output_config"] = json!({ "effort": level });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio_util::sync::CancellationToken;
    use vela_protocol::{
        CacheHints, ConversationMessage, ModelCapabilities, ModelOptions, ProviderReplay,
        ToolResult,
    };

    use super::*;

    fn test_ctx(caps: &ModelCapabilities) -> AdapterRequestContext<'_> {
        AdapterRequestContext {
            provider_name: "anthropic",
            wire_model_id: "claude-sonnet-4-6",
            base_url: "https://api.anthropic.com",
            api_key: None,
            capabilities: caps,
        }
    }

    fn base_req(visibility: ModelVisibility, cache_hints: Option<CacheHints>) -> ModelGenerate {
        ModelGenerate {
            model_id: "claude-sonnet-4-6".to_owned(),
            expected_config_revision: 1,
            system_prompt: Some("Vela".to_owned()),
            messages: vec![
                ConversationMessage::user_text("first"),
                ConversationMessage::assistant(
                    vec![vela_protocol::ContentPart::Text("second".to_owned())],
                    vec![],
                ),
                ConversationMessage::tool_results(vec![ToolResult::success(
                    vela_protocol::ToolCallId::new("toolu_1")
                        .unwrap_or_else(|e| unreachable!("{e}")),
                    "files",
                    "third",
                    None,
                )]),
            ],
            tools: vec![],
            cache_hints,
            allow_hosted_web_search: false,
            visibility,
            options: ModelOptions::default(),
            cancellation: CancellationToken::new(),
        }
    }

    #[test]
    fn rolling_breakpoint_marks_last_cacheable_user_facing_message()
    -> Result<(), Box<dyn std::error::Error>> {
        let caps = ModelCapabilities::default();
        let ctx = test_ctx(&caps);
        let adapter = AnthropicAdapter {
            hosted_search: false,
        };
        let req = base_req(
            ModelVisibility::UserFacing,
            Some(CacheHints {
                cache_static_prefix: true,
                history_anchor_msg_index: None,
            }),
        );
        let body = adapter.encode_request(&ctx, &req)?.body;
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert!(
            body["messages"][0]["content"][0]
                .get("cache_control")
                .is_none()
        );
        assert_eq!(
            body["messages"][2]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        Ok(())
    }

    #[test]
    fn silent_requests_skip_rolling_tail_breakpoint_and_preserve_anchor()
    -> Result<(), Box<dyn std::error::Error>> {
        let caps = ModelCapabilities::default();
        let ctx = test_ctx(&caps);
        let adapter = AnthropicAdapter {
            hosted_search: false,
        };
        let req = base_req(
            ModelVisibility::InternalSilent,
            Some(CacheHints {
                cache_static_prefix: true,
                history_anchor_msg_index: Some(0),
            }),
        );
        let body = adapter.encode_request(&ctx, &req)?.body;
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert!(
            body["messages"][2]["content"][0]
                .get("cache_control")
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn rolling_breakpoint_skips_thinking_only_tail_and_avoids_duplicate_on_anchor()
    -> Result<(), Box<dyn std::error::Error>> {
        let caps = ModelCapabilities::default();
        let ctx = test_ctx(&caps);
        let adapter = AnthropicAdapter {
            hosted_search: false,
        };
        let mut req = base_req(
            ModelVisibility::UserFacing,
            Some(CacheHints {
                cache_static_prefix: true,
                history_anchor_msg_index: Some(1),
            }),
        );
        let mut thinking_only = ConversationMessage::assistant(vec![], vec![]);
        thinking_only.provider_replay = Some(Box::new(ProviderReplay {
            protocol: ModelProtocol::Messages,
            provider: "anthropic".to_owned(),
            model: "claude-sonnet-4-6".to_owned(),
            parts: vec![json!({"type":"thinking","thinking":"plan","signature":"sig"})],
        }));
        req.messages[2] = thinking_only;

        let body = adapter.encode_request(&ctx, &req)?.body;
        assert_eq!(
            body["messages"][1]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert!(
            body["messages"][2]["content"][0]
                .get("cache_control")
                .is_none()
        );
        assert_eq!(body.to_string().matches("cache_control").count(), 2);
        Ok(())
    }

    #[test]
    fn budget_mode_expands_default_max_tokens_to_preserve_output_headroom()
    -> Result<(), Box<dyn std::error::Error>> {
        let adapter = AnthropicAdapter {
            hosted_search: false,
        };
        for mode in [ThinkingMode::Budget, ThinkingMode::InterleavedBudget] {
            let caps = ModelCapabilities {
                thinking_mode: mode,
                max_output_tokens: Some(64_000),
                ..ModelCapabilities::default()
            };
            let ctx = test_ctx(&caps);
            for (effort, budget) in [
                (ThinkingEffort::Medium, 8192),
                (ThinkingEffort::High, 16384),
                (ThinkingEffort::XHigh, 24576),
                (ThinkingEffort::Max, 32768),
            ] {
                let mut req = base_req(ModelVisibility::UserFacing, None);
                req.options.thinking_effort = Some(effort);
                let body = adapter.encode_request(&ctx, &req)?.body;
                assert_eq!(body["thinking"]["budget_tokens"], budget);
                assert_eq!(body["max_tokens"], budget + DEFAULT_MAX_TOKENS);
            }
        }
        Ok(())
    }

    #[test]
    fn budget_mode_respects_capability_and_explicit_max_tokens_caps()
    -> Result<(), Box<dyn std::error::Error>> {
        let adapter = AnthropicAdapter {
            hosted_search: false,
        };
        for mode in [ThinkingMode::Budget, ThinkingMode::InterleavedBudget] {
            let caps = ModelCapabilities {
                thinking_mode: mode,
                max_output_tokens: Some(20_000),
                ..ModelCapabilities::default()
            };
            let ctx = test_ctx(&caps);
            let mut req = base_req(ModelVisibility::UserFacing, None);
            req.options.thinking_effort = Some(ThinkingEffort::Max);
            let body = adapter.encode_request(&ctx, &req)?.body;
            assert_eq!(body["max_tokens"], 20_000);
            assert_eq!(body["thinking"]["budget_tokens"], 15_904);

            req.options.max_tokens = Some(4096);
            let body = adapter.encode_request(&ctx, &req)?.body;
            assert_eq!(body["max_tokens"], 4096);
            assert_eq!(body["thinking"]["budget_tokens"], 3072);
        }
        Ok(())
    }

    #[test]
    fn budget_mode_capped_outputs_preserve_headroom() -> Result<(), Box<dyn std::error::Error>> {
        let adapter = AnthropicAdapter {
            hosted_search: false,
        };
        for mode in [ThinkingMode::Budget, ThinkingMode::InterleavedBudget] {
            let caps = ModelCapabilities {
                thinking_mode: mode,
                max_output_tokens: Some(384_000),
                ..ModelCapabilities::default()
            };
            let ctx = test_ctx(&caps);
            for effort in [
                ThinkingEffort::High,
                ThinkingEffort::XHigh,
                ThinkingEffort::Max,
            ] {
                let mut req = base_req(ModelVisibility::UserFacing, None);
                req.options.thinking_effort = Some(effort);
                req.options.max_tokens = Some(16_384);
                let body = adapter.encode_request(&ctx, &req)?.body;
                assert_eq!(body["max_tokens"], 16_384);
                assert_eq!(body["thinking"]["budget_tokens"], 12_288);
            }

            let mut req = base_req(ModelVisibility::UserFacing, None);
            req.options.thinking_effort = Some(ThinkingEffort::Low);
            req.options.max_tokens = Some(16_384);
            let body = adapter.encode_request(&ctx, &req)?.body;
            assert_eq!(body["thinking"]["budget_tokens"], 2048);

            req.options.thinking_effort = Some(ThinkingEffort::Max);
            req.options.max_tokens = Some(1025);
            let body = adapter.encode_request(&ctx, &req)?.body;
            assert_eq!(body["max_tokens"], 1025);
            assert_eq!(body["thinking"]["budget_tokens"], MIN_THINKING_BUDGET);

            req.options.thinking_effort = None;
            req.options.max_tokens = Some(1024);
            let body = adapter.encode_request(&ctx, &req)?.body;
            assert_eq!(body["max_tokens"], 1024);
            assert!(body.get("thinking").is_none());

            req.options.thinking_effort = Some(ThinkingEffort::Low);
            assert!(adapter.encode_request(&ctx, &req).is_err());
        }
        Ok(())
    }

    #[test]
    fn already_fitting_budget_is_unchanged() -> Result<(), Box<dyn std::error::Error>> {
        let adapter = AnthropicAdapter {
            hosted_search: false,
        };
        for mode in [ThinkingMode::Budget, ThinkingMode::InterleavedBudget] {
            let caps = ModelCapabilities {
                thinking_mode: mode,
                max_output_tokens: Some(384_000),
                ..ModelCapabilities::default()
            };
            let ctx = test_ctx(&caps);
            for (effort, budget) in [
                (ThinkingEffort::Minimal, 1024),
                (ThinkingEffort::Low, 2048),
                (ThinkingEffort::Medium, 8192),
            ] {
                let mut req = base_req(ModelVisibility::UserFacing, None);
                req.options.thinking_effort = Some(effort);
                req.options.max_tokens = Some(16_384);
                let body = adapter.encode_request(&ctx, &req)?.body;
                assert_eq!(body["thinking"]["budget_tokens"], budget);
            }
        }
        Ok(())
    }

    #[test]
    fn adaptive_and_off_keep_default_max_tokens_cap() -> Result<(), Box<dyn std::error::Error>> {
        let adapter = AnthropicAdapter {
            hosted_search: false,
        };
        let adaptive_caps = ModelCapabilities {
            max_output_tokens: Some(128_000),
            ..ModelCapabilities::default()
        };
        let budget_caps = ModelCapabilities {
            thinking_mode: ThinkingMode::Budget,
            max_output_tokens: Some(64_000),
            ..ModelCapabilities::default()
        };
        for (caps, effort) in [
            (&adaptive_caps, Some(ThinkingEffort::Max)),
            (&budget_caps, Some(ThinkingEffort::Off)),
            (&budget_caps, None),
        ] {
            let mut req = base_req(ModelVisibility::UserFacing, None);
            req.options.thinking_effort = effort;
            let body = adapter.encode_request(&test_ctx(caps), &req)?.body;
            assert_eq!(body["max_tokens"], DEFAULT_MAX_TOKENS);
        }
        Ok(())
    }
}
