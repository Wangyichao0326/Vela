mod definitions;
mod lifecycle;
mod suite;

use std::error::Error;
use std::fs;
use std::num::NonZeroUsize;
use std::path::Path;

use crate::{BatchEvent, BatchReporter, ScenarioContext, ScenarioFuture};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

fn noop<'a>(_: &'a mut ScenarioContext<'_>) -> ScenarioFuture<'a> {
    Box::pin(async { Ok(()) })
}

fn read_journal(parent: &Path) -> TestResult<Vec<BatchEvent>> {
    fs::read_to_string(parent.join("events.jsonl"))?
        .lines()
        .map(|line| serde_json::from_str(line).map_err(Into::into))
        .collect()
}

fn batch(path: &Path) -> TestResult<BatchReporter> {
    Ok(BatchReporter::start(
        path,
        "runner-batch",
        NonZeroUsize::MIN.saturating_add(255),
    )?)
}
