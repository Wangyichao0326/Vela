//! Per-batch event format and append-only journal.

mod error;
mod format;
mod reader;
mod terminal;
mod writer;

pub use error::ReportError;
pub use format::{
    AssertionSummary, BATCH_DIR_ENV, BATCH_ID_ENV, BATCH_TEMP_ENV, BatchEndReason, BatchEvent,
    BatchEventData, BatchEventKind, BatchFinished, BatchMetadata, CaseConfigSummary, CaseOutcome,
    CoreEventDetail, CoreEventSummary, CoreMemorySample, Diagnostic, FieldDifference,
};
pub use reader::{BatchSummary, ReadError, ReportReader};
pub use terminal::{
    BatchReplay, CaseSnapshot, CaseStatus, ConcurrentWave, LatencyPercentiles, MessageTiming,
    StreamOutput, TerminalReportOptions, latency_percentiles, render_batch_list,
    render_batch_report,
};
pub use writer::{BatchReporter, CaseReporter, WriteReceipt};
