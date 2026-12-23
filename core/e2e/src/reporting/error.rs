//! Failures that a case or the entire batch can observe.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use thiserror::Error;

use super::BatchEventKind;

/// A failure while opening, submitting to, or writing the batch journal.
#[derive(Debug, Clone, Error)]
pub enum ReportError {
    /// The requested queue capacity exceeds the channel's supported limit.
    #[error("report queue capacity {0} exceeds the supported limit")]
    InvalidCapacity(usize),
    /// The batch directory or its new journal could not be created.
    #[error("cannot create report journal at {path}: {source}")]
    Open {
        /// Path of the journal.
        path: PathBuf,
        /// Failure reported by the filesystem.
        #[source]
        source: Arc<io::Error>,
    },
    /// The dedicated writer thread could not be started.
    #[error("cannot start report writer: {0}")]
    Start(#[source] Arc<io::Error>),
    /// A nonblocking submission could not enter the bounded queue.
    #[error("report queue is full for case {case_id} event {kind}")]
    QueueFull {
        /// Case whose event was rejected.
        case_id: Arc<str>,
        /// First affected event kind when observed through the case status.
        kind: BatchEventKind,
    },
    /// An event could not be encoded as JSON Lines.
    #[error("cannot encode case {case_id} event {kind}: {source}")]
    Encode {
        /// Case whose event could not be encoded.
        case_id: Arc<str>,
        /// Kind of event that failed to encode.
        kind: BatchEventKind,
        /// Original serialization error.
        #[source]
        source: Arc<serde_json::Error>,
    },
    /// No further batch sequence numbers are available.
    #[error("report sequence numbers exhausted")]
    SequenceExhausted,
    /// The journal refused or only partially accepted an event line.
    #[error("cannot append report event: {0}")]
    Write(#[source] Arc<io::Error>),
    /// Synchronizing the journal failed.
    #[error("cannot synchronize report journal: {0}")]
    Sync(#[source] Arc<io::Error>),
    /// The journal no longer accepts commands.
    #[error("report writer is closed")]
    Closed,
}
