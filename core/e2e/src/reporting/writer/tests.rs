use std::error::Error;
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;
use std::{fs, str};

use serde_json::Value;
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::{BatchReporter, Command};
use crate::{
    AssertionSummary, BatchEvent, BatchEventData, BatchEventKind, CaseOutcome, CasePhase,
    CoreEventDetail, CoreEventSummary, Diagnostic, FieldDifference, ReportError,
};
use std::num::NonZeroUsize;

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

const CAPACITY: NonZeroUsize = NonZeroUsize::MIN.saturating_add(63);
const TEST_TIMEOUT: Duration = Duration::from_secs(5);

fn request(request_id: impl Into<String>) -> BatchEventData {
    BatchEventData::ClientRequest {
        operation: "send_message".into(),
        request_id: request_id.into(),
    }
}

fn phase() -> BatchEventData {
    BatchEventData::PhaseChanged {
        phase: CasePhase::Execute,
    }
}

fn read_events(directory: &Path) -> Result<Vec<BatchEvent>, Box<dyn Error + Send + Sync>> {
    let text = fs::read_to_string(directory.join("events.jsonl"))?;
    assert!(text.ends_with('\n'));
    text.lines()
        .map(|line| serde_json::from_str(line).map_err(Into::into))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_producers_share_contiguous_sequence() -> TestResult {
    let directory = tempfile::tempdir()?;
    let batch = BatchReporter::start(directory.path(), "batch-a", CAPACITY)?;
    let mut tasks = Vec::new();
    for producer in 0..4 {
        let case = batch.case(format!("case-{producer}"), &[]);
        tasks.push(tokio::spawn(async move {
            for index in 0..8 {
                case.try_record(request(index.to_string()))?;
            }
            Ok::<(), ReportError>(())
        }));
    }
    for task in tasks {
        task.await??;
    }
    batch.shutdown().await?;

    let events = read_events(directory.path())?;
    assert_eq!(events.len(), 32);
    for (event, seq) in events.iter().zip(1..) {
        assert_eq!(event.batch_id, "batch-a");
        assert_eq!(event.kind(), BatchEventKind::ClientRequest);
        assert_eq!(event.seq, seq);
    }
    assert!(
        events
            .windows(2)
            .all(|pair| pair[0].elapsed_ms <= pair[1].elapsed_ms)
    );
    for producer in 0..4 {
        let case_id = format!("case-{producer}");
        let requests: Vec<_> = events
            .iter()
            .filter(|event| event.case_id == case_id)
            .filter_map(|event| match &event.event {
                BatchEventData::ClientRequest { request_id, .. } => Some(request_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(requests, ["0", "1", "2", "3", "4", "5", "6", "7"]);
    }
    Ok(())
}

#[tokio::test]
async fn confirmations_publish_complete_lifecycle_lines() -> TestResult {
    let directory = tempfile::tempdir()?;
    let batch = BatchReporter::start(directory.path(), "batch-a", CAPACITY)?;
    let case = batch.case("conversation", &[]);
    let started = case
        .submit(BatchEventData::CaseStarted {
            suite_id: "sessions".into(),
            title: "两轮对话\r\n回读".into(),
            tags: vec!["sqlite".into()],
            timeout_ms: 2000,
            config: None,
        })
        .await?;
    started.wait().await?;
    assert_eq!(read_events(directory.path())?.len(), 1);

    case.try_record(phase())?;
    case.submit(BatchEventData::CaseFinished {
        status: CaseOutcome::Passed,
        assertions: AssertionSummary {
            passed: 1,
            failed: 0,
        },
        error: None,
        cleanup_errors: Vec::new(),
    })
    .await?
    .wait()
    .await?;
    case.flush_case().await?;

    let contents = fs::read_to_string(directory.path().join("events.jsonl"))?;
    let json: Vec<Value> = contents
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(json.len(), 3);
    assert_eq!(json[0]["kind"], "case_started");
    assert_eq!(json[0]["data"]["title"], "两轮对话\r\n回读");
    assert_eq!(json[1]["data"]["phase"], "execute");
    assert_eq!(json[2]["kind"], "case_finished");
    assert_eq!(json[2]["data"]["status"], "Passed");
    assert!(contents.ends_with('\n'));
    assert!(!contents.contains('\r'));
    batch.shutdown().await?;
    assert!(matches!(case.try_record(phase()), Err(ReportError::Closed)));
    Ok(())
}

#[tokio::test]
async fn overflow_notifies_only_affected_case_and_preserves_first_failure() -> TestResult {
    let (output, entered, release) = gated_output();
    let batch = BatchReporter::start_with_output(output, "batch-a".into(), NonZeroUsize::MIN)?;
    let first = batch.case("first", &[]);
    let second = batch.case("second", &[]);
    let receipt = first.submit(request("waiting-for-disk")).await?;
    timeout(TEST_TIMEOUT, entered).await??;
    second.try_record(request("fills-queue"))?;
    assert!(matches!(
        first.try_record(phase()),
        Err(ReportError::QueueFull {
            kind: BatchEventKind::PhaseChanged,
            ..
        })
    ));
    assert!(matches!(
        first.try_record(request("also-rejected")),
        Err(ReportError::QueueFull {
            kind: BatchEventKind::ClientRequest,
            ..
        })
    ));

    let failure = timeout(TEST_TIMEOUT, first.wait_for_failure()).await?;
    assert!(matches!(
        failure,
        ReportError::QueueFull { case_id, kind: BatchEventKind::PhaseChanged }
            if &*case_id == "first"
    ));
    assert!(second.failure().is_none());
    release.send(())?;
    timeout(TEST_TIMEOUT, receipt.wait()).await??;
    assert!(matches!(
        first.flush_case().await,
        Err(ReportError::QueueFull { .. })
    ));
    second.flush_case().await?;
    batch.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn shutdown_drains_records_accepted_behind_the_shutdown_command() -> TestResult {
    let (output, entered, release) = gated_output();
    let batch = BatchReporter::start_with_output(output, "batch-a".into(), CAPACITY)?;
    let case = batch.case("case-a", &[]);
    let first = case.submit(request("first")).await?;
    timeout(TEST_TIMEOUT, entered).await??;
    batch
        .queue
        .send(Command::Shutdown)
        .await
        .map_err(|_| ReportError::Closed)?;
    let last = case.submit(request("last")).await?;
    release.send(())?;

    timeout(TEST_TIMEOUT, batch.shutdown()).await??;
    first.wait().await?;
    last.wait().await?;
    assert!(matches!(case.try_record(phase()), Err(ReportError::Closed)));
    Ok(())
}

#[tokio::test]
async fn partial_write_preserves_complete_lines_and_notifies_all_cases() -> TestResult {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let (gate, entered, release) = gated_output();
    let output = PartialOutput {
        bytes: bytes.clone(),
        writes: 0,
        gate,
    };
    let batch = BatchReporter::start_with_output(output, "batch-a".into(), CAPACITY)?;
    let first = batch.case("first", &[]);
    let second = batch.case("second", &[]);

    first.submit(request("complete")).await?.wait().await?;
    let partial = second.submit(request("partial")).await?;
    timeout(TEST_TIMEOUT, entered).await??;
    let queued = first.submit(request("queued-behind-failure")).await?;
    release.send(())?;
    assert!(matches!(partial.wait().await, Err(ReportError::Write(_))));
    assert!(matches!(queued.wait().await, Err(ReportError::Write(_))));
    assert!(matches!(
        timeout(TEST_TIMEOUT, first.wait_for_failure()).await?,
        ReportError::Write(_)
    ));
    assert!(matches!(second.failure(), Some(ReportError::Write(_))));
    assert!(matches!(batch.shutdown().await, Err(ReportError::Write(_))));

    let bytes = bytes
        .lock()
        .map_err(|_| io::Error::other("test output poisoned"))?;
    let text = str::from_utf8(&bytes)?;
    let (good, tail) = text
        .split_once('\n')
        .ok_or_else(|| io::Error::other("missing line"))?;
    let event: BatchEvent = serde_json::from_str(good)?;
    assert_eq!(event.seq, 1);
    assert_eq!(event.case_id, "first");
    assert_ne!(tail.len(), 0);
    assert!(!tail.contains('\n'));
    assert!(serde_json::from_str::<BatchEvent>(tail).is_err());
    Ok(())
}

#[tokio::test]
async fn flush_failure_reaches_barrier_waiters_and_other_cases() -> TestResult {
    let batch = BatchReporter::start_with_output(FailingSync, "batch-a".into(), CAPACITY)?;
    let first = batch.case("first", &[]);
    let second = batch.case("second", &[]);

    first.try_record(phase())?;
    assert!(matches!(
        first.flush_case().await,
        Err(ReportError::Sync(_))
    ));
    assert!(matches!(
        timeout(TEST_TIMEOUT, second.wait_for_failure()).await?,
        ReportError::Sync(_)
    ));
    assert!(matches!(batch.shutdown().await, Err(ReportError::Sync(_))));
    Ok(())
}

#[tokio::test]
async fn sensitive_fields_and_literals_are_redacted_before_writing() -> TestResult {
    let directory = tempfile::tempdir()?;
    let batch = BatchReporter::start(directory.path(), "batch-a", CAPACITY)?;
    let case = batch.case("case-a", &["literal-demo-secret", ""]);
    case.try_record(BatchEventData::ModelRequest {
        request_seq: 1,
        step_id: Some("match-model".into()),
        matched: false,
        differences: vec![
            FieldDifference {
                path: "$.headers.Authorization".into(),
                expected: "header-example-1".into(),
                actual: "header-example-2".into(),
            },
            FieldDifference {
                path: "$.messages".into(),
                expected: "safe prompt".into(),
                actual: "X-API-Key: key-example-1".into(),
            },
        ],
    })?;
    case.try_record(BatchEventData::Error(Diagnostic {
        source: "mock".into(),
        message: "process returned MY_TEST_ENV=private-env-example".into(),
        phase: Some(CasePhase::Verify),
        step_id: None,
        request_id: None,
        run_id: None,
    }))?;
    case.try_record(BatchEventData::CoreEvent(CoreEventSummary {
        event_kind: "model_text_delta".into(),
        session_id: None,
        run_id: Some("run-a".into()),
        step_index: Some(0),
        detail: Some(CoreEventDetail::Text {
            text: "text containing literal-demo-secret".into(),
        }),
    }))?;
    case.try_record(BatchEventData::Assertion {
        step_id: "response".into(),
        name: "check-body".into(),
        expected: "Authorization: Basic basic-demo-secret".into(),
        actual: "API key = free-form-test-key".into(),
        passed: false,
    })?;
    batch.shutdown().await?;

    let contents = fs::read_to_string(directory.path().join("events.jsonl"))?;
    for value in [
        "header-example-1",
        "header-example-2",
        "key-example-1",
        "private-env-example",
        "literal-demo-secret",
        "basic-demo-secret",
        "free-form-test-key",
    ] {
        assert!(!contents.contains(value));
    }
    assert!(contents.contains("safe prompt"));
    assert_eq!(contents.matches("[redacted]").count(), 7);
    assert_eq!(read_events(directory.path())?.len(), 4);
    Ok(())
}

#[test]
fn existing_journal_is_preserved() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("events.jsonl");
    fs::write(&path, b"previous journal\n")?;
    assert!(matches!(
        BatchReporter::start(directory.path(), "batch-a", CAPACITY),
        Err(ReportError::Open { source, .. }) if source.kind() == io::ErrorKind::AlreadyExists
    ));
    assert_eq!(fs::read(&path)?, b"previous journal\n");
    Ok(())
}

struct GatedOutput {
    entered: Option<oneshot::Sender<()>>,
    release: mpsc::Receiver<()>,
}

fn gated_output() -> (GatedOutput, oneshot::Receiver<()>, mpsc::Sender<()>) {
    let (entered, notification) = oneshot::channel();
    let (release, wait) = mpsc::channel();
    (
        GatedOutput {
            entered: Some(entered),
            release: wait,
        },
        notification,
        release,
    )
}

impl Write for GatedOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(entered) = self.entered.take() {
            let _ = entered.send(());
            self.release.recv().map_err(io::Error::other)?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct PartialOutput {
    bytes: Arc<Mutex<Vec<u8>>>,
    writes: usize,
    gate: GatedOutput,
}

impl Write for PartialOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let size = match self.writes {
            0 => bytes.len(),
            1 => self.gate.write(&bytes[..bytes.len() / 2])?,
            _ => return Err(io::Error::other("simulated write failure")),
        };
        self.writes += 1;
        let mut output = self
            .bytes
            .lock()
            .map_err(|_| io::Error::other("test output poisoned"))?;
        output.extend_from_slice(&bytes[..size]);
        Ok(size)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct FailingSync;

impl Write for FailingSync {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Err(io::Error::other("simulated sync failure"))
    }
}
