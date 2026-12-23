//! Render batch listings, case summaries, performance metrics, and timelines to a terminal.

use std::io::{self, Write};

use crate::{
    BatchEndReason, BatchEvent, BatchEventData, BatchSummary, CoreEventDetail, Diagnostic,
};

use super::replay::{
    BatchReplay, CaseSnapshot, CaseStatus, LatencyPercentiles, MessageTiming, latency_percentiles,
};

/// Options controlling how much detail is printed for a terminal batch report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TerminalReportOptions {
    /// Optional case identifier filter.
    pub case_id: Option<String>,
    /// Whether to include aggregated model text streams.
    pub show_streams: bool,
    /// Whether to include the event timeline.
    pub show_timeline: bool,
    /// Maximum number of per-message latency rows printed per case (`None` prints all).
    pub max_message_rows: Option<usize>,
}

#[derive(Default)]
struct StatusCounts {
    passed: usize,
    failed: usize,
    interrupted: usize,
    running: usize,
    unknown: usize,
}

impl StatusCounts {
    fn record(&mut self, status: CaseStatus) {
        match status {
            CaseStatus::Passed => self.passed += 1,
            CaseStatus::Failed => self.failed += 1,
            CaseStatus::Interrupted => self.interrupted += 1,
            CaseStatus::Running => self.running += 1,
            CaseStatus::Unknown => self.unknown += 1,
        }
    }
}

/// Prints a compact list of discovered batches.
///
/// # Errors
///
/// Returns an error if writing to `out` fails.
pub fn render_batch_list(batches: &[BatchSummary], out: &mut impl Write) -> io::Result<()> {
    if batches.is_empty() {
        return writeln!(out, "No batches found.");
    }
    writeln!(out, "Batches ({}):", batches.len())?;
    for batch in batches {
        let status = batch_status_label(batch);
        let args = batch
            .started
            .as_ref()
            .filter(|start| !start.test_args.is_empty())
            .map_or_else(|| "-".into(), |start| start.test_args.join(" "));
        writeln!(out, "  {}  [{}]  args: {}", batch.batch_id, status, args)?;
        for error in &batch.metadata_errors {
            writeln!(out, "    metadata error: {error}")?;
        }
    }
    Ok(())
}

/// Prints a full terminal report for one batch.
///
/// # Errors
///
/// Returns an error if writing to `out` fails.
pub fn render_batch_report(
    summary: &BatchSummary,
    events: &[BatchEvent],
    options: &TerminalReportOptions,
    out: &mut impl Write,
) -> io::Result<()> {
    let replay = BatchReplay::from_events(summary, events);
    render_batch_header(summary, &replay, out)?;
    let selected: Vec<&CaseSnapshot> = replay
        .cases()
        .iter()
        .filter(|case| {
            options
                .case_id
                .as_deref()
                .is_none_or(|id| case.case_id == id)
        })
        .collect();
    if selected.is_empty() {
        return match options.case_id.as_deref() {
            Some(id) => writeln!(out, "No events found for case `{id}`."),
            None => writeln!(out, "No case events recorded."),
        };
    }
    for case in selected {
        render_case(&replay, case, options, out)?;
    }
    Ok(())
}

fn render_batch_header(
    summary: &BatchSummary,
    replay: &BatchReplay,
    out: &mut impl Write,
) -> io::Result<()> {
    writeln!(out, "=== Core E2E Report: {} ===", summary.batch_id)?;
    writeln!(out, "Batch status: {}", batch_status_label(summary))?;
    if let Some(started) = &summary.started {
        let args = if started.test_args.is_empty() {
            "-".into()
        } else {
            started.test_args.join(" ")
        };
        writeln!(
            out,
            "Test args: {args} (timeout: {}s)",
            started.timeout_secs
        )?;
    }
    if let Some(finished) = &summary.finished {
        if let Some(error) = &finished.process_error {
            writeln!(out, "Process error: {error}")?;
        }
        if let Some(error) = &finished.cleanup_error {
            writeln!(out, "Cleanup error: {error}")?;
        }
    }
    for error in &summary.metadata_errors {
        writeln!(out, "Metadata error: {error}")?;
    }
    render_case_counts(replay, out)
}

fn render_case_counts(replay: &BatchReplay, out: &mut impl Write) -> io::Result<()> {
    let mut counts = StatusCounts::default();
    for case in replay.cases() {
        counts.record(replay.case_status(case));
    }
    writeln!(
        out,
        "Cases ({}): {} passed, {} failed, {} interrupted, {} running, {} unknown",
        replay.cases().len(),
        counts.passed,
        counts.failed,
        counts.interrupted,
        counts.running,
        counts.unknown,
    )
}

fn render_case(
    replay: &BatchReplay,
    case: &CaseSnapshot,
    options: &TerminalReportOptions,
    out: &mut impl Write,
) -> io::Result<()> {
    let status = replay.case_status(case);
    let title = case.title.as_deref().unwrap_or(&case.case_id);
    let suite = case.suite_id.as_deref().unwrap_or("-");
    writeln!(out)?;
    writeln!(
        out,
        "[{}] {} ({}) | suite: {} | assertions: {} passed, {} failed | events: {}",
        status.badge(),
        title,
        case.case_id,
        suite,
        case.assertions.passed,
        case.assertions.failed,
        case.events.len(),
    )?;
    if let Some(error) = &case.error {
        render_diagnostic("Error", error, out)?;
    }
    for cleanup in &case.cleanup_errors {
        render_diagnostic("Cleanup error", cleanup, out)?;
    }
    render_performance(case, options.max_message_rows, out)?;
    if options.show_streams && !case.streams.is_empty() {
        render_streams(case, out)?;
    }
    if options.show_timeline && !case.events.is_empty() {
        render_timeline(case, out)?;
    }
    Ok(())
}

fn render_diagnostic(label: &str, diagnostic: &Diagnostic, out: &mut impl Write) -> io::Result<()> {
    let mut context = vec![format!("source={}", diagnostic.source)];
    if let Some(phase) = diagnostic.phase {
        context.push(format!("phase={phase:?}"));
    }
    if let Some(step_id) = &diagnostic.step_id {
        context.push(format!("step={step_id}"));
    }
    if let Some(request_id) = &diagnostic.request_id {
        context.push(format!("request={request_id}"));
    }
    if let Some(run_id) = &diagnostic.run_id {
        context.push(format!("run={run_id}"));
    }
    writeln!(
        out,
        "  {label} ({}): {}",
        context.join(", "),
        diagnostic.message
    )
}

fn render_performance(
    case: &CaseSnapshot,
    max_message_rows: Option<usize>,
    out: &mut impl Write,
) -> io::Result<()> {
    let messages = case.message_timings();
    let is_load = case.tags.iter().any(|tag| tag == "load") || !case.concurrency.is_empty();
    if !is_load && case.memory.is_empty() && messages.is_empty() {
        return Ok(());
    }
    if is_load {
        render_load_summary(case, &messages, out)?;
    }
    render_memory_table(case, out)?;
    render_message_timings(&messages, max_message_rows, out)
}

fn render_load_summary(
    case: &CaseSnapshot,
    messages: &[MessageTiming],
    out: &mut impl Write,
) -> io::Result<()> {
    let finished: Vec<&MessageTiming> = messages
        .iter()
        .filter(|item| item.terminal_kind.as_deref() == Some("run_finished"))
        .collect();
    let failed = messages
        .iter()
        .filter(|item| {
            item.terminal_kind.as_deref() == Some("run_failed")
                || item.reply_kind.as_deref() == Some("error")
        })
        .count();
    let peak = case
        .concurrency
        .iter()
        .map(|wave| wave.sessions)
        .max()
        .unwrap_or(0);
    let peak_text = if peak > 0 {
        peak.to_string()
    } else {
        "-".into()
    };
    writeln!(
        out,
        "  Load: {peak_text} peak streaming | {} finished | {failed} failed | {} dispatched",
        finished.len(),
        messages.len(),
    )?;
    if !finished.is_empty() {
        render_percentile_row(
            "Start reply",
            latency_percentiles(&finished, |m| m.reply_us),
            out,
        )?;
        render_percentile_row(
            "First text",
            latency_percentiles(&finished, |m| m.first_text_us),
            out,
        )?;
        render_percentile_row(
            "Terminal",
            latency_percentiles(&finished, |m| m.terminal_us),
            out,
        )?;
    }
    for wave in &case.concurrency {
        writeln!(
            out,
            "    wave {}: {} streaming | {} MiB resident",
            wave.wave,
            wave.sessions,
            format_opt_mib(wave.resident_bytes),
        )?;
    }
    Ok(())
}

fn render_percentile_row(
    label: &str,
    percentiles: Option<LatencyPercentiles>,
    out: &mut impl Write,
) -> io::Result<()> {
    let Some(p) = percentiles else {
        return Ok(());
    };
    writeln!(
        out,
        "    latency {label:<11}: P50 {} ms | P95 {} ms | P99 {} ms",
        format_ms(p.p50_us),
        format_ms(p.p95_us),
        format_ms(p.p99_us),
    )
}

fn render_memory_table(case: &CaseSnapshot, out: &mut impl Write) -> io::Result<()> {
    if case.memory.is_empty() {
        return Ok(());
    }
    writeln!(out, "  Core startup memory (MiB):")?;
    for (index, sample) in case.memory.iter().enumerate() {
        let delta = match (sample.before_boot_bytes, sample.ready_bytes) {
            (Some(before), Some(ready)) => format_delta_mib(before, ready),
            _ => "-".into(),
        };
        writeln!(
            out,
            "    boot {}: before={} | ready={} | delta={delta}",
            index + 1,
            format_opt_mib(sample.before_boot_bytes),
            format_opt_mib(sample.ready_bytes),
        )?;
    }
    Ok(())
}

fn render_message_timings(
    messages: &[MessageTiming],
    max_rows: Option<usize>,
    out: &mut impl Write,
) -> io::Result<()> {
    if messages.is_empty() {
        return Ok(());
    }
    writeln!(out, "  Message latency (ms):")?;
    let limit = max_rows.unwrap_or(messages.len());
    for message in messages.iter().take(limit) {
        let id = message.run_id.as_deref().unwrap_or(&message.request_id);
        writeln!(
            out,
            "    {id} | reply={} | first_text={} | terminal={} | {}",
            format_opt_ms(message.reply_us),
            format_opt_ms(message.first_text_us),
            format_opt_ms(message.terminal_us),
            message.outcome(),
        )?;
    }
    if messages.len() > limit {
        writeln!(
            out,
            "    ... ({} more messages; run `core-e2e-view --timeline` to inspect all)",
            messages.len() - limit,
        )?;
    }
    Ok(())
}

fn render_streams(case: &CaseSnapshot, out: &mut impl Write) -> io::Result<()> {
    writeln!(out, "  Model output:")?;
    for stream in case.streams.values() {
        let text = if stream.text.is_empty() {
            "<empty>"
        } else {
            &stream.text
        };
        writeln!(
            out,
            "    Run {} | Step {} | Attempt {}: {text}",
            stream.run_id,
            stream.step_index,
            stream.resets + 1,
        )?;
    }
    Ok(())
}

fn render_timeline(case: &CaseSnapshot, out: &mut impl Write) -> io::Result<()> {
    writeln!(out, "  Timeline:")?;
    for event in &case.events {
        let (name, detail) = describe_event(event);
        if detail.is_empty() {
            writeln!(out, "    #{} +{}ms {name}", event.seq, event.elapsed_ms)?;
        } else {
            writeln!(
                out,
                "    #{} +{}ms {name}: {detail}",
                event.seq, event.elapsed_ms
            )?;
        }
    }
    Ok(())
}

fn describe_event(event: &BatchEvent) -> (String, String) {
    match &event.event {
        BatchEventData::CaseStarted { title, .. } => ("case_started".into(), title.clone()),
        BatchEventData::CaseFinished { status, error, .. } => {
            let detail = error
                .as_ref()
                .map_or_else(|| format!("{status:?}"), |err| err.message.clone());
            ("case_finished".into(), detail)
        }
        BatchEventData::PhaseChanged { phase } => ("phase_changed".into(), format!("{phase:?}")),
        BatchEventData::Assertion { name, passed, .. } => {
            let label = if *passed { "Passed" } else { "Failed" };
            ("assertion".into(), format!("{label} | {name}"))
        }
        BatchEventData::CoreMemory(sample) => (
            "core_memory".into(),
            format!(
                "{} -> {} MiB",
                format_opt_mib(sample.before_boot_bytes),
                format_opt_mib(sample.ready_bytes),
            ),
        ),
        BatchEventData::ConcurrentSessions {
            wave,
            sessions,
            resident_bytes,
        } => (
            "concurrent_sessions".into(),
            format!(
                "wave {wave} | {sessions} streaming | {} MiB",
                format_opt_mib(*resident_bytes),
            ),
        ),
        BatchEventData::ClientRequest { operation, .. } => {
            ("client_request".into(), operation.clone())
        }
        BatchEventData::ClientResponse {
            operation,
            reply_kind,
            ..
        } => (
            "client_response".into(),
            format!("{operation} | {reply_kind}"),
        ),
        BatchEventData::CoreEvent(core) => (
            core.event_kind.clone(),
            describe_core_detail(core.detail.as_ref()),
        ),
        BatchEventData::ModelRequest {
            request_seq,
            matched,
            differences,
            ..
        } => {
            let state = if *matched { "Matched" } else { "Mismatch" };
            let mut parts = vec![format!("request {request_seq}"), state.into()];
            parts.extend(differences.iter().map(|diff| diff.path.clone()));
            ("model_request".into(), parts.join(" | "))
        }
        BatchEventData::ModelResponse {
            request_seq,
            outcome,
            ..
        } => (
            "model_response".into(),
            format!("request {request_seq} | {outcome}"),
        ),
        BatchEventData::Error(diagnostic) => ("error".into(), diagnostic.message.clone()),
    }
}

fn describe_core_detail(detail: Option<&CoreEventDetail>) -> String {
    match detail {
        Some(CoreEventDetail::Text { text }) => text.clone(),
        Some(CoreEventDetail::Approval { approval_id }) => approval_id.clone(),
        Some(CoreEventDetail::Tool { name, outcome }) => outcome
            .as_deref()
            .map_or_else(|| name.clone(), |out| format!("{name} | {out}")),
        None => String::new(),
    }
}

fn batch_status_label(summary: &BatchSummary) -> String {
    let Some(finished) = &summary.finished else {
        return "in_progress / unknown".into();
    };
    let reason = match finished.reason {
        BatchEndReason::ProcessExit => "process_exit",
        BatchEndReason::HardTimeout => "hard_timeout",
        BatchEndReason::StartFailed => "start_failed",
        BatchEndReason::SupervisionFailed => "supervision_failed",
    };
    finished
        .exit_code
        .map_or_else(|| reason.into(), |code| format!("{reason} (exit {code})"))
}

fn format_opt_mib(bytes: Option<u64>) -> String {
    bytes.map_or_else(|| "-".into(), format_mib)
}

fn format_mib(bytes: u64) -> String {
    let hundredths = (u128::from(bytes) * 100 + 524_288) / 1_048_576;
    format!("{}.{:02}", hundredths / 100, hundredths % 100)
}

fn format_delta_mib(before: u64, ready: u64) -> String {
    if ready >= before {
        format!("+{}", format_mib(ready - before))
    } else {
        format!("-{}", format_mib(before - ready))
    }
}

fn format_opt_ms(micros: Option<u64>) -> String {
    micros.map_or_else(|| "-".into(), format_ms)
}

fn format_ms(micros: u64) -> String {
    format!("{}.{:03}", micros / 1000, micros % 1000)
}
