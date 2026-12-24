//! Tool descriptors, invocation arguments, outcomes, and allowlist filters.

pub mod report;
use report::FilesystemReport;
use std::collections::BTreeSet;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::core::error::{ModelErrorCode, ModelFacingError};
use crate::core::id::ToolCallId;

/// Dynamically typed JSON value used for validated tool arguments and metadata.
pub type JsonValue = serde_json::Value;

/// JSON Schema document describing a tool's input parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JsonSchema(JsonValue);

impl JsonSchema {
    /// Wraps a raw [`JsonValue`] as a [`JsonSchema`].
    #[must_use]
    pub const fn new(value: JsonValue) -> Self {
        Self(value)
    }

    /// Returns a shared reference to the underlying JSON value.
    #[must_use]
    pub const fn as_value(&self) -> &JsonValue {
        &self.0
    }

    /// Consumes this wrapper and returns the inner [`JsonValue`].
    #[must_use]
    pub fn into_inner(self) -> JsonValue {
        self.0
    }
}

impl From<JsonValue> for JsonSchema {
    fn from(value: JsonValue) -> Self {
        Self(value)
    }
}

/// Controls whether and how a registered tool is exposed to the LLM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ToolExposure {
    /// Always included in the model's tool definitions when permitted by profile/session rules.
    Core,
    /// Extension tool accessed via `discover_tools` and `invoke_tool`.
    #[default]
    Extension,
    /// Provider-hosted capability (e.g. `web_search` in Hosted mode).
    /// Governed by `tool_allowlist` and model capabilities in `Context`,
    /// then mapped to the provider's native server tool in `Model`.
    ProviderHosted,
    /// Internal kernel/policy-only capability (e.g. `read_skill_page`).
    /// Never exposed in LLM tool schemas or `discover_tools`.
    InternalOnly,
}

/// Risk classification for a tool, defaulting conservatively to [`Self::Mutating`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ToolRiskLevel {
    /// Side-effect-free filesystem or search operations.
    ReadOnly,
    /// Workspace-modifying operations such as file edits.
    #[default]
    Mutating,
    /// High-impact or shell execution operations.
    Destructive,
}

/// Self-describing schema exposed to LLM providers and validators.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSchema {
    /// Unique tool name.
    pub name: String,
    /// Concise model-facing tool description.
    pub description: String,
    /// JSON Schema for tool arguments.
    pub parameters_schema: JsonSchema,
}

/// Parsed or malformed tool call arguments produced by `Model`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolArguments {
    /// Syntactically valid JSON arguments ready for schema validation.
    Valid(JsonValue),
    /// Malformed raw JSON preserved so `Tool` can return `InvalidToolArgs` to the model.
    Malformed {
        /// Raw unparsed argument string emitted by the model.
        raw: String,
        /// JSON parse error description.
        error: String,
    },
}

/// Single tool invocation requested by an assistant message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Unique call identifier used to pair with [`ToolResult`].
    pub id: ToolCallId,
    /// Target tool name.
    pub name: String,
    /// Parsed or malformed invocation arguments.
    pub arguments: ToolArguments,
}

/// Non-fatal advisory attached when a tool ran but a better-suited route exists.
///
/// The call itself completed: the advisory only steers the next attempt, so it
/// never turns a result into a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolAdvisory {
    /// A plain workspace listing, read, or search ran through `shell`; `files` fits better.
    PreferFiles,
    /// The command prefixed `cd <workspace> &&` even though it already starts there.
    RedundantCd,
}

impl ToolAdvisory {
    /// Stable tag carried in [`ToolOutcome`] metadata and rendered by the UI.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreferFiles => "prefer_files",
            Self::RedundantCd => "redundant_cd",
        }
    }

    /// Parses a tag produced by [`Self::as_str`].
    #[must_use]
    pub fn from_tag(tag: &str) -> Option<Self> {
        match tag {
            "prefer_files" => Some(Self::PreferFiles),
            "redundant_cd" => Some(Self::RedundantCd),
            _ => None,
        }
    }
}

/// Metadata key carrying a [`ToolAdvisory`] tag inside a successful [`ToolOutcome`].
pub const ADVISORY_METADATA_KEY: &str = "advisory";

/// Execution outcome of a single tool invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolOutcome {
    /// Tool succeeded and produced output text plus optional structured metadata.
    Success {
        /// Trusted workspace execution facts, never part of the model output.
        #[serde(skip_serializing_if = "Option::is_none")]
        report: Option<Arc<FilesystemReport>>,
        /// Text output returned to the model.
        content: String,
        /// Optional structured metadata for UI or working state updates.
        #[serde(skip_serializing_if = "Option::is_none")]
        metadata: Option<JsonValue>,
    },
    /// Tier 1 business/execution error fed back to the model.
    Error {
        /// A failure can carry confirmed partial writes or per-operation diagnostics.
        #[serde(skip_serializing_if = "Option::is_none")]
        report: Option<Arc<FilesystemReport>>,
        /// Structured error classification.
        code: ModelErrorCode,
        /// Error explanation.
        message: String,
        /// Whether retrying the call may succeed.
        retryable: bool,
    },
}

impl ToolOutcome {
    /// Returns the same report for successful and failed calls.
    #[must_use]
    pub fn report(&self) -> Option<&Arc<FilesystemReport>> {
        match self {
            Self::Success { report, .. } | Self::Error { report, .. } => report.as_ref(),
        }
    }

    /// Attaches an executor-produced receipt.
    #[must_use]
    pub fn with_report(mut self, receipt: FilesystemReport) -> Self {
        match &mut self {
            Self::Success { report, .. } | Self::Error { report, .. } => {
                *report = Some(Arc::new(receipt));
            }
        }
        self
    }

    /// Attaches an advisory tag to a successful outcome's metadata.
    ///
    /// Failures are left alone: the error already tells the model what went wrong,
    /// and a suggestion would only blur it.
    #[must_use]
    pub fn with_advisory(mut self, advisory: ToolAdvisory) -> Self {
        let Self::Success { metadata, .. } = &mut self else {
            return self;
        };
        let entry = metadata.get_or_insert_with(|| JsonValue::Object(serde_json::Map::new()));
        if !entry.is_object() {
            *entry = JsonValue::Object(serde_json::Map::new());
        }
        if let JsonValue::Object(map) = entry {
            map.insert(
                ADVISORY_METADATA_KEY.to_owned(),
                JsonValue::String(advisory.as_str().to_owned()),
            );
        }
        self
    }

    /// Advisory the tool attached to a successful outcome, if any.
    #[must_use]
    pub fn advisory(&self) -> Option<ToolAdvisory> {
        let Self::Success {
            metadata: Some(metadata),
            ..
        } = self
        else {
            return None;
        };
        metadata
            .get(ADVISORY_METADATA_KEY)?
            .as_str()
            .and_then(ToolAdvisory::from_tag)
    }

    /// Classify failures without a worker receipt, including crash recovery.
    #[must_use]
    pub fn for_tool(self, name: &str) -> Self {
        match (&self, name) {
            (
                Self::Error {
                    code: ModelErrorCode::ToolInterrupted,
                    report: None,
                    ..
                },
                "edit",
            ) => self.with_report(FilesystemReport::Unknown),
            (Self::Error { report: None, .. }, "files" | "edit") => {
                self.with_report(FilesystemReport::Failed)
            }
            _ => self,
        }
    }
}

impl From<ModelFacingError> for ToolOutcome {
    fn from(err: ModelFacingError) -> Self {
        Self::Error {
            report: None,
            code: err.code,
            message: err.message,
            retryable: err.retryable,
        }
    }
}

/// Only trusted built-in output types can request protected retention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionPolicy {
    /// Ordinary observations can be reduced.
    Normal,
    /// Complete tool definitions must survive all reductions.
    Protected,
}

/// Paired result for a [`ToolCall`] stored in [`crate::StepRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    /// Identifier of the corresponding [`ToolCall`].
    pub tool_call_id: ToolCallId,
    /// Name of the invoked tool.
    pub tool_name: String,
    /// Execution outcome (success or Tier 1 error).
    pub outcome: ToolOutcome,
}

impl ToolResult {
    /// Classify by the trusted route, never by plugin-provided metadata flags.
    #[must_use]
    pub fn retention(&self) -> RetentionPolicy {
        if self.tool_name == "discover_tools" && matches!(self.outcome, ToolOutcome::Success { .. })
        {
            RetentionPolicy::Protected
        } else {
            RetentionPolicy::Normal
        }
    }

    /// An unsettled slot in an in-progress step.
    #[must_use]
    pub fn pending(tool_call_id: ToolCallId, tool_name: impl Into<String>) -> Self {
        Self {
            tool_call_id,
            tool_name: tool_name.into(),
            outcome: ModelFacingError::new(ModelErrorCode::ToolPending, String::new(), false)
                .into(),
        }
    }

    /// Creates a successful [`ToolResult`].
    #[must_use]
    pub fn success(
        tool_call_id: ToolCallId,
        tool_name: impl Into<String>,
        content: impl Into<String>,
        metadata: Option<JsonValue>,
    ) -> Self {
        Self {
            tool_call_id,
            tool_name: tool_name.into(),
            outcome: ToolOutcome::Success {
                report: None,
                content: content.into(),
                metadata,
            },
        }
    }

    /// Creates an error [`ToolResult`] from a [`ModelFacingError`].
    #[must_use]
    pub fn from_error(
        tool_call_id: ToolCallId,
        tool_name: impl Into<String>,
        error: ModelFacingError,
    ) -> Self {
        let tool_name = tool_name.into();
        let outcome = ToolOutcome::from(error).for_tool(&tool_name);
        Self {
            tool_call_id,
            tool_name,
            outcome,
        }
    }

    /// Returns `true` when this result represents a Tier 1 error.
    #[must_use]
    pub const fn is_error(&self) -> bool {
        matches!(self.outcome, ToolOutcome::Error { .. })
    }
}

/// Allowlist/denylist filter controlling which tools are visible and executable.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ToolFilter {
    /// All registered tools are allowed.
    #[default]
    All,
    /// Only the listed tool names are allowed.
    Allow(Vec<String>),
    /// All tools except the listed tool names are allowed.
    Deny(Vec<String>),
}

impl ToolFilter {
    /// Returns `true` if `tool_name` is permitted by this filter.
    #[must_use]
    pub fn allows(&self, tool_name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Allow(allowed) => allowed.iter().any(|name| name == tool_name),
            Self::Deny(denied) => !denied.iter().any(|name| name == tool_name),
        }
    }

    /// Returns a filter that always permits the built-in `files` and `shell` tools.
    #[must_use]
    pub fn with_baseline_tools(&self) -> Self {
        match self {
            Self::All => Self::All,
            Self::Allow(allowed) => {
                let mut allowed = allowed.clone();
                for name in ["files", "shell"] {
                    if !allowed.iter().any(|item| item == name) {
                        allowed.push(name.to_owned());
                    }
                }
                Self::Allow(allowed)
            }
            Self::Deny(denied) => Self::Deny(
                denied
                    .iter()
                    .filter(|name| !matches!(name.as_str(), "files" | "shell"))
                    .cloned()
                    .collect(),
            ),
        }
    }

    /// Computes a monotonically stricter filter representing the intersection of `self` and `other`.
    #[must_use]
    pub fn tighten(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::All, rhs) => rhs.clone(),
            (lhs, Self::All) => lhs.clone(),
            (Self::Allow(lhs), Self::Allow(rhs)) => {
                let rhs_set: BTreeSet<&str> = rhs.iter().map(String::as_str).collect();
                let narrowed = lhs
                    .iter()
                    .filter(|name| rhs_set.contains(name.as_str()))
                    .cloned()
                    .collect();
                Self::Allow(narrowed)
            }
            (Self::Allow(allowed), Self::Deny(denied))
            | (Self::Deny(denied), Self::Allow(allowed)) => {
                let deny_set: BTreeSet<&str> = denied.iter().map(String::as_str).collect();
                let narrowed = allowed
                    .iter()
                    .filter(|name| !deny_set.contains(name.as_str()))
                    .cloned()
                    .collect();
                Self::Allow(narrowed)
            }
            (Self::Deny(lhs), Self::Deny(rhs)) => {
                let union: BTreeSet<String> = lhs.iter().chain(rhs.iter()).cloned().collect();
                Self::Deny(union.into_iter().collect())
            }
        }
    }
}
