//! Shared case catalog and report writer for one libtest process.

use std::env;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use core_e2e::{
    BATCH_DIR_ENV, BATCH_ID_ENV, BATCH_TEMP_ENV, BatchReporter, CaseRunner, TestSuite,
    validate_catalog,
};
use uuid::Uuid;

use crate::scenarios;

pub(super) type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

static CONTEXT: OnceLock<Result<Batch, String>> = OnceLock::new();

struct Batch {
    reporter: BatchReporter,
    suites: Vec<TestSuite>,
    temp_root: Option<PathBuf>,
}

impl Batch {
    fn load() -> TestResult<Self> {
        let (id, reports, temp_root) = location()?;
        let suites = scenarios::suites()?;
        validate_catalog(&suites)?;
        let reporter = BatchReporter::start(&reports, id, scenarios::report_capacity()?)?;
        Ok(Self {
            reporter,
            suites,
            temp_root,
        })
    }
}

pub(super) async fn run(suite_id: &str, case_id: &str) -> TestResult {
    let batch = CONTEXT
        .get_or_init(|| Batch::load().map_err(|error| error.to_string()))
        .as_ref()
        .map_err(String::as_str)?;
    let suite = batch
        .suites
        .iter()
        .find(|suite| suite.id() == suite_id)
        .ok_or_else(|| format!("suite {suite_id:?} is missing from the catalog"))?;
    let mut runner = CaseRunner::new(&batch.reporter);
    if let Some(root) = &batch.temp_root {
        runner = runner.with_temp_parent(root);
    }
    runner.run(suite, case_id).await?;
    Ok(())
}

fn location() -> TestResult<(String, PathBuf, Option<PathBuf>)> {
    let batch = env::var_os(BATCH_ID_ENV);
    let reports = env::var_os(BATCH_DIR_ENV);
    let temp = env::var_os(BATCH_TEMP_ENV);
    match (batch, reports, temp) {
        (Some(id), Some(reports), Some(temp)) => {
            let id = id
                .into_string()
                .map_err(|_| "batch ID is not valid UTF-8")?;
            Ok((id, reports.into(), Some(temp.into())))
        }
        (None, None, None) => {
            let id = Uuid::new_v4().to_string();
            let reports = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/core-e2e-direct")
                .join(&id);
            Ok((id, reports, None))
        }
        _ => Err("partial batch environment, use the launcher or clear all batch variables".into()),
    }
}
