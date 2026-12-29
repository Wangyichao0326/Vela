//! Watchdog bounds, silence detection, and stall observation formatting.

use std::io;
use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use process_wrap::tokio::ChildWrapper;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::capture::OutputStreams;
use super::health;
use super::jobs::JobState;
use super::runner::AbortKind;
use super::{ShellRun, elapsed_ms};

/// Silence before the watchdog reports a possible stall to the model.
const SILENT_NOTICE_MS: u64 = 90_000;
/// Poll interval of the silence watchdog.
const WATCHDOG_TICK_MS: u64 = 15_000;
/// Number of consecutive samples without CPU or I/O progress required for a stall notice.
const STALL_SAMPLE_PERIODS: u8 = 3;
/// Poll interval of the idle-window check.
const IDLE_ABORT_TICK_MS: u64 = 250;

pub(super) struct WatchdogSignals<'a> {
    pub(super) cancellation: &'a CancellationToken,
    pub(super) interrupt: &'a CancellationToken,
    pub(super) events: Option<&'a crate::registry::ToolEventPublisher>,
    pub(super) execution_id: &'a str,
    pub(super) state: &'a watch::Sender<JobState>,
}

/// Resolves once `window` passes with no byte on either stream.
async fn wait_for_silence(window: Duration, last_output_ms: Arc<AtomicU64>, started: Instant) {
    let window_ms = u64::try_from(window.as_millis()).unwrap_or(u64::MAX);
    loop {
        tokio::time::sleep(Duration::from_millis(IDLE_ABORT_TICK_MS)).await;
        let idle = elapsed_ms(started).saturating_sub(last_output_ms.load(Ordering::Relaxed));
        if idle >= window_ms {
            return;
        }
    }
}

/// Waits for the command against its bounds: the idle window, the budget and the cancellation.
///
/// `biased` polls the exit first, so a command that finished as the idle window lapsed counts as
/// a completion rather than a stall.
pub(super) async fn race_bounds(
    child: &mut Box<dyn ChildWrapper>,
    streams: &OutputStreams,
    run: &ShellRun,
    signals: WatchdogSignals<'_>,
) -> Result<io::Result<ExitStatus>, AbortKind> {
    let WatchdogSignals {
        cancellation,
        interrupt,
        events,
        execution_id,
        state,
    } = signals;
    let timeout_fut = tokio::time::sleep(run.budget);
    tokio::pin!(timeout_fut);
    let pid = child.id();
    // `process-wrap`'s outer wait waits for the complete job/process group. The shell
    // invocation completes when its direct leader exits, so wait on the wrapped native child.
    let mut wait_fut = child.inner_mut().wait();
    let idle_fut = async {
        if let Some(window) = run.idle {
            wait_for_silence(window, Arc::clone(&streams.last_output_ms), streams.started).await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(idle_fut);
    let mut ticker = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_millis(WATCHDOG_TICK_MS),
        Duration::from_millis(WATCHDOG_TICK_MS),
    );
    let mut previous = health::sample(pid);
    let mut inactive_samples = 0_u8;
    let mut anomaly_reported = false;
    loop {
        tokio::select! {
            biased;
            res = &mut wait_fut => return Ok(res),
            () = &mut idle_fut => return Err(AbortKind::Idle),
            () = &mut timeout_fut => return Err(AbortKind::Timeout),
            () = cancellation.cancelled() => return Err(AbortKind::Cancelled),
            () = interrupt.cancelled() => return Err(AbortKind::Interrupted),
            _ = ticker.tick() => {
                let current = health::sample(pid);
                if process_activity_advanced(previous, current) {
                    inactive_samples = 0;
                } else {
                    inactive_samples = inactive_samples.saturating_add(1);
                }
                if !anomaly_reported
                    && streams.idle_ms() >= SILENT_NOTICE_MS
                    && inactive_samples >= STALL_SAMPLE_PERIODS
                {
                    let details = watchdog_details(
                        streams.idle_ms(),
                        previous,
                        current,
                        inactive_samples,
                    );
                    let prior = state.borrow().clone();
                    state.send_replace(JobState {
                        anomaly: Some(details.clone()),
                        outcome: prior.outcome,
                    });
                    if let Some(events) = events {
                        events.shell_exception(execution_id, &details);
                    }
                    tracing::warn!(
                        pid,
                        execution_id,
                        idle_ms = streams.idle_ms(),
                        "shell watchdog observed a possible stall"
                    );
                    anomaly_reported = true;
                }
                previous = current;
            }
        }
    }
}

fn process_activity_advanced(
    previous: health::ProcessSample,
    current: health::ProcessSample,
) -> bool {
    current
        .cpu
        .zip(previous.cpu)
        .is_some_and(|(new, old)| new != old)
        || current
            .io
            .zip(previous.io)
            .is_some_and(|(new, old)| new != old)
}

fn watchdog_details(
    idle_ms: u64,
    previous: health::ProcessSample,
    current: health::ProcessSample,
    inactive_samples: u8,
) -> String {
    let alive = match current.alive {
        Some(true) => "tracked process scope is alive",
        Some(false) => "tracked process scope was not present in the latest sample",
        None => "process liveness could not be sampled",
    };
    let cpu = match current.cpu.zip(previous.cpu) {
        Some((new, old)) if new != old => "CPU time changed in the latest sample",
        Some(_) => "CPU time did not advance across recent samples",
        None => "CPU time is unavailable on this sample",
    };
    let io = match current.io.zip(previous.io) {
        Some((new, old)) if new != old => {
            format!("I/O counters changed by {} bytes", new.abs_diff(old))
        }
        Some(_) => "I/O counters did not advance across recent samples".to_owned(),
        None => "I/O counters are unavailable on this sample".to_owned(),
    };
    format!(
        "No stdout or stderr for {idle_ms}ms. {alive}; {cpu}; {io}. No progress was observed in readable counters across {inactive_samples} consecutive watchdog samples. Unavailable counters remain unknown. This is a suspicion, not proof of a hang."
    )
}
