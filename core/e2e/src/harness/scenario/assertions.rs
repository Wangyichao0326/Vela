//! Structured assertion records for scenario observations.

use std::fmt::Debug;

use vela_core::prelude::{RunId, VelaEventKind, VelaSessionSnapshot};
use vela_core::protocol::contracts::session::HistoryItem;
use vela_core::protocol::{MessageRole, StepStatus};

use super::{ScenarioContext, ScenarioError};
use crate::{BatchEventData, RunOutput};

/// A committed user message followed by one completed assistant step.
#[derive(Debug, Clone)]
pub struct ExpectedTurn<'a> {
    run: &'a RunId,
    user: &'a str,
    assistant: &'a str,
}

impl<'a> ExpectedTurn<'a> {
    /// Declares both messages of an expected completed turn.
    #[must_use]
    pub const fn complete(run: &'a RunId, user: &'a str, assistant: &'a str) -> Self {
        Self {
            run,
            user,
            assistant,
        }
    }
}

pub(super) struct Comparison {
    pub(super) actual: String,
    pub(super) expected: String,
    pub(super) passed: bool,
}

impl ScenarioContext<'_> {
    /// Checks equality and writes a structured assertion record.
    ///
    /// # Errors
    ///
    /// Returns a structured assertion failure when values differ, or a reporting error
    /// when a passing assertion cannot enter the event queue.
    pub fn assert_that<T: Debug + PartialEq + ?Sized>(
        &mut self,
        step_id: &str,
        name: &str,
        actual: &T,
        expected: &T,
    ) -> Result<(), ScenarioError> {
        self.record_assertion(
            step_id,
            name,
            Comparison {
                actual: format!("{actual:?}"),
                expected: format!("{expected:?}"),
                passed: actual == expected,
            },
        )
    }

    /// Checks a successful run terminal and its reconstructed output text.
    ///
    /// # Errors
    ///
    /// Returns a scenario assertion error when either condition fails.
    pub fn assert_finished_text(
        &mut self,
        step_id: &str,
        output: &RunOutput,
        expected: &str,
    ) -> Result<(), ScenarioError> {
        let finished = matches!(&output.terminal.event.kind, VelaEventKind::RunFinished(_));
        self.assert_that(step_id, "run finished", &finished, &true)?;
        self.assert_that(step_id, "run text", output.text.as_str(), expected)
    }

    /// Checks committed messages and their ordering for the supplied runs.
    ///
    /// # Errors
    ///
    /// Returns a scenario assertion error when the expected complete turns differ.
    pub fn assert_committed_turns(
        &mut self,
        step_id: &str,
        history: &VelaSessionSnapshot,
        turns: &[ExpectedTurn<'_>],
    ) -> Result<(), ScenarioError> {
        let mut expected = Vec::with_capacity(turns.len() * 2);
        for turn in turns {
            expected.push((turn.run, "user", turn.user.to_owned()));
            expected.push((turn.run, "assistant", turn.assistant.to_owned()));
        }
        let observed: Vec<_> = history
            .session
            .entries
            .iter()
            .filter_map(|item| match &item.item {
                HistoryItem::UserMessage {
                    run_id, message, ..
                } if turns.iter().any(|turn| turn.run == run_id) => {
                    Some((run_id, role_name(message.role), message.plain_text()))
                }
                HistoryItem::Step(step) if turns.iter().any(|turn| turn.run == &step.run_id) => {
                    let role = if step.status == StepStatus::Complete {
                        role_name(step.assistant_message.role)
                    } else {
                        "incomplete step"
                    };
                    Some((&step.run_id, role, step.assistant_message.plain_text()))
                }
                _ => None,
            })
            .collect();
        self.assert_that(step_id, "committed turns", &observed, &expected)
    }

    pub(super) fn record_assertion(
        &mut self,
        step_id: &str,
        name: &str,
        comparison: Comparison,
    ) -> Result<(), ScenarioError> {
        let Comparison {
            actual,
            expected,
            passed,
        } = comparison;
        self.last_step = Some(step_id.into());
        let actual = self.reports.safe_summary(actual);
        let expected = self.reports.safe_summary(expected);
        let record = self.reports.try_record(BatchEventData::Assertion {
            step_id: step_id.into(),
            name: name.into(),
            expected: expected.clone(),
            actual: actual.clone(),
            passed,
        });
        if passed {
            self.assertions.passed += 1;
            record.map_err(|error| ScenarioError::step(step_id, error))
        } else {
            self.assertions.failed += 1;
            Err(ScenarioError::Assertion {
                step_id: step_id.into(),
                name: name.into(),
                expected,
                actual,
            })
        }
    }
}

const fn role_name(role: MessageRole) -> &'static str {
    match role {
        MessageRole::User => "user",
        MessageRole::Assistant => "assistant",
        MessageRole::Tool => "tool",
    }
}
