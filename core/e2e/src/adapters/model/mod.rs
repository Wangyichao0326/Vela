//! Scripted HTTP provider for integration tests.

mod mock;
mod protocol;
mod script;

pub(crate) use mock::validate_model_script;

pub use mock::{
    ModelCall, ModelMatch, ModelMock, ModelMockError, ModelStreamEnd, ModelVerification,
};
pub use script::{MessageMatcher, ModelExchange, ModelResponse, RequestMatcher, ToolCallScript};
