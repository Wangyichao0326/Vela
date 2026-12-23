//! Typed operations backed by the connection task's correlated request table.

use tokio::time::Instant;
use uuid::Uuid;
use vela_core::prelude::{
    ApprovalDecision, ApprovalId, ApprovalSubmit, CancelReason, ConversationMessage, RunCancel,
    RunId, RunStart, SessionCreate, SessionId, SessionMeta, VelaReply, VelaSessionSnapshot,
};
use vela_core::protocol::contracts::orchestrator::{RunCancelAck, RunStartReply};
use vela_core::protocol::contracts::policy::ApprovalSubmitAck;

use super::report::reply_kind;
use super::requests::Request;
use super::{ClientError, ClientReply, TestClient};

impl TestClient {
    /// Creates a root session and awaits the session metadata.
    ///
    /// # Errors
    ///
    /// Returns the dispatch, reply, deadline, or connection failure.
    pub async fn create_session(
        &self,
        title: Option<&str>,
        deadline: Instant,
    ) -> Result<ClientReply<SessionMeta>, ClientError> {
        self.create_session_with(
            new_id(),
            SessionCreate {
                title: title.map(str::to_owned),
                ..SessionCreate::default()
            },
            deadline,
        )
        .await
    }

    /// Creates a session using the supplied request ID and full parameters.
    ///
    /// # Errors
    ///
    /// Returns a duplicate request ID error or the dispatch, reply, deadline, or connection failure.
    pub async fn create_session_with(
        &self,
        request_id: impl Into<String>,
        request: SessionCreate,
        deadline: Instant,
    ) -> Result<ClientReply<SessionMeta>, ClientError> {
        self.call(request_id.into(), Request::CreateSession(request), deadline)
            .await?
            .decode(|reply| {
                if let VelaReply::SessionCreated(meta) = reply {
                    Some(meta)
                } else {
                    None
                }
            })
    }

    /// Starts a run from user text and returns its pre-dispatch event cursor.
    ///
    /// # Errors
    ///
    /// Returns the dispatch, reply, deadline, or connection failure.
    pub async fn send_message(
        &self,
        session_id: SessionId,
        text: impl Into<String>,
        deadline: Instant,
    ) -> Result<ClientReply<RunStartReply>, ClientError> {
        self.start_run_with(
            new_id(),
            RunStart {
                session_id,
                input: ConversationMessage::user_text(text),
                profile_id: None,
                policy_mode: None,
                root_session_id: None,
                parent_run_id: None,
            },
            deadline,
        )
        .await
    }

    /// Starts a run with full protocol parameters and a caller-supplied request ID.
    ///
    /// # Errors
    ///
    /// Returns a duplicate request ID error or the dispatch, reply, deadline, or connection failure.
    pub async fn start_run_with(
        &self,
        request_id: impl Into<String>,
        request: RunStart,
        deadline: Instant,
    ) -> Result<ClientReply<RunStartReply>, ClientError> {
        self.call(
            request_id.into(),
            Request::StartRun(Box::new(request)),
            deadline,
        )
        .await?
        .decode(|reply| {
            if let VelaReply::RunStarted(started) = reply {
                Some(started)
            } else {
                None
            }
        })
    }

    /// Loads a session and subscribes the connection to its updates.
    ///
    /// # Errors
    ///
    /// Returns the dispatch, reply, deadline, or connection failure.
    pub async fn load_session(
        &self,
        session_id: SessionId,
        deadline: Instant,
    ) -> Result<ClientReply<VelaSessionSnapshot>, ClientError> {
        self.load_session_with(new_id(), session_id, deadline).await
    }

    /// Loads a session using a caller-supplied request ID.
    ///
    /// # Errors
    ///
    /// Returns a duplicate request ID error or the dispatch, reply, deadline, or connection failure.
    pub async fn load_session_with(
        &self,
        request_id: impl Into<String>,
        session_id: SessionId,
        deadline: Instant,
    ) -> Result<ClientReply<VelaSessionSnapshot>, ClientError> {
        self.call(
            request_id.into(),
            Request::LoadSession(session_id),
            deadline,
        )
        .await?
        .decode(|reply| {
            if let VelaReply::SessionLoaded(snapshot) = reply {
                Some(*snapshot)
            } else {
                None
            }
        })
    }

    /// Submits an approval decision and waits for acknowledgment.
    ///
    /// # Errors
    ///
    /// Returns the dispatch, reply, deadline, or connection failure.
    pub async fn submit_approval(
        &self,
        approval_id: ApprovalId,
        decision: ApprovalDecision,
        deadline: Instant,
    ) -> Result<ClientReply<ApprovalSubmitAck>, ClientError> {
        self.submit_approval_with(
            new_id(),
            ApprovalSubmit {
                approval_id,
                decision,
            },
            deadline,
        )
        .await
    }

    /// Submits full approval parameters under a caller-supplied request ID.
    ///
    /// # Errors
    ///
    /// Returns a duplicate request ID error or the dispatch, reply, deadline, or connection failure.
    pub async fn submit_approval_with(
        &self,
        request_id: impl Into<String>,
        request: ApprovalSubmit,
        deadline: Instant,
    ) -> Result<ClientReply<ApprovalSubmitAck>, ClientError> {
        self.call(
            request_id.into(),
            Request::SubmitApproval(request),
            deadline,
        )
        .await?
        .decode(|reply| {
            if let VelaReply::ApprovalSubmitted(ack) = reply {
                Some(ack)
            } else {
                None
            }
        })
    }

    /// Requests user cancellation of a run and waits for acknowledgment.
    ///
    /// # Errors
    ///
    /// Returns the dispatch, reply, deadline, or connection failure.
    pub async fn cancel_run(
        &self,
        run_id: RunId,
        deadline: Instant,
    ) -> Result<ClientReply<RunCancelAck>, ClientError> {
        self.cancel_run_with(
            new_id(),
            RunCancel {
                run_id,
                reason: CancelReason::UserRequested,
            },
            deadline,
        )
        .await
    }

    /// Requests cancellation using full protocol parameters and a supplied request ID.
    ///
    /// # Errors
    ///
    /// Returns a duplicate request ID error or the dispatch, reply, deadline, or connection failure.
    pub async fn cancel_run_with(
        &self,
        request_id: impl Into<String>,
        request: RunCancel,
        deadline: Instant,
    ) -> Result<ClientReply<RunCancelAck>, ClientError> {
        self.call(request_id.into(), Request::CancelRun(request), deadline)
            .await?
            .decode(|reply| {
                if let VelaReply::RunCancelled(ack) = reply {
                    Some(ack)
                } else {
                    None
                }
            })
    }
}

impl ClientReply<VelaReply> {
    fn decode<T>(
        self,
        decode: impl FnOnce(VelaReply) -> Option<T>,
    ) -> Result<ClientReply<T>, ClientError> {
        let actual = reply_kind(&self.reply);
        let Some(reply) = decode(self.reply) else {
            return Err(ClientError::UnexpectedReply {
                request: self.request,
                actual,
            });
        };
        Ok(ClientReply {
            request: self.request,
            cursor: self.cursor,
            reply,
        })
    }
}

fn new_id() -> String {
    Uuid::new_v4().to_string()
}
