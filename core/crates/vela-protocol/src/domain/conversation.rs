//! Unified conversation messages and atomic `StepRecord` persistence units.

mod step;
use std::{fmt, sync::Arc};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::contracts::config::ModelProtocol;
use crate::core::id::{RunId, StepIndex};
use crate::domain::execution::TokenUsage;
use crate::domain::tool::{JsonValue, ToolCall, ToolResult};

/// Speaker role within a [`ConversationMessage`] stream (`system_prompt` lives at top level).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MessageRole {
    /// End-user or synthesized prompt turn.
    User,
    /// Model-generated turn (text, thinking, and optional tool calls).
    Assistant,
    /// Paired tool result turn.
    Tool,
}

/// Inline image snapshot shared by the draft, queue, and conversation history.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageInput {
    /// IANA image MIME type.
    pub media_type: String,
    /// Standard base64 without a data URL prefix.
    pub data: Arc<str>,
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
}

impl ImageInput {
    /// Visible placeholder in the editable draft and persisted transcript.
    pub const MARKER: &str = "[Image]";
}

impl fmt::Debug for ImageInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImageInput")
            .field("media_type", &self.media_type)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// Content fragment inside a [`ConversationMessage`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContentPart {
    /// Plain text segment.
    Text(String),
    /// User-provided image.
    Image(ImageInput),
    /// Reasoning/thinking block with optional provider signature for multi-turn verification.
    Thinking {
        /// Reasoning text produced by the model.
        text: String,
        /// Provider-specific verification signature passed back within the same provider.
        signature: Option<String>,
    },
}

/// Native assistant content used to replay signed blocks and their surrounding parts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderReplay {
    /// Protocol that produced the content.
    pub protocol: ModelProtocol,
    /// Configured provider that produced the content.
    pub provider: String,
    /// Wire model that produced the content.
    pub model: String,
    /// Ordered provider content blocks, including opaque signatures.
    pub parts: Vec<JsonValue>,
}

/// One cited web source, in order of first appearance in an assistant answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebCitation {
    /// Absolute HTTP(S) link supplied by the provider.
    pub url: String,
    /// Optional source title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Half-open UTF-8 byte ranges in [`ConversationMessage::plain_text`], when known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spans: Vec<std::ops::Range<usize>>,
}

/// A provider-hosted web action, kept separate from executable local tool calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSearchCall {
    /// Stable within a single model attempt.
    pub id: String,
    /// Action reported by the provider.
    pub action: WebSearchAction,
    /// Most recent known state of this call.
    pub status: WebSearchStatus,
}

/// Displayable parameters only. Native tool results and signatures stay in replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebSearchAction {
    /// One or more queries sent together.
    Search(Vec<String>),
    /// The model opened a search result.
    OpenPage(String),
    /// The model searched an opened page for a pattern.
    FindInPage {
        /// Page address.
        url: String,
        /// Text to find.
        pattern: String,
    },
}

/// Lifecycle of a provider-hosted web action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebSearchStatus {
    /// The provider has started the action.
    Running,
    /// The action finished successfully.
    Completed,
    /// The provider reported an error.
    Failed,
    /// The stream ended before the provider confirmed the result.
    Incomplete,
}

/// Unified conversation message exchanged across `Session`, `Context`, `Model`, and `Orchestrator`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationMessage {
    /// Message role.
    pub role: MessageRole,
    /// Ordered text, image and thinking content parts.
    pub parts: Vec<ContentPart>,
    /// Tool calls requested by the model (valid only when `role == MessageRole::Assistant`).
    pub tool_calls: Vec<ToolCall>,
    /// Tool execution results (valid only when `role == MessageRole::Tool`).
    pub tool_results: Vec<ToolResult>,
    /// Provider-hosted web activity for history display, in order of first appearance.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub web_searches: Vec<WebSearchCall>,
    /// Sources cited by the assistant, separate from its text and native replay.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citations: Vec<WebCitation>,
    /// Provider-specific assistant content for subsequent requests to the same route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_replay: Option<Box<ProviderReplay>>,
}

impl ConversationMessage {
    /// Constructs a plain-text user message.
    #[must_use]
    pub fn user_text(text: impl Into<String>) -> Self {
        Self::user_parts(vec![ContentPart::Text(text.into())])
    }

    /// Constructs a user turn preserving the order of text and images.
    #[must_use]
    pub const fn user_parts(parts: Vec<ContentPart>) -> Self {
        Self {
            role: MessageRole::User,
            parts,
            tool_calls: Vec::new(),
            tool_results: Vec::new(),
            web_searches: Vec::new(),
            citations: Vec::new(),
            provider_replay: None,
        }
    }

    /// Constructs an assistant message with the given parts and tool calls.
    #[must_use]
    pub const fn assistant(parts: Vec<ContentPart>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: MessageRole::Assistant,
            parts,
            tool_calls,
            tool_results: Vec::new(),
            web_searches: Vec::new(),
            citations: Vec::new(),
            provider_replay: None,
        }
    }

    /// Constructs a tool-role message carrying paired [`ToolResult`] items.
    #[must_use]
    pub const fn tool_results(tool_results: Vec<ToolResult>) -> Self {
        Self {
            role: MessageRole::Tool,
            parts: Vec::new(),
            tool_calls: Vec::new(),
            tool_results,
            web_searches: Vec::new(),
            citations: Vec::new(),
            provider_replay: None,
        }
    }

    /// Concatenates all [`ContentPart::Text`] segments in order.
    #[must_use]
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for part in &self.parts {
            if let ContentPart::Text(text) = part {
                out.push_str(text);
            }
        }
        out
    }

    /// Text for titles and transcripts, including a placeholder for each image.
    #[must_use]
    pub fn display_text(&self) -> String {
        self.parts
            .iter()
            .filter_map(|part| match part {
                ContentPart::Text(text) => Some(text.as_str()),
                ContentPart::Image(_) => Some(ImageInput::MARKER),
                ContentPart::Thinking { .. } => None,
            })
            .collect()
    }

    /// Whether the message contains an image.
    #[must_use]
    pub fn has_image(&self) -> bool {
        self.parts
            .iter()
            .any(|part| matches!(part, ContentPart::Image(image) if !image.data.is_empty()))
    }

    /// Returns whether a text segment contains a non-whitespace character.
    #[must_use]
    pub fn has_text(&self) -> bool {
        self.parts
            .iter()
            .any(|part| matches!(part, ContentPart::Text(text) if !text.trim().is_empty()))
    }
}

/// Lifecycle state of a persisted [`StepRecord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StepStatus {
    /// Tools are currently executing; incomplete slots hold placeholder results.
    InProgress,
    /// Step finished normally (text-only or all tool results finalized).
    Complete,
    /// Step was cancelled mid-execution with remaining slots filled as `ToolCancelled`.
    Cancelled,
    /// Process crashed while `InProgress` and was reconciled on startup recovery.
    Interrupted,
}

/// Validation failure raised when a [`StepRecord`] violates pairing invariants.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StepValidationError {
    /// `assistant_message.role` was not [`MessageRole::Assistant`].
    #[error("step assistant_message must have role Assistant")]
    InvalidAssistantRole,
    /// `tool_results` count does not match `assistant_message.tool_calls` count.
    #[error("tool_results length ({actual}) does not match tool_calls length ({expected})")]
    ToolCountMismatch {
        /// Number of `tool_calls` in `assistant_message`.
        expected: usize,
        /// Number of `tool_results` in [`StepRecord`].
        actual: usize,
    },
    /// Assistant contains tool-role output or a result has a mismatched name/report.
    #[error("invalid tool execution at index {index}")]
    InvalidExecution {
        /// Zero-based execution index.
        index: usize,
    },
    /// A `tool_results[index].tool_call_id` does not match `tool_calls[index].id`.
    #[error("tool_call_id mismatch at index {index}")]
    ToolCallIdMismatch {
        /// Zero-based position where mismatch occurred.
        index: usize,
    },
}

/// Minimum atomic persistence unit committed to `Session` history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRecord {
    /// Run identifier owning this step.
    pub run_id: RunId,
    /// One-based step index within the run.
    pub step_index: StepIndex,
    /// Assistant output for this step (plain text or with `tool_calls`).
    pub assistant_message: ConversationMessage,
    /// Tool results paired strictly by length, order, and `tool_call_id` with `tool_calls`.
    pub tool_results: Vec<ToolResult>,
    /// Token usage recorded for this step's model generation.
    pub usage: TokenUsage,
    /// Current persistence status of this step.
    pub status: StepStatus,
}

impl StepRecord {
    /// Validates that `assistant_message` has role `Assistant` and that `tool_results`
    /// matches `assistant_message.tool_calls` in length, order, and `tool_call_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StepValidationError`] if any pairing invariant is violated.
    pub fn validate_pairing(&self) -> Result<(), StepValidationError> {
        if self.assistant_message.role != MessageRole::Assistant
            || !self.assistant_message.tool_results.is_empty()
        {
            return Err(StepValidationError::InvalidAssistantRole);
        }

        let calls = &self.assistant_message.tool_calls;
        if calls.len() != self.tool_results.len() {
            return Err(StepValidationError::ToolCountMismatch {
                expected: calls.len(),
                actual: self.tool_results.len(),
            });
        }

        for (index, (call, result)) in calls.iter().zip(&self.tool_results).enumerate() {
            if call.id != result.tool_call_id {
                return Err(StepValidationError::ToolCallIdMismatch { index });
            }
            if call.name != result.tool_name
                || !step::valid_execution(call, &result.outcome, self.status)
            {
                return Err(StepValidationError::InvalidExecution { index });
            }
        }

        Ok(())
    }
}
