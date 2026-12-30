//! Capability micro-contract for the `Model` LLM streaming gateway.

use tokio_util::sync::CancellationToken;

use crate::core::envelope::{Command, Event, EventDeliveryClass};
use crate::core::error::SystemError;
use crate::core::id::ToolCallId;
use crate::domain::conversation::ConversationMessage;
use crate::domain::execution::TokenUsage;
use crate::domain::model::{
    CacheHints, FinishReason, ModelCapabilities, ModelOptions, ModelVisibility,
};
use crate::domain::tool::ToolSchema;

/// Executes a single-step LLM inference request against a configured provider.
#[derive(Debug, Clone)]
pub struct ModelGenerate {
    /// Canonical model identifier or `"model_name:provider_name"`.
    pub model_id: String,
    /// Expected configuration revision for stale-snapshot reconciliation.
    pub expected_config_revision: u64,
    /// Top-level system prompt.
    pub system_prompt: Option<String>,
    /// Assembled conversation message history.
    pub messages: Vec<ConversationMessage>,
    /// Available tool schemas for this step.
    pub tools: Vec<ToolSchema>,
    /// Allow provider-hosted search for this step, independently of local tools.
    pub allow_hosted_web_search: bool,
    /// Optional logical prefix-caching hints.
    pub cache_hints: Option<CacheHints>,
    /// Controls whether streaming delta events are broadcast.
    pub visibility: ModelVisibility,
    /// Sampling and reasoning options.
    pub options: ModelOptions,
    /// Cooperative cancellation token bound to the run.
    pub cancellation: CancellationToken,
}

/// Complete response returned by [`ModelGenerate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelGenerateReply {
    /// Complete assistant message including text, thinking, and ordered tool calls.
    pub assistant_message: ConversationMessage,
    /// Token usage metrics for this call.
    pub usage: TokenUsage,
    /// Normalized finish reason.
    pub finish_reason: FinishReason,
    /// Provider name that served the request.
    pub resolved_provider: String,
    /// Upstream provider response identifier, if returned.
    pub response_id: Option<String>,
}

impl Command for ModelGenerate {
    type Reply = Result<ModelGenerateReply, SystemError>;
}

/// Model descriptor returned by [`ModelList`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelDescriptor {
    /// Canonical model identifier.
    pub model_id: String,
    /// Provider hosting this model.
    pub provider: String,
    /// Optional human-readable display name.
    pub display_name: Option<String>,
    /// Declared model capabilities.
    pub capabilities: ModelCapabilities,
}

/// Queries configured providers and available models with their [`ModelCapabilities`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModelList;

impl Command for ModelList {
    type Reply = Result<Vec<ModelDescriptor>, SystemError>;
}

/// High-frequency text delta streamed when `visibility == ModelVisibility::UserFacing`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelTextDelta {
    /// Incremental assistant text fragment.
    pub delta: String,
    /// One-based request attempt counter (increments on retry after stream reset).
    pub attempt: u32,
}

impl Event for ModelTextDelta {
    fn delivery_class(&self) -> EventDeliveryClass {
        EventDeliveryClass::DroppableDelta
    }
}

/// High-frequency reasoning delta streamed when `visibility == ModelVisibility::UserFacing`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelThinkingDelta {
    /// Incremental reasoning text fragment.
    pub delta: String,
    /// One-based request attempt counter.
    pub attempt: u32,
}

impl Event for ModelThinkingDelta {
    fn delivery_class(&self) -> EventDeliveryClass {
        EventDeliveryClass::DroppableDelta
    }
}

/// Snapshot of one provider-hosted web action during user-facing generation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ModelWebSearch {
    /// Replace the previous snapshot with the same call ID in this attempt.
    pub call: crate::WebSearchCall,
    /// One-based request attempt counter.
    pub attempt: u32,
}

impl Event for ModelWebSearch {}

/// Final citation snapshot for one successful user-facing model attempt.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ModelCitations {
    /// Sources in answer order, with duplicate URLs merged.
    pub citations: Vec<crate::WebCitation>,
    /// One-based request attempt counter.
    pub attempt: u32,
}

impl Event for ModelCitations {}

/// High-frequency tool call argument delta streamed during `UserFacing` generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelToolCallDelta {
    /// Zero-based tool call index within the current assistant turn.
    pub index: usize,
    /// Tool call identifier once emitted by the provider.
    pub tool_call_id: Option<ToolCallId>,
    /// Tool name once emitted by the provider.
    pub tool_name: Option<String>,
    /// Incremental raw JSON argument fragment.
    pub arguments_delta: String,
    /// One-based request attempt counter.
    pub attempt: u32,
}

impl Event for ModelToolCallDelta {
    fn delivery_class(&self) -> EventDeliveryClass {
        EventDeliveryClass::DroppableDelta
    }
}

/// Critical notification that an interrupted stream is retrying from scratch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelStreamReset {
    /// Attempt number that failed mid-stream.
    pub failed_attempt: u32,
    /// Next attempt number starting fresh.
    pub next_attempt: u32,
    /// Human-readable reset reason.
    pub reason: String,
}

impl Event for ModelStreamReset {}

/// Broadcast immediately before dispatching an HTTP model attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRequestStarted {
    /// Model identifier.
    pub model_id: String,
    /// Resolved provider name.
    pub provider: String,
    /// One-based attempt counter.
    pub attempt: u32,
}

impl Event for ModelRequestStarted {}

/// Timing breakdown (in milliseconds) recorded for a model request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct ModelRequestTiming {
    /// End-to-end duration of the `ModelGenerate` request (including permit wait and retries).
    pub duration_ms: u64,
    /// Duration of the final HTTP attempt from dispatch to completion.
    pub attempt_duration_ms: u64,
    /// Time from dispatching the final HTTP attempt until its first streamed delta.
    pub ttft_ms: Option<u64>,
    /// Streaming duration from the first streamed delta until stream completion.
    pub decode_ms: Option<u64>,
}

/// Broadcast when a `UserFacing` model request completes or exhausts retries.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ModelRequestFinished {
    /// Model identifier.
    pub model_id: String,
    /// Resolved provider name.
    pub provider: String,
    /// Final token usage if available.
    pub usage: Option<TokenUsage>,
    /// Timing metrics recorded for this request when available.
    pub timing: Option<ModelRequestTiming>,
    /// Estimated request cost in micro-USD (`1e-6` USD) when the routed model declares pricing.
    pub cost_micros: Option<u64>,
    /// Whether the request succeeded.
    pub success: bool,
}

impl Event for ModelRequestFinished {}
