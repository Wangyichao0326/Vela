//! `OpenAI` Responses (`/v1/responses`) SSE and non-streaming response decoding.

use serde::Deserialize;
use serde_json::Value as JsonValue;
use vela_protocol::contracts::config::ProtocolDialect;
use vela_protocol::{
    FinishReason, SystemError, TokenUsage, WebSearchAction, WebSearchCall, WebSearchStatus,
};

use crate::adapter::{
    NonStreamingResponse, ParsedStreamChunk, ReplayDelta, ToolCallDeltaChunk, web_search,
};

#[derive(Default)]
pub(super) struct State {
    text_chars: usize,
    part_offsets: std::collections::BTreeMap<(usize, usize), usize>,
}

impl State {
    fn record_part(&mut self, event: &RawResponsesStreamEvent) {
        if let Some(delta) = &event.delta {
            self.part_offsets
                .entry(event.part())
                .or_insert(self.text_chars);
            self.text_chars += delta.chars().count();
        }
    }

    fn annotation(&self, event: &RawResponsesStreamEvent) -> Option<ParsedStreamChunk> {
        let offset = self
            .part_offsets
            .get(&event.part())
            .copied()
            .unwrap_or(self.text_chars);
        web_search::annotation(event.annotation.as_ref()?, offset)
    }
}

impl RawResponsesStreamEvent {
    fn part(&self) -> (usize, usize) {
        (
            self.output_index.unwrap_or_default(),
            self.content_index.unwrap_or_default(),
        )
    }
}

pub(super) fn decode_sse_frame(
    event_name: Option<&str>,
    data: &str,
    dialect: ProtocolDialect,
    hosted_search: bool,
    state: &mut State,
) -> Result<Vec<ParsedStreamChunk>, SystemError> {
    let trimmed = data.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return Ok(Vec::new());
    }

    let raw: RawResponsesStreamEvent = serde_json::from_str(trimmed).map_err(|err| {
        SystemError::model_provider(format!(
            "failed to decode OpenAI Responses SSE JSON chunk: {err}"
        ))
    })?;

    let kind = raw.event_type.as_deref().or(event_name).unwrap_or_default();

    let mut out = Vec::new();
    match kind {
        "response.created" => {
            if let Some(id) = raw.response.and_then(|r| r.id) {
                out.push(ParsedStreamChunk::ResponseId(id));
            }
        }
        "response.output_text.delta" => {
            if hosted_search {
                state.record_part(&raw);
            }
            push_text_delta(raw.delta, &mut out);
        }
        "response.output_text.annotation.added" if hosted_search => {
            out.extend(state.annotation(&raw));
        }
        "response.reasoning_summary_text.delta"
        | "response.reasoning_text.delta"
        | "response.reasoning.delta" => push_thinking_delta(raw.delta, &mut out),
        "response.web_search_call.in_progress"
        | "response.web_search_call.searching"
        | "response.web_search_call.completed"
            if hosted_search =>
        {
            push_search_status(raw.item_id, kind, &mut out);
        }
        "response.output_item.added" | "response.output_item.done" => {
            if let Some(item) = raw.item {
                let added = kind == "response.output_item.added";
                if hosted_search && item["type"] == "web_search_call" {
                    web_search::collect_web_search(&item, added, &mut out);
                } else if added && item["type"] == "function_call" {
                    out.push(ParsedStreamChunk::ToolCallDelta(function_call(
                        raw.output_index.unwrap_or(0),
                        parse_output_item(&item)?,
                    )));
                }
            }
        }
        "response.function_call_arguments.delta" => {
            handle_fn_args_delta(raw.output_index, raw.item_id, raw.delta, &mut out);
        }
        "response.completed" | "response.incomplete" => {
            handle_terminal_response(raw.response, dialect, hosted_search, &mut out)?;
            out.push(ParsedStreamChunk::StreamEnd);
        }
        "response.failed" => {
            let msg = raw.response.and_then(|r| r.error).map_or_else(
                || "OpenAI Responses stream failed".to_owned(),
                format_resp_error,
            );
            return Err(SystemError::model_provider(msg));
        }
        "error" => {
            let msg = raw.error.map_or_else(
                || "OpenAI Responses stream error".to_owned(),
                format_resp_error,
            );
            return Err(SystemError::model_provider(msg));
        }
        _ => {}
    }

    Ok(out)
}

fn push_search_status(item_id: Option<String>, kind: &str, out: &mut Vec<ParsedStreamChunk>) {
    if let Some(id) = item_id.filter(|id| !id.is_empty()) {
        out.push(ParsedStreamChunk::WebSearch(WebSearchCall {
            id,
            action: WebSearchAction::Search(Vec::new()),
            status: if kind == "response.web_search_call.completed" {
                WebSearchStatus::Completed
            } else {
                WebSearchStatus::Running
            },
        }));
    }
}

pub(super) fn decode_non_streaming(
    body: &JsonValue,
    dialect: ProtocolDialect,
    hosted_search: bool,
) -> Result<NonStreamingResponse, SystemError> {
    let raw: RawResponseObject = serde_json::from_value(body.clone()).map_err(|err| {
        SystemError::model_provider(format!(
            "failed to decode OpenAI Responses non-streaming JSON: {err}"
        ))
    })?;
    if let Some(err) = raw.error {
        return Err(SystemError::model_provider(format_resp_error(err)));
    }

    let mut chunks = Vec::new();
    if let Some(id) = raw.id {
        chunks.push(ParsedStreamChunk::ResponseId(id));
    }

    let mut has_tool_call = false;
    for (idx, item) in raw.output.iter().enumerate() {
        has_tool_call |= collect_output_item(idx, parse_output_item(item)?, &mut chunks);
    }
    collect_output_metadata(raw.output, dialect, hosted_search, &mut chunks);
    if let Some(usage) = raw.usage {
        chunks.push(ParsedStreamChunk::Usage(map_usage(usage)));
    }
    let finish = map_finish_reason(
        raw.status.as_deref(),
        raw.incomplete_details.and_then(|d| d.reason).as_deref(),
        has_tool_call,
    );
    chunks.push(ParsedStreamChunk::FinishReason(finish));

    Ok(NonStreamingResponse { chunks })
}

fn push_text_delta(delta: Option<String>, out: &mut Vec<ParsedStreamChunk>) {
    if let Some(text) = delta
        && !text.is_empty()
    {
        out.push(ParsedStreamChunk::TextDelta(text));
    }
}

fn push_thinking_delta(delta: Option<String>, out: &mut Vec<ParsedStreamChunk>) {
    if let Some(text) = delta
        && !text.is_empty()
    {
        out.push(ParsedStreamChunk::ThinkingDelta(text));
    }
}

fn handle_fn_args_delta(
    output_index: Option<usize>,
    item_id: Option<String>,
    delta: Option<String>,
    out: &mut Vec<ParsedStreamChunk>,
) {
    let Some(args) = delta else {
        return;
    };
    out.push(ParsedStreamChunk::ToolCallDelta(ToolCallDeltaChunk {
        index: output_index.unwrap_or(0),
        id: item_id.filter(|id| id.starts_with("call_")),
        name: None,
        arguments_delta: args,
    }));
}

fn handle_terminal_response(
    response: Option<RawResponseObject>,
    dialect: ProtocolDialect,
    hosted_search: bool,
    out: &mut Vec<ParsedStreamChunk>,
) -> Result<(), SystemError> {
    let Some(resp) = response else {
        out.push(ParsedStreamChunk::FinishReason(FinishReason::Stop));
        return Ok(());
    };
    if let Some(err) = resp.error {
        return Err(SystemError::model_provider(format_resp_error(err)));
    }
    if let Some(id) = resp.id {
        out.push(ParsedStreamChunk::ResponseId(id));
    }
    if let Some(usage) = resp.usage {
        out.push(ParsedStreamChunk::Usage(map_usage(usage)));
    }

    let has_tool_call = resp
        .output
        .iter()
        .any(|item| item["type"] == "function_call");
    // Some endpoints only echo call IDs here. Keep streamed arguments in that case.
    for (index, item) in resp.output.iter().enumerate() {
        if item["type"] == "function_call"
            && item["name"].is_string()
            && item["arguments"].is_string()
        {
            out.push(ParsedStreamChunk::ToolCallSnapshot(function_call(
                index,
                parse_output_item(item)?,
            )));
        }
    }
    collect_output_metadata(resp.output, dialect, hosted_search, out);
    let finish = map_finish_reason(
        resp.status.as_deref(),
        resp.incomplete_details.and_then(|d| d.reason).as_deref(),
        has_tool_call,
    );
    out.push(ParsedStreamChunk::FinishReason(finish));
    Ok(())
}

fn parse_output_item(item: &JsonValue) -> Result<RawOutputItem, SystemError> {
    RawOutputItem::deserialize(item).map_err(|err| {
        SystemError::model_provider(format!("failed to decode Responses output item: {err}"))
    })
}

fn function_call(index: usize, item: RawOutputItem) -> ToolCallDeltaChunk {
    ToolCallDeltaChunk {
        index,
        id: item.call_id.or(item.id),
        name: item.name,
        arguments_delta: item.arguments.unwrap_or_default(),
    }
}

fn collect_output_metadata(
    items: Vec<JsonValue>,
    dialect: ProtocolDialect,
    hosted_search: bool,
    out: &mut Vec<ParsedStreamChunk>,
) {
    if hosted_search {
        collect_search_output(&items, out);
    }
    if dialect == ProtocolDialect::DeepSeek {
        let replay = items.into_iter().filter(|item| {
            matches!(
                item["type"].as_str(),
                Some("reasoning" | "message" | "function_call")
            ) || (hosted_search && item["type"] == "web_search_call")
        });
        out.extend(replay.map(|item| ParsedStreamChunk::Replay(ReplayDelta::Append(item))));
    }
}

fn collect_search_output(items: &[JsonValue], out: &mut Vec<ParsedStreamChunk>) {
    for item in items
        .iter()
        .filter(|item| item["type"] == "web_search_call")
    {
        web_search::collect_web_search(item, false, out);
    }
    let mut offset = 0;
    for part in items
        .iter()
        .filter(|item| item["type"] == "message")
        .filter_map(|msg| msg["content"].as_array())
        .flatten()
    {
        if let Some(annotations) = part["annotations"].as_array() {
            out.extend(
                annotations
                    .iter()
                    .filter_map(|a| web_search::annotation(a, offset)),
            );
        }
        offset += part["text"].as_str().map_or(0, |text| text.chars().count());
    }
}

fn collect_output_item(
    index: usize,
    item: RawOutputItem,
    out: &mut Vec<ParsedStreamChunk>,
) -> bool {
    match item.item_type.as_deref() {
        Some("reasoning") => {
            for part in item.summary.into_iter().chain(item.content) {
                if let Some(text) = part.text
                    && !text.is_empty()
                {
                    out.push(ParsedStreamChunk::ThinkingDelta(text));
                }
            }
            false
        }
        Some("message") => {
            for part in item.content {
                if let Some(text) = part.text
                    && !text.is_empty()
                {
                    out.push(ParsedStreamChunk::TextDelta(text));
                }
            }
            false
        }
        Some("function_call") => {
            out.push(ParsedStreamChunk::ToolCallDelta(function_call(index, item)));
            true
        }
        _ => false,
    }
}

fn map_finish_reason(
    status: Option<&str>,
    incomplete_reason: Option<&str>,
    has_tool_call: bool,
) -> FinishReason {
    match status {
        Some("incomplete") => match incomplete_reason {
            Some("max_output_tokens" | "max_tokens") | None => FinishReason::Length,
            Some("content_filter") => FinishReason::ContentFilter,
            Some(other) => FinishReason::Other(other.to_owned()),
        },
        _ if has_tool_call => FinishReason::ToolCalls,
        _ => FinishReason::Stop,
    }
}

fn map_usage(raw: RawResponsesUsage) -> TokenUsage {
    TokenUsage {
        input_tokens: raw.input_tokens.unwrap_or(0),
        output_tokens: raw.output_tokens.unwrap_or(0),
        cached_tokens: raw.input_tokens_details.and_then(|d| d.cached_tokens),
        cache_write_tokens: None,
        reasoning_tokens: raw.output_tokens_details.and_then(|d| d.reasoning_tokens),
    }
}

fn format_resp_error(err: RawResponsesError) -> String {
    match (err.code, err.message) {
        (Some(code), Some(msg)) => format!("upstream error ({code}): {msg}"),
        (None, Some(msg)) => format!("upstream error: {msg}"),
        (Some(code), None) => format!("upstream error ({code})"),
        (None, None) => "upstream error".to_owned(),
    }
}

#[derive(Debug, Deserialize)]
struct RawResponsesStreamEvent {
    #[serde(rename = "type")]
    event_type: Option<String>,
    output_index: Option<usize>,
    content_index: Option<usize>,
    item_id: Option<String>,
    delta: Option<String>,
    item: Option<JsonValue>,
    annotation: Option<JsonValue>,
    response: Option<RawResponseObject>,
    error: Option<RawResponsesError>,
}

#[derive(Debug, Deserialize)]
struct RawResponseObject {
    id: Option<String>,
    status: Option<String>,
    #[serde(default)]
    output: Vec<JsonValue>,
    usage: Option<RawResponsesUsage>,
    incomplete_details: Option<RawIncompleteDetails>,
    error: Option<RawResponsesError>,
}

#[derive(Debug, Deserialize)]
struct RawIncompleteDetails {
    reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawOutputItem {
    #[serde(rename = "type")]
    item_type: Option<String>,
    id: Option<String>,
    call_id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
    #[serde(default)]
    content: Vec<RawTextPart>,
    #[serde(default)]
    summary: Vec<RawTextPart>,
}

#[derive(Debug, Deserialize)]
struct RawTextPart {
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawResponsesUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    input_tokens_details: Option<RawInputTokensDetails>,
    output_tokens_details: Option<RawOutputTokensDetails>,
}

#[derive(Debug, Deserialize)]
struct RawInputTokensDetails {
    cached_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RawOutputTokensDetails {
    reasoning_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RawResponsesError {
    code: Option<JsonValue>,
    message: Option<String>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio_util::sync::CancellationToken;
    use vela_protocol::contracts::model::ModelGenerate;
    use vela_protocol::{
        ConversationMessage, FinishReason, ModelCapabilities, ModelOptions, ModelVisibility,
        TokenUsage, ToolArguments, ToolResult,
    };

    use crate::adapter::accumulator::{CollectSink, StreamAccumulator};
    use crate::adapter::{AdapterRequestContext, ProviderAdapter};

    use super::*;

    #[test]
    fn decodes_responses_sse_and_preserves_malformed_tool_args()
    -> Result<(), Box<dyn std::error::Error>> {
        let frames = [
            (
                Some("response.created"),
                r#"{"type":"response.created","response":{"id":"resp_1"}}"#,
            ),
            (
                Some("response.reasoning_summary_text.delta"),
                r#"{"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"thinking "}"#,
            ),
            (
                Some("response.output_text.delta"),
                r#"{"type":"response.output_text.delta","output_index":1,"delta":"hello "}"#,
            ),
            (
                Some("response.output_item.added"),
                r#"{"type":"response.output_item.added","output_index":2,"item":{"id":"fc_item_1","type":"function_call","call_id":"call_abc","name":"shell","arguments":""}}"#,
            ),
            (
                Some("response.function_call_arguments.delta"),
                r#"{"type":"response.function_call_arguments.delta","output_index":2,"item_id":"fc_item_1","delta":"{\"cmd\":"}"#,
            ),
            (
                Some("response.function_call_arguments.done"),
                r#"{"type":"response.function_call_arguments.done","output_index":2,"item_id":"fc_item_1","arguments":"{\"cmd\":"}"#,
            ),
            (
                Some("response.completed"),
                r#"{"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[{"type":"function_call","call_id":"call_abc"}],"usage":{"input_tokens":20,"output_tokens":7,"input_tokens_details":{"cached_tokens":12},"output_tokens_details":{"reasoning_tokens":3}}}}"#,
            ),
        ];

        let mut acc = StreamAccumulator::default();
        let mut sink = CollectSink::default();
        for (evt, data) in frames {
            for chunk in decode_sse_frame(
                evt,
                data,
                ProtocolDialect::Standard,
                false,
                &mut State::default(),
            )? {
                acc.apply_chunk(chunk, 1, &mut sink);
            }
        }

        assert_eq!(sink.thinkings, vec!["thinking "]);
        assert_eq!(sink.texts, vec!["hello "]);

        let reply = acc.finalize(
            "openai-resp".to_owned(),
            "gpt",
            vela_protocol::contracts::config::ModelProtocol::Responses,
        )?;
        assert_eq!(reply.finish_reason, FinishReason::ToolCalls);
        assert_eq!(reply.response_id.as_deref(), Some("resp_1"));
        assert_eq!(
            reply.usage,
            TokenUsage {
                input_tokens: 20,
                output_tokens: 7,
                cached_tokens: Some(12),
                cache_write_tokens: None,
                reasoning_tokens: Some(3),
            }
        );
        assert_eq!(
            reply.assistant_message.tool_calls[0].id.as_str(),
            "call_abc"
        );
        let ToolArguments::Malformed { raw, .. } = &reply.assistant_message.tool_calls[0].arguments
        else {
            return Err("expected malformed arguments".into());
        };
        assert_eq!(raw, "{\"cmd\":");
        Ok(())
    }

    #[test]
    fn openai_search_merges_status_events_items_and_terminal_output() -> Result<(), SystemError> {
        let adapter = crate::adapter::openai_resp::ResponsesAdapter {
            dialect: ProtocolDialect::Standard,
            hosted_search: true,
        };
        let search = json!({"type":"web_search_call","id":"ws_1","status":"completed",
                            "action":{"type":"search","query":"Rust docs"}});
        let message = json!({"type":"message","role":"assistant","content":[
            {"type":"output_text","text":"Found it.","annotations":[
                {"type":"url_citation","url":"https://doc.rust-lang.org/"}
            ]}
        ]});
        let response = json!({"status":"completed","output":[search, message]});
        let mut streamed = Vec::new();
        let mut state = crate::StreamDecodeState::default();
        for frame in [
            json!({"type":"response.web_search_call.in_progress","item_id":"ws_1"}),
            json!({"type":"response.web_search_call.searching","item_id":"ws_1"}),
            json!({"type":"response.output_item.done","item":search}),
            json!({"type":"response.web_search_call.completed","item_id":"ws_1"}),
            json!({"type":"response.output_text.delta","delta":"Found it."}),
            json!({"type":"response.completed","response":response}),
        ] {
            streamed.extend(adapter.decode_sse_frame(None, &frame.to_string(), &mut state)?);
        }
        for (chunks, count) in [
            (streamed, 2),
            (adapter.decode_non_streaming(&response, 1)?.chunks, 1),
        ] {
            let mut acc = StreamAccumulator::default();
            let mut sink = CollectSink::default();
            for chunk in chunks {
                acc.apply_chunk(chunk, 1, &mut sink);
            }
            let reply = acc.finalize("work".into(), "future-model", adapter.protocol())?;
            assert_eq!(sink.searches.len(), count);
            assert_eq!(reply.finish_reason, FinishReason::Stop);
            assert_eq!(reply.assistant_message.tool_calls, []);
            check_web_search(&reply.assistant_message);
        }
        Ok(())
    }

    #[test]
    fn deepseek_responses_replays_web_search_and_pairs_local_tools() -> Result<(), SystemError> {
        let search = json!({"type": "web_search_call", "id": "search_1", "status": "completed",
            "action": {"type": "search", "queries": ["Rust docs"], "sources": [{"url": "https://doc.rust-lang.org/"}]}});
        let reasoning = json!({"type": "reasoning", "id": "reason_1",
            "content": [{"type": "reasoning_text", "text": "Check the docs."}]});
        let message = json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Found it.",
            "annotations": [{"type": "url_citation", "url": "https://doc.rust-lang.org/"}]}]});
        let call = json!({"type": "function_call", "id": "fn_item_1", "call_id": "call_read",
            "name": "files", "arguments": r#"{"path":"lib.rs"}"#});
        let response = json!({"status": "completed", "output": [reasoning, search, message, call]});
        let ctx = AdapterRequestContext {
            provider_name: "deepseek",
            wire_model_id: "future-responses",
            base_url: "https://api.deepseek.com",
            api_key: None,
            capabilities: &ModelCapabilities {
                hosted_web_search: true,
                ..ModelCapabilities::default()
            },
        };
        let adapter = crate::adapter::openai_resp::ResponsesAdapter {
            dialect: ProtocolDialect::DeepSeek,
            hosted_search: true,
        };
        for (chunks, expected_events) in [
            (streamed_response(&adapter, &response)?, 2),
            (adapter.decode_non_streaming(&response, 1)?.chunks, 1),
        ] {
            let mut acc = StreamAccumulator::default();
            let mut sink = CollectSink::default();
            for chunk in chunks {
                acc.apply_chunk(chunk, 1, &mut sink);
            }
            let reply = acc.finalize(
                ctx.provider_name.into(),
                ctx.wire_model_id,
                adapter.protocol(),
            )?;
            assert_eq!(reply.finish_reason, FinishReason::ToolCalls);
            let assistant = reply.assistant_message;
            assert_eq!(sink.searches.len(), expected_events);
            check_web_search(&assistant);
            assert_eq!(assistant.tool_calls.len(), 1);
            let local_call = &assistant.tool_calls[0];
            assert_eq!(local_call.name, "files");
            assert_eq!(
                local_call.arguments,
                ToolArguments::Valid(json!({"path": "lib.rs"}))
            );
            let results = ConversationMessage::tool_results(vec![ToolResult::success(
                local_call.id.clone(),
                "files",
                "file data",
                None,
            )]);
            let req = ModelGenerate {
                model_id: ctx.wire_model_id.to_owned(),
                expected_config_revision: 1,
                system_prompt: None,
                messages: vec![
                    ConversationMessage::user_text("Look it up"),
                    assistant,
                    results,
                ],
                tools: vec![],
                cache_hints: None,
                allow_hosted_web_search: true,
                visibility: ModelVisibility::UserFacing,
                options: ModelOptions::default(),
                cancellation: CancellationToken::new(),
            };
            let body = adapter.encode_request(&ctx, &req)?.body;
            assert_eq!(body["input"][1], reasoning);
            assert_eq!(body["input"][2], search);
            assert_eq!(body["input"][3], message);
            assert_eq!(body["input"][4]["call_id"], "call_read");
            assert_eq!(body["input"][5]["call_id"], "call_read");
            check_search_disabled(&ctx, req)?;
        }
        Ok(())
    }

    fn check_search_disabled(
        ctx: &AdapterRequestContext<'_>,
        mut req: ModelGenerate,
    ) -> Result<(), SystemError> {
        use vela_protocol::contracts::config::ModelProtocol;
        req.allow_hosted_web_search = false;
        let route = crate::adapter::adapter_for_request(
            ProtocolDialect::DeepSeek,
            ModelProtocol::Responses,
            ctx,
            &req,
        );
        let body = route.encode_request(ctx, &req)?.body;
        assert!(body.get("tools").is_none());
        assert!(!body.to_string().contains("web_search_call"));
        assert_eq!(body["input"][3]["call_id"], "call_read");
        assert_eq!(body["input"][4]["call_id"], "call_read");
        Ok(())
    }

    fn check_web_search(assistant: &ConversationMessage) {
        assert_eq!(assistant.plain_text(), "Found it.");
        assert_eq!(assistant.citations.len(), 1);
        assert_eq!(assistant.citations[0].url, "https://doc.rust-lang.org/");
        assert_eq!(assistant.web_searches.len(), 1);
        assert_eq!(
            assistant.web_searches[0].status,
            vela_protocol::WebSearchStatus::Completed
        );
        assert_eq!(
            assistant.web_searches[0].action,
            vela_protocol::WebSearchAction::Search(vec!["Rust docs".into()])
        );
    }

    fn streamed_response(
        adapter: &dyn ProviderAdapter,
        response: &JsonValue,
    ) -> Result<Vec<ParsedStreamChunk>, SystemError> {
        let mut chunks = Vec::new();
        let mut state = crate::StreamDecodeState::default();
        for frame in [
            json!({"type": "response.reasoning_text.delta", "delta": "Check the docs."}),
            json!({"type": "response.output_item.added", "output_index": 1, "item": response["output"][1]}),
            json!({"type": "response.output_item.done", "output_index": 1, "item": response["output"][1]}),
            json!({"type": "response.output_text.delta", "delta": "Found it."}),
            json!({"type": "response.output_item.added", "output_index": 3,
                "item": {"type": "function_call", "id": "fn_item_1", "call_id": "call_read", "name": "files", "arguments": ""}}),
            json!({"type": "response.completed", "response": response}),
        ] {
            chunks.extend(adapter.decode_sse_frame(None, &frame.to_string(), &mut state)?);
        }
        assert!(matches!(chunks.last(), Some(ParsedStreamChunk::StreamEnd)));
        Ok(chunks)
    }
}
