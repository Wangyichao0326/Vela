//! Shared stream accumulator and malformed tool-argument preservation.

use std::collections::BTreeMap;

use vela_protocol::contracts::config::ModelProtocol;
use vela_protocol::contracts::model::{
    ModelGenerateReply, ModelTextDelta, ModelThinkingDelta, ModelToolCallDelta, ModelWebSearch,
};
use vela_protocol::{
    ContentPart, ConversationMessage, FinishReason, SystemError, TokenUsage, ToolArguments,
    ToolCall, ToolCallId, WebSearchCall, WebSearchStatus,
};

use super::replay::ReplayParts;
use super::{ParsedStreamChunk, ToolCallDeltaChunk, UsageUpdate};

/// Receiver for incremental streaming events emitted while accumulating a model turn.
pub(crate) trait DeltaSink {
    fn on_text_delta(&mut self, event: ModelTextDelta);
    fn on_thinking_delta(&mut self, event: ModelThinkingDelta);
    fn on_web_search(&mut self, event: ModelWebSearch);
    fn on_tool_call_delta(&mut self, event: ModelToolCallDelta);
}

#[derive(Debug, Default)]
struct PendingToolCall {
    id: Option<String>,
    name: Option<String>,
    arguments_raw: String,
}

#[derive(Debug, Default)]
pub(crate) struct StreamAccumulator {
    request_seq: u64,
    text_buf: String,
    thinking_buf: String,
    thinking_sig: Option<String>,
    web_searches: Vec<WebSearchCall>,
    citations: super::web_search::Citations,
    tool_calls: BTreeMap<usize, PendingToolCall>,
    usage: TokenUsage,
    replay: ReplayParts,
    finish_reason: Option<FinishReason>,
    response_id: Option<String>,
    emitted_any_delta: bool,
}

impl StreamAccumulator {
    pub(crate) fn new(request_seq: u64) -> Self {
        Self {
            request_seq,
            ..Self::default()
        }
    }

    pub(crate) const fn has_emitted_delta(&self) -> bool {
        self.emitted_any_delta
    }

    pub(crate) fn apply_chunk(
        &mut self,
        chunk: ParsedStreamChunk,
        attempt: u32,
        sink: &mut impl DeltaSink,
    ) {
        match chunk {
            ParsedStreamChunk::TextDelta(delta) => self.push_text(delta, attempt, sink),
            ParsedStreamChunk::ThinkingDelta(delta) => self.push_thinking(delta, attempt, sink),
            ParsedStreamChunk::ThinkingSignature(sig) => {
                self.thinking_sig = Some(sig);
            }
            ParsedStreamChunk::ToolCallDelta(delta) => {
                self.push_tool_delta(delta, attempt, sink);
            }
            ParsedStreamChunk::ToolCallSnapshot(call) => {
                self.tool_calls.insert(
                    call.index,
                    PendingToolCall {
                        id: call.id,
                        name: call.name,
                        arguments_raw: call.arguments_delta,
                    },
                );
            }
            ParsedStreamChunk::Usage(usage) => {
                self.usage = usage;
            }
            ParsedStreamChunk::UsageUpdate(usage) => self.update_usage(usage),
            ParsedStreamChunk::ToolCall {
                id,
                name,
                arguments,
            } => {
                let index = self.tool_calls.len();
                let id = id.unwrap_or_else(|| format!("gemini_call_{}_{index}", self.request_seq));
                self.push_tool_delta(
                    ToolCallDeltaChunk {
                        index,
                        id: Some(id),
                        name: Some(name),
                        arguments_delta: arguments,
                    },
                    attempt,
                    sink,
                );
            }
            ParsedStreamChunk::Replay(delta) => {
                self.replay.apply(delta, &self.thinking_buf);
            }
            ParsedStreamChunk::WebSearch(call) => self.push_web_search(call, attempt, sink),
            ParsedStreamChunk::Citation {
                citation,
                characters,
            } => {
                self.citations.push(citation, characters);
            }
            ParsedStreamChunk::FinishReason(reason) => {
                self.finish_reason = Some(reason);
            }
            ParsedStreamChunk::ResponseId(id) => {
                self.response_id = Some(id);
            }
            ParsedStreamChunk::StreamEnd => {}
        }
    }

    fn push_web_search(
        &mut self,
        mut call: WebSearchCall,
        attempt: u32,
        sink: &mut impl DeltaSink,
    ) {
        if let Some(previous) = self.web_searches.iter_mut().find(|c| c.id == call.id) {
            // A completion may only report status. Keep the action from the start event.
            if matches!(&call.action, vela_protocol::WebSearchAction::Search(q) if q.is_empty()) {
                call.action.clone_from(&previous.action);
            }
            if *previous == call
                || call.status == WebSearchStatus::Running
                    && previous.status != WebSearchStatus::Running
            {
                return;
            }
            previous.clone_from(&call);
        } else {
            self.web_searches.push(call.clone());
        }
        self.emitted_any_delta = true;
        sink.on_web_search(ModelWebSearch { call, attempt });
    }

    fn update_usage(&mut self, usage: UsageUpdate) {
        self.usage.input_tokens = usage.input.unwrap_or(self.usage.input_tokens);
        self.usage.output_tokens = usage.output.unwrap_or(self.usage.output_tokens);
        self.usage.cached_tokens = usage.cache_read.or(self.usage.cached_tokens);
        self.usage.cache_write_tokens = usage.cache_write.or(self.usage.cache_write_tokens);
        self.usage.reasoning_tokens = usage.thinking.or(self.usage.reasoning_tokens);
    }

    fn push_text(&mut self, delta: String, attempt: u32, sink: &mut impl DeltaSink) {
        if delta.is_empty() {
            return;
        }
        self.text_buf.push_str(&delta);
        self.emitted_any_delta = true;
        sink.on_text_delta(ModelTextDelta { delta, attempt });
    }

    fn push_thinking(&mut self, delta: String, attempt: u32, sink: &mut impl DeltaSink) {
        if delta.is_empty() {
            return;
        }
        self.thinking_buf.push_str(&delta);
        self.emitted_any_delta = true;
        sink.on_thinking_delta(ModelThinkingDelta { delta, attempt });
    }

    fn push_tool_delta(
        &mut self,
        delta: ToolCallDeltaChunk,
        attempt: u32,
        sink: &mut impl DeltaSink,
    ) {
        let entry = self.tool_calls.entry(delta.index).or_default();
        if let Some(ref id) = delta.id
            && !id.is_empty()
        {
            entry.id = Some(id.clone());
        }
        if let Some(ref name) = delta.name
            && !name.is_empty()
        {
            entry.name = Some(name.clone());
        }
        if !delta.arguments_delta.is_empty() {
            entry.arguments_raw.push_str(&delta.arguments_delta);
        }

        let tool_call_id = delta
            .id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .and_then(|id| ToolCallId::new(id).ok());

        self.emitted_any_delta = true;
        sink.on_tool_call_delta(ModelToolCallDelta {
            index: delta.index,
            tool_call_id,
            tool_name: delta.name,
            arguments_delta: delta.arguments_delta,
            attempt,
        });
    }

    pub(crate) fn finalize(
        mut self,
        resolved_provider: String,
        wire_model_id: &str,
        protocol: ModelProtocol,
    ) -> Result<ModelGenerateReply, SystemError> {
        let citations = self.citations.finish(&self.text_buf);
        let mut parts = Vec::new();
        if !self.thinking_buf.is_empty() || self.thinking_sig.is_some() {
            parts.push(ContentPart::Thinking {
                text: self.thinking_buf,
                signature: self.thinking_sig,
            });
        }
        if !self.text_buf.is_empty() {
            parts.push(ContentPart::Text(self.text_buf));
        }

        let mut tool_calls = Vec::with_capacity(self.tool_calls.len());
        for (index, pending) in self.tool_calls {
            let id = match pending.id.as_deref().filter(|raw| !raw.trim().is_empty()) {
                Some(raw) => ToolCallId::new(raw).map_err(|err| {
                    SystemError::model_provider_for(&resolved_provider, err.to_string())
                })?,
                None => ToolCallId::new(format!("call_{}_{index}", self.request_seq)).map_err(
                    |err| SystemError::model_provider_for(&resolved_provider, err.to_string()),
                )?,
            };
            let name = pending.name.unwrap_or_default();
            let raw = if protocol == ModelProtocol::Messages && pending.arguments_raw.is_empty() {
                "{}".to_owned()
            } else {
                pending.arguments_raw
            };
            let arguments = parse_tool_arguments(raw);
            tool_calls.push(ToolCall {
                id,
                name,
                arguments,
            });
        }

        let default_reason = if tool_calls.is_empty() {
            FinishReason::Stop
        } else {
            FinishReason::ToolCalls
        };
        let mut finish_reason = self.finish_reason.unwrap_or(default_reason);
        if protocol == ModelProtocol::GenerateContent {
            if finish_reason == FinishReason::Stop && !tool_calls.is_empty() {
                finish_reason = FinishReason::ToolCalls;
            }
            self.usage.output_tokens = self
                .usage
                .output_tokens
                .saturating_add(self.usage.reasoning_tokens.unwrap_or_default());
        }
        if protocol == ModelProtocol::Messages {
            self.usage.input_tokens = self
                .usage
                .input_tokens
                .saturating_add(self.usage.cached_tokens.unwrap_or_default())
                .saturating_add(self.usage.cache_write_tokens.unwrap_or_default());
        }
        let provider_replay =
            self.replay
                .finish(protocol, &resolved_provider, wire_model_id, &tool_calls);
        let mut assistant_message = ConversationMessage::assistant(parts, tool_calls);
        for call in &mut self.web_searches {
            if call.status == WebSearchStatus::Running {
                call.status = WebSearchStatus::Incomplete;
            }
        }
        assistant_message.web_searches = self.web_searches;
        assistant_message.citations = citations;
        assistant_message.provider_replay = provider_replay.map(Box::new);

        Ok(ModelGenerateReply {
            assistant_message,
            usage: self.usage,
            finish_reason,
            resolved_provider,
            response_id: self.response_id,
        })
    }
}

fn parse_tool_arguments(raw: String) -> ToolArguments {
    match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(value) => ToolArguments::Valid(value),
        Err(err) => ToolArguments::Malformed {
            raw,
            error: err.to_string(),
        },
    }
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct CollectSink {
    pub(super) searches: Vec<ModelWebSearch>,
    pub(super) texts: Vec<String>,
    pub(super) thinkings: Vec<String>,
    pub(super) tools: Vec<(usize, Option<String>, String)>,
}

#[cfg(test)]
impl DeltaSink for CollectSink {
    fn on_text_delta(&mut self, event: ModelTextDelta) {
        self.texts.push(event.delta);
    }

    fn on_thinking_delta(&mut self, event: ModelThinkingDelta) {
        self.thinkings.push(event.delta);
    }

    fn on_web_search(&mut self, event: ModelWebSearch) {
        self.searches.push(event);
    }

    fn on_tool_call_delta(&mut self, event: ModelToolCallDelta) {
        self.tools
            .push((event.index, event.tool_name, event.arguments_delta));
    }
}
