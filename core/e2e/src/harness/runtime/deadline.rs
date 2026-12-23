//! Case, step, and teardown time limits.

use std::time::Duration;

use tokio::time::Instant;

pub(in crate::harness) const DEFAULT_STEP_TIMEOUT: Duration = Duration::from_secs(5);
pub(in crate::harness) const DEFAULT_CLEANUP_TIMEOUT: Duration = Duration::from_secs(15);

pub(in crate::harness) fn step_deadline(case_deadline: Instant, budget: Duration) -> Instant {
    let now = Instant::now();
    now + budget.min(case_deadline.saturating_duration_since(now))
}

pub(in crate::harness) fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
