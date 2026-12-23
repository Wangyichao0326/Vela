//! Adapters for the public boundaries exercised by the test harness.

mod core;
mod model;

// Vela Core permits one instance per process, including during shutdown.
pub(crate) static CORE_SLOT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub use core::*;
pub(crate) use model::validate_model_script;
pub use model::{
    MessageMatcher, ModelCall, ModelExchange, ModelMatch, ModelMock, ModelMockError, ModelResponse,
    ModelStreamEnd, ModelVerification, RequestMatcher, ToolCallScript,
};
