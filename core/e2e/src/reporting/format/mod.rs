//! Persistent report records shared by the writer and future readers.

mod batch;
mod event;
mod payload;

pub use batch::{
    BATCH_DIR_ENV, BATCH_ID_ENV, BATCH_TEMP_ENV, BatchEndReason, BatchFinished, BatchMetadata,
};
pub use event::{BatchEvent, BatchEventData, BatchEventKind};
pub use payload::{
    AssertionSummary, CaseConfigSummary, CaseOutcome, CoreEventDetail, CoreEventSummary,
    CoreMemorySample, Diagnostic, FieldDifference,
};
