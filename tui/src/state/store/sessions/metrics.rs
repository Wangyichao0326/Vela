//! In-memory run duration, approval pause deduction, and LLM throughput metrics.

use std::time::{Duration, Instant};

use vela_protocol::contracts::model::ModelRequestFinished;
use vela_protocol::{RunId, TokenUsage};

/// Minimum streaming decode window (ms) required to compute decode-only TPS.
const MIN_DECODE_WINDOW_MS: u64 = 20;

/// Aggregated LLM timing and token statistics across a run's user-facing model calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LlmRunStats {
    /// Cumulative end-to-end LLM request duration in milliseconds.
    pub request_duration_ms: u64,
    /// Cumulative streaming decode duration across streamed calls in milliseconds.
    pub decode_duration_ms: u64,
    /// Time-to-first-token of the first streamed step in milliseconds, if observed.
    pub first_ttft_ms: Option<u64>,
    /// Cumulative time-to-first-token across streamed steps in milliseconds.
    pub total_ttft_ms: u64,
    /// Aggregated main-model token usage across finished steps.
    pub usage: TokenUsage,
    /// Output tokens paired with valid timing for TPS calculation.
    pub tps_tokens: u64,
    /// Effective LLM generation duration in milliseconds used as the TPS denominator.
    pub tps_duration_ms: u64,
    /// Estimated total cost in micro-USD (`1e-6` USD) for priced `UserFacing` requests.
    pub cost_micros: Option<u64>,
    /// `true` when at least one successful request lacked pricing metadata.
    pub cost_partial: bool,
    /// Estimated total cost in micro-USD across child (`worker`) model requests.
    pub child_cost_micros: Option<u64>,
    /// `true` when at least one successful child request lacked pricing metadata.
    pub child_cost_partial: bool,
}

impl LlmRunStats {
    /// Records one completed `UserFacing` model request into this run's LLM stats.
    pub fn record_request(&mut self, event: &ModelRequestFinished) {
        if !event.success {
            return;
        }
        if let Some(cost) = event.cost_micros {
            self.cost_micros = Some(self.cost_micros.unwrap_or(0).saturating_add(cost));
        } else if event.usage.is_some() {
            self.cost_partial = true;
        }
        let Some(timing) = event.timing else {
            return;
        };
        self.request_duration_ms = self.request_duration_ms.saturating_add(timing.duration_ms);
        if let Some(ttft) = timing.ttft_ms {
            self.first_ttft_ms.get_or_insert(ttft);
            self.total_ttft_ms = self.total_ttft_ms.saturating_add(ttft);
        }
        if let Some(decode) = timing.decode_ms {
            self.decode_duration_ms = self.decode_duration_ms.saturating_add(decode);
        }
        let tokens = event.usage.map_or(0, |usage| usage.output_tokens);
        let step_tps_ms = match timing.decode_ms {
            Some(decode) if decode >= MIN_DECODE_WINDOW_MS => decode,
            _ => timing.attempt_duration_ms,
        };
        if tokens > 0 && step_tps_ms > 0 {
            self.tps_tokens = self.tps_tokens.saturating_add(tokens);
            self.tps_duration_ms = self.tps_duration_ms.saturating_add(step_tps_ms);
        }
    }

    /// Records only cost metadata from a completed child-run model request without
    /// affecting root-run timing, throughput, token usage, or context occupancy.
    pub fn record_child_request(&mut self, event: &ModelRequestFinished) {
        if !event.success {
            return;
        }
        if let Some(cost) = event.cost_micros {
            self.child_cost_micros = Some(self.child_cost_micros.unwrap_or(0).saturating_add(cost));
        } else if event.usage.is_some() {
            self.child_cost_partial = true;
        }
    }

    /// Accumulates step-level main-model token usage from `StepFinished`.
    pub fn record_step_usage(&mut self, usage: &TokenUsage) {
        self.usage.accumulate(usage);
    }

    /// Returns average LLM output throughput in tokens per second, if measurable.
    #[must_use]
    pub fn tps(&self) -> Option<f64> {
        if self.tps_tokens == 0 || self.tps_duration_ms == 0 {
            return None;
        }
        #[allow(clippy::cast_precision_loss)]
        Some((self.tps_tokens as f64) * 1000.0 / (self.tps_duration_ms as f64))
    }
}

/// Execution and LLM throughput summary recorded when a run completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RunCompletionMetrics {
    /// Active wall-clock duration in milliseconds (excluding human approval wait time).
    pub total_duration_ms: u64,
    /// Human approval wait time deducted from wall-clock duration, in milliseconds.
    pub approval_wait_ms: u64,
    /// Aggregated LLM request timing and token usage statistics.
    pub llm: LlmRunStats,
}

impl RunCompletionMetrics {
    /// Returns average LLM output throughput in tokens per second, if measurable.
    #[must_use]
    pub fn tps(&self) -> Option<f64> {
        self.llm.tps()
    }
}

/// In-memory execution and LLM throughput tracker for an active run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveRunMetrics {
    /// Bound run identifier once assigned by `RunStarted`.
    pub run_id: Option<RunId>,
    /// Timestamp when the turn or run started.
    pub started_at: Instant,
    /// Timestamp when the workspace entered `WaitingApproval`, if currently paused.
    pub approval_paused_at: Option<Instant>,
    /// Cumulative duration spent waiting for human approval.
    pub approval_wait: Duration,
    /// Accumulated LLM timing and token statistics.
    pub llm: LlmRunStats,
}

impl ActiveRunMetrics {
    /// Starts tracking metrics for a new run at `now`.
    #[must_use]
    pub fn new(run_id: Option<RunId>, now: Instant) -> Self {
        Self {
            run_id,
            started_at: now,
            approval_paused_at: None,
            approval_wait: Duration::ZERO,
            llm: LlmRunStats::default(),
        }
    }

    /// Synchronizes approval pause state with whether the workspace is waiting on approval.
    pub fn sync_approval_pause(&mut self, waiting_approval: bool, now: Instant) {
        if waiting_approval {
            self.approval_paused_at.get_or_insert(now);
        } else if let Some(since) = self.approval_paused_at.take() {
            self.approval_wait = self
                .approval_wait
                .saturating_add(now.saturating_duration_since(since));
        }
    }

    /// Finalizes active wall-clock duration (with approval wait deducted) at `now`.
    #[must_use]
    pub fn finish(mut self, now: Instant) -> RunCompletionMetrics {
        self.sync_approval_pause(false, now);
        let wall = now.saturating_duration_since(self.started_at);
        let active = wall.saturating_sub(self.approval_wait);
        RunCompletionMetrics {
            total_duration_ms: duration_to_ms(active),
            approval_wait_ms: duration_to_ms(self.approval_wait),
            llm: self.llm,
        }
    }
}

fn duration_to_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vela_protocol::contracts::model::ModelRequestTiming;

    fn finished_request(
        output_tokens: u64,
        attempt_duration_ms: u64,
        ttft_ms: Option<u64>,
        decode_ms: Option<u64>,
    ) -> ModelRequestFinished {
        ModelRequestFinished {
            model_id: "test-model".to_owned(),
            provider: "test-provider".to_owned(),
            usage: Some(TokenUsage {
                input_tokens: 50,
                output_tokens,
                ..TokenUsage::default()
            }),
            timing: Some(ModelRequestTiming {
                duration_ms: attempt_duration_ms,
                attempt_duration_ms,
                ttft_ms,
                decode_ms,
            }),
            cost_micros: None,
            success: true,
        }
    }

    #[test]
    fn llm_stats_prefers_streaming_decode_window_and_falls_back_on_short_burst() {
        let mut stats = LlmRunStats::default();
        let mut priced = finished_request(200, 2500, Some(500), Some(2000));
        priced.cost_micros = Some(1250);
        stats.record_request(&priced);
        assert_eq!(stats.tps_tokens, 200);
        assert_eq!(stats.tps_duration_ms, 2000);
        assert_eq!(stats.first_ttft_ms, Some(500));
        assert_eq!(stats.tps().map(|v| (v * 10.0).round()), Some(1000.0));
        assert_eq!(stats.cost_micros, Some(1250));
        assert!(!stats.cost_partial);

        // Missing pricing marks the accumulated cost as partial.
        stats.record_request(&finished_request(10, 400, None, None));
        assert_eq!(stats.cost_micros, Some(1250));
        assert!(stats.cost_partial);

        // Very short decode window (<20ms) falls back to full attempt duration.
        let mut burst = LlmRunStats::default();
        burst.record_request(&finished_request(10, 400, Some(399), Some(1)));
        assert_eq!(burst.tps_duration_ms, 400);
        assert_eq!(burst.tps().map(|v| (v * 10.0).round()), Some(250.0));

        // Non-streaming omits decode_ms and uses attempt_duration_ms.
        let mut non_stream = LlmRunStats::default();
        non_stream.record_request(&finished_request(50, 1000, None, None));
        assert_eq!(non_stream.tps_duration_ms, 1000);
        assert_eq!(non_stream.tps().map(|v| (v * 10.0).round()), Some(500.0));
    }

    #[test]
    fn child_request_tracks_only_cost_without_polluting_root_metrics() {
        let mut stats = LlmRunStats::default();
        let mut root = finished_request(100, 1000, Some(200), Some(800));
        root.cost_micros = Some(1000);
        stats.record_request(&root);

        let mut child = finished_request(500, 5000, Some(900), Some(4100));
        child.cost_micros = Some(400);
        stats.record_child_request(&child);

        assert_eq!(stats.first_ttft_ms, Some(200));
        assert_eq!(stats.request_duration_ms, 1000);
        assert_eq!(stats.tps_tokens, 100);
        assert_eq!(stats.tps_duration_ms, 800);
        assert_eq!(stats.cost_micros, Some(1000));
        assert!(!stats.cost_partial);
        assert_eq!(stats.child_cost_micros, Some(400));
        assert!(!stats.child_cost_partial);

        // Unpriced successful child request marks child cost partial only.
        stats.record_child_request(&finished_request(50, 200, None, None));
        assert!(!stats.cost_partial);
        assert!(stats.child_cost_partial);
    }

    #[test]
    fn approval_pause_is_idempotent_and_deducted_from_active_duration() {
        let t0 = Instant::now();
        let mut tracker = ActiveRunMetrics::new(None, t0);
        tracker.sync_approval_pause(true, t0 + Duration::from_secs(2));
        // Repeatedly entering WaitingApproval preserves the original pause timestamp.
        tracker.sync_approval_pause(true, t0 + Duration::from_secs(5));
        tracker.sync_approval_pause(false, t0 + Duration::from_secs(12));
        let summary = tracker.finish(t0 + Duration::from_secs(15));
        assert_eq!(summary.approval_wait_ms, 10_000);
        assert_eq!(summary.total_duration_ms, 5_000);
    }
}
