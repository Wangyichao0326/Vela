//! Request identity and in-flight reply ownership.

use std::collections::{HashMap, hash_map::Entry};
use std::fmt;

use tokio::sync::oneshot;
use tokio::time::Instant;
use vela_core::prelude::{
    ApprovalSubmit, RunCancel, RunStart, SessionCreate, SessionId, VelaReply,
};

use super::{ClientError, ConnectionEnd, EventCursor};

/// Operation submitted to the public Core client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestOperation {
    /// Create a root session.
    CreateSession,
    /// Start a new run.
    StartRun,
    /// Load a session and subscribe to its updates.
    LoadSession,
    /// Submit an approval decision.
    SubmitApproval,
    /// Cancel a run.
    CancelRun,
}

impl RequestOperation {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::CreateSession => "create_session",
            Self::StartRun => "start_run",
            Self::LoadSession => "load_session",
            Self::SubmitApproval => "submit_approval",
            Self::CancelRun => "cancel_run",
        }
    }
}

/// Stable correlation information for a request and its diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestInfo {
    /// The submitted operation.
    pub operation: RequestOperation,
    /// Request ID unique within the connection.
    pub request_id: String,
}

impl fmt::Display for RequestInfo {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} request {}",
            self.operation.name(),
            self.request_id
        )
    }
}

/// Typed reply and the connection position captured just before dispatch.
#[derive(Debug, Clone)]
pub struct ClientReply<T> {
    /// Operation and ID matched by the client.
    pub request: RequestInfo,
    /// Event cursor immediately before the request was sent.
    pub cursor: EventCursor,
    /// Original reply payload from Core.
    pub reply: T,
}

pub(super) enum Request {
    CreateSession(SessionCreate),
    StartRun(Box<RunStart>),
    LoadSession(SessionId),
    SubmitApproval(ApprovalSubmit),
    CancelRun(RunCancel),
}

impl Request {
    pub(super) const fn operation(&self) -> RequestOperation {
        match self {
            Self::CreateSession(_) => RequestOperation::CreateSession,
            Self::StartRun(_) => RequestOperation::StartRun,
            Self::LoadSession(_) => RequestOperation::LoadSession,
            Self::SubmitApproval(_) => RequestOperation::SubmitApproval,
            Self::CancelRun(_) => RequestOperation::CancelRun,
        }
    }
}

type ReplySender = oneshot::Sender<Result<ClientReply<VelaReply>, ClientError>>;

pub(super) struct Dispatch {
    pub(super) request: RequestInfo,
    pub(super) payload: Request,
    pub(super) deadline: Instant,
    pub(super) reply: ReplySender,
}

pub(super) struct Pending {
    pub(super) request: RequestInfo,
    pub(super) cursor: EventCursor,
    pub(super) deadline: Instant,
    pub(super) reply: ReplySender,
}

impl Pending {
    pub(super) fn timeout(self) {
        let _ = self
            .reply
            .send(Err(ClientError::RequestTimeout(self.request)));
    }

    pub(super) fn closed(self, reason: ConnectionEnd) {
        let _ = self.reply.send(Err(ClientError::RequestClosed {
            request: self.request,
            reason,
        }));
    }

    pub(super) fn respond(self, reply: Result<VelaReply, vela_core::VelaCallError>) {
        let result = match reply {
            Ok(reply) => Ok(ClientReply {
                request: self.request,
                cursor: self.cursor,
                reply,
            }),
            Err(source) => Err(ClientError::Reply {
                request: self.request,
                source,
            }),
        };
        let _ = self.reply.send(result);
    }
}

#[derive(Default)]
pub(super) struct Requests {
    known: HashMap<String, RequestOperation>,
    inflight: HashMap<String, Pending>,
}

impl Requests {
    pub(super) fn register(&mut self, pending: Pending) -> Result<(), Pending> {
        let id = pending.request.request_id.clone();
        match self.known.entry(id.clone()) {
            Entry::Vacant(slot) => {
                slot.insert(pending.request.operation);
                self.inflight.insert(id, pending);
                Ok(())
            }
            Entry::Occupied(_) => Err(pending),
        }
    }

    pub(super) fn dispatch_failed(&mut self, id: &str) -> Option<Pending> {
        self.known.remove(id);
        self.inflight.remove(id)
    }

    pub(super) fn take(&mut self, id: &str) -> (Option<RequestOperation>, Option<Pending>) {
        (self.known.get(id).copied(), self.inflight.remove(id))
    }

    pub(super) fn expire(&mut self) -> Option<Instant> {
        let now = Instant::now();
        for (_, pending) in self
            .inflight
            .extract_if(|_, pending| pending.reply.is_closed() || pending.deadline <= now)
        {
            pending.timeout();
        }
        self.inflight.values().map(|pending| pending.deadline).min()
    }

    pub(super) fn close(&mut self, reason: ConnectionEnd) {
        for (_, pending) in self.inflight.drain() {
            pending.closed(reason);
        }
    }
}
