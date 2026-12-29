//! Anthropic Messages request encoding.

use serde_json::{Value, json};
use vela_protocol::contracts::config::ModelProtocol;
use vela_protocol::contracts::model::ModelGenerate;
use vela_protocol::{MessageRole, SystemError, ThinkingEffort, ThinkingMode, ToolOutcome};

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
        let max_tokens = req.options.max_tokens.unwrap_or_else(|| {
            ctx.capabilities
                .max_output_tokens
                .map_or(8192, |limit| limit.min(8192))
        });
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
        if Some(index) == anchor
            && let Some(block) = content.iter_mut().rev().find(|block| {
                matches!(
                    block["type"].as_str(),
                    Some("text" | "tool_use" | "tool_result")
                )
            })
        {
            cache_breakpoint(block);
        }
        messages.push(json!({ "role": role, "content": content }));
    }
    messages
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
    let (level, budget): (&str, u32) = match effort {
        ThinkingEffort::Off => {
            body["thinking"] = json!({ "type": "disabled" });
            return Ok(());
        }
        ThinkingEffort::Minimal => ("low", 1024),
        ThinkingEffort::Low => ("low", 2048),
        ThinkingEffort::Medium => ("medium", 8192),
        ThinkingEffort::High => ("high", 16384),
        ThinkingEffort::XHigh => ("xhigh", 24576),
        ThinkingEffort::Max => ("max", 32768),
    };
    let mode = ctx.capabilities.thinking_mode;
    if matches!(mode, ThinkingMode::Budget | ThinkingMode::InterleavedBudget) {
        if max_tokens <= 1024 {
            return Err(SystemError::model_provider_for(
                ctx.provider_name,
                "Claude extended thinking requires max_tokens greater than 1024",
            ));
        }
        body["thinking"] =
            json!({ "type": "enabled", "budget_tokens": budget.min(max_tokens - 1) });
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
