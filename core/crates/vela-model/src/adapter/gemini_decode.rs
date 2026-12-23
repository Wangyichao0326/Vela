//! Gemini `GenerateContent` response and SSE decoding.

use super::web_search;
use serde_json::Value;
use vela_protocol::{
    FinishReason, SystemError, WebCitation, WebSearchAction, WebSearchCall, WebSearchStatus,
};

use super::{ParsedStreamChunk as Chunk, ReplayDelta, UsageUpdate};

#[derive(Default)]
pub(super) struct State {
    sources: Vec<Option<WebCitation>>,
    has_supports: bool,
    text_len: usize,
    part_starts: Vec<Option<usize>>,
    calls: Vec<WebSearchCall>,
}

pub(super) fn decode_response(
    body: &Value,
    stream: bool,
    hosted: bool,
    state: &mut State,
) -> Result<Vec<Chunk>, SystemError> {
    if let Some(error) = body.get("error") {
        return Err(SystemError::model_provider(format!(
            "Gemini error: {}",
            error["message"].as_str().unwrap_or("unknown error"),
        )));
    }
    let mut chunks = Vec::new();
    if let Some(id) = body["responseId"].as_str() {
        chunks.push(Chunk::ResponseId(id.to_owned()));
    }
    if let Some(usage) = body.get("usageMetadata") {
        chunks.push(Chunk::UsageUpdate(UsageUpdate {
            input: usage["promptTokenCount"].as_u64(),
            output: usage["candidatesTokenCount"].as_u64(),
            cache_read: usage["cachedContentTokenCount"].as_u64(),
            cache_write: None,
            thinking: usage["thoughtsTokenCount"].as_u64(),
        }));
    }
    if let Some(candidate) = body["candidates"].as_array().and_then(|candidates| {
        candidates
            .iter()
            .find(|c| c["index"].as_u64().unwrap_or(0) == 0)
    }) {
        if let Some(parts) = candidate["content"]["parts"].as_array() {
            for part in parts {
                if hosted {
                    state.record_part(part, &mut chunks);
                }
                if part.get("toolCall").is_none() && part.get("toolResponse").is_none() {
                    decode_part(part, &mut chunks)?;
                }
            }
        }
        if hosted {
            state.collect_metadata(candidate, stream, &mut chunks);
        }
        if let Some(reason) = candidate["finishReason"]
            .as_str()
            .filter(|reason| *reason != "FINISH_REASON_UNSPECIFIED")
        {
            chunks.push(Chunk::FinishReason(finish_reason(reason)));
        }
    } else if body["promptFeedback"]["blockReason"]
        .as_str()
        .is_some_and(|reason| reason != "BLOCK_REASON_UNSPECIFIED")
    {
        chunks.push(Chunk::FinishReason(FinishReason::ContentFilter));
    } else if !stream || body.get("usageMetadata").is_none() {
        return Err(SystemError::model_provider(
            "Gemini response is missing a candidate",
        ));
    }
    Ok(chunks)
}

fn decode_part(part: &Value, chunks: &mut Vec<Chunk>) -> Result<(), SystemError> {
    if let Some(call) = part.get("functionCall") {
        let name = call["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| SystemError::model_provider("Gemini function call is missing a name"))?;
        chunks.push(Chunk::ToolCall {
            id: call["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
            name: name.to_owned(),
            arguments: call
                .get("args")
                .map_or_else(|| "{}".to_owned(), Value::to_string),
        });
    } else if let Some(text) = part["text"].as_str() {
        let thought = part["thought"].as_bool().unwrap_or(false);
        chunks.push(if thought {
            Chunk::ThinkingDelta(text.to_owned())
        } else {
            Chunk::TextDelta(text.to_owned())
        });
    } else if part.get("thoughtSignature").is_none() {
        return Ok(());
    }
    chunks.push(Chunk::Replay(ReplayDelta::Append(part.clone())));
    Ok(())
}

fn finish_reason(reason: &str) -> FinishReason {
    match reason {
        "STOP" => FinishReason::Stop,
        "MAX_TOKENS" => FinishReason::Length,
        "SAFETY"
        | "RECITATION"
        | "BLOCKLIST"
        | "PROHIBITED_CONTENT"
        | "SPII"
        | "IMAGE_SAFETY"
        | "IMAGE_PROHIBITED_CONTENT"
        | "IMAGE_RECITATION" => FinishReason::ContentFilter,
        other => FinishReason::Other(other.to_owned()),
    }
}

impl State {
    fn record_part(&mut self, part: &Value, chunks: &mut Vec<Chunk>) {
        let start = part["text"]
            .as_str()
            .filter(|_| part["thought"] != true)
            .map(|text| {
                let start = self.text_len;
                self.text_len += text.len();
                start
            });
        self.part_starts.push(start);
        let (tool, result) = if let Some(call) = part.get("toolCall") {
            (call, false)
        } else if let Some(response) = part.get("toolResponse") {
            (response, true)
        } else {
            return;
        };
        if tool["toolType"] != "GOOGLE_SEARCH_WEB" {
            return;
        }
        chunks.push(Chunk::Replay(ReplayDelta::Append(part.clone())));
        let id = tool["id"].as_str().filter(|id| !id.is_empty());
        let existing = self.calls.iter_mut().find(|call| {
            id.map_or(result && call.status == WebSearchStatus::Running, |id| {
                id == call.id
            })
        });
        let status = if !result {
            WebSearchStatus::Running
        } else if tool["response"]["error"].is_null() {
            WebSearchStatus::Completed
        } else {
            WebSearchStatus::Failed
        };
        let call = if let Some(call) = existing {
            call.status = status;
            call.clone()
        } else {
            let args = &tool["args"];
            let queries = strings(&args["queries"])
                .chain(args["query"].as_str())
                .map(str::to_owned)
                .collect();
            let call = WebSearchCall {
                id: id.map_or_else(
                    || format!("google-search-{}", self.calls.len()),
                    str::to_owned,
                ),
                action: WebSearchAction::Search(queries),
                status,
            };
            self.calls.push(call.clone());
            call
        };
        chunks.push(Chunk::WebSearch(call));
    }

    fn collect_metadata(&mut self, candidate: &Value, stream: bool, chunks: &mut Vec<Chunk>) {
        if let Some(metadata) = candidate.get("groundingMetadata") {
            self.grounding(metadata, chunks);
        }
        for source in candidate["citationMetadata"]["citationSources"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(mut citation) = web_search::citation(source) {
                citation.spans.extend(self.segment(source));
                chunks.push(Chunk::Citation {
                    citation,
                    characters: None,
                });
            }
        }
        // A later SSE frame may identify which sources were actually cited.
        if !self.has_supports
            && (!stream
                || candidate["finishReason"]
                    .as_str()
                    .is_some_and(|r| r != "FINISH_REASON_UNSPECIFIED"))
        {
            for citation in self.sources.iter().flatten() {
                chunks.push(Chunk::Citation {
                    citation: citation.clone(),
                    characters: None,
                });
            }
        }
    }

    fn grounding(&mut self, metadata: &Value, chunks: &mut Vec<Chunk>) {
        let queries: Vec<_> = strings(&metadata["webSearchQueries"])
            .map(str::to_owned)
            .collect();
        if let Some(sources) = metadata["groundingChunks"].as_array() {
            // Preserve holes: supports index the original chunk list, including non-web items.
            self.sources = sources
                .iter()
                .map(|s| web_search::citation(&s["web"]))
                .collect();
        }
        if !queries.is_empty() || self.sources.iter().any(Option::is_some) {
            if self.calls.is_empty() {
                chunks.push(Chunk::WebSearch(WebSearchCall {
                    id: "google-grounding".into(),
                    action: WebSearchAction::Search(queries),
                    status: WebSearchStatus::Completed,
                }));
            } else if let [call] = self.calls.as_mut_slice() {
                if !queries.is_empty() {
                    call.action = WebSearchAction::Search(queries);
                }
                if call.status == WebSearchStatus::Running {
                    call.status = WebSearchStatus::Completed;
                }
                chunks.push(Chunk::WebSearch(call.clone()));
            }
        }

        for support in metadata["groundingSupports"]
            .as_array()
            .into_iter()
            .flatten()
        {
            self.has_supports = true;
            let span = self.segment(&support["segment"]);
            for index in support["groundingChunkIndices"]
                .as_array()
                .into_iter()
                .flatten()
            {
                if let Some(mut citation) = index
                    .as_u64()
                    .and_then(|i| usize::try_from(i).ok())
                    .and_then(|i| self.sources.get(i))
                    .cloned()
                    .flatten()
                {
                    citation.spans.extend(span.clone());
                    chunks.push(Chunk::Citation {
                        citation,
                        characters: None,
                    });
                }
            }
        }
    }

    fn segment(&self, segment: &Value) -> Option<std::ops::Range<usize>> {
        let offset = if let Some(index) = segment.get("partIndex") {
            self.part_starts
                .get(usize::try_from(index.as_u64()?).ok()?)
                .copied()
                .flatten()?
        } else {
            0
        };
        let start = match segment.get("startIndex") {
            Some(start) => usize::try_from(start.as_u64()?).ok()?,
            None => 0,
        };
        let end = usize::try_from(segment["endIndex"].as_u64()?).ok()?;
        Some(offset.checked_add(start)?..offset.checked_add(end)?)
    }
}

fn strings(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty())
}
