//! Event envelopes and their allowlisted payloads.

use std::fmt;

use serde::{Deserialize, Serialize};

use super::{
    AssertionSummary, CaseConfigSummary, CaseOutcome, CoreEventSummary, CoreMemorySample,
    Diagnostic, FieldDifference,
};
use crate::CasePhase;

/// A complete event line in a batch journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchEvent {
    /// Identifier assigned to the batch by its caller.
    pub batch_id: String,
    /// Identifier of the case that generated the event.
    pub case_id: String,
    /// Batch-wide sequence starting at one.
    pub seq: u64,
    /// Milliseconds since the batch writer was initialized.
    pub elapsed_ms: u64,
    /// Observation time in microseconds since batch initialization, before sequence ordering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_us: Option<u64>,
    /// The event's kind and corresponding payload, serialized as `kind` and `data`.
    #[serde(flatten)]
    pub event: BatchEventData,
}

impl BatchEvent {
    /// Returns the event category without inspecting its payload.
    #[must_use]
    pub const fn kind(&self) -> BatchEventKind {
        self.event.kind()
    }
}

/// Categories of events written to the batch journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchEventKind {
    /// A case entered the running state.
    CaseStarted,
    /// A case published its final outcome.
    CaseFinished,
    /// A case entered a different lifecycle phase.
    PhaseChanged,
    /// An assertion evaluated an observation.
    Assertion,
    /// The process sampled resident memory around Core boot.
    CoreMemory,
    /// A load wave reached simultaneous streaming before its model gate opened.
    ConcurrentSessions,
    /// The test client submitted a request.
    ClientRequest,
    /// The test client received a response.
    ClientResponse,
    /// The test client observed a Core event.
    CoreEvent,
    /// The model mock observed an HTTP request.
    ModelRequest,
    /// The model mock served a response or observed its stream ending.
    ModelResponse,
    /// A participant reported a diagnostic.
    Error,
}

impl fmt::Display for BatchEventKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::CaseStarted => "case_started",
            Self::CaseFinished => "case_finished",
            Self::PhaseChanged => "phase_changed",
            Self::Assertion => "assertion",
            Self::CoreMemory => "core_memory",
            Self::ConcurrentSessions => "concurrent_sessions",
            Self::ClientRequest => "client_request",
            Self::ClientResponse => "client_response",
            Self::CoreEvent => "core_event",
            Self::ModelRequest => "model_request",
            Self::ModelResponse => "model_response",
            Self::Error => "error",
        };
        formatter.write_str(name)
    }
}

/// Event details that can be submitted to a batch journal.
///
/// Callers supply diagnostic summaries. The format has no field for raw HTTP headers,
/// provider credentials, full request bodies, or process environment snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum BatchEventData {
    /// A case entered the running state.
    CaseStarted {
        /// Identifier of the suite that owns the case.
        suite_id: String,
        /// Display title of the case.
        title: String,
        /// Labels assigned to the case.
        tags: Vec<String>,
        /// Time budget for setup, execution, and verification in milliseconds.
        timeout_ms: u64,
        /// Reportable configuration overrides and effective settings.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        config: Option<CaseConfigSummary>,
    },
    /// The runner determined the final outcome after cleanup.
    CaseFinished {
        /// Final outcome determined by the runner.
        status: CaseOutcome,
        /// Counts of assertions evaluated during the case.
        assertions: AssertionSummary,
        /// Primary cause when the case failed.
        error: Option<Diagnostic>,
        /// Additional failures in cleanup order.
        cleanup_errors: Vec<Diagnostic>,
    },
    /// A case entered a lifecycle phase.
    PhaseChanged {
        /// Phase that just began.
        phase: CasePhase,
    },
    /// A named assertion evaluated an observation.
    Assertion {
        /// Scenario step identifier.
        step_id: String,
        /// Name of the assertion.
        name: String,
        /// Summary of the expected value.
        expected: String,
        /// Summary of the observed value.
        actual: String,
        /// Whether the observation satisfied the assertion.
        passed: bool,
    },
    /// Resident memory sampled around a successful Core boot.
    CoreMemory(CoreMemorySample),
    /// Simultaneous sessions and process memory observed before opening a wave's model gate.
    ConcurrentSessions {
        /// One-based wave number.
        wave: u32,
        /// Sessions observed streaming at the same time.
        sessions: u32,
        /// Resident bytes in the E2E process, if available from the OS.
        resident_bytes: Option<u64>,
    },
    /// The client submitted a request through Core's facade.
    ClientRequest {
        /// Public client operation.
        operation: String,
        /// Correlation identifier of the request.
        request_id: String,
    },
    /// The client received a reply to a request.
    ClientResponse {
        /// Public client operation.
        operation: String,
        /// Correlation identifier of the request.
        request_id: String,
        /// Reply type or error reply kind.
        reply_kind: String,
        /// Run identifier allocated by a successful start request.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<String>,
        /// Whether a known request no longer had an active waiter.
        #[serde(default)]
        late: bool,
        /// Failure detail when the reply was an error.
        error: Option<Diagnostic>,
    },
    /// The client observed a Core event.
    CoreEvent(CoreEventSummary),
    /// The mock evaluated an incoming model request.
    ModelRequest {
        /// Request number in the case's model ledger.
        request_seq: u64,
        /// Model script entry used for matching, if present.
        step_id: Option<String>,
        /// Whether the request matched the script.
        matched: bool,
        /// Field differences that explain a mismatch.
        differences: Vec<FieldDifference>,
    },
    /// The mock served a response or observed the end of a response stream.
    ModelResponse {
        /// Request number in the case's model ledger.
        request_seq: u64,
        /// Associated model script entry, if present.
        step_id: Option<String>,
        /// Response action or stream end reason.
        outcome: String,
    },
    /// A participant reported a diagnostic.
    Error(Diagnostic),
}

impl BatchEventData {
    /// Returns the category that will be written as `kind`.
    #[must_use]
    pub const fn kind(&self) -> BatchEventKind {
        match self {
            Self::CaseStarted { .. } => BatchEventKind::CaseStarted,
            Self::CaseFinished { .. } => BatchEventKind::CaseFinished,
            Self::PhaseChanged { .. } => BatchEventKind::PhaseChanged,
            Self::Assertion { .. } => BatchEventKind::Assertion,
            Self::CoreMemory(_) => BatchEventKind::CoreMemory,
            Self::ConcurrentSessions { .. } => BatchEventKind::ConcurrentSessions,
            Self::ClientRequest { .. } => BatchEventKind::ClientRequest,
            Self::ClientResponse { .. } => BatchEventKind::ClientResponse,
            Self::CoreEvent(_) => BatchEventKind::CoreEvent,
            Self::ModelRequest { .. } => BatchEventKind::ModelRequest,
            Self::ModelResponse { .. } => BatchEventKind::ModelResponse,
            Self::Error(_) => BatchEventKind::Error,
        }
    }
}
