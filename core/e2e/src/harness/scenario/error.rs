//! Failures associated with a named scenario step.

use std::error::Error as StdError;

use thiserror::Error;

/// A failed scenario operation or assertion.
#[derive(Debug, Error)]
pub enum ScenarioError {
    /// A scenario operation failed.
    #[error("step {step_id} failed: {source}")]
    Step {
        /// Scenario step identifier.
        step_id: String,
        /// Underlying operation error.
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },
    /// An assertion did not observe the expected result.
    #[error("step {step_id} assertion {name} failed: expected {expected}, observed {actual}")]
    Assertion {
        /// Scenario step identifier.
        step_id: String,
        /// Assertion name used in diagnostics.
        name: String,
        /// Summary of the expected value, with credentials omitted.
        expected: String,
        /// Summary of the observed value, with credentials omitted.
        actual: String,
    },
}

impl ScenarioError {
    /// Wraps an operation's original error with its scenario step identifier.
    #[must_use]
    pub fn step(step_id: &str, source: impl StdError + Send + Sync + 'static) -> Self {
        Self::Step {
            step_id: step_id.into(),
            source: Box::new(source),
        }
    }

    /// Returns the named step associated with the failure.
    #[must_use]
    pub fn step_id(&self) -> &str {
        match self {
            Self::Step { step_id, .. } | Self::Assertion { step_id, .. } => step_id,
        }
    }
}
