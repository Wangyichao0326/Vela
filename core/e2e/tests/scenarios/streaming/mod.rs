//! Stream interruption and provider error scenarios.

mod cancellation;
mod provider_error;
mod retry;

use core_e2e::{CaseDefinitionError, TestSuite};

const SUITE: &str = "streaming";

pub(super) fn suite() -> Result<TestSuite, CaseDefinitionError> {
    Ok(TestSuite::new(SUITE)
        .case(cancellation::case()?)
        .case(retry::case()?)
        .case(provider_error::case()))
}
