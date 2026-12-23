//! `OpenAI` Chat Completions (`/v1/chat/completions`) response and SSE decoding.

use serde::Deserialize;
use serde_json::Value as JsonValue;
use vela_protocol::{FinishReason, SystemError, TokenUsage};

use crate::adapter::{
    NonStreamingResponse, ParsedStreamChunk, ReplayDelta, ToolCallDeltaChunk, web_search,
};

pub(super) fn decode_sse_frame(
    data: &str,
    hosted_search: bool,
) -> Result<Vec<ParsedStreamChunk>, SystemError> {
    let trimmed = data.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return Ok(Vec::new());
    }

    let raw: RawChatStreamChunk = serde_json::from_str(trimmed).map_err(|err| {
        SystemError::model_provider(format!("failed to decode OpenAI SSE JSON chunk: {err}"))
    })?;
    if let Some(err) = raw.error {
        return Err(SystemError::model_provider(format_upstream_error(err)));
    }

    let mut out = Vec::new();
    if let Some(id) = raw.id {
        out.push(ParsedStreamChunk::ResponseId(id));
    }
    if let Some(usage) = raw.usage {
        out.push(ParsedStreamChunk::Usage(map_usage(usage)));
    }
    if let Some(choice) = raw.choices.into_iter().next() {
        let web_search = collect_delta_chunks(choice.delta, &mut out);
        if hosted_search {
            if let Some(event) = choice.server_tool_event {
                match event["type"].as_str() {
                    Some("step_reasoning_done") => {
                        out.push(ParsedStreamChunk::Replay(ReplayDelta::ThinkingBoundary));
                    }
                    Some("call_started") => {
                        web_search::collect_web_search(&event["call"], true, &mut out);
                    }
                    Some("call_completed") => {
                        web_search::collect_web_search(&event["call"], false, &mut out);
                    }
                    _ => {}
                }
            }
            collect_deepseek_search_output(web_search, &mut out);
        }
        if let Some(reason) = choice.finish_reason {
            out.push(ParsedStreamChunk::FinishReason(normalize_finish_reason(
                &reason,
            )));
        }
    }
    Ok(out)
}

pub(super) fn decode_non_streaming(
    body: &JsonValue,
    hosted_search: bool,
) -> Result<NonStreamingResponse, SystemError> {
    let raw: RawChatCompletionResponse = serde_json::from_value(body.clone()).map_err(|err| {
        SystemError::model_provider(format!(
            "failed to decode OpenAI non-streaming response: {err}"
        ))
    })?;
    if let Some(err) = raw.error {
        return Err(SystemError::model_provider(format_upstream_error(err)));
    }

    let mut chunks = Vec::new();
    if let Some(id) = raw.id {
        chunks.push(ParsedStreamChunk::ResponseId(id));
    }
    if let Some(choice) = raw.choices.into_iter().next() {
        let web_search = collect_non_stream_message(choice.message, &mut chunks);
        if hosted_search {
            collect_deepseek_search_output(web_search, &mut chunks);
        }
        if let Some(reason) = choice.finish_reason {
            chunks.push(ParsedStreamChunk::FinishReason(normalize_finish_reason(
                &reason,
            )));
        }
    }
    if let Some(usage) = raw.usage {
        chunks.push(ParsedStreamChunk::Usage(map_usage(usage)));
    }
    Ok(NonStreamingResponse { chunks })
}

fn collect_delta_chunks(delta: RawStreamDelta, out: &mut Vec<ParsedStreamChunk>) -> RawWebSearch {
    if let Some(reasoning) = delta.reasoning_content.or(delta.reasoning)
        && !reasoning.is_empty()
    {
        out.push(ParsedStreamChunk::ThinkingDelta(reasoning));
    }
    if let Some(content) = delta.content
        && !content.is_empty()
    {
        out.push(ParsedStreamChunk::TextDelta(content));
    }
    for call in delta.tool_calls {
        let (name, arguments_delta) = match call.function {
            Some(func) => (func.name, func.arguments.unwrap_or_default()),
            None => (None, String::new()),
        };
        out.push(ParsedStreamChunk::ToolCallDelta(ToolCallDeltaChunk {
            index: call.index,
            id: call.id,
            name,
            arguments_delta,
        }));
    }
    delta.web_search
}

fn collect_non_stream_message(
    message: RawCompletionMessage,
    out: &mut Vec<ParsedStreamChunk>,
) -> RawWebSearch {
    if let Some(reasoning) = message.reasoning_content.or(message.reasoning)
        && !reasoning.is_empty()
    {
        out.push(ParsedStreamChunk::ThinkingDelta(reasoning));
    }
    if let Some(content) = message.content
        && !content.is_empty()
    {
        out.push(ParsedStreamChunk::TextDelta(content));
    }
    for (index, call) in message.tool_calls.into_iter().enumerate() {
        let (name, arguments_delta) = match call.function {
            Some(func) => (func.name, func.arguments.unwrap_or_default()),
            None => (None, String::new()),
        };
        out.push(ParsedStreamChunk::ToolCallDelta(ToolCallDeltaChunk {
            index,
            id: call.id,
            name,
            arguments_delta,
        }));
    }
    message.web_search
}

fn collect_deepseek_search_output(web_search: RawWebSearch, out: &mut Vec<ParsedStreamChunk>) {
    let calls = web_search
        .server_tool_calls
        .filter(|calls| calls.as_array().is_some_and(|calls| !calls.is_empty()));
    for call in calls
        .iter()
        .filter_map(JsonValue::as_array)
        .flatten()
        .filter_map(|step| step["calls"].as_array())
        .flatten()
    {
        web_search::collect_web_search(call, false, out);
    }
    out.extend(
        web_search
            .annotations
            .iter()
            .filter_map(JsonValue::as_array)
            .flatten()
            .filter_map(|a| web_search::annotation(a, 0)),
    );
    if let Some(calls) = calls {
        out.push(ParsedStreamChunk::Replay(ReplayDelta::Snapshot {
            part: serde_json::json!({"server_tool_calls": calls}),
            thinking_field: "reasoning_content",
        }));
    }
}

fn normalize_finish_reason(raw: &str) -> FinishReason {
    match raw {
        "stop" => FinishReason::Stop,
        "tool_calls" | "function_call" => FinishReason::ToolCalls,
        "length" => FinishReason::Length,
        "content_filter" => FinishReason::ContentFilter,
        other => FinishReason::Other(other.to_owned()),
    }
}

fn map_usage(raw: RawUsage) -> TokenUsage {
    TokenUsage {
        input_tokens: raw.prompt_tokens.unwrap_or(0),
        output_tokens: raw.completion_tokens.unwrap_or(0),
        cached_tokens: raw.prompt_tokens_details.and_then(|d| d.cached_tokens),
        cache_write_tokens: None,
        reasoning_tokens: raw
            .completion_tokens_details
            .and_then(|d| d.reasoning_tokens),
    }
}

fn format_upstream_error(err: RawUpstreamError) -> String {
    match (err.code, err.message) {
        (Some(code), Some(msg)) => format!("upstream error ({code}): {msg}"),
        (None, Some(msg)) => format!("upstream error: {msg}"),
        (Some(code), None) => format!("upstream error ({code})"),
        (None, None) => "upstream error".to_owned(),
    }
}

#[derive(Debug, Deserialize)]
struct RawChatStreamChunk {
    id: Option<String>,
    #[serde(default)]
    choices: Vec<RawStreamChoice>,
    usage: Option<RawUsage>,
    error: Option<RawUpstreamError>,
}

#[derive(Debug, Deserialize)]
struct RawStreamChoice {
    #[serde(default)]
    delta: RawStreamDelta,
    finish_reason: Option<String>,
    server_tool_event: Option<JsonValue>,
}

#[derive(Debug, Default, Deserialize)]
struct RawStreamDelta {
    content: Option<String>,
    reasoning_content: Option<String>,
    reasoning: Option<String>,
    #[serde(default)]
    tool_calls: Vec<RawDeltaToolCall>,
    #[serde(flatten)]
    web_search: RawWebSearch,
}

#[derive(Debug, Deserialize)]
struct RawDeltaToolCall {
    #[serde(default)]
    index: usize,
    id: Option<String>,
    function: Option<RawDeltaFunction>,
}

#[derive(Debug, Deserialize)]
struct RawDeltaFunction {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawChatCompletionResponse {
    id: Option<String>,
    #[serde(default)]
    choices: Vec<RawCompletionChoice>,
    usage: Option<RawUsage>,
    error: Option<RawUpstreamError>,
}

#[derive(Debug, Deserialize)]
struct RawCompletionChoice {
    message: RawCompletionMessage,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawCompletionMessage {
    content: Option<String>,
    reasoning_content: Option<String>,
    reasoning: Option<String>,
    #[serde(default)]
    tool_calls: Vec<RawCompletionToolCall>,
    #[serde(flatten)]
    web_search: RawWebSearch,
}

#[derive(Debug, Default, Deserialize)]
struct RawWebSearch {
    server_tool_calls: Option<JsonValue>,
    annotations: Option<JsonValue>,
}

#[derive(Debug, Deserialize)]
struct RawCompletionToolCall {
    id: Option<String>,
    function: Option<RawDeltaFunction>,
}

#[derive(Debug, Deserialize)]
struct RawUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    prompt_tokens_details: Option<RawPromptTokensDetails>,
    completion_tokens_details: Option<RawCompletionTokensDetails>,
}

#[derive(Debug, Deserialize)]
struct RawPromptTokensDetails {
    cached_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RawCompletionTokensDetails {
    reasoning_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RawUpstreamError {
    message: Option<String>,
    code: Option<JsonValue>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio_util::sync::CancellationToken;
    use vela_protocol::contracts::config::{ModelProtocol, ProtocolDialect};
    use vela_protocol::contracts::model::ModelGenerate;
    use vela_protocol::{
        ConversationMessage, FinishReason, ModelCapabilities, ModelOptions, ModelVisibility,
        TokenUsage, ToolArguments,
    };

    use crate::adapter::accumulator::{CollectSink, StreamAccumulator};
    use crate::adapter::{AdapterRequestContext, ProviderAdapter};

    use super::*;

    #[test]
    fn decodes_streaming_chunks_and_preserves_malformed_tool_args()
    -> Result<(), Box<dyn std::error::Error>> {
        let frames = [
            r#"{"id":"chatcmpl-1","choices":[{"delta":{"reasoning_content":"think "}}]}"#,
            r#"{"id":"chatcmpl-1","choices":[{"delta":{"content":"hello "}}]}"#,
            r#"{"id":"chatcmpl-1","choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"shell","arguments":"{\"cmd\":"}}]}}]}"#,
            r#"{"id":"chatcmpl-1","choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"ls"}}]},"finish_reason":"tool_calls"}]}"#,
            r#"{"id":"chatcmpl-1","choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5,"prompt_tokens_details":{"cached_tokens":4},"completion_tokens_details":{"reasoning_tokens":2}}}"#,
            "[DONE]",
        ];

        let mut acc = StreamAccumulator::default();
        let mut sink = CollectSink::default();
        for frame in frames {
            let chunks = decode_sse_frame(frame, false)?;
            for chunk in chunks {
                acc.apply_chunk(chunk, 1, &mut sink);
            }
        }

        assert!(acc.has_emitted_delta());
        assert_eq!(sink.thinkings, vec!["think "]);
        assert_eq!(sink.texts, vec!["hello "]);
        assert_eq!(sink.tools.len(), 2);

        let reply = acc.finalize(
            "openai".to_owned(),
            "gpt",
            vela_protocol::contracts::config::ModelProtocol::ChatCompletions,
        )?;
        let expected_usage = TokenUsage {
            input_tokens: 10,
            output_tokens: 5,
            cached_tokens: Some(4),
            cache_write_tokens: None,
            reasoning_tokens: Some(2),
        };
        assert_eq!(reply.finish_reason, FinishReason::ToolCalls);
        assert_eq!(reply.response_id.as_deref(), Some("chatcmpl-1"));
        assert_eq!(reply.usage, expected_usage);
        assert_eq!(reply.assistant_message.tool_calls.len(), 1);
        let malformed_raw = match &reply.assistant_message.tool_calls[0].arguments {
            ToolArguments::Malformed { raw, .. } => raw.as_str(),
            ToolArguments::Valid(_) => return Err("expected malformed tool arguments".into()),
        };
        assert_eq!(malformed_raw, "{\"cmd\":\"ls");
        Ok(())
    }

    fn hosted_search_result() -> (JsonValue, JsonValue) {
        let calls = json!([{
            "index": 0,
            "reasoning_content": "查找资料。",
            "calls": [{
                "index": 0, "type": "deepseek_web_search", "kind": "deep_search",
                "id": "srvtoolu_1", "action": { "type": "open_page", "url": "https://example.com/a" },
                "status": "completed", "signature": "opaque"
            }]
        }]);
        let annotation = json!({
            "type": "url_citation",
            "url_citation": { "url": "https://example.com/a", "start_index": 0, "end_index": 3 }
        });
        let annotations = json!([annotation, annotation, {
            "type": "url_citation", "url_citation": { "url": "javascript:example" }
        }]);
        (calls, annotations)
    }

    #[test]
    fn disabled_search_ignores_server_tool_events_and_citations() -> Result<(), SystemError> {
        let (calls, annotations) = hosted_search_result();
        let payload = json!({"server_tool_calls": calls, "annotations": annotations});
        let body = json!({"choices": [{"delta": payload, "message": payload,
            "server_tool_event": {"type": "step_reasoning_done"}}]});
        assert_eq!(decode_sse_frame(&body.to_string(), false)?, []);
        assert_eq!(decode_non_streaming(&body, false)?.chunks, []);
        Ok(())
    }

    #[test]
    fn chat_search_tracks_parallel_calls_without_executing_local_tools() -> Result<(), SystemError>
    {
        use vela_protocol::WebSearchStatus;
        let mut acc = StreamAccumulator::default();
        let mut sink = CollectSink::default();
        let first = json!({"id":"a", "action":{"type":"search","queries":["rust", "cargo"]}});
        let second = json!({"id":"b", "action":{"type":"find_in_page","url":"https://example.org","pattern":"build"}});
        for event in [
            json!({"type":"call_started","call":first}),
            json!({"type":"call_started","call":second}),
            json!({"type":"call_completed","call":{"id":"b","status":"failed"}}),
            json!({"type":"call_completed","call":{"id":"a","status":"completed"}}),
        ] {
            let frame = json!({"choices":[{"server_tool_event":event}]}).to_string();
            assert_eq!(decode_sse_frame(&frame, false)?, []);
            for chunk in decode_sse_frame(&frame, true)? {
                acc.apply_chunk(chunk, 2, &mut sink);
            }
            assert!(acc.has_emitted_delta());
        }
        assert_eq!(sink.searches.len(), 4);
        assert!(sink.searches.iter().all(|e| e.attempt == 2));
        assert_eq!(sink.searches[0].call.status, WebSearchStatus::Running);
        assert_eq!(sink.tools, []);
        let message = acc
            .finalize("test".into(), "test", ModelProtocol::ChatCompletions)?
            .assistant_message;
        check_parallel_searches(&message);
        Ok(())
    }

    fn check_parallel_searches(message: &ConversationMessage) {
        use vela_protocol::{WebSearchAction, WebSearchStatus};
        assert_eq!(message.parts, []);
        assert_eq!(message.tool_calls, []);
        assert_eq!(message.web_searches.len(), 2);
        assert_eq!(message.web_searches[0].status, WebSearchStatus::Completed);
        assert_eq!(
            message.web_searches[0].action,
            WebSearchAction::Search(vec!["rust".into(), "cargo".into()])
        );
        assert_eq!(message.web_searches[1].status, WebSearchStatus::Failed);
        assert!(
            matches!(&message.web_searches[1].action, WebSearchAction::FindInPage {pattern, ..} if pattern == "build")
        );
    }

    #[test]
    fn deepseek_search_extracts_sources_and_replays_native_calls()
    -> Result<(), Box<dyn std::error::Error>> {
        let (calls, annotations) = hosted_search_result();
        let dialect = ProtocolDialect::DeepSeek;
        let ctx = AdapterRequestContext {
            provider_name: "deepseek",
            wire_model_id: "future-chat",
            base_url: "https://api.deepseek.com",
            api_key: None,
            capabilities: &ModelCapabilities {
                hosted_web_search: true,
                ..ModelCapabilities::default()
            },
        };
        let adapter = crate::adapter::openai_chat::ChatAdapter {
            dialect,
            hosted_search: true,
        };
        let frames = [
            json!({ "choices": [{ "delta": { "reasoning_content": "查找资料。" } }] }),
            json!({ "choices": [{ "delta": {}, "server_tool_event": { "type": "step_reasoning_done", "step": 0 } }] }),
            json!({ "choices": [{ "delta": { "reasoning_content": "资料齐了。", "content": "这是结果。" } }] }),
            json!({ "choices": [{ "delta": { "server_tool_calls": calls } }] }),
            json!({ "choices": [{ "delta": { "annotations": annotations }, "finish_reason": "stop" }] }),
        ];
        let non_streaming = json!({ "choices": [{ "message": {
            "reasoning_content": "资料齐了。", "content": "这是结果。",
            "server_tool_calls": calls, "annotations": annotations
        }, "finish_reason": "stop" }] });
        let mut state = crate::StreamDecodeState::default();
        let streamed = frames.iter().try_fold(Vec::new(), |mut chunks, frame| {
            chunks.extend(adapter.decode_sse_frame(None, &frame.to_string(), &mut state)?);
            Ok::<_, SystemError>(chunks)
        })?;

        for chunks in [
            streamed,
            adapter.decode_non_streaming(&non_streaming, 1)?.chunks,
        ] {
            let mut acc = StreamAccumulator::default();
            let mut sink = CollectSink::default();
            for chunk in chunks {
                acc.apply_chunk(chunk, 1, &mut sink);
            }
            let reply = acc.finalize("deepseek".to_owned(), "future-chat", adapter.protocol())?;
            check_sources(&reply.assistant_message, &sink);

            let req = ModelGenerate {
                model_id: "future-chat".to_owned(),
                expected_config_revision: 1,
                system_prompt: None,
                messages: vec![
                    reply.assistant_message,
                    ConversationMessage::user_text("然后呢？"),
                ],
                tools: vec![],
                cache_hints: None,
                allow_hosted_web_search: true,
                visibility: ModelVisibility::UserFacing,
                options: ModelOptions::default(),
                cancellation: CancellationToken::new(),
            };
            let body = adapter.encode_request(&ctx, &req)?.body;
            assert_eq!(body["messages"][1]["content"], "这是结果。");
            assert_eq!(body["messages"][1]["reasoning_content"], "资料齐了。");
            assert_eq!(body["messages"][1]["server_tool_calls"], calls);

            let other = AdapterRequestContext {
                provider_name: "other",
                ..ctx
            };
            let body = adapter.encode_request(&other, &req)?.body;
            assert!(body["messages"][1].get("server_tool_calls").is_none());
        }
        Ok(())
    }

    fn check_sources(msg: &ConversationMessage, sink: &CollectSink) {
        let display = "这是结果。";
        assert_eq!(msg.citations.len(), 1);
        assert_eq!(msg.citations[0].spans.first(), Some(&(0..9)));
        assert_eq!(msg.citations[0].url, "https://example.com/a");
        assert_eq!(msg.plain_text(), display);
        assert_eq!(sink.texts.concat(), display);
        assert_eq!(sink.searches.len(), 1);
        assert_eq!(
            sink.searches[0].call.action,
            vela_protocol::WebSearchAction::OpenPage("https://example.com/a".into())
        );
        assert_eq!(sink.tools.len(), 0);
        assert_eq!(msg.tool_calls.len(), 0);
    }
}
