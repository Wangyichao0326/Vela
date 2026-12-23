//! Validate discovered identifiers and a selected case's effective definition.

use std::collections::HashSet;
use std::time::Duration;

use super::config::{self, EffectiveConfig};
use super::{CaseDefinitionError, ModelPlan, Tag, TestCase, TestSuite};
use crate::ScenarioFn;
use crate::adapters::validate_model_script;

/// Validates nonempty and unique suite and case IDs across the discovered catalog.
///
/// # Errors
///
/// Returns the location of the first missing or duplicate ID.
pub fn validate_catalog(suites: &[TestSuite]) -> Result<(), CaseDefinitionError> {
    let mut suite_ids = HashSet::new();
    let mut case_ids = HashSet::new();
    for suite in suites {
        if suite.id.trim().is_empty() || !suite_ids.insert(&suite.id) {
            return Err(invalid(
                format!("suite {:?}", suite.id),
                "suite id must be nonempty and unique",
            ));
        }
        for case in &suite.cases {
            if case.id.trim().is_empty() || !case_ids.insert(&case.id) {
                return Err(invalid(
                    location(suite, case),
                    "case id must be nonempty and unique",
                ));
            }
        }
    }
    Ok(())
}

pub(in crate::harness) struct PreparedCase {
    pub(in crate::harness) suite_id: String,
    pub(in crate::harness) id: String,
    pub(in crate::harness) title: String,
    pub(in crate::harness) tags: Vec<String>,
    pub(in crate::harness) timeout: Duration,
    pub(in crate::harness) config: EffectiveConfig,
    pub(in crate::harness) script: Vec<crate::ModelExchange>,
    pub(in crate::harness) scenario: ScenarioFn,
}

pub(in crate::harness) fn prepare(
    suite: &TestSuite,
    id: &str,
) -> Result<PreparedCase, CaseDefinitionError> {
    validate_catalog(std::slice::from_ref(suite))?;
    prepare_case(suite, suite.case_by_id(id)?)
}

pub(in crate::harness) fn prepare_case(
    suite: &TestSuite,
    case: &TestCase,
) -> Result<PreparedCase, CaseDefinitionError> {
    let here = || location(suite, case);
    if case.title.trim().is_empty() {
        return Err(invalid(here(), "case title must not be empty"));
    }
    let timeout = case.timeout.unwrap_or(suite.defaults.timeout);
    if timeout.is_zero() {
        return Err(invalid(here(), "timeout must be positive"));
    }
    let scenario = case
        .scenario
        .ok_or_else(|| invalid(here(), "scenario is required"))?;
    let tags = tags(&suite.defaults.tags, &case.tags)
        .map_err(|tag| invalid(here(), format!("invalid kebab-case tag {tag:?}")))?;
    let script = match &case.model {
        ModelPlan::None => Vec::new(),
        ModelPlan::Script(script) if !script.is_empty() => {
            validate_model_script(script).map_err(|error| invalid(here(), error.to_string()))?;
            script.clone()
        }
        _ => {
            return Err(invalid(
                here(),
                "declare a model script or no_model_requests",
            ));
        }
    };
    let config = config::resolve(&suite.defaults.config, &case.config)
        .map_err(|error| invalid(here(), error.to_string()))?;
    Ok(PreparedCase {
        suite_id: suite.id.clone(),
        id: case.id.clone(),
        title: case.title.clone(),
        tags,
        timeout,
        config,
        script,
        scenario,
    })
}

fn tags(suite: &[Tag], case: &[Tag]) -> Result<Vec<String>, String> {
    let mut seen = HashSet::new();
    let mut output = vec!["core-e2e".into()];
    seen.insert("core-e2e");
    for tag in suite.iter().chain(case) {
        let value = tag.as_str();
        if !value.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        }) {
            return Err(value.into());
        }
        if seen.insert(value) {
            output.push(value.into());
        }
    }
    Ok(output)
}

fn invalid(location: String, message: impl Into<String>) -> CaseDefinitionError {
    CaseDefinitionError {
        location,
        message: message.into(),
    }
}

fn location(suite: &TestSuite, case: &TestCase) -> String {
    format!("suite {:?} case {:?}", suite.id, case.id)
}
