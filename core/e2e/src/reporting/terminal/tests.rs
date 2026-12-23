use std::error::Error;

use crate::{
    AssertionSummary, BatchEndReason, BatchEvent, BatchEventData, BatchFinished, BatchMetadata,
    BatchSummary, CaseOutcome, CasePhase, CoreEventDetail, CoreEventSummary, CoreMemorySample,
    Diagnostic,
};

use super::{
    BatchReplay, CaseStatus, TerminalReportOptions, latency_percentiles, render_batch_list,
    render_batch_report,
};

type TestResult = Result<(), Box<dyn Error>>;

fn event(seq: u64, case_id: &str, observed_us: u64, data: BatchEventData) -> BatchEvent {
    BatchEvent {
        batch_id: "batch-1".into(),
        case_id: case_id.into(),
        seq,
        elapsed_ms: observed_us / 1000,
        observed_us: Some(observed_us),
        event: data,
    }
}

fn summary(finished: Option<BatchEndReason>) -> BatchSummary {
    BatchSummary {
        batch_id: "batch-1".into(),
        started: Some(BatchMetadata {
            batch_id: "batch-1".into(),
            test_args: vec!["--ignored".into()],
            started_unix_ms: 1000,
            timeout_secs: 60,
        }),
        finished: finished.map(|reason| BatchFinished {
            batch_id: "batch-1".into(),
            reason,
            exit_code: Some(124),
            exit_status: None,
            process_error: None,
            cleanup_error: None,
            finished_unix_ms: 2000,
        }),
        metadata_errors: Vec::new(),
    }
}

fn core_event(
    seq: u64,
    observed_us: u64,
    event_kind: &str,
    step_index: Option<u64>,
    detail: Option<CoreEventDetail>,
) -> BatchEvent {
    event(
        seq,
        "pass-case",
        observed_us,
        BatchEventData::CoreEvent(CoreEventSummary {
            event_kind: event_kind.into(),
            session_id: None,
            run_id: Some("run-1".into()),
            step_index,
            detail,
        }),
    )
}

fn sample_pass_events() -> Vec<BatchEvent> {
    let text = |value: &str| Some(CoreEventDetail::Text { text: value.into() });
    vec![
        event(
            1,
            "pass-case",
            1_000,
            BatchEventData::CaseStarted {
                suite_id: "suite".into(),
                title: "Passing case".into(),
                tags: vec!["load".into()],
                timeout_ms: 10_000,
                config: None,
            },
        ),
        event(
            2,
            "pass-case",
            2_000,
            BatchEventData::CoreMemory(CoreMemorySample {
                before_boot_bytes: Some(10 * 1_048_576),
                ready_bytes: Some(12 * 1_048_576),
            }),
        ),
        event(
            3,
            "pass-case",
            3_000,
            BatchEventData::ClientRequest {
                operation: "start_run".into(),
                request_id: "req-1".into(),
            },
        ),
        event(
            4,
            "pass-case",
            4_500,
            BatchEventData::ClientResponse {
                operation: "start_run".into(),
                request_id: "req-1".into(),
                reply_kind: "run_started".into(),
                run_id: Some("run-1".into()),
                late: false,
                error: None,
            },
        ),
        core_event(5, 5_000, "model_text_delta", Some(0), text("stale ")),
        core_event(6, 5_500, "model_stream_reset", Some(0), None),
        core_event(7, 6_000, "model_text_delta", Some(0), text("final")),
        core_event(8, 9_000, "run_finished", None, None),
        event(
            9,
            "pass-case",
            10_000,
            BatchEventData::CaseFinished {
                status: CaseOutcome::Passed,
                assertions: AssertionSummary {
                    passed: 2,
                    failed: 0,
                },
                error: None,
                cleanup_errors: Vec::new(),
            },
        ),
        event(
            10,
            "interrupted-case",
            11_000,
            BatchEventData::CaseStarted {
                suite_id: "suite".into(),
                title: "Timed out".into(),
                tags: Vec::new(),
                timeout_ms: 5_000,
                config: None,
            },
        ),
    ]
}

#[test]
fn replay_derives_statuses_streams_and_message_latencies() {
    let events = sample_pass_events();
    let replay = BatchReplay::from_events(&summary(Some(BatchEndReason::HardTimeout)), &events);
    assert_eq!(replay.cases().len(), 2);
    let passed = &replay.cases()[0];
    let interrupted = &replay.cases()[1];
    assert_eq!(replay.case_status(passed), CaseStatus::Passed);
    assert_eq!(replay.case_status(interrupted), CaseStatus::Interrupted);

    let stream = passed.streams.get(&("run-1".into(), 0));
    assert_eq!(stream.map(|s| s.text.as_str()), Some("final"));
    assert_eq!(stream.map(|s| s.resets), Some(1));

    let timings = passed.message_timings();
    assert_eq!(timings.len(), 1);
    assert_eq!(timings[0].reply_us, Some(1_500));
    assert_eq!(timings[0].first_text_us, Some(2_000));
    assert_eq!(timings[0].terminal_us, Some(6_000));
    assert_eq!(timings[0].outcome(), "Finished");

    let refs: Vec<_> = timings.iter().collect();
    let pct = latency_percentiles(&refs, |m| m.terminal_us);
    assert_eq!(pct.map(|p| p.p95_us), Some(6_000));
}

#[test]
fn render_outputs_terminal_summary_streams_and_timeline() -> TestResult {
    let events = vec![
        event(
            1,
            "fail-case",
            1_000,
            BatchEventData::CaseStarted {
                suite_id: "tools".into(),
                title: "Approval check".into(),
                tags: Vec::new(),
                timeout_ms: 5_000,
                config: None,
            },
        ),
        event(
            2,
            "fail-case",
            2_000,
            BatchEventData::CoreEvent(CoreEventSummary {
                event_kind: "model_text_delta".into(),
                session_id: None,
                run_id: Some("run-9".into()),
                step_index: Some(0),
                detail: Some(CoreEventDetail::Text {
                    text: "hello".into(),
                }),
            }),
        ),
        event(
            3,
            "fail-case",
            3_000,
            BatchEventData::CaseFinished {
                status: CaseOutcome::Failed,
                assertions: AssertionSummary {
                    passed: 0,
                    failed: 1,
                },
                error: Some(Diagnostic {
                    source: "scenario".into(),
                    message: "expected file".into(),
                    phase: Some(CasePhase::Execute),
                    step_id: Some("check".into()),
                    request_id: None,
                    run_id: Some("run-9".into()),
                }),
                cleanup_errors: Vec::new(),
            },
        ),
    ];

    let batch = summary(Some(BatchEndReason::ProcessExit));
    let mut list_buf = Vec::new();
    render_batch_list(std::slice::from_ref(&batch), &mut list_buf)?;
    let list_text = String::from_utf8(list_buf)?;
    assert!(list_text.contains("batch-1"));
    assert!(list_text.contains("process_exit (exit 124)"));

    let mut report_buf = Vec::new();
    render_batch_report(
        &batch,
        &events,
        &TerminalReportOptions {
            case_id: Some("fail-case".into()),
            show_streams: true,
            show_timeline: true,
            max_message_rows: None,
        },
        &mut report_buf,
    )?;
    let text = String::from_utf8(report_buf)?;
    assert!(text.contains("[FAIL] Approval check (fail-case)"));
    assert!(text.contains("expected file"));
    assert!(text.contains("Run run-9 | Step 0 | Attempt 1: hello"));
    assert!(text.contains("#1 +1ms case_started: Approval check"));
    Ok(())
}
