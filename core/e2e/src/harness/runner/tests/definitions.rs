use std::time::Duration;

use crate::harness::case::prepare;
use crate::{
    CaseRunError, ModelExchange, ModelResponse, SuiteDefaults, Tag, TestCase, TestConfig,
    TestConfigOverride, TestSuite, run_case, validate_catalog,
};

use super::{TestResult, batch, noop, read_journal};

#[test]
fn configuration_layers_merge_fields_and_tags_in_order() -> TestResult {
    let suite = TestSuite::new("suite")
        .defaults(SuiteDefaults {
            timeout: Duration::from_secs(20),
            tags: vec![Tag::new("suite-tag"), Tag::new("core-e2e")],
            config: TestConfig::with_overrides(TestConfigOverride::from_toml(
                r"
[providers.mock]
max_retries = 1
timeout_secs = 20
[profiles.assistant]
max_steps = 4
",
            )?),
        })
        .case(
            TestCase::new("case", "title")
                .no_model_requests()
                .scenario(noop)
                .tags(["case-tag", "suite-tag"])
                .timeout(Duration::from_secs(12))
                .config(TestConfigOverride::from_toml(
                    "[providers.mock]\nmax_retries = 0",
                )?),
        );
    let case = prepare(&suite, "case")?;
    assert_eq!(case.timeout, Duration::from_secs(12));
    assert_eq!(case.tags, ["core-e2e", "suite-tag", "case-tag"]);
    assert_eq!(
        case.config.table["core"]["default_profile"].as_str(),
        Some("assistant")
    );
    assert_eq!(
        case.config.table["profiles"]["assistant"]["max_steps"].as_integer(),
        Some(4)
    );
    assert_eq!(
        case.config.table["providers"]["mock"]["timeout_secs"].as_integer(),
        Some(20)
    );
    assert_eq!(
        case.config.table["providers"]["mock"]["max_retries"].as_integer(),
        Some(0)
    );
    Ok(())
}

#[test]
fn discovery_and_static_validation_find_conflicting_definitions() {
    let case = || {
        TestCase::new("duplicate", "case")
            .no_model_requests()
            .scenario(noop)
    };
    assert!(
        validate_catalog(&[
            TestSuite::new("suite-a").case(case()),
            TestSuite::new("suite-b").case(case())
        ])
        .is_err()
    );
    assert!(validate_catalog(&[TestSuite::new("suite"), TestSuite::new("suite")]).is_err());
    let cases = [
        TestCase::new("empty-title", " ")
            .no_model_requests()
            .scenario(noop),
        TestCase::new("bad-tag", "title")
            .tags(["bad--tag"])
            .no_model_requests()
            .scenario(noop),
        TestCase::new("zero-time", "title")
            .timeout(Duration::ZERO)
            .no_model_requests()
            .scenario(noop),
        TestCase::new("no-script", "title").scenario(noop),
        TestCase::new("no-scenario", "title").no_model_requests(),
        TestCase::new("duplicate-step", "title")
            .model_script([
                ModelExchange::new("same", ModelResponse::text_sse(["a"])),
                ModelExchange::new("same", ModelResponse::text_sse(["b"])),
            ])
            .scenario(noop),
        TestCase::new("bad-profile", "title")
            .config(TestConfigOverride::profile("missing"))
            .no_model_requests()
            .scenario(noop),
    ];
    for case in cases {
        let id = case.id().to_owned();
        assert!(
            prepare(&TestSuite::new("invalid").case(case), &id).is_err(),
            "{id}"
        );
    }
}

#[tokio::test]
async fn effective_config_failure_is_reported_without_booting_core() -> TestResult {
    let directory = tempfile::tempdir()?;
    let batch = batch(directory.path())?;
    let case = TestCase::new("config", "invalid generated config")
        .config(TestConfigOverride::from_toml(
            "[core]\nmax_active_runs = \"invalid\"",
        )?)
        .no_model_requests()
        .scenario(noop);
    let result = run_case(&batch, &TestSuite::new("suite").case(case), "config").await;
    assert!(
        matches!(result, Err(CaseRunError::Definition(error)) if error.message.contains("max_active_runs"))
    );
    let records = read_journal(directory.path())?;
    assert!(records.iter().all(|event| !matches!(
        event.event,
        crate::BatchEventData::PhaseChanged {
            phase: crate::CasePhase::Execute,
        }
    )));
    assert!(matches!(
        records.last().map(|event| &event.event),
        Some(crate::BatchEventData::CaseFinished {
            status: crate::CaseOutcome::Failed,
            ..
        })
    ));
    batch.shutdown().await?;
    Ok(())
}
