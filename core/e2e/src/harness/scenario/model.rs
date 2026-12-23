//! Scenario operations on the case's model mock.

use super::{ScenarioContext, ScenarioError};
use crate::{ModelCall, ModelMock};

impl ScenarioContext<'_> {
    /// Waits for a named model exchange to match.
    ///
    /// # Errors
    ///
    /// Returns a step error if the mock stops or the wait expires.
    pub async fn wait_for_model_call(
        &mut self,
        step_id: &str,
        exchange_id: &str,
    ) -> Result<ModelCall, ScenarioError> {
        let deadline = self.step(step_id);
        self.mock(step_id)?
            .wait_for_model_call(exchange_id, deadline)
            .await
            .map_err(|error| ScenarioError::step(step_id, error))
    }

    /// Waits for the client side of a named model response to close.
    ///
    /// # Errors
    ///
    /// Returns a step error on timeout, shutdown, or an unexpected end reason.
    pub async fn wait_for_model_peer_close(
        &mut self,
        step_id: &str,
        exchange_id: &str,
    ) -> Result<ModelCall, ScenarioError> {
        let deadline = self.step(step_id);
        self.mock(step_id)?
            .wait_for_model_peer_close(exchange_id, deadline)
            .await
            .map_err(|error| ScenarioError::step(step_id, error))
    }

    /// Lets the model mock complete a paused response.
    ///
    /// # Errors
    ///
    /// Returns a step error if the mock or the gate is unavailable.
    pub fn release_model_gate(
        &mut self,
        step_id: &str,
        gate_id: &str,
    ) -> Result<(), ScenarioError> {
        self.last_step = Some(step_id.into());
        self.mock(step_id)?
            .release_gate(gate_id)
            .map_err(|error| ScenarioError::step(step_id, error))
    }

    fn mock(&self, step_id: &str) -> Result<&ModelMock, ScenarioError> {
        self.resources
            .mock()
            .map_err(|error| ScenarioError::step(step_id, error))
    }
}
