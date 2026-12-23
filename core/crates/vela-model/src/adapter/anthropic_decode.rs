//! Anthropic Messages response and SSE decoding.

use super::web_search;
use serde_json::Value;
use std::collections::BTreeMap;
use vela_protocol::{FinishReason, SystemError};
use vela_protocol::{WebCitation, WebSearchAction, WebSearchCall, WebSearchStatus};

use super::{
    NonStreamingResponse, ParsedStreamChunk as Chunk, ReplayDelta, ToolCallDeltaChunk, UsageUpdate,
};

#[derive(Default)]
pub(super) struct State {
    server: BTreeMap<usize, (Value, String)>,
    text_len: usize,
    text_start: usize,
    citations: Vec<WebCitation>,
}

pub(super) fn decode_sse_frame(
    event: Option<&str>,
    data: &str,
    hosted: bool,
    state: &mut State,
) -> Result<Vec<Chunk>, SystemError> {
    let payload: Value = serde_json::from_str(data).map_err(|error| {
        SystemError::model_provider(format!("invalid Anthropic SSE payload: {error}"))
    })?;
    check_error(&payload)?;
    let mut chunks = Vec::new();
    match payload["type"].as_str().or(event) {
        Some("message_start") => {
            let message = &payload["message"];
            push_message_metadata(message, &mut chunks);
            if let Some(parts) = message["content"].as_array() {
                for (index, part) in parts.iter().enumerate() {
                    state.block(index, part, hosted, &mut chunks);
                    state.stop(index, hosted, &mut chunks);
                }
            }
        }
        Some("content_block_start") => state.block(
            block_index(&payload)?,
            &payload["content_block"],
            hosted,
            &mut chunks,
        ),
        Some("content_block_delta") => {
            state.delta(
                block_index(&payload)?,
                &payload["delta"],
                hosted,
                &mut chunks,
            );
        }
        Some("content_block_stop") => {
            state.stop(block_index(&payload)?, hosted, &mut chunks);
        }
        Some("message_delta") => {
            push_usage(&payload, &mut chunks);
            push_finish_reason(&payload["delta"], hosted, &mut chunks);
        }
        Some("message_stop") => chunks.push(Chunk::StreamEnd),
        _ => {}
    }
    Ok(chunks)
}

pub(super) fn decode_non_streaming(
    body: &Value,
    hosted: bool,
) -> Result<NonStreamingResponse, SystemError> {
    check_error(body)?;
    let content = body["content"]
        .as_array()
        .ok_or_else(|| SystemError::model_provider("Anthropic response is missing content"))?;
    let mut chunks = Vec::new();
    push_message_metadata(body, &mut chunks);
    let mut state = State::default();
    for (index, part) in content.iter().enumerate() {
        state.block(index, part, hosted, &mut chunks);
        state.stop(index, hosted, &mut chunks);
    }
    push_finish_reason(body, hosted, &mut chunks);
    Ok(NonStreamingResponse { chunks })
}

fn check_error(body: &Value) -> Result<(), SystemError> {
    if body["type"] == "error" || body.get("error").is_some() {
        return Err(SystemError::model_provider(format!(
            "Anthropic error: {}",
            body["error"]["message"].as_str().unwrap_or("unknown error")
        )));
    }
    Ok(())
}

fn block_index(body: &Value) -> Result<usize, SystemError> {
    body["index"]
        .as_u64()
        .and_then(|index| usize::try_from(index).ok())
        .ok_or_else(|| {
            SystemError::model_provider("Anthropic content event is missing a valid index")
        })
}

fn push_message_metadata(body: &Value, chunks: &mut Vec<Chunk>) {
    if let Some(id) = body["id"].as_str() {
        chunks.push(Chunk::ResponseId(id.to_owned()));
    }
    push_usage(body, chunks);
}

fn push_usage(body: &Value, chunks: &mut Vec<Chunk>) {
    if let Some(usage) = body.get("usage") {
        chunks.push(Chunk::UsageUpdate(UsageUpdate {
            input: usage["input_tokens"].as_u64(),
            output: usage["output_tokens"].as_u64(),
            cache_read: usage["cache_read_input_tokens"].as_u64(),
            cache_write: usage["cache_creation_input_tokens"].as_u64(),
            thinking: usage["output_tokens_details"]["thinking_tokens"].as_u64(),
        }));
    }
}

fn push_finish_reason(body: &Value, hosted: bool, chunks: &mut Vec<Chunk>) {
    if let Some(reason) = body["stop_reason"].as_str() {
        chunks.push(Chunk::FinishReason(match reason {
            "end_turn" | "stop_sequence" => FinishReason::Stop,
            "tool_use" => FinishReason::ToolCalls,
            "pause_turn" if hosted => FinishReason::PauseTurn,
            "max_tokens" | "model_context_window_exceeded" => FinishReason::Length,
            "refusal" => FinishReason::ContentFilter,
            other => FinishReason::Other(other.to_owned()),
        }));
    }
}

impl State {
    fn block(&mut self, index: usize, part: &Value, hosted: bool, chunks: &mut Vec<Chunk>) {
        match part["type"].as_str() {
            Some("server_tool_use") => {
                // A server tool shares input_json_delta with local tools. Always consume its fragments.
                if hosted {
                    search_started(part, chunks);
                }
                self.server.insert(index, (part.clone(), String::new()));
                return;
            }
            Some("web_search_tool_result") if hosted => {
                if let Some(id) = part["tool_use_id"].as_str().filter(|id| !id.is_empty()) {
                    let status = if part["content"].is_array() {
                        WebSearchStatus::Completed
                    } else {
                        WebSearchStatus::Failed
                    };
                    chunks.push(Chunk::WebSearch(WebSearchCall {
                        id: id.to_owned(),
                        action: WebSearchAction::Search(Vec::new()),
                        status,
                    }));
                }
            }
            Some("text") => {
                self.text_start = self.text_len;
                if hosted {
                    self.citations.extend(
                        part["citations"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(web_citation),
                    );
                }
                if let Some(text) = part["text"].as_str() {
                    self.text_len += text.len();
                    chunks.push(Chunk::TextDelta(text.to_owned()));
                }
            }
            Some("thinking") => {
                if let Some(text) = part["thinking"].as_str() {
                    chunks.push(Chunk::ThinkingDelta(text.to_owned()));
                }
            }
            Some("redacted_thinking") => {}
            Some("tool_use") => {
                let input = part
                    .get("input")
                    .filter(|input| input.as_object().is_none_or(|obj| !obj.is_empty()));
                chunks.push(Chunk::ToolCallDelta(ToolCallDeltaChunk {
                    index,
                    id: part["id"].as_str().map(str::to_owned),
                    name: part["name"].as_str().map(str::to_owned),
                    arguments_delta: input.map_or_else(String::new, Value::to_string),
                }));
            }
            _ => return,
        }
        chunks.push(Chunk::Replay(ReplayDelta::Block {
            index,
            part: part.clone(),
        }));
    }

    fn stop(&mut self, index: usize, hosted: bool, chunks: &mut Vec<Chunk>) {
        if let Some((mut part, raw)) = self.server.remove(&index)
            && hosted
            && part["name"] == "web_search"
        {
            if let Ok(input) = serde_json::from_str::<Value>(&raw) {
                part["input"] = input;
                search_started(&part, chunks);
            }
            chunks.push(Chunk::Replay(ReplayDelta::Block { index, part }));
        }
        for mut citation in self.citations.drain(..) {
            citation.spans.push(self.text_start..self.text_len);
            chunks.push(Chunk::Citation {
                citation,
                characters: None,
            });
        }
    }

    fn delta(&mut self, index: usize, delta: &Value, hosted: bool, chunks: &mut Vec<Chunk>) {
        let field = match delta["type"].as_str() {
            Some("text_delta") => "text",
            Some("thinking_delta") => "thinking",
            Some("signature_delta") => "signature",
            Some("citations_delta") if hosted => {
                if let Some(native) = delta.get("citation") {
                    self.citations.extend(web_citation(native));
                    chunks.push(Chunk::Replay(ReplayDelta::BlockCitation {
                        index,
                        citation: native.clone(),
                    }));
                }
                return;
            }
            Some("input_json_delta") => {
                if let Some(input) = delta["partial_json"].as_str() {
                    if let Some((_, raw)) = self.server.get_mut(&index) {
                        raw.push_str(input);
                        return;
                    }
                    chunks.push(Chunk::ToolCallDelta(ToolCallDeltaChunk {
                        index,
                        id: None,
                        name: None,
                        arguments_delta: input.to_owned(),
                    }));
                }
                return;
            }
            _ => return,
        };
        if let Some(text) = delta[field].as_str() {
            match field {
                "text" => {
                    self.text_len += text.len();
                    chunks.push(Chunk::TextDelta(text.to_owned()));
                }
                "thinking" => chunks.push(Chunk::ThinkingDelta(text.to_owned())),
                _ => {}
            }
            chunks.push(Chunk::Replay(ReplayDelta::Field {
                index,
                field,
                delta: text.to_owned(),
            }));
        }
    }
}

fn search_started(part: &Value, chunks: &mut Vec<Chunk>) {
    if part["name"] == "web_search"
        && let Some(id) = part["id"].as_str().filter(|id| !id.is_empty())
    {
        let queries = part["input"]["query"]
            .as_str()
            .map(str::to_owned)
            .into_iter()
            .collect();
        chunks.push(Chunk::WebSearch(WebSearchCall {
            id: id.to_owned(),
            action: WebSearchAction::Search(queries),
            status: WebSearchStatus::Running,
        }));
    }
}

fn web_citation(value: &Value) -> Option<WebCitation> {
    (value["type"] == "web_search_result_location")
        .then(|| web_search::citation(value))
        .flatten()
}
