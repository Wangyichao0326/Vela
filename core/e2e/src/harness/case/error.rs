//! Errors found while validating a case definition.

use thiserror::Error;

/// A definition that failed validation before Core startup.
#[derive(Debug, Error)]
#[error("invalid case definition at {location}: {message}")]
pub struct CaseDefinitionError {
    /// Configuration path or script entry where validation failed.
    pub location: String,
    /// Description of the validation failure.
    pub message: String,
}
