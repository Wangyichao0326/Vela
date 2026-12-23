//! Batch lifecycle files written by the process supervisor.

use serde::{Deserialize, Serialize};

/// Environment variable carrying the current batch ID.
pub const BATCH_ID_ENV: &str = "VELA_CORE_E2E_BATCH_ID";
/// Environment variable carrying the batch report directory.
pub const BATCH_DIR_ENV: &str = "VELA_CORE_E2E_BATCH_DIR";
/// Environment variable carrying the parent of the temporary case workspaces.
pub const BATCH_TEMP_ENV: &str = "VELA_CORE_E2E_BATCH_TEMP";

/// Metadata published before starting the test executable.
#[derive(Debug, Serialize, Deserialize)]
pub struct BatchMetadata {
    /// Unique directory and journal identifier.
    pub batch_id: String,
    /// Arguments supplied to libtest, including any selection filters.
    pub test_args: Vec<String>,
    /// Start time as milliseconds since the Unix epoch.
    pub started_unix_ms: u64,
    /// Hard process deadline relative to start, in seconds.
    pub timeout_secs: u64,
}

/// How a supervised batch ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchEndReason {
    /// The test process ran and exited.
    ProcessExit,
    /// The deadline elapsed and the test process was terminated.
    HardTimeout,
    /// Launching the test executable failed.
    StartFailed,
    /// The test process could not be monitored or reaped normally.
    SupervisionFailed,
}

/// Metadata published after process exit and final cleanup.
#[derive(Debug, Serialize, Deserialize)]
pub struct BatchFinished {
    /// Identifier from the corresponding batch start record.
    pub batch_id: String,
    /// How the process reached its final state.
    pub reason: BatchEndReason,
    /// Exit code when reported by the operating system.
    pub exit_code: Option<i32>,
    /// Formatted status, including signal information on supported platforms.
    pub exit_status: Option<String>,
    /// Launch, wait or termination diagnostic, if any.
    pub process_error: Option<String>,
    /// Failure to clean up the temporary root, if any.
    pub cleanup_error: Option<String>,
    /// Finish time as milliseconds since the Unix epoch.
    pub finished_unix_ms: u64,
}
