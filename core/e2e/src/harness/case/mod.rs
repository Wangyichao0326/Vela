//! Case declarations, configuration, and static validation.

mod config;
mod error;
mod validate;

use std::time::Duration;

use crate::{ModelExchange, ScenarioFn};

pub use config::{TestConfig, TestConfigOverride};
pub use error::CaseDefinitionError;
pub use validate::validate_catalog;
pub(super) use validate::{PreparedCase, prepare, prepare_case};

/// A case label that is checked for lowercase kebab-case before execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag(String);

impl Tag {
    /// Declares a label.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the declared label.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Configuration, deadline and labels inherited by a suite's cases.
#[derive(Debug, Clone)]
pub struct SuiteDefaults {
    /// Configuration overlay applied before any case override.
    pub config: TestConfig,
    /// Case timeout unless overridden.
    pub timeout: Duration,
    /// Additional suite-wide labels.
    pub tags: Vec<Tag>,
}

impl Default for SuiteDefaults {
    fn default() -> Self {
        Self {
            config: TestConfig::default(),
            timeout: Duration::from_secs(30),
            tags: Vec::new(),
        }
    }
}

/// A named collection of test cases in discovery order.
#[derive(Debug)]
#[must_use]
pub struct TestSuite {
    id: String,
    defaults: SuiteDefaults,
    cases: Vec<TestCase>,
}

impl TestSuite {
    /// Declares an empty suite with repository defaults.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            defaults: SuiteDefaults::default(),
            cases: Vec::new(),
        }
    }

    /// Returns the stable suite identifier used in discovery and reports.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Replaces the suite's inherited settings.
    pub fn defaults(mut self, defaults: SuiteDefaults) -> Self {
        self.defaults = defaults;
        self
    }

    /// Adds a case to the suite.
    pub fn case(mut self, case: TestCase) -> Self {
        self.cases.push(case);
        self
    }

    /// Returns the cases in declaration order.
    #[must_use]
    pub fn cases(&self) -> &[TestCase] {
        &self.cases
    }

    /// Finds a case by its declared ID.
    ///
    /// # Errors
    ///
    /// Returns an error if the ID is absent or ambiguous in the suite.
    pub fn case_by_id(&self, id: &str) -> Result<&TestCase, CaseDefinitionError> {
        let mut matches = self.cases.iter().filter(|case| case.id == id);
        let first = matches.next();
        if let (Some(case), None) = (first, matches.next()) {
            return Ok(case);
        }
        Err(CaseDefinitionError {
            location: format!("suite {:?} case {id:?}", self.id),
            message: "case id must identify one case in the suite".into(),
        })
    }
}

#[derive(Debug)]
enum ModelPlan {
    Unspecified,
    None,
    Script(Vec<ModelExchange>),
}

/// One isolated scenario with its configuration and expected model exchanges.
#[derive(Debug)]
#[must_use]
pub struct TestCase {
    id: String,
    title: String,
    config: TestConfigOverride,
    timeout: Option<Duration>,
    tags: Vec<Tag>,
    model: ModelPlan,
    scenario: Option<ScenarioFn>,
}

impl TestCase {
    /// Declares a case ID and report title.
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            config: TestConfigOverride::default(),
            timeout: None,
            tags: Vec::new(),
            model: ModelPlan::Unspecified,
            scenario: None,
        }
    }

    /// Returns the ID used to select and report the case.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Declares the case-specific configuration layer.
    pub fn config(mut self, override_config: TestConfigOverride) -> Self {
        self.config = override_config;
        self
    }

    /// Overrides the inherited case timeout.
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Adds case labels.
    pub fn tags(mut self, tags: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tags.extend(tags.into_iter().map(Tag::new));
        self
    }

    /// Declares the expected exchanges, in request matching order.
    pub fn model_script(mut self, script: impl IntoIterator<Item = ModelExchange>) -> Self {
        self.model = ModelPlan::Script(script.into_iter().collect());
        self
    }

    /// Requires that Core make no model requests.
    pub fn no_model_requests(mut self) -> Self {
        self.model = ModelPlan::None;
        self
    }

    /// Supplies the scenario function.
    pub const fn scenario(mut self, scenario: ScenarioFn) -> Self {
        self.scenario = Some(scenario);
        self
    }
}
