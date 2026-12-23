//! Structured diagnostics for test client operations and waits.

use std::fmt;
use std::sync::Arc;

use thiserror::Error;
use tokio::runtime::TryCurrentError;
use tokio::task::JoinError;
use vela_core::{VelaCallError, VelaError};

use super::{EventCursor, EventWait, RequestInfo};

/// Why the connection stopped accepting new frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionEnd {
    /// The test host requested shutdown.
    Requested,
    /// Core ended its outbound stream.
    PeerClosed,
    /// The connection task ended without reporting a normal stop.
    TaskStopped,
}

impl fmt::Display for ConnectionEnd {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Requested => "client closed by the test host",
            Self::PeerClosed => "core closed the outbound stream",
            Self::TaskStopped => "connection task stopped",
        })
    }
}

/// A test client operation could not complete.
#[derive(Debug, Error)]
pub enum ClientError {
    /// Starting the client requires an active Tokio runtime.
    #[error("cannot start the client task: {0}")]
    Runtime(#[source] TryCurrentError),
    /// This connection already sent a request with the supplied ID.
    #[error("request id already used for {0}")]
    DuplicateRequest(RequestInfo),
    /// The public Core client rejected dispatch.
    #[error("cannot dispatch {request}: {source}")]
    Dispatch {
        /// Operation and request identifier.
        request: RequestInfo,
        /// Transport dispatch failure returned by Core.
        #[source]
        source: Box<VelaError>,
    },
    /// The operation was delivered but Core returned a call error.
    #[error("core rejected {request}: {source}")]
    Reply {
        /// Operation and request identifier.
        request: RequestInfo,
        /// Original typed error returned by Core.
        #[source]
        source: VelaCallError,
    },
    /// Core sent a success reply of the wrong type.
    #[error("unexpected {actual} reply for {request}")]
    UnexpectedReply {
        /// Operation and request identifier.
        request: RequestInfo,
        /// Kind of success reply that arrived.
        actual: &'static str,
    },
    /// The submission or reply did not complete by its deadline.
    #[error("timed out waiting for {0}")]
    RequestTimeout(RequestInfo),
    /// The connection closed before the operation could complete.
    #[error("{reason} while waiting for {request}")]
    RequestClosed {
        /// Operation and request identifier.
        request: RequestInfo,
        /// Observed end of the connection.
        reason: ConnectionEnd,
    },
    /// The cursor belongs to a different connection.
    #[error("event cursor {0:?} belongs to a different connection")]
    ForeignCursor(EventCursor),
    /// An event did not arrive by its deadline.
    #[error("timed out waiting for {0}")]
    EventTimeout(Box<EventWait>),
    /// The connection closed before a matching event was observed.
    #[error("{reason} while waiting for {wait}")]
    EventClosed {
        /// Expected event and relevant observations.
        wait: Box<EventWait>,
        /// Observed end of the connection.
        reason: ConnectionEnd,
    },
    /// An unexpected failure ended the connection task.
    #[error("cannot join the connection task: {0}")]
    Join(#[source] Arc<JoinError>),
}
