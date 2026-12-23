//! Typed Core session and run operations used by cases.

use tokio::time::timeout_at;
use vela_core::prelude::{ApprovalDecision, ApprovalId, RunId, SessionId, VelaSessionSnapshot};
use vela_core::protocol::contracts::orchestrator::RunCancelAck;
use vela_core::protocol::contracts::policy::ApprovalSubmitAck;

use super::{ScenarioContext, ScenarioError};
use crate::{EventCursor, EventFilter, EventMatch, RunOutput};

/// Run identifier and the event cursor captured before starting the run.
#[derive(Debug, Clone)]
pub struct RunObservation {
    /// Run allocated by Core.
    pub run_id: RunId,
    /// Cursor immediately before dispatching the run request.
    pub cursor: EventCursor,
}

impl ScenarioContext<'_> {
    /// Creates an isolated root session.
    ///
    /// # Errors
    ///
    /// Returns a step error on client failure or timeout.
    pub async fn create_session(
        &mut self,
        step_id: &str,
        title: &str,
    ) -> Result<SessionId, ScenarioError> {
        let deadline = self.step(step_id);
        let reply = self
            .client(step_id)?
            .create_session(Some(title), deadline)
            .await
            .map_err(|error| ScenarioError::step(step_id, error))?;
        Ok(reply.reply.session_id)
    }

    /// Starts a run from user text and captures its pre-dispatch cursor.
    ///
    /// # Errors
    ///
    /// Returns a step error on client failure or timeout.
    pub async fn send_message(
        &mut self,
        step_id: &str,
        session: &SessionId,
        text: &str,
    ) -> Result<RunObservation, ScenarioError> {
        let deadline = self.step(step_id);
        let reply = self
            .client(step_id)?
            .send_message(session.clone(), text, deadline)
            .await
            .map_err(|error| ScenarioError::step(step_id, error))?;
        Ok(RunObservation {
            run_id: reply.reply.run_id,
            cursor: reply.cursor,
        })
    }

    /// Waits for a matching event after a connection-local cursor.
    ///
    /// # Errors
    ///
    /// Returns a step error when the connection closes or the wait fails.
    pub async fn wait_for_event(
        &mut self,
        step_id: &str,
        cursor: EventCursor,
        filter: &EventFilter,
    ) -> Result<EventMatch, ScenarioError> {
        let deadline = self.step(step_id);
        self.client(step_id)?
            .wait_for_event(cursor, filter, deadline)
            .await
            .map_err(|error| ScenarioError::step(step_id, error))
    }

    /// Collects text and the terminal event, applying stream resets per Core step.
    ///
    /// # Errors
    ///
    /// Returns a step error when the terminal event cannot be observed.
    pub async fn collect_run_output(
        &mut self,
        step_id: &str,
        run: &RunObservation,
    ) -> Result<RunOutput, ScenarioError> {
        let deadline = self.step(step_id);
        self.client(step_id)?
            .collect_output_from(&run.run_id, run.cursor, deadline)
            .await
            .map_err(|error| ScenarioError::step(step_id, error))
    }

    /// Submits an approval decision and waits for its acknowledgment.
    ///
    /// # Errors
    ///
    /// Returns a step error on client failure or timeout.
    pub async fn approve(
        &mut self,
        step_id: &str,
        approval: &ApprovalId,
        decision: ApprovalDecision,
    ) -> Result<ApprovalSubmitAck, ScenarioError> {
        let deadline = self.step(step_id);
        self.client(step_id)?
            .submit_approval(approval.clone(), decision, deadline)
            .await
            .map(|reply| reply.reply)
            .map_err(|error| ScenarioError::step(step_id, error))
    }

    /// Requests cancellation. The caller observes the terminal event separately.
    ///
    /// # Errors
    ///
    /// Returns a step error on client failure or timeout.
    pub async fn cancel_run(
        &mut self,
        step_id: &str,
        run: &RunId,
    ) -> Result<RunCancelAck, ScenarioError> {
        let deadline = self.step(step_id);
        self.client(step_id)?
            .cancel_run(run.clone(), deadline)
            .await
            .map(|reply| reply.reply)
            .map_err(|error| ScenarioError::step(step_id, error))
    }

    /// Loads committed history and subscribes to updates for the session.
    ///
    /// # Errors
    ///
    /// Returns a step error on client failure or timeout.
    pub async fn load_session(
        &mut self,
        step_id: &str,
        session: &SessionId,
    ) -> Result<VelaSessionSnapshot, ScenarioError> {
        let deadline = self.step(step_id);
        self.client(step_id)?
            .load_session(session.clone(), deadline)
            .await
            .map(|reply| reply.reply)
            .map_err(|error| ScenarioError::step(step_id, error))
    }

    /// Reopens Core using the same `SQLite` database, workspace, and model mock.
    ///
    /// # Errors
    ///
    /// Returns a step error on close, boot, or deadline failure.
    pub async fn reopen_core(&mut self, step_id: &str) -> Result<(), ScenarioError> {
        let deadline = self.step(step_id);
        timeout_at(deadline, self.resources.reopen(self.reports))
            .await
            .map_err(|error| ScenarioError::step(step_id, error))?
            .map_err(|source| ScenarioError::Step {
                step_id: step_id.into(),
                source,
            })
    }
}
