//! Core communication primitives, error models, domain types, and micro-contracts
//! shared across all Vela single-process kernel crates.

pub mod contracts;
pub mod core;
pub mod domain;

pub use tokio_util::sync::CancellationToken;

pub use core::envelope::{
    Command, Envelope, Event, EventDeliveryClass, MessageMeta, Timestamp, TraceContext,
};
pub use core::error::{BusError, ModelErrorCode, ModelFacingError, SystemError};
pub use core::id::{
    ApprovalId, FolderId, MessageId, ParentRunId, ProfileId, ProtocolIdError, RunId, SecretString,
    SessionId, StepIndex, ToolCallId, TrashBatchId,
};
pub use core::opcode::{Opcode, OpcodeKind};

pub use domain::conversation::{
    ContentPart, ConversationMessage, ImageInput, MessageRole, ProviderReplay, StepRecord,
    StepStatus, StepValidationError, WebCitation, WebSearchAction, WebSearchCall, WebSearchStatus,
};
pub use domain::execution::{
    ApprovalDecision, ApprovalScope, CancelReason, PolicyDecision, PolicyMode, RunOutcome,
    RunStatus, RunSummary, SessionRole, TokenUsage,
};
pub use domain::model::{
    CacheHints, FinishReason, Modality, ModelCapabilities, ModelOptions, ModelPricing,
    ModelVisibility, ProfileSnapshot, ThinkingCapability, ThinkingEffort, ThinkingMode,
};
pub use domain::tool::report::*;
pub use domain::tool::{
    ADVISORY_METADATA_KEY, JsonSchema, JsonValue, RetentionPolicy, ToolAdvisory, ToolArguments,
    ToolCall, ToolExposure, ToolFilter, ToolOutcome, ToolResult, ToolRiskLevel, ToolSchema,
};
