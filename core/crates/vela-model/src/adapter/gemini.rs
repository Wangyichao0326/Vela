//! Google Gemini `GenerateContent` request encoding.

use std::collections::HashSet;

use reqwest::Url;
use serde_json::{Map, Value, json};
use vela_protocol::contracts::config::ModelProtocol;
use vela_protocol::contracts::model::ModelGenerate;
use vela_protocol::{MessageRole, SystemError, ThinkingEffort, ThinkingMode, ToolOutcome};

use super::{
    AdapterRequestContext, EncodedRequest, NonStreamingResponse, ParsedStreamChunk,
    ProviderAdapter, gemini_decode, json_headers, replay_parts, tool_arguments_object,
};

pub(super) struct GeminiAdapter {
    pub(super) hosted_search: bool,
}

impl ProviderAdapter for GeminiAdapter {
    fn protocol(&self) -> ModelProtocol {
        ModelProtocol::GenerateContent
    }

    fn encode_request(
        &self,
        ctx: &AdapterRequestContext<'_>,
        req: &ModelGenerate,
    ) -> Result<EncodedRequest, SystemError> {
        let stream = ctx.capabilities.streaming;
        let mut headers = json_headers(stream);
        if let Some(key) = ctx.api_key {
            headers.push(("x-goog-api-key".into(), key.expose().to_owned()));
        }
        let mut body = json!({ "contents": encode_contents(ctx, req, self.hosted_search) });
        if let Some(prompt) =
            super::web_search::system_prompt(req.system_prompt.as_deref(), self.hosted_search)
        {
            body["systemInstruction"] = json!({ "parts": [{ "text": prompt }] });
        }
        let mut tools = Vec::new();
        if !req.tools.is_empty() {
            let declarations: Vec<_> = req
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "name": tool.name,
                        "description": tool.description,
                        "parametersJsonSchema": tool.parameters_schema.as_value(),
                    })
                })
                .collect();
            tools.push(json!({ "functionDeclarations": declarations }));
        }
        if self.hosted_search {
            tools.push(json!({ "googleSearch": {} }));
            body["toolConfig"] = json!({"includeServerSideToolInvocations": true});
        }
        if !tools.is_empty() {
            body["tools"] = Value::Array(tools);
        }
        let generation_config = generation_config(ctx, req);
        if !generation_config.is_empty() {
            body["generationConfig"] = Value::Object(generation_config);
        }
        Ok(EncodedRequest {
            url: generate_url(ctx)?,
            headers,
            body,
            stream,
        })
    }

    fn decode_sse_frame(
        &self,
        _event_name: Option<&str>,
        data: &str,
        state: &mut super::StreamDecodeState,
    ) -> Result<Vec<ParsedStreamChunk>, SystemError> {
        let payload: Value = serde_json::from_str(data).map_err(|error| {
            SystemError::model_provider(format!("invalid Gemini SSE payload: {error}"))
        })?;
        gemini_decode::decode_response(&payload, true, self.hosted_search, &mut state.gemini)
    }

    fn decode_non_streaming(
        &self,
        body: &Value,
        _request_seq: u64,
    ) -> Result<NonStreamingResponse, SystemError> {
        Ok(NonStreamingResponse {
            chunks: gemini_decode::decode_response(
                body,
                false,
                self.hosted_search,
                &mut gemini_decode::State::default(),
            )?,
        })
    }
}

fn generate_url(ctx: &AdapterRequestContext<'_>) -> Result<String, SystemError> {
    let stream = ctx.capabilities.streaming;
    let mut url = Url::parse(ctx.base_url).map_err(|err| {
        SystemError::model_provider_for(
            ctx.provider_name,
            format!("invalid Gemini base URL: {err}"),
        )
    })?;
    let base_path = url.path().trim_end_matches('/');
    let has_models_path = base_path.ends_with("/models");
    let has_version = matches!(
        base_path.rsplit('/').next(),
        Some("v1" | "v1beta" | "v1alpha")
    );
    let method = if stream {
        "streamGenerateContent"
    } else {
        "generateContent"
    };
    let model = ctx
        .wire_model_id
        .strip_prefix("models/")
        .unwrap_or(ctx.wire_model_id);
    {
        let mut path = url.path_segments_mut().map_err(|()| {
            SystemError::model_provider_for(ctx.provider_name, "invalid Gemini base path")
        })?;
        path.pop_if_empty();
        if !has_models_path {
            if !has_version {
                path.push("v1beta");
            }
            path.push("models");
        }
        path.push(&format!("{model}:{method}"));
    }
    if stream {
        url.query_pairs_mut().append_pair("alt", "sse");
    }
    Ok(url.into())
}

fn encode_contents(
    ctx: &AdapterRequestContext<'_>,
    req: &ModelGenerate,
    hosted: bool,
) -> Vec<Value> {
    let mut contents = Vec::with_capacity(req.messages.len());
    let mut native_ids = HashSet::new();
    for msg in &req.messages {
        let (role, parts) = match msg.role {
            MessageRole::User => {
                native_ids.clear();
                ("user", super::user::blocks(msg, super::user::Format::Gemini))
            }
            MessageRole::Assistant => {
                native_ids.clear();
                let parts = if let Some(parts) = replay_parts(msg, ctx, ModelProtocol::GenerateContent) {
                    native_ids.extend(parts.iter().filter_map(|part| part["functionCall"]["id"].as_str()));
                    parts.iter().filter(|p| hosted || (p.get("toolCall").is_none() && p.get("toolResponse").is_none())).cloned().collect()
                } else {
                    let mut parts = text_part(&msg.plain_text());
                    parts.extend(msg.tool_calls.iter().map(|call| json!({
                        "functionCall": { "name": call.name, "args": tool_arguments_object(&call.arguments) }
                    })));
                    parts
                };
                ("model", parts)
            }
            MessageRole::Tool => ("user", msg.tool_results.iter().map(|result| {
                let response = match &result.outcome {
                    ToolOutcome::Success { content, .. } => json!({ "output": content }),
                    ToolOutcome::Error { code, message, retryable, .. } =>
                        json!({ "error": { "code": code.to_string(), "message": message, "retryable": retryable } }),
                };
                let mut part = json!({ "name": result.tool_name, "response": response });
                if native_ids.contains(result.tool_call_id.as_str()) {
                    part["id"] = json!(result.tool_call_id.as_str());
                }
                json!({ "functionResponse": part })
            }).collect()),
        };
        if !parts.is_empty() {
            contents.push(json!({ "role": role, "parts": parts }));
        }
    }
    contents
}

fn text_part(text: &str) -> Vec<Value> {
    if text.is_empty() {
        Vec::new()
    } else {
        vec![json!({ "text": text })]
    }
}

fn generation_config(ctx: &AdapterRequestContext<'_>, req: &ModelGenerate) -> Map<String, Value> {
    let options = &req.options;
    let mut config = Map::new();
    if let Some(temperature) = options.temperature {
        config.insert("temperature".into(), json!(temperature));
    }
    if let Some(top_p) = options.top_p {
        config.insert("topP".into(), json!(top_p));
    }
    if let Some(max_tokens) = options.max_tokens {
        config.insert("maxOutputTokens".into(), json!(max_tokens));
    }
    if !options.stop_sequences.is_empty() {
        config.insert("stopSequences".into(), json!(options.stop_sequences));
    }
    if let Some(effort) = options.thinking_effort {
        config.insert(
            "thinkingConfig".into(),
            thinking_config(ctx.capabilities.thinking_mode, effort),
        );
    } else if ctx.capabilities.thinking.supported {
        config.insert("thinkingConfig".into(), json!({ "includeThoughts": true }));
    }
    config
}

fn thinking_config(mode: ThinkingMode, effort: ThinkingEffort) -> Value {
    let (level, budget) = match effort {
        ThinkingEffort::Off if mode == ThinkingMode::BinaryLevel => {
            return json!({ "thinkingLevel": "MINIMAL" });
        }
        ThinkingEffort::Off => return json!({ "thinkingBudget": 0 }),
        ThinkingEffort::Minimal => ("MINIMAL", 512),
        ThinkingEffort::Low => ("LOW", 1024),
        ThinkingEffort::Medium => ("MEDIUM", 8192),
        ThinkingEffort::High => ("HIGH", 16384),
        ThinkingEffort::XHigh | ThinkingEffort::Max => ("XHIGH", 24576),
    };
    if mode == ThinkingMode::Budget {
        json!({ "includeThoughts": true, "thinkingBudget": budget })
    } else {
        json!({ "includeThoughts": true, "thinkingLevel": level })
    }
}
