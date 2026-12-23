//! Match the queue head and record request and response state in receive order.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};

use hyper::StatusCode;
use serde_json::Value;
use tokio::sync::watch;

use super::super::protocol::openai_chat::Rejection;
use super::super::script::ModelExchange;
use crate::{BatchEventData, CaseReporter, FieldDifference};

/// Outcome of comparing an HTTP request to the head of the script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelMatch {
    /// The queue head matched and was consumed.
    Matched,
    /// Fields differed. The entry remains at the head of the queue.
    Mismatch(Vec<FieldDifference>),
    /// The method, path or body did not satisfy the HTTP contract.
    Invalid(Vec<FieldDifference>),
    /// No expectation remained for this request.
    Extra,
    /// A custom matcher panicked while evaluating this request.
    MatcherFailed,
}

/// Why a matched request's response ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelStreamEnd {
    /// A normal SSE response completed.
    Completed,
    /// The script returned a complete HTTP error.
    HttpError,
    /// The script deliberately truncated the response.
    Disconnected,
    /// The gate was released and the SSE response completed.
    GateReleased,
    /// The client closed the response connection.
    PeerClosed,
    /// The response exceeded its script deadline.
    TimedOut,
    /// The mock stopped while the response was still open.
    Shutdown,
    /// The server could not drive the response as scripted.
    Failed,
}

impl ModelStreamEnd {
    const fn name(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::HttpError => "http_error",
            Self::Disconnected => "disconnected",
            Self::GateReleased => "gate_released",
            Self::PeerClosed => "peer_closed",
            Self::TimedOut => "timed_out",
            Self::Shutdown => "shutdown",
            Self::Failed => "failed",
        }
    }
}

/// One request in the mock's per-case ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCall {
    /// Sequence assigned when the request entered the HTTP service.
    pub request_seq: u64,
    /// Script entry examined for the request, if available.
    pub step_id: Option<String>,
    /// Result of matching the request.
    pub matching: ModelMatch,
    /// Response termination reason, once the HTTP connection ends.
    pub stream_end: Option<ModelStreamEnd>,
    /// Whether the end reason was allowed by the selected response script.
    pub response_satisfied: Option<bool>,
}

/// Request, response, and service state used for final case verification.
#[derive(Debug, Clone)]
pub struct ModelVerification {
    /// Script entries that were not consumed, in queue order.
    pub unconsumed: Vec<String>,
    /// Requests and their observed outcomes, in request order.
    pub calls: Vec<ModelCall>,
    /// Server errors that could not be associated with a matched response.
    pub service_errors: Vec<String>,
}

impl ModelVerification {
    /// Returns whether the whole script matched and the service completed cleanly.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.unconsumed.is_empty()
            && self.service_errors.is_empty()
            && self.calls.iter().all(|call| {
                call.matching == ModelMatch::Matched && call.response_satisfied == Some(true)
            })
    }
}

pub(super) enum Decision {
    Respond(Box<ModelExchange>),
    Reject(StatusCode),
}

pub(super) struct Ledger {
    expected: VecDeque<ModelExchange>,
    calls: Vec<ModelCall>,
    errors: Vec<String>,
    reports: CaseReporter,
    pub(super) closed: bool,
}

impl Ledger {
    pub(super) fn shared(
        expected: Vec<ModelExchange>,
        reports: CaseReporter,
    ) -> watch::Sender<Self> {
        watch::channel(Self {
            expected: expected.into(),
            calls: Vec::new(),
            errors: Vec::new(),
            reports,
            closed: false,
        })
        .0
    }

    pub(super) fn decide(&mut self, body: Result<Value, Rejection>) -> (usize, Decision) {
        let (matching, decision) = match body {
            Ok(body) => self.match_head(&body),
            Err(rejection) => (
                ModelMatch::Invalid(vec![rejection.difference]),
                Decision::Reject(rejection.status),
            ),
        };
        let step_id = match &decision {
            Decision::Respond(entry) => Some(entry.step_id.clone()),
            Decision::Reject(_) => self.expected.front().map(|entry| entry.step_id.clone()),
        };
        let index = self.calls.len();
        self.record_match(step_id, matching);
        (index, decision)
    }

    fn match_head(&mut self, body: &Value) -> (ModelMatch, Decision) {
        let Some(entry) = self.expected.front() else {
            return (ModelMatch::Extra, Decision::Reject(StatusCode::CONFLICT));
        };
        let differences = catch_unwind(AssertUnwindSafe(|| {
            entry
                .matchers
                .iter()
                .filter_map(|matcher| matcher.check(body).err())
                .collect::<Vec<_>>()
        }));
        match differences {
            Ok(differences) if !differences.is_empty() => (
                ModelMatch::Mismatch(differences),
                Decision::Reject(StatusCode::UNPROCESSABLE_ENTITY),
            ),
            Ok(_) => self.expected.pop_front().map_or(
                (ModelMatch::Extra, Decision::Reject(StatusCode::CONFLICT)),
                |entry| (ModelMatch::Matched, Decision::Respond(Box::new(entry))),
            ),
            Err(_) => (
                ModelMatch::MatcherFailed,
                Decision::Reject(StatusCode::INTERNAL_SERVER_ERROR),
            ),
        }
    }

    fn record_match(&mut self, step_id: Option<String>, matching: ModelMatch) {
        let request_seq = u64::try_from(self.calls.len())
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        let mut differences = match &matching {
            ModelMatch::Mismatch(diff) | ModelMatch::Invalid(diff) => diff.clone(),
            ModelMatch::Extra => vec![FieldDifference {
                path: "$".into(),
                expected: "end of the model script".into(),
                actual: "additional HTTP request".into(),
            }],
            ModelMatch::MatcherFailed => vec![FieldDifference {
                path: "$".into(),
                expected: "matcher result".into(),
                actual: "custom matcher panicked".into(),
            }],
            ModelMatch::Matched => Vec::new(),
        };
        for difference in &mut differences {
            self.reports.redact_difference(difference);
            truncate(&mut difference.expected);
            truncate(&mut difference.actual);
        }
        let matching = match matching {
            ModelMatch::Mismatch(_) => ModelMatch::Mismatch(differences.clone()),
            ModelMatch::Invalid(_) => ModelMatch::Invalid(differences.clone()),
            other => other,
        };
        let matched = matching == ModelMatch::Matched;
        self.calls.push(ModelCall {
            request_seq,
            step_id: step_id.clone(),
            matching,
            stream_end: None,
            response_satisfied: None,
        });
        let _ = self.reports.try_record(BatchEventData::ModelRequest {
            request_seq,
            step_id,
            matched,
            differences,
        });
    }

    pub(super) fn finish(&mut self, index: usize, end: ModelStreamEnd, allowed: bool) {
        let call = &mut self.calls[index];
        call.stream_end = Some(end);
        call.response_satisfied = Some(allowed);
        let _ = self.reports.try_record(BatchEventData::ModelResponse {
            request_seq: call.request_seq,
            step_id: call.step_id.clone(),
            outcome: end.name().into(),
        });
    }

    pub(super) fn service_error(&mut self, error: String) {
        self.errors.push(error);
    }

    pub(super) fn matched(&self, step_id: &str) -> Option<&ModelCall> {
        self.calls.iter().find(|call| {
            call.step_id.as_deref() == Some(step_id) && call.matching == ModelMatch::Matched
        })
    }

    pub(super) fn verify(&self) -> ModelVerification {
        ModelVerification {
            unconsumed: self
                .expected
                .iter()
                .map(|exchange| exchange.step_id.clone())
                .collect(),
            calls: self.calls.clone(),
            service_errors: self.errors.clone(),
        }
    }
}

fn truncate(text: &mut String) {
    const MAX_SUMMARY_BYTES: usize = 512;
    if text.len() > MAX_SUMMARY_BYTES {
        text.truncate(text.floor_char_boundary(MAX_SUMMARY_BYTES));
        text.push('…');
    }
}
