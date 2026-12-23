//! A use case's ordered model expectations and response fixtures.

mod matcher;
mod response;

use std::time::Duration;

use crate::CaseDefinitionError;

pub use matcher::{MessageMatcher, RequestMatcher};
pub use response::{ModelResponse, ToolCallScript};

/// One expected HTTP request and its response script.
#[derive(Debug, Clone)]
#[must_use]
pub struct ModelExchange {
    pub(super) step_id: String,
    pub(super) matchers: Vec<RequestMatcher>,
    pub(super) response: ModelResponse,
    pub(super) timeout: Duration,
}

impl ModelExchange {
    /// Defines a response for the named step.
    pub fn new(step_id: impl Into<String>, response: ModelResponse) -> Self {
        Self {
            step_id: step_id.into(),
            matchers: Vec::new(),
            response,
            timeout: Duration::from_secs(10),
        }
    }

    /// Adds a request condition. All conditions on the entry must match.
    pub fn request(mut self, matcher: RequestMatcher) -> Self {
        self.matchers.push(matcher);
        self
    }

    /// Sets the deadline relative to the start of the response script.
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Returns the step ID used for model waits and reporting.
    #[must_use]
    pub fn step_id(&self) -> &str {
        &self.step_id
    }

    pub(super) fn validate(&self) -> Result<(), CaseDefinitionError> {
        let why = if self.step_id.trim().is_empty() {
            Some("step id must not be empty")
        } else if self.timeout.is_zero() {
            Some("response timeout must be positive")
        } else {
            self.response.invalid_reason()
        };
        why.map_or(Ok(()), |message| {
            Err(CaseDefinitionError {
                location: format!("model script step {:?}", self.step_id),
                message: message.into(),
            })
        })
    }
}
