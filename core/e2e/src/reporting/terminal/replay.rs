//! Reconstruct case outcomes, streams, and performance metrics from a batch journal.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use crate::{
    AssertionSummary, BatchEvent, BatchEventData, BatchSummary, CaseOutcome, CoreEventDetail,
    CoreEventSummary, CoreMemorySample, Diagnostic,
};

/// Derived status of a case in a batch report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseStatus {
    /// Setup, scenario, verification, and cleanup succeeded.
    Passed,
    /// Primary failure or cleanup failure was recorded.
    Failed,
    /// Case started before the batch ended without a final outcome.
    Interrupted,
    /// Case started and the batch has not recorded a finish marker yet.
    Running,
    /// No start record was seen in the journal.
    Unknown,
}

impl CaseStatus {
    /// Short fixed-width badge for terminal tables.
    #[must_use]
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Passed => "PASS",
            Self::Failed => "FAIL",
            Self::Interrupted => "INTR",
            Self::Running => "RUN",
            Self::Unknown => "UNKN",
        }
    }
}

impl fmt::Display for CaseStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Passed => "Passed",
            Self::Failed => "Failed",
            Self::Interrupted => "Interrupted",
            Self::Running => "Running",
            Self::Unknown => "Unknown",
        };
        formatter.write_str(text)
    }
}

/// Concurrent streaming wave sample recorded during load scenarios.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConcurrentWave {
    /// One-based wave ordinal.
    pub wave: u32,
    /// Simultaneous streaming sessions observed before opening the model gate.
    pub sessions: u32,
    /// Resident process bytes sampled during the wave.
    pub resident_bytes: Option<u64>,
}

/// Aggregated model text stream for one run step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamOutput {
    /// Run identifier.
    pub run_id: String,
    /// Core step index.
    pub step_index: u64,
    /// Accumulated text for the latest attempt.
    pub text: String,
    /// Number of `model_stream_reset` events observed on this step.
    pub resets: u32,
}

/// Measured client-side latencies for one `start_run` dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageTiming {
    /// Request identifier passed to `start_run`.
    pub request_id: String,
    /// Assigned run identifier when `start_run` succeeded.
    pub run_id: Option<String>,
    /// Reply kind returned by the client call.
    pub reply_kind: Option<String>,
    /// Terminal Core event kind (`run_finished`, `run_failed`, `run_cancelled`).
    pub terminal_kind: Option<String>,
    /// Microseconds from dispatch to `start_run` reply.
    pub reply_us: Option<u64>,
    /// Microseconds from dispatch to the first non-empty text delta.
    pub first_text_us: Option<u64>,
    /// Microseconds from dispatch to the terminal run event.
    pub terminal_us: Option<u64>,
}

impl MessageTiming {
    /// Human-readable outcome label for terminal tables.
    #[must_use]
    pub fn outcome(&self) -> &'static str {
        match self.terminal_kind.as_deref() {
            Some("run_finished") => "Finished",
            Some("run_failed") => "Failed",
            Some("run_cancelled") => "Cancelled",
            _ if self.reply_kind.as_deref() == Some("run_started") => "Started",
            _ if self.reply_kind.is_none() => "No reply",
            _ => "Rejected",
        }
    }
}

/// P50, P95, and P99 latency values in microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatencyPercentiles {
    /// 50th percentile latency in microseconds.
    pub p50_us: u64,
    /// 95th percentile latency in microseconds.
    pub p95_us: u64,
    /// 99th percentile latency in microseconds.
    pub p99_us: u64,
}

/// Computes P50, P95, and P99 latencies across non-missing samples.
#[must_use]
pub fn latency_percentiles(
    messages: &[&MessageTiming],
    select: fn(&MessageTiming) -> Option<u64>,
) -> Option<LatencyPercentiles> {
    let mut samples: Vec<u64> = messages.iter().filter_map(|item| select(item)).collect();
    if samples.is_empty() {
        return None;
    }
    samples.sort_unstable();
    Some(LatencyPercentiles {
        p50_us: pick_percentile(&samples, 50),
        p95_us: pick_percentile(&samples, 95),
        p99_us: pick_percentile(&samples, 99),
    })
}

fn pick_percentile(sorted: &[u64], pct: usize) -> u64 {
    let index = (sorted.len() * pct).div_ceil(100).saturating_sub(1);
    sorted.get(index).copied().unwrap_or(0)
}

#[derive(Debug, Clone)]
struct MessageRequestRecord {
    request_id: String,
    started_us: u64,
    reply_us: Option<u64>,
    run_id: Option<String>,
    reply_kind: Option<String>,
}

/// Reconstructed state for one test case within a batch.
#[derive(Debug, Clone)]
pub struct CaseSnapshot {
    /// Case identifier.
    pub case_id: String,
    /// Suite identifier from `case_started`.
    pub suite_id: Option<String>,
    /// Case display title from `case_started`.
    pub title: Option<String>,
    /// Tags assigned to the case.
    pub tags: Vec<String>,
    /// Whether `case_started` was observed.
    pub started: bool,
    /// Final runner outcome from `case_finished`.
    pub outcome: Option<CaseOutcome>,
    /// Assertion summary from `case_finished`.
    pub assertions: AssertionSummary,
    /// Primary diagnostic from `case_finished`.
    pub error: Option<Diagnostic>,
    /// Cleanup diagnostics from `case_finished`.
    pub cleanup_errors: Vec<Diagnostic>,
    /// Core boot memory samples.
    pub memory: Vec<CoreMemorySample>,
    /// Concurrent load wave samples.
    pub concurrency: Vec<ConcurrentWave>,
    /// Aggregated model output streams keyed by `(run_id, step_index)`.
    pub streams: BTreeMap<(String, u64), StreamOutput>,
    /// Ordered journal events belonging to this case.
    pub events: Vec<BatchEvent>,
    requests: Vec<MessageRequestRecord>,
    request_index: HashMap<String, usize>,
}

impl CaseSnapshot {
    fn new(case_id: String) -> Self {
        Self {
            case_id,
            suite_id: None,
            title: None,
            tags: Vec::new(),
            started: false,
            outcome: None,
            assertions: AssertionSummary::default(),
            error: None,
            cleanup_errors: Vec::new(),
            memory: Vec::new(),
            concurrency: Vec::new(),
            streams: BTreeMap::new(),
            events: Vec::new(),
            requests: Vec::new(),
            request_index: HashMap::new(),
        }
    }

    /// Computes per-message latency records for all `start_run` dispatches in this case.
    #[must_use]
    pub fn message_timings(&self) -> Vec<MessageTiming> {
        let mut timings = Vec::with_capacity(self.requests.len());
        let mut by_run: HashMap<&str, (u64, usize)> = HashMap::new();
        for request in &self.requests {
            let index = timings.len();
            if let Some(run_id) = request.run_id.as_deref() {
                by_run.insert(run_id, (request.started_us, index));
            }
            timings.push(MessageTiming {
                request_id: request.request_id.clone(),
                run_id: request.run_id.clone(),
                reply_kind: request.reply_kind.clone(),
                terminal_kind: None,
                reply_us: request
                    .reply_us
                    .map(|reply| reply.saturating_sub(request.started_us)),
                first_text_us: None,
                terminal_us: None,
            });
        }
        if !by_run.is_empty() {
            for event in &self.events {
                if let BatchEventData::CoreEvent(core) = &event.event {
                    observe_run_event(&by_run, &mut timings, event.observed_us, core);
                }
            }
        }
        timings
    }

    fn apply(&mut self, event: &BatchEvent) {
        self.events.push(event.clone());
        match &event.event {
            BatchEventData::CaseStarted {
                suite_id,
                title,
                tags,
                ..
            } => {
                self.started = true;
                self.suite_id = Some(suite_id.clone());
                self.title = Some(title.clone());
                self.tags.clone_from(tags);
            }
            BatchEventData::CaseFinished {
                status,
                assertions,
                error,
                cleanup_errors,
            } => {
                self.outcome = Some(*status);
                self.assertions = assertions.clone();
                self.error.clone_from(error);
                self.cleanup_errors.clone_from(cleanup_errors);
            }
            BatchEventData::CoreMemory(sample) => self.memory.push(sample.clone()),
            BatchEventData::ConcurrentSessions {
                wave,
                sessions,
                resident_bytes,
            } => self.concurrency.push(ConcurrentWave {
                wave: *wave,
                sessions: *sessions,
                resident_bytes: *resident_bytes,
            }),
            BatchEventData::ClientRequest {
                operation,
                request_id,
            } => self.record_request(operation, request_id, event.observed_us),
            BatchEventData::ClientResponse {
                request_id,
                reply_kind,
                run_id,
                ..
            } => self.record_response(request_id, reply_kind, run_id.as_deref(), event.observed_us),
            BatchEventData::CoreEvent(core) => update_stream(&mut self.streams, core),
            BatchEventData::PhaseChanged { .. }
            | BatchEventData::Assertion { .. }
            | BatchEventData::ModelRequest { .. }
            | BatchEventData::ModelResponse { .. }
            | BatchEventData::Error(_) => {}
        }
    }

    fn record_request(&mut self, operation: &str, request_id: &str, observed_us: Option<u64>) {
        if operation != "start_run" {
            return;
        }
        let Some(started_us) = observed_us else {
            return;
        };
        if self.request_index.contains_key(request_id) {
            return;
        }
        let index = self.requests.len();
        self.request_index.insert(request_id.to_owned(), index);
        self.requests.push(MessageRequestRecord {
            request_id: request_id.to_owned(),
            started_us,
            reply_us: None,
            run_id: None,
            reply_kind: None,
        });
    }

    fn record_response(
        &mut self,
        request_id: &str,
        reply_kind: &str,
        run_id: Option<&str>,
        observed_us: Option<u64>,
    ) {
        let Some(&index) = self.request_index.get(request_id) else {
            return;
        };
        let Some(observed_us) = observed_us else {
            return;
        };
        if let Some(record) = self.requests.get_mut(index) {
            record.reply_us = Some(observed_us);
            record.reply_kind = Some(reply_kind.to_owned());
            record.run_id = run_id.map(str::to_owned);
        }
    }
}

fn observe_run_event(
    by_run: &HashMap<&str, (u64, usize)>,
    timings: &mut [MessageTiming],
    observed_us: Option<u64>,
    core: &CoreEventSummary,
) {
    let Some(observed_us) = observed_us else {
        return;
    };
    let Some(run_id) = core.run_id.as_deref() else {
        return;
    };
    let Some(&(started_us, index)) = by_run.get(run_id) else {
        return;
    };
    let Some(timing) = timings.get_mut(index) else {
        return;
    };
    if observed_us < started_us || timing.terminal_kind.is_some() {
        return;
    }
    let elapsed = observed_us - started_us;
    if core.event_kind == "model_text_delta"
        && let Some(CoreEventDetail::Text { text }) = &core.detail
        && !text.is_empty()
    {
        timing.first_text_us.get_or_insert(elapsed);
    } else if matches!(
        core.event_kind.as_str(),
        "run_finished" | "run_failed" | "run_cancelled"
    ) {
        timing.terminal_kind = Some(core.event_kind.clone());
        timing.terminal_us = Some(elapsed);
    }
}

fn update_stream(streams: &mut BTreeMap<(String, u64), StreamOutput>, event: &CoreEventSummary) {
    let Some(run_id) = event.run_id.as_deref() else {
        return;
    };
    let Some(step_index) = event.step_index else {
        return;
    };
    let is_reset = event.event_kind == "model_stream_reset";
    let delta_text = match (&event.event_kind == "model_text_delta", &event.detail) {
        (true, Some(CoreEventDetail::Text { text })) => Some(text.as_str()),
        _ => None,
    };
    if !is_reset && delta_text.is_none() {
        return;
    }
    let key = (run_id.to_owned(), step_index);
    let stream = streams.entry(key).or_insert_with(|| StreamOutput {
        run_id: run_id.to_owned(),
        step_index,
        text: String::new(),
        resets: 0,
    });
    if is_reset {
        stream.text.clear();
        stream.resets = stream.resets.saturating_add(1);
    } else if let Some(text) = delta_text {
        stream.text.push_str(text);
    }
}

/// Replayed view of all cases and events for one batch.
#[derive(Debug, Clone)]
pub struct BatchReplay {
    batch_id: String,
    finished: bool,
    cursor: u64,
    cases: Vec<CaseSnapshot>,
    case_index: HashMap<String, usize>,
}

impl BatchReplay {
    /// Reconstructs batch state from batch metadata and ordered events.
    #[must_use]
    pub fn from_events(summary: &BatchSummary, events: &[BatchEvent]) -> Self {
        let mut replay = Self {
            batch_id: summary.batch_id.clone(),
            finished: summary.finished.is_some(),
            cursor: 0,
            cases: Vec::new(),
            case_index: HashMap::new(),
        };
        for event in events {
            if event.batch_id != replay.batch_id || event.seq <= replay.cursor {
                continue;
            }
            let index = if let Some(&idx) = replay.case_index.get(&event.case_id) {
                idx
            } else {
                let idx = replay.cases.len();
                replay.case_index.insert(event.case_id.clone(), idx);
                replay.cases.push(CaseSnapshot::new(event.case_id.clone()));
                idx
            };
            if let Some(case) = replay.cases.get_mut(index) {
                case.apply(event);
            }
            replay.cursor = event.seq;
        }
        replay
    }

    /// Returns all reconstructed cases in first-seen order.
    #[must_use]
    pub fn cases(&self) -> &[CaseSnapshot] {
        &self.cases
    }

    /// Computes the authoritative status for a case in this batch.
    #[must_use]
    pub fn case_status(&self, case: &CaseSnapshot) -> CaseStatus {
        match case.outcome {
            Some(CaseOutcome::Passed) => CaseStatus::Passed,
            Some(CaseOutcome::Failed) => CaseStatus::Failed,
            None if !case.started => CaseStatus::Unknown,
            None if self.finished => CaseStatus::Interrupted,
            None => CaseStatus::Running,
        }
    }
}
