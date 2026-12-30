//! Pure in-memory provider protocol encoding, SSE chunk decoding, and stream accumulation.

mod accumulator;
mod anthropic;
mod anthropic_decode;
mod deepseek;
mod gemini;
mod gemini_decode;
mod openai_chat;
mod openai_chat_decode;
mod openai_resp;
mod openai_resp_decode;
mod opencode_go;
mod replay;
#[cfg(test)]
mod search_tests;
mod user;
mod web_search;
pub(crate) use web_search::official_endpoint;

use std::fmt;

use serde_json::{Value as JsonValue, json};
use sha2::{Digest, Sha256};
use vela_protocol::contracts::config::{ModelProtocol, ProtocolDialect};
use vela_protocol::contracts::model::{ModelGenerate, ModelGenerateReply};
use vela_protocol::{
    ConversationMessage, FinishReason, ModelCapabilities, ModelVisibility, SecretString,
    SystemError, ThinkingEffort, TokenUsage, ToolArguments, ToolOutcome,
};

pub(crate) use accumulator::{DeltaSink, StreamAccumulator};
use anthropic::AnthropicAdapter;
use gemini::GeminiAdapter;
use openai_chat::ChatAdapter;
use openai_resp::ResponsesAdapter;

/// Context passed into [`ProviderAdapter::encode_request`].
#[derive(Debug, Clone)]
pub struct AdapterRequestContext<'a> {
    /// Logical provider name from configuration.
    pub provider_name: &'a str,
    /// Canonical model identifier stripped of any `:provider` suffix.
    pub wire_model_id: &'a str,
    /// Provider base URL.
    pub base_url: &'a str,
    /// Optional resolved API key credential.
    pub api_key: Option<&'a SecretString>,
    /// Declared capabilities of the target model.
    pub capabilities: &'a ModelCapabilities,
}

/// Encoded HTTP request produced by a [`ProviderAdapter`] without performing network IO.
#[derive(Clone, PartialEq, Eq)]
pub struct EncodedRequest {
    /// Target HTTP endpoint URL.
    pub url: String,
    /// HTTP headers (credential headers are redacted in [`fmt::Debug`]).
    pub headers: Vec<(String, String)>,
    /// Serialized JSON request payload.
    pub body: JsonValue,
    /// Whether the upstream response uses SSE streaming.
    pub stream: bool,
}

impl fmt::Debug for EncodedRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| {
                let lower = k.to_ascii_lowercase();
                if lower == "authorization" || lower == "x-api-key" || lower == "x-goog-api-key" {
                    (k.as_str(), "***")
                } else {
                    (k.as_str(), v.as_str())
                }
            })
            .collect();
        f.debug_struct("EncodedRequest")
            .field("url", &self.url)
            .field("headers", &redacted_headers)
            .field("body", &"<redacted>")
            .field("stream", &self.stream)
            .finish()
    }
}

/// Incremental tool call fragment emitted by [`ProviderAdapter::decode_sse_frame`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallDeltaChunk {
    /// Zero-based tool call slot index in the current assistant response.
    pub index: usize,
    /// Tool call identifier if provided in this frame.
    pub id: Option<String>,
    /// Tool name if provided in this frame.
    pub name: Option<String>,
    /// Incremental JSON arguments fragment.
    pub arguments_delta: String,
}

/// Provider-neutral incremental event decoded from a single SSE frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedStreamChunk {
    /// Assistant plain text fragment.
    TextDelta(String),
    /// Assistant reasoning/thinking fragment.
    ThinkingDelta(String),
    /// Cryptographic thinking verification signature fragment.
    ThinkingSignature(String),
    /// Tool call metadata or argument JSON fragment.
    ToolCallDelta(ToolCallDeltaChunk),
    /// Authoritative tool call metadata and arguments from a complete response item.
    ToolCallSnapshot(ToolCallDeltaChunk),
    /// A complete tool call whose index follows the calls in previous frames.
    ToolCall {
        /// Upstream identifier, if supplied.
        id: Option<String>,
        /// Function name.
        name: String,
        /// Serialized JSON arguments.
        arguments: String,
    },
    /// Upstream token usage snapshot.
    Usage(TokenUsage),
    /// Cumulative usage fields supplied by one provider frame.
    UsageUpdate(UsageUpdate),
    /// Native content needed for signature-preserving replay.
    Replay(ReplayDelta),
    /// Snapshot of a provider-hosted web action.
    WebSearch(vela_protocol::WebSearchCall),
    /// Cited web source and optional character offsets awaiting conversion to bytes.
    Citation {
        /// Source with any already-normalized byte spans.
        citation: vela_protocol::WebCitation,
        /// Character offsets for providers that count Unicode scalar values.
        characters: Option<std::ops::Range<usize>>,
    },
    /// Normalized finish reason.
    FinishReason(FinishReason),
    /// Upstream provider response identifier.
    ResponseId(String),
    /// Explicit end marker.
    StreamEnd,
}

/// Optional counts allow incremental providers to omit fields reported in earlier frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UsageUpdate {
    /// Prompt token count as reported by the provider.
    pub input: Option<u64>,
    /// Completion token count as reported by the provider.
    pub output: Option<u64>,
    /// Cached prompt tokens.
    pub cache_read: Option<u64>,
    /// Prompt tokens written into cache.
    pub cache_write: Option<u64>,
    /// Thinking tokens.
    pub thinking: Option<u64>,
}

/// Updates to the ordered native content in one assistant message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayDelta {
    /// Earlier thinking is already represented in the native history.
    ThinkingBoundary,
    /// Capture native fields with reasoning since the last boundary.
    Snapshot {
        /// Native fields supplied by the decoder.
        part: JsonValue,
        /// Field for reasoning since the last boundary.
        thinking_field: &'static str,
    },
    /// Append a complete native part.
    Append(JsonValue),
    /// Start or set an indexed Anthropic block.
    Block {
        /// Block index.
        index: usize,
        /// Native block.
        part: JsonValue,
    },
    /// Append a native citation to a text block for subsequent turns.
    BlockCitation {
        /// Block index.
        index: usize,
        /// Native citation, including opaque provider data.
        citation: JsonValue,
    },
    /// Append a streamed field to an indexed Anthropic block.
    Field {
        /// Block index.
        index: usize,
        /// Native string field.
        field: &'static str,
        /// Incremental field value.
        delta: String,
    },
}

/// Complete non-streaming decoded output produced by [`ProviderAdapter::decode_non_streaming`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NonStreamingResponse {
    /// Ordered chunks representing the complete turn.
    pub chunks: Vec<ParsedStreamChunk>,
}

/// Per-attempt scratch space for native SSE blocks and cross-frame source indices.
#[derive(Default)]
pub struct StreamDecodeState {
    anthropic: anthropic_decode::State,
    gemini: gemini_decode::State,
    responses: openai_resp_decode::State,
}

/// Pure-memory protocol translation boundary for an LLM provider family.
pub trait ProviderAdapter: Send + Sync {
    /// Returns the wire protocol family implemented by this adapter.
    fn protocol(&self) -> ModelProtocol;

    /// Encodes a [`ModelGenerate`] request into an HTTP endpoint, headers, and JSON body.
    ///
    /// # Errors
    ///
    /// Returns [`SystemError::ModelProviderError`] if request encoding fails.
    fn encode_request(
        &self,
        ctx: &AdapterRequestContext<'_>,
        req: &ModelGenerate,
    ) -> Result<EncodedRequest, SystemError>;

    /// Decodes one SSE frame into zero or more [`ParsedStreamChunk`] values.
    ///
    /// # Errors
    ///
    /// Returns [`SystemError::ModelProviderError`] if the frame contains an upstream error object
    /// or malformed provider envelope.
    fn decode_sse_frame(
        &self,
        event_name: Option<&str>,
        data: &str,
        state: &mut StreamDecodeState,
    ) -> Result<Vec<ParsedStreamChunk>, SystemError>;

    /// Decodes a complete non-streaming JSON response when `capabilities.streaming == false`.
    ///
    /// # Errors
    ///
    /// Returns [`SystemError::ModelProviderError`] if the response payload is invalid or reports
    /// an upstream error.
    fn decode_non_streaming(
        &self,
        body: &JsonValue,
        request_seq: u64,
    ) -> Result<NonStreamingResponse, SystemError>;
}

pub(crate) struct RequestAdapter {
    inner: Box<dyn ProviderAdapter>,
    workspace_search_alias: Option<deepseek::WorkspaceSearchAlias>,
    session_id: Option<String>,
    send_prompt_cache_key: bool,
}

impl RequestAdapter {
    pub(crate) fn with_session_id(mut self, session_id: Option<String>) -> Self {
        self.session_id = session_id;
        self
    }
}

pub(crate) fn adapter_for_request(
    dialect: ProtocolDialect,
    protocol: ModelProtocol,
    ctx: &AdapterRequestContext<'_>,
    req: &ModelGenerate,
) -> RequestAdapter {
    let hosted_search = web_search::enabled(dialect, protocol, ctx, req);
    tracing::debug!(
        provider = ctx.provider_name,
        model = ctx.wire_model_id,
        ?protocol,
        hosted_search,
        local_tools = req.tools.len(),
        "selecting model tools"
    );
    let deepseek = dialect == ProtocolDialect::DeepSeek;
    let inner: Box<dyn ProviderAdapter> = match protocol {
        ModelProtocol::ChatCompletions => Box::new(ChatAdapter {
            dialect,
            hosted_search,
        }),
        ModelProtocol::Responses => Box::new(ResponsesAdapter {
            dialect,
            hosted_search,
        }),
        ModelProtocol::Messages => Box::new(AnthropicAdapter { hosted_search }),
        ModelProtocol::GenerateContent => Box::new(GeminiAdapter { hosted_search }),
    };
    let workspace_search_alias = if deepseek && hosted_search {
        deepseek::WorkspaceSearchAlias::for_request(req)
    } else {
        None
    };
    let send_prompt_cache_key = dialect == ProtocolDialect::Standard
        && protocol == ModelProtocol::Responses
        && official_endpoint(dialect, protocol, ctx.base_url);
    RequestAdapter {
        inner,
        workspace_search_alias,
        session_id: None,
        send_prompt_cache_key,
    }
}

impl ProviderAdapter for RequestAdapter {
    fn protocol(&self) -> ModelProtocol {
        self.inner.protocol()
    }

    fn encode_request(
        &self,
        ctx: &AdapterRequestContext<'_>,
        req: &ModelGenerate,
    ) -> Result<EncodedRequest, SystemError> {
        let mut encoded = self.inner.encode_request(ctx, req)?;
        if let Some(alias) = &self.workspace_search_alias {
            alias.encode(&mut encoded.body);
        }
        opencode_go::apply_headers(
            ctx.base_url,
            self.session_id.as_deref(),
            &mut encoded.headers,
        );
        apply_prompt_cache_key(
            self.send_prompt_cache_key,
            self.session_id.as_deref(),
            req,
            &mut encoded.body,
        );
        Ok(encoded)
    }

    fn decode_sse_frame(
        &self,
        event_name: Option<&str>,
        data: &str,
        state: &mut StreamDecodeState,
    ) -> Result<Vec<ParsedStreamChunk>, SystemError> {
        let mut chunks = self.inner.decode_sse_frame(event_name, data, state)?;
        if let Some(alias) = &self.workspace_search_alias {
            alias.decode(&mut chunks);
        }
        Ok(chunks)
    }

    fn decode_non_streaming(
        &self,
        body: &JsonValue,
        request_seq: u64,
    ) -> Result<NonStreamingResponse, SystemError> {
        let mut decoded = self.inner.decode_non_streaming(body, request_seq)?;
        if let Some(alias) = &self.workspace_search_alias {
            alias.decode(&mut decoded.chunks);
        }
        Ok(decoded)
    }
}

pub(crate) struct NonStreamingDecodeTarget<'a> {
    pub(crate) resolved_provider: String,
    pub(crate) wire_model_id: &'a str,
    pub(crate) request_seq: u64,
    pub(crate) attempt: u32,
    pub(crate) body: &'a JsonValue,
}

pub(crate) fn finalize_non_streaming(
    adapter: &dyn ProviderAdapter,
    target: NonStreamingDecodeTarget<'_>,
    sink: &mut impl DeltaSink,
) -> Result<ModelGenerateReply, SystemError> {
    let decoded = adapter.decode_non_streaming(target.body, target.request_seq)?;
    let mut acc = StreamAccumulator::new(target.request_seq);
    for chunk in decoded.chunks {
        acc.apply_chunk(chunk, target.attempt, sink);
    }
    acc.finalize(
        target.resolved_provider,
        target.wire_model_id,
        adapter.protocol(),
    )
}

pub(super) fn replay_parts<'a>(
    msg: &'a ConversationMessage,
    ctx: &AdapterRequestContext<'_>,
    protocol: ModelProtocol,
) -> Option<&'a [JsonValue]> {
    let replay = msg.provider_replay.as_ref()?;
    (replay.protocol == protocol
        && replay.provider == ctx.provider_name
        && replay.model == ctx.wire_model_id)
        .then_some(replay.parts.as_slice())
}

/// A provider can be configured with a base or a complete endpoint. Models sharing
/// it may override the protocol, so replace the endpoint suffix instead of nesting it.
fn openai_base_url(url: &str) -> &str {
    let trimmed = url.trim_end_matches('/');
    trimmed
        .strip_suffix("/chat/completions")
        .or_else(|| trimmed.strip_suffix("/responses"))
        .filter(|base| !base.ends_with('/'))
        .unwrap_or(trimmed)
}

pub(super) fn build_bearer_json_headers(
    api_key: Option<&SecretString>,
    stream: bool,
) -> Vec<(String, String)> {
    let mut headers = json_headers(stream);
    if let Some(key) = api_key {
        headers.push((
            "Authorization".to_owned(),
            format!("Bearer {}", key.expose()),
        ));
    }
    headers
}

pub(super) fn json_headers(stream: bool) -> Vec<(String, String)> {
    let accept = if stream {
        "text/event-stream"
    } else {
        "application/json"
    };
    vec![
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("Accept".to_owned(), accept.to_owned()),
    ]
}

pub(super) fn tool_arguments_object(arguments: &ToolArguments) -> JsonValue {
    match arguments {
        ToolArguments::Valid(value) if value.is_object() => value.clone(),
        ToolArguments::Valid(value) => json!({ "_value": value }),
        ToolArguments::Malformed { raw, error } => {
            json!({ "_malformed_raw": raw, "_parse_error": error })
        }
    }
}

pub(super) fn serialize_tool_arguments_string(arguments: &ToolArguments) -> String {
    match arguments {
        ToolArguments::Valid(val) => serde_json::to_string(val).unwrap_or_else(|_| "{}".to_owned()),
        ToolArguments::Malformed { raw, .. } => raw.clone(),
    }
}

pub(super) fn format_tool_outcome_text(outcome: &ToolOutcome) -> String {
    match outcome {
        ToolOutcome::Success { content, .. } => content.clone(),
        ToolOutcome::Error {
            code,
            message,
            retryable,
            ..
        } => json!({
            "error": {
                "code": code.to_string(),
                "message": message,
                "retryable": retryable,
            }
        })
        .to_string(),
    }
}

pub(super) const fn encode_openai_reasoning_effort(effort: ThinkingEffort) -> &'static str {
    match effort {
        ThinkingEffort::Off => "none",
        _ => effort.as_str(),
    }
}

fn apply_prompt_cache_key(
    enabled: bool,
    session_id: Option<&str>,
    req: &ModelGenerate,
    body: &mut JsonValue,
) {
    if !enabled
        || !req
            .cache_hints
            .is_some_and(|hints| hints.cache_static_prefix)
        || !matches!(
            req.visibility,
            ModelVisibility::UserFacing | ModelVisibility::InternalSilent
        )
    {
        return;
    }
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    if obj.contains_key("prompt_cache_key") {
        return;
    }
    let Some(raw) = session_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return;
    };
    let key = if raw.len() <= 64 {
        raw.to_owned()
    } else {
        format!("{:x}", Sha256::digest(raw.as_bytes()))
    };
    obj.insert("prompt_cache_key".to_owned(), JsonValue::String(key));
}

#[cfg(test)]
mod tests {
    use tokio_util::sync::CancellationToken;
    use vela_protocol::{CacheHints, ModelOptions};

    use super::*;

    fn req_with(visibility: ModelVisibility, cache_hints: Option<CacheHints>) -> ModelGenerate {
        ModelGenerate {
            model_id: "gpt-6.2-sol".to_owned(),
            expected_config_revision: 1,
            system_prompt: Some("Vela".to_owned()),
            messages: vec![ConversationMessage::user_text("hi")],
            tools: vec![],
            allow_hosted_web_search: false,
            cache_hints,
            visibility,
            options: ModelOptions::default(),
            cancellation: CancellationToken::new(),
        }
    }

    fn official_ctx(caps: &ModelCapabilities) -> AdapterRequestContext<'_> {
        AdapterRequestContext {
            provider_name: "openai",
            wire_model_id: "gpt-6.2-sol",
            base_url: "https://api.openai.com/v1",
            api_key: None,
            capabilities: caps,
        }
    }

    fn static_cache_hints() -> CacheHints {
        CacheHints {
            cache_static_prefix: true,
            history_anchor_msg_index: None,
        }
    }

    #[test]
    fn openai_responses_sets_and_hashes_prompt_cache_key() -> Result<(), Box<dyn std::error::Error>>
    {
        let caps = ModelCapabilities::default();
        let ctx = official_ctx(&caps);
        let static_cache = Some(static_cache_hints());

        for visibility in [ModelVisibility::UserFacing, ModelVisibility::InternalSilent] {
            let req = req_with(visibility, static_cache);
            let body = adapter_for_request(
                ProtocolDialect::Standard,
                ModelProtocol::Responses,
                &ctx,
                &req,
            )
            .with_session_id(Some("sess-123".to_owned()))
            .encode_request(&ctx, &req)?
            .body;
            assert_eq!(body["prompt_cache_key"], "sess-123");
        }

        let long_id = "s".repeat(80);
        let req = req_with(ModelVisibility::UserFacing, static_cache);
        let hashed = adapter_for_request(
            ProtocolDialect::Standard,
            ModelProtocol::Responses,
            &ctx,
            &req,
        )
        .with_session_id(Some(long_id.clone()))
        .encode_request(&ctx, &req)?
        .body["prompt_cache_key"]
            .as_str()
            .ok_or("missing hashed key")?
            .to_owned();
        assert_eq!(hashed.len(), 64);
        assert_ne!(hashed, long_id);
        assert_eq!(hashed, format!("{:x}", Sha256::digest(long_id.as_bytes())));
        Ok(())
    }

    fn assert_no_cache_key(
        (dialect, protocol): (ProtocolDialect, ModelProtocol),
        ctx: &AdapterRequestContext<'_>,
        visibility: ModelVisibility,
        hints: Option<CacheHints>,
        sid: Option<&str>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let req = req_with(visibility, hints);
        let body = adapter_for_request(dialect, protocol, ctx, &req)
            .with_session_id(sid.map(str::to_owned))
            .encode_request(ctx, &req)?
            .body;
        assert!(
            body.get("prompt_cache_key").is_none(),
            "unexpected prompt_cache_key for ({dialect:?}, {protocol:?}, {visibility:?})"
        );
        Ok(())
    }

    #[test]
    fn prompt_cache_key_skips_ineligible_requests() -> Result<(), Box<dyn std::error::Error>> {
        use ModelProtocol::{ChatCompletions, Responses};
        use ModelVisibility::{ConnectivityProbe, SearchTool, UserFacing};
        use ProtocolDialect::{DeepSeek, Standard};
        let caps = ModelCapabilities::default();
        let ctx = official_ctx(&caps);
        let gateway_ctx = AdapterRequestContext {
            base_url: "https://gateway.example.com/v1",
            ..ctx
        };
        let on = Some(static_cache_hints());
        let off = Some(CacheHints {
            cache_static_prefix: false,
            history_anchor_msg_index: None,
        });
        assert_no_cache_key(
            (Standard, Responses),
            &gateway_ctx,
            UserFacing,
            on,
            Some("s"),
        )?;
        assert_no_cache_key((Standard, ChatCompletions), &ctx, UserFacing, on, Some("s"))?;
        assert_no_cache_key((DeepSeek, Responses), &ctx, UserFacing, on, Some("s"))?;
        assert_no_cache_key(
            (Standard, Responses),
            &ctx,
            ConnectivityProbe,
            on,
            Some("s"),
        )?;
        assert_no_cache_key((Standard, Responses), &ctx, SearchTool, on, Some("s"))?;
        assert_no_cache_key((Standard, Responses), &ctx, UserFacing, None, Some("s"))?;
        assert_no_cache_key((Standard, Responses), &ctx, UserFacing, off, Some("s"))?;
        assert_no_cache_key((Standard, Responses), &ctx, UserFacing, on, None)?;
        Ok(())
    }
}
