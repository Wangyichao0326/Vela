//! Shared details used by the report event payloads.

use serde::{Deserialize, Serialize};

use crate::CasePhase;

/// Resident memory of the test process around a successful Core boot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreMemorySample {
    /// Resident bytes immediately before boot, if available from the OS.
    pub before_boot_bytes: Option<u64>,
    /// Resident bytes after boot returns, before opening the scenario client.
    pub ready_bytes: Option<u64>,
}

/// Final outcomes written by the runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaseOutcome {
    /// Scenario, verification, and cleanup all succeeded.
    Passed,
    /// The case had a primary or cleanup failure.
    Failed,
}

/// Counts of evaluated assertions in a finished case.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertionSummary {
    /// Assertions that succeeded.
    pub passed: u64,
    /// Assertions that failed.
    pub failed: u64,
}

/// Allowlisted configuration fields used for case diagnostics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseConfigSummary {
    /// Reportable settings declared by the suite.
    pub suite: std::collections::BTreeMap<String, serde_json::Value>,
    /// Reportable settings declared by the case.
    pub overrides: std::collections::BTreeMap<String, serde_json::Value>,
    /// Effective settings selected from the merged configuration.
    pub effective: std::collections::BTreeMap<String, serde_json::Value>,
}

/// Safe diagnostic text and its available correlation identifiers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    /// Component or operation that produced the diagnostic.
    pub source: String,
    /// Short description of the failure.
    pub message: String,
    /// Lifecycle phase associated with the diagnostic.
    pub phase: Option<CasePhase>,
    /// Scenario step associated with the diagnostic.
    pub step_id: Option<String>,
    /// Client request associated with the diagnostic.
    pub request_id: Option<String>,
    /// Core run associated with the diagnostic.
    pub run_id: Option<String>,
}

/// A model request mismatch at a particular field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldDifference {
    /// JSON path of the field that differed.
    pub path: String,
    /// Summary of the expected value.
    pub expected: String,
    /// Summary of the observed value.
    pub actual: String,
}

/// Selected fields of an event observed through Core's public client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreEventSummary {
    /// Name of the Core event.
    pub event_kind: String,
    /// Session associated with the event.
    pub session_id: Option<String>,
    /// Run associated with the event.
    pub run_id: Option<String>,
    /// Core step associated with the event.
    pub step_index: Option<u64>,
    /// Optional event-specific detail for the timeline.
    pub detail: Option<CoreEventDetail>,
}

/// Event-specific content selected for the timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CoreEventDetail {
    /// Text emitted by a model step.
    Text {
        /// Text fragment emitted by Core.
        text: String,
    },
    /// Approval event emitted by Core.
    Approval {
        /// Approval request identifier.
        approval_id: String,
    },
    /// Tool activity observed by Core.
    Tool {
        /// Name of the tool.
        name: String,
        /// Summary of the outcome when the call ended.
        outcome: Option<String>,
    },
}
