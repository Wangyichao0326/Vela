//! In-process session client hiding `vela-gateway` behind ergonomic `vela-protocol` methods.

mod types;

use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::mpsc::error::TryRecvError;
use vela_gateway::{CliTransportClient, GatewayRequest};
use vela_protocol::contracts::orchestrator::{RunCancel, RunStart, SetPolicyMode};
use vela_protocol::contracts::policy::ApprovalSubmit;
use vela_protocol::contracts::session::SessionCreate;
use vela_protocol::{
    ApprovalDecision, ApprovalId, CancelReason, ConversationMessage, RunId, SessionId,
};

use crate::error::VelaError;

pub use types::{VelaEvent, VelaEventKind, VelaInbound, VelaReply, VelaSessionSnapshot};

/// Zero-serialization in-process client for driving sessions, runs, approvals,
/// and root-session event streams.
#[derive(Debug)]
pub struct VelaClient {
    inner: CliTransportClient,
    next_req_seq: AtomicU64,
}

impl VelaClient {
    pub(crate) const fn from_gateway(inner: CliTransportClient) -> Self {
        Self {
            inner,
            next_req_seq: AtomicU64::new(1),
        }
    }

    /// Creates an in-memory root session draft, returning the generated `request_id`.
    /// The session is stored when its first user message is committed.
    ///
    /// # Errors
    ///
    /// Returns [`VelaError::Bus`] if the underlying transport channel is closed or full.
    pub fn create_session(&self, title: Option<&str>) -> Result<String, VelaError> {
        let req_id = self.alloc_request_id();
        self.create_session_with(
            &req_id,
            SessionCreate {
                title: title.map(str::to_owned),
                ..SessionCreate::default()
            },
        )?;
        Ok(req_id)
    }

    /// Atomically subscribes in `Syncing` mode and fetches session history, active runs,
    /// and pending approvals for `session_id`, returning the generated `request_id`.
    ///
    /// # Errors
    ///
    /// Returns [`VelaError::Bus`] if the underlying transport channel is closed or full.
    pub fn load_session(&self, session_id: SessionId) -> Result<String, VelaError> {
        let req_id = self.alloc_request_id();
        self.load_session_with(&req_id, session_id)?;
        Ok(req_id)
    }

    /// Sends a user text message to start a run on `session_id`, returning the generated
    /// `request_id`.
    ///
    /// # Errors
    ///
    /// Returns [`VelaError::Bus`] if the underlying transport channel is closed or full.
    pub fn send_message(
        &self,
        session_id: SessionId,
        text: impl Into<String>,
    ) -> Result<String, VelaError> {
        let req_id = self.alloc_request_id();
        self.start_run_with(
            &req_id,
            RunStart {
                session_id,
                input: ConversationMessage::user_text(text),
                profile_id: None,
                policy_mode: None,
                root_session_id: None,
                parent_run_id: None,
            },
        )?;
        Ok(req_id)
    }

    /// Requests user-initiated cancellation of `run_id`, returning the generated `request_id`.
    ///
    /// # Errors
    ///
    /// Returns [`VelaError::Bus`] if the underlying transport channel is closed or full.
    pub fn cancel_run(&self, run_id: RunId) -> Result<String, VelaError> {
        let req_id = self.alloc_request_id();
        self.cancel_run_with(
            &req_id,
            RunCancel {
                run_id,
                reason: CancelReason::UserRequested,
            },
        )?;
        Ok(req_id)
    }

    /// Submits an approval decision for `approval_id`, returning the generated `request_id`.
    ///
    /// # Errors
    ///
    /// Returns [`VelaError::Bus`] if the underlying transport channel is closed or full.
    pub fn submit_approval(
        &self,
        approval_id: ApprovalId,
        decision: ApprovalDecision,
    ) -> Result<String, VelaError> {
        let req_id = self.alloc_request_id();
        self.submit_approval_with(
            &req_id,
            ApprovalSubmit {
                approval_id,
                decision,
            },
        )?;
        Ok(req_id)
    }

    /// Creates a session draft using a caller-supplied `request_id` and full [`SessionCreate`].
    ///
    /// # Errors
    ///
    /// Returns [`VelaError::Bus`] if the underlying transport channel is closed or full.
    pub fn create_session_with(
        &self,
        request_id: impl Into<String>,
        req: SessionCreate,
    ) -> Result<(), VelaError> {
        self.send_request(request_id, GatewayRequest::SessionCreate(req))
    }

    /// Subscribes and loads `session_id` using a caller-supplied `request_id`.
    ///
    /// # Errors
    ///
    /// Returns [`VelaError::Bus`] if the underlying transport channel is closed or full.
    pub fn load_session_with(
        &self,
        request_id: impl Into<String>,
        session_id: SessionId,
    ) -> Result<(), VelaError> {
        self.send_request(request_id, GatewayRequest::SessionGet { session_id })
    }

    /// Starts a run using a caller-supplied `request_id` and full [`RunStart`] parameters.
    ///
    /// # Errors
    ///
    /// Returns [`VelaError::Bus`] if the underlying transport channel is closed or full.
    pub fn start_run_with(
        &self,
        request_id: impl Into<String>,
        req: RunStart,
    ) -> Result<(), VelaError> {
        self.send_request(request_id, GatewayRequest::RunStart(req))
    }

    /// Changes a session's permission mode or saves the new mode globally.
    ///
    /// # Errors
    ///
    /// Returns a transport error if the request cannot be sent.
    pub fn set_policy_mode_with(
        &self,
        request_id: impl Into<String>,
        request: SetPolicyMode,
    ) -> Result<(), VelaError> {
        self.send_request(request_id, GatewayRequest::SetPolicyMode(request))
    }

    /// Cancels an active run using a caller-supplied `request_id` and full [`RunCancel`].
    ///
    /// # Errors
    ///
    /// Returns [`VelaError::Bus`] if the underlying transport channel is closed or full.
    pub fn cancel_run_with(
        &self,
        request_id: impl Into<String>,
        req: RunCancel,
    ) -> Result<(), VelaError> {
        self.send_request(request_id, GatewayRequest::RunCancel(req))
    }

    /// Submits an approval decision using a caller-supplied `request_id` and [`ApprovalSubmit`].
    ///
    /// # Errors
    ///
    /// Returns [`VelaError::Bus`] if the underlying transport channel is closed or full.
    pub fn submit_approval_with(
        &self,
        request_id: impl Into<String>,
        req: ApprovalSubmit,
    ) -> Result<(), VelaError> {
        self.send_request(request_id, GatewayRequest::ApprovalSubmit(req))
    }

    /// Asynchronously receives the next response or subscribed event frame.
    pub async fn recv(&mut self) -> Option<VelaInbound> {
        self.inner.recv().await.map(types::map_inbound)
    }

    /// Attempts a non-blocking receive of the next response or event frame.
    ///
    /// # Errors
    ///
    /// Returns [`TryRecvError`] if no frame is currently queued or the channel is closed.
    pub fn try_recv(&mut self) -> Result<VelaInbound, TryRecvError> {
        self.inner.try_recv().map(types::map_inbound)
    }

    /// Explicitly disconnects this client and cleans up its session subscriptions.
    pub fn close(self) {
        self.inner.close();
    }

    fn alloc_request_id(&self) -> String {
        let seq = self.next_req_seq.fetch_add(1, Ordering::Relaxed);
        format!("req-{seq}")
    }

    fn send_request(
        &self,
        request_id: impl Into<String>,
        request: GatewayRequest,
    ) -> Result<(), VelaError> {
        self.inner.send_request(request_id, request)?;
        Ok(())
    }
}
