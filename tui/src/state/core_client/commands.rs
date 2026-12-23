//! Blocking session and run control commands.

use std::path::PathBuf;

use vela_protocol::contracts::orchestrator::{RunStart, SetPolicyMode};
use vela_protocol::contracts::session::SessionCreate;
use vela_protocol::{
    ApprovalDecision, ApprovalId, ConversationMessage, PolicyMode, ProfileId, RunId, SessionId,
};

use crate::state::effect::SessionCreatePurpose;

/// Metadata retained for each in-flight `VelaClient` request to enable rollback on `VelaCallError`.
use super::{CoreClientBridge, CoreClientError, PendingCoreRequest};

impl CoreClientBridge {
    /// Sends `CreateSession` and tracks `purpose` for chaining after `SessionCreated`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreClientError`] if the client is closed or the bus channel fails.
    pub fn create_session(
        &mut self,
        title: Option<String>,
        working_directory: Option<PathBuf>,
        profile_id: Option<ProfileId>,
        purpose: SessionCreatePurpose,
    ) -> Result<(), CoreClientError> {
        let client = self.client.as_ref().ok_or(CoreClientError::ClientClosed)?;
        let req_id = self.tracker.alloc_request_id();
        client.create_session_with(
            &req_id,
            SessionCreate {
                title,
                working_directory,
                default_profile_id: profile_id,
                ..SessionCreate::default()
            },
        )?;
        self.tracker
            .insert(req_id, PendingCoreRequest::CreateSession { purpose });
        Ok(())
    }

    /// Subscribes to and loads history/active state for `session_id`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreClientError`] if the client is closed or the bus channel fails.
    pub fn load_session(&mut self, session_id: SessionId) -> Result<(), CoreClientError> {
        let client = self.client.as_ref().ok_or(CoreClientError::ClientClosed)?;
        let req_id = self.tracker.alloc_request_id();
        client.load_session_with(&req_id, session_id.clone())?;
        self.tracker
            .insert(req_id, PendingCoreRequest::LoadSession { session_id });
        Ok(())
    }

    /// Starts an agent run on `session_id`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreClientError`] if the client is closed or the bus channel fails.
    pub fn start_run(
        &mut self,
        session_id: SessionId,
        input: ConversationMessage,
        profile_id: Option<ProfileId>,
    ) -> Result<(), CoreClientError> {
        let client = self.client.as_ref().ok_or(CoreClientError::ClientClosed)?;
        let req_id = self.tracker.alloc_request_id();
        let prompt_text = input.display_text();
        client.start_run_with(
            &req_id,
            RunStart {
                session_id: session_id.clone(),
                input,
                profile_id,
                policy_mode: None,
                root_session_id: None,
                parent_run_id: None,
            },
        )?;
        self.tracker.insert(
            req_id,
            PendingCoreRequest::StartRun {
                session_id,
                prompt_text,
            },
        );
        Ok(())
    }

    /// Saves the user-global permission mode.
    ///
    /// # Errors
    ///
    /// Returns a client or transport error if the request cannot be sent.
    pub fn set_policy_mode(&mut self, policy_mode: PolicyMode) -> Result<(), CoreClientError> {
        let client = self.client.as_ref().ok_or(CoreClientError::ClientClosed)?;
        let req_id = self.tracker.alloc_request_id();
        client.set_policy_mode_with(
            &req_id,
            SetPolicyMode {
                session_id: None,
                policy_mode,
            },
        )?;
        self.tracker
            .insert(req_id, PendingCoreRequest::SetPolicyMode);
        Ok(())
    }

    /// Requests cancellation of `run_id`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreClientError`] if the client is closed or the bus channel fails.
    pub fn cancel_run(
        &mut self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<(), CoreClientError> {
        let client = self.client.as_ref().ok_or(CoreClientError::ClientClosed)?;
        let req_id = client.cancel_run(run_id.clone())?;
        self.tracker
            .insert(req_id, PendingCoreRequest::CancelRun { session_id, run_id });
        Ok(())
    }

    /// Submits a human approval decision.
    ///
    /// # Errors
    ///
    /// Returns [`CoreClientError`] if the client is closed or the bus channel fails.
    pub fn submit_approval(
        &mut self,
        session_id: SessionId,
        approval_id: ApprovalId,
        decision: ApprovalDecision,
    ) -> Result<(), CoreClientError> {
        let client = self.client.as_ref().ok_or(CoreClientError::ClientClosed)?;
        let req_id = client.submit_approval(approval_id.clone(), decision)?;
        self.tracker.insert(
            req_id,
            PendingCoreRequest::SubmitApproval {
                session_id,
                approval_id,
            },
        );
        Ok(())
    }
}
