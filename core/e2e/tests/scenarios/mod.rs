//! Core scenarios grouped by the public behavior they exercise.

mod concurrency;
mod conversation;
mod streaming;
mod tools;

use core_e2e::{
    CaseDefinitionError, EventCursor, EventFilter, EventKind, EventMatch, RunObservation,
};
use core_e2e::{ScenarioContext, ScenarioError, TestSuite};

pub(super) use concurrency::report_capacity;

pub(super) fn suites() -> Result<Vec<TestSuite>, CaseDefinitionError> {
    Ok(vec![
        conversation::suite(),
        tools::suite()?,
        streaming::suite()?,
        concurrency::suite()?,
    ])
}

async fn run_event(
    ctx: &mut ScenarioContext<'_>,
    step: &str,
    run: &RunObservation,
    cursor: EventCursor,
    kind: EventKind,
) -> Result<EventMatch, ScenarioError> {
    let filter = EventFilter {
        kind: Some(kind),
        run_id: Some(run.run_id.clone()),
        ..EventFilter::default()
    };
    ctx.wait_for_event(step, cursor, &filter).await
}

fn unexpected(step: &str) -> ScenarioError {
    ScenarioError::step(step, std::io::Error::other("unexpected Core event"))
}
