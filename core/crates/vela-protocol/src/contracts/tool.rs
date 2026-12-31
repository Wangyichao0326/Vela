//! Capability micro-contract for the `Tool` registry and execution facade.

mod summary;

use thiserror::Error;
use tokio_util::sync::CancellationToken;

use crate::core::envelope::{Command, Event};
use crate::core::error::{ModelErrorCode, SystemError};
use crate::core::id::ToolCallId;
use crate::core::opcode::Opcode;
use crate::domain::tool::{
    JsonValue, ToolAdvisory, ToolArguments, ToolCall, ToolExposure, ToolFilter, ToolOutcome,
    ToolResult, ToolRiskLevel, ToolSchema,
};

pub use summary::{delegation_task, shell_command, summarize_tool_arguments};

/// Stable name of the built-in public web search function.
pub const WEB_SEARCH: &str = "web_search";

/// Native entry point for a previously discovered extension.
pub const INVOKE_TOOL: &str = "invoke_tool";

/// Legacy built-in read-only sub-agent tool name (used in `Standard` mode).
pub const DELEGATE_TASK: &str = "delegate_task";

/// Built-in unified delegation tool name for `Manager` + `Worker` hybrid mode.
pub const WORKER_TOOL: &str = "worker";

/// Permission mode for a [`WORKER_TOOL`] invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerMode {
    /// Parallel read-only survey (blocks `edit`, `mcp__`, and nested delegation).
    #[default]
    ReadOnly,
    /// Serial writable execution (enables `edit` and `mcp__`, blocks nested delegation).
    Write,
}

/// Returns `true` for any built-in delegation tool name (`delegate_task` or `worker`).
#[must_use]
pub fn is_delegate_tool(name: &str) -> bool {
    matches!(name, DELEGATE_TASK | WORKER_TOOL)
}

/// Placeholder values models sometimes pass for `worker.resume` that mean "no resume".
const WORKER_RESUME_PLACEHOLDERS: [&str; 3] = ["none", "initial", "null"];

/// Maximum characters kept in a non-delegated `ToolFinished.output_summary`.
const OUTPUT_SUMMARY_CHARS: usize = 240;

/// Returns `true` when a `worker` `resume` string is a placeholder meaning "start a fresh worker".
///
/// Matching ignores surrounding whitespace and ASCII case. Exact session IDs are never altered.
#[must_use]
pub fn is_worker_resume_placeholder(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty()
        && WORKER_RESUME_PLACEHOLDERS
            .iter()
            .any(|placeholder| trimmed.eq_ignore_ascii_case(placeholder))
}

/// One complete discovery page, both model-visible and durable.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DiscoveryPage {
    /// Complete, unsliced definitions.
    pub tools: Vec<ToolSchema>,
    /// First unreturned match for the same query.
    pub next_offset: Option<usize>,
    /// Already loaded matches omitted from this page.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub already_loaded: Vec<String>,
}

/// Replace the list of model-backed search routes, without registering plugin schemas.
#[derive(Debug, Clone)]
pub struct WebSearchBackends {
    /// Global search selection from this provider snapshot.
    pub config: crate::contracts::config::WebSearchConfig,
    /// Eligible fully qualified routes served by this handler.
    pub models: Vec<String>,
    /// Mode B handler that executes a selected route.
    pub target_opcode: Opcode,
}

impl Command for WebSearchBackends {
    type Reply = Result<(), ToolRegisterError>;
}

/// Private arguments sent to a model backend after validating the public query.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSearchRequest {
    /// Trusted route selected by Tool, never supplied by the calling model.
    pub model: String,
    /// Public search terms.
    pub query: String,
}

/// Source information persisted with the tool result. Answer offsets belong to the inner answer.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct WebSearchMetadata {
    /// Route that performed the search.
    pub model: String,
    /// Deduplicated citations without inner answer offsets.
    pub sources: Vec<crate::WebCitation>,
    /// A length limit interrupted generation, so only sources are returned.
    #[serde(default)]
    pub truncated: bool,
    /// Total model usage including any provider continuations.
    pub usage: crate::TokenUsage,
}

/// Built-in internal policy-only skill page reader name. Never exposed to the model.
pub const READ_SKILL_PAGE: &str = "read_skill_page";

/// Execution backend mode of a registered tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolExecutionMode {
    /// In-process Mode A tool executed in the `Tool` worker pool.
    ModeA,
    /// Independent `Bus` Mode B plugin tool invoked via dynamic `Opcode`.
    ModeB,
    /// Workspace plan tool (`files` / `edit`) compiled and authorized via `FilesystemPlan`.
    FilesystemPlan,
    /// Built-in tool intercepted and handled directly by `Orchestrator` (`delegate_task`, `invoke_tool`, `activate_skill`, `discover_skills`).
    OrchestratorBuiltin,
    /// Built-in `web_search` function routed to the calling session's model when eligible.
    SessionWebSearch,
    /// Provider-hosted capability (`web_search` in Hosted mode) routed by `Model`.
    ProviderHosted,
    /// Internal kernel/policy-only capability (`read_skill_page`).
    Internal,
}

/// Summary metadata returned by [`ToolList`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolDescriptorSummary {
    /// Process-local registration identity. Changes on plugin replacement even for identical schemas.
    pub registration_id: u64,
    /// Tool schema.
    pub schema: ToolSchema,
    /// Declared risk classification.
    pub risk_level: ToolRiskLevel,
    /// Exposure category controlling LLM visibility and progressive disclosure.
    pub exposure: ToolExposure,
    /// Execution mode.
    pub mode: ToolExecutionMode,
    /// Whether this tool is restricted to main sessions (hidden from sub-sessions).
    pub main_session_only: bool,
}

/// Target selector for [`ToolUnregister`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolUnregisterTarget {
    /// Unregister a single tool by exact name.
    ByName(String),
    /// Unregister all tools owned by the specified plugin/module identifier.
    ByOwner(String),
}

/// Registration error returned by [`ToolRegister`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ToolRegisterError {
    /// A tool with the same name is already registered.
    #[error("tool {name:?} is already registered")]
    DuplicateTool {
        /// Conflicting tool name.
        name: String,
    },
    /// Supplied JSON Schema failed compilation or validation.
    #[error("invalid JSON schema for tool {name:?}: {reason}")]
    InvalidSchema {
        /// Tool name.
        name: String,
        /// Schema compilation error message.
        reason: String,
    },
}

/// Executes a single [`ToolCall`] with allowlist verification, schema validation, and timeout.
#[derive(Debug, Clone)]
pub struct ToolExecute {
    /// Require this exact extension descriptor at dispatch, even if the registry changed during approval.
    pub expected_extension: Option<Box<ToolDescriptorSummary>>,
    /// Tool call to validate and execute.
    pub tool_call: ToolCall,
    /// Active profile allowlist enforced at execution time.
    pub tool_allowlist: ToolFilter,
    /// Optional per-call timeout override in milliseconds.
    pub timeout_override_ms: Option<u64>,
    /// Active session model ID supplied by `Orchestrator` for session-scoped built-in tools.
    pub caller_model_id: Option<String>,
    /// Cooperative cancellation token bound to the run.
    pub cancellation: CancellationToken,
}

impl Command for ToolExecute {
    type Reply = Result<ToolResult, SystemError>;
}

/// Queries registered tool descriptors, optionally filtered by a [`ToolFilter`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ToolList {
    /// Optional allowlist/denylist filter (`None` returns all registered tools).
    pub filter: Option<ToolFilter>,
}

impl Command for ToolList {
    type Reply = Result<Vec<ToolDescriptorSummary>, SystemError>;
}

/// Dynamically registers a Mode B plugin tool backed by a `Bus` [`Opcode`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRegister {
    /// Owning module/plugin identifier for bulk unregistration.
    pub owner_id: String,

    /// Tool schema.
    pub schema: ToolSchema,
    /// Declared risk level.
    pub risk_level: ToolRiskLevel,
    /// Target command `Opcode` receiving [`ToolInvoke`].
    pub target_opcode: Opcode,
    /// Optional default execution timeout in milliseconds.
    pub default_timeout_ms: Option<u64>,
}

impl Command for ToolRegister {
    type Reply = Result<(), ToolRegisterError>;
}

/// Apply a single owner's catalog change atomically, preserving unchanged registrations.
pub struct ToolDelta {
    /// Plugin owning all removed and added entries.
    pub owner_id: String,
    /// Names to remove, including old versions of changed tools.
    pub removed: Vec<String>,
    /// New and changed tools.
    pub added: Vec<ToolRegister>,
}

impl Command for ToolDelta {
    type Reply = Result<(), ToolRegisterError>;
}

/// Dynamically unregisters Mode B plugin tool(s) and fails any in-flight invocations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolUnregister {
    /// Selector identifying tools to remove.
    pub target: ToolUnregisterTarget,
}

impl Command for ToolUnregister {
    type Reply = Result<usize, SystemError>;
}

/// Unified Mode B forwarding command dispatched to a plugin's registered `target_opcode`.
#[derive(Debug, Clone)]
pub struct ToolInvoke {
    /// Unique dispatch sequence number used to correlate replies.
    pub dispatch_id: u64,
    /// Original tool call identifier.
    pub tool_call_id: ToolCallId,
    /// Target tool name.
    pub tool_name: String,
    /// Schema-validated JSON arguments.
    pub arguments: JsonValue,
    /// Effective timeout budget in milliseconds.
    pub timeout_ms: u64,
    /// Cooperative cancellation token.
    pub cancellation: CancellationToken,
}

/// Reply returned by a Mode B plugin for [`ToolInvoke`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolInvokeReply {
    /// Echoed dispatch sequence identifier.
    pub dispatch_id: u64,
    /// Tool execution outcome.
    pub outcome: ToolOutcome,
}

impl Command for ToolInvoke {
    type Reply = ToolInvokeReply;
}

/// Invalidates cached descriptors after an extension has been registered or removed.
#[derive(Debug, Clone, Copy)]
pub struct ToolRegistryChanged;

impl Event for ToolRegistryChanged {}

/// Broadcast before tool execution or when the orchestrator accepts a delegation for processing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolStarted {
    /// Tool call identifier.
    pub tool_call_id: ToolCallId,
    /// Tool name.
    pub tool_name: String,
    /// Risk level of the tool.
    pub risk_level: ToolRiskLevel,
    /// Truncated/redacted arguments summary for UI rendering.
    pub args_summary: String,
    /// Full submitted command for a validated built-in shell call.
    pub command: Option<String>,
    /// Full task text for a delegation call (`worker` or `delegate_task`).
    ///
    /// Distinct from the single-line `args_summary` and symmetric with `command`
    /// for validated built-in shell calls; preserves the original text verbatim,
    /// including line breaks.
    pub task: Option<String>,
}

impl Event for ToolStarted {}

/// Broadcast after a tool invocation finishes (success, Tier 1 failure, or cancellation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolFinished {
    /// Tool call identifier.
    pub tool_call_id: ToolCallId,
    /// Tool name.
    pub tool_name: String,
    /// Whether the tool succeeded.
    pub success: bool,
    /// Typed operation report for a workspace call.
    pub report: Option<std::sync::Arc<crate::FilesystemReport>>,
    /// Output summary for live observability. Delegation tools (`worker`,
    /// `delegate_task`) keep their child report verbatim; other tools are
    /// truncated to a bounded preview.
    pub output_summary: String,
    /// Tier 1 error code when `success == false`.
    pub error_code: Option<ModelErrorCode>,
    /// Non-fatal advisory when the call ran but a better-suited route exists.
    pub advisory: Option<ToolAdvisory>,
}

impl ToolFinished {
    /// Builds the same card for live execution and history. Search previews belong
    /// to the event only, leaving the stored outcome and wire summaries unchanged.
    #[must_use]
    pub fn from_call(call: &ToolCall, outcome: &ToolOutcome) -> Self {
        let mut event = Self::from_outcome(&call.id, &call.name, outcome);
        if call.name == "files"
            && let ToolArguments::Valid(args) = &call.arguments
            && let Some(report) = &mut event.report
        {
            summary::attach_search_previews(report, args);
        }
        event
    }

    /// Builds a live summary without truncating the persisted tool result. Delegation
    /// tools keep their full child report; other tools get a bounded preview.
    #[must_use]
    pub fn from_outcome(call_id: &ToolCallId, tool_name: &str, outcome: &ToolOutcome) -> Self {
        let (text, error_code) = match outcome {
            ToolOutcome::Success { content, .. } => (content, None),
            ToolOutcome::Error { code, message, .. } => (message, Some(*code)),
        };
        let advisory = outcome.advisory();
        let output_summary = summary::filesystem_result(tool_name, outcome).unwrap_or_else(|| {
            if is_delegate_tool(tool_name) {
                return text.clone();
            }
            let mut chars = text.chars();
            let mut summary: String = chars.by_ref().take(OUTPUT_SUMMARY_CHARS).collect();
            if chars.next().is_some() {
                summary.push_str("...");
            }
            summary
        });
        Self {
            tool_call_id: call_id.clone(),
            tool_name: tool_name.to_owned(),
            success: error_code.is_none(),
            report: outcome.report().cloned(),
            output_summary,
            error_code,
            advisory,
        }
    }
}

impl Event for ToolFinished {}

/// Reports an observed runtime anomaly while a tool execution is still active.
///
/// The event is for live observability. A tool that needs a model decision must also return the
/// observation in its tool result so the normal model/tool loop can act on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolException {
    /// Tool call that owns the execution.
    pub tool_call_id: ToolCallId,
    /// Registered tool name.
    pub tool_name: String,
    /// Opaque execution identifier accepted by that tool's follow-up actions.
    pub execution_id: String,
    /// Short anomaly classification.
    pub kind: String,
    /// Bounded diagnostic details from the watchdog.
    pub details: String,
}

impl Event for ToolException {}
