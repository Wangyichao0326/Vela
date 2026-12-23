//! Configuration cross-field validation and provider credential checks.

pub(crate) mod config;
pub(crate) mod provider;

pub(crate) use config::validate_and_build;
