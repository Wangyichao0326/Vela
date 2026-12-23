use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::sync::mpsc;
use std::time::Duration;

use tokio::sync::oneshot;
use tokio::time::{Instant, timeout};
use vela_core::prelude::{
    EventDeliveryClass, ProfileId, RunId, RunOutcome, SessionId, StepIndex, TokenUsage,
    TraceContext, VelaEvent, VelaEventKind, VelaInbound, VelaReply,
};
use vela_core::protocol::FinishReason;
use vela_core::protocol::contracts::model::{ModelStreamReset, ModelTextDelta};
use vela_core::protocol::contracts::orchestrator::{RunCancelAck, RunFinished, RunStartReply};

use super::{LIMIT, TestResult, connect, deadline, recorded, reports};
use crate::{
    BatchEventData, BatchEventKind, BatchReporter, CasePhase, ClientError, ConnectionEnd,
    EventFilter, EventKind, ReportError,
};

fn event(session: &SessionId, run: &RunId, step: StepIndex, kind: VelaEventKind) -> VelaInbound {
    VelaInbound::Event(VelaEvent {
        delivery_class: EventDeliveryClass::CriticalState,
        trace: TraceContext {
            session_id: Some(session.clone()),
            run_id: Some(run.clone()),
            step_index: Some(step),
            ..TraceContext::default()
        },
        kind,
    })
}

fn text(delta: &str, attempt: u32) -> VelaEventKind {
    VelaEventKind::ModelTextDelta(ModelTextDelta {
        delta: delta.into(),
        attempt,
    })
}

fn run_finished() -> VelaEventKind {
    VelaEventKind::RunFinished(RunFinished {
        outcome: RunOutcome::Completed {
            total_steps: 2,
            total_usage: TokenUsage::default(),
            finish_reason: FinishReason::Stop,
            truncated: false,
        },
    })
}

fn started(session: &SessionId, run: &RunId) -> VelaReply {
    VelaReply::RunStarted(RunStartReply {
        run_id: run.clone(),
        session_id: session.clone(),
        root_session_id: session.clone(),
        resolved_profile_id: ProfileId::default(),
    })
}

#[tokio::test]
async fn events_before_reply_are_replayed_and_text_reset_is_step_local() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (batch, report) = reports(directory.path())?;
    let (client, mut peer) = connect(report, false)?;
    let session = SessionId::new("session-a")?;
    let run = RunId::new("run-a")?;
    let other = RunId::new("run-b")?;
    let one = StepIndex::FIRST;
    let two = StepIndex::new(2)?;
    peer.frame(event(&session, &run, one, text("prior", 1)))?;
    let prior = client
        .wait_for_event(client.beginning(), &EventFilter::default(), deadline())
        .await?;
    let frames = async {
        let (id, _) = peer.request().await?;
        peer.frame(event(&session, &other, one, text("other run", 1)))?;
        peer.frame(event(&session, &run, one, text("first ", 1)))?;
        peer.frame(event(&session, &run, two, text("discarded", 1)))?;
        peer.respond(id, Ok(started(&session, &run)))?;
        peer.frame(event(
            &session,
            &run,
            two,
            VelaEventKind::ModelStreamReset(ModelStreamReset {
                failed_attempt: 1,
                next_attempt: 2,
                reason: "retry".into(),
            }),
        ))?;
        peer.frame(event(&session, &run, two, text("second", 2)))?;
        peer.frame(event(&session, &run, two, run_finished()))
    };
    let (run_start, simulated) = tokio::join!(
        client.send_message(session.clone(), "hello", deadline()),
        frames
    );
    simulated?;
    let run_start = run_start?;
    assert_eq!(run_start.cursor, prior.cursor);
    let filter = EventFilter {
        kind: Some(EventKind::ModelTextDelta),
        run_id: Some(run),
        session_id: Some(session),
        step_index: Some(two),
    };
    let first = client
        .wait_for_event(run_start.cursor, &filter, deadline())
        .await?;
    let next = client
        .wait_for_event(first.cursor, &filter, deadline())
        .await?;
    assert!(
        matches!(&first.event.kind, VelaEventKind::ModelTextDelta(delta) if delta.delta == "discarded")
    );
    assert!(
        matches!(&next.event.kind, VelaEventKind::ModelTextDelta(delta) if delta.delta == "second")
    );
    let output = client.collect_run_output(&run_start, deadline()).await?;
    assert_eq!(output.text, "first second");
    assert!(matches!(
        output.terminal.event.kind,
        VelaEventKind::RunFinished(_)
    ));
    client.close().await?;
    batch.shutdown().await?;
    let journal = recorded(directory.path())?;
    let response = journal.iter().position(|event| {
        matches!(&event.event, BatchEventData::ClientResponse { run_id: Some(run), .. } if run == "run-a")
    });
    let delta = journal.iter().position(|event| matches!(&event.event, BatchEventData::CoreEvent(core) if core.run_id.as_deref() == Some("run-b")));
    assert!(matches!((delta, response), (Some(delta), Some(reply)) if delta < reply));
    let first_text = journal.iter().find(|event| {
        matches!(&event.event, BatchEventData::CoreEvent(core)
            if core.run_id.as_deref() == Some("run-a")
                && matches!(&core.detail, Some(crate::CoreEventDetail::Text { text }) if text == "first "))
    });
    let text_us = first_text.and_then(|event| event.observed_us);
    let reply_us = response.and_then(|index| journal[index].observed_us);
    assert!(matches!((text_us, reply_us), (Some(text), Some(reply)) if text <= reply));
    Ok(())
}

#[tokio::test]
async fn peer_close_keeps_buffered_frames_and_reports_related_events() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (batch, report) = reports(directory.path())?;
    let (client, peer) = connect(report.clone(), false)?;
    let run = RunId::new("run-a")?;
    let session = SessionId::new("session-a")?;
    peer.frame(event(&session, &run, StepIndex::FIRST, text("present", 1)))?;
    drop(peer);
    let missed = EventFilter {
        kind: Some(EventKind::RunFinished),
        run_id: Some(run),
        ..EventFilter::default()
    };
    let start = client.beginning();
    assert!(matches!(
        client.wait_for_event(start, &missed, deadline()).await,
        Err(ClientError::EventClosed { reason: ConnectionEnd::PeerClosed, wait })
            if wait.start == start && wait.filter == missed && wait.observed.len() == 1
                && wait.observed[0].kind == EventKind::ModelTextDelta
    ));
    let present = client
        .wait_for_event(start, &EventFilter::default(), deadline())
        .await?;
    assert_eq!(present.cursor.position(), 1);
    client.close().await?;

    let (replacement, _peer) = connect(report, false)?;
    assert!(matches!(
        replacement
            .wait_for_event(present.cursor, &EventFilter::default(), deadline())
            .await,
        Err(ClientError::ForeignCursor(_))
    ));
    assert_eq!(replacement.cursor().position(), 0);
    replacement.close().await?;
    batch.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn explicit_close_wakes_pending_operations_and_is_repeatable() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (batch, report) = reports(directory.path())?;
    let (client, mut peer) = connect(report, false)?;
    let run = RunId::new("run-a")?;
    let filter = EventFilter::default();
    let close = async {
        peer.request().await?;
        client.close().await?;
        TestResult::Ok(())
    };
    let (call, event, closed) = tokio::join!(
        client.cancel_run(run, deadline()),
        client.wait_for_event(client.beginning(), &filter, deadline()),
        close
    );
    closed?;
    assert!(matches!(
        call,
        Err(ClientError::RequestClosed {
            reason: ConnectionEnd::Requested,
            ..
        })
    ));
    assert!(matches!(
        event,
        Err(ClientError::EventClosed {
            reason: ConnectionEnd::Requested,
            ..
        })
    ));
    client.close().await?;
    batch.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn event_timeout_identifies_target_and_relevant_frames() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (batch, report) = reports(directory.path())?;
    let (client, peer) = connect(report, false)?;
    let run = RunId::new("run-a")?;
    let other = RunId::new("run-b")?;
    let session = SessionId::new("session-a")?;
    let step = StepIndex::FIRST;
    peer.frame(event(&session, &run, step, text("relevant", 1)))?;
    peer.frame(event(&session, &other, step, text("unrelated", 1)))?;
    client
        .wait_for_event(
            client.beginning(),
            &EventFilter {
                run_id: Some(other),
                ..EventFilter::default()
            },
            deadline(),
        )
        .await?;
    let filter = EventFilter {
        kind: Some(EventKind::RunFinished),
        run_id: Some(run),
        session_id: Some(session),
        step_index: Some(step),
    };
    assert!(matches!(
        client.wait_for_event(client.beginning(), &filter, Instant::now()).await,
        Err(ClientError::EventTimeout(wait))
            if wait.filter == filter && wait.observed.len() == 1 && wait.observed[0].cursor.position() == 1
    ));
    client.close().await?;
    batch.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_full_report_queue_does_not_stop_frame_delivery() -> TestResult {
    let (entered, blocked) = oneshot::channel();
    let (release, gate) = mpsc::channel();
    let sink = GatedWriter {
        entered: Some(entered),
        gate,
    };
    let batch = BatchReporter::start_with_output(sink, "client-a".into(), NonZeroUsize::MIN)?;
    let report = batch.case("case-a", &[]);
    let phase = || BatchEventData::PhaseChanged {
        phase: CasePhase::Execute,
    };
    let first = report.submit(phase()).await?;
    timeout(LIMIT, blocked).await??;
    report.try_record(phase())?;
    let (client, mut peer) = connect(report.clone(), false)?;
    let run = RunId::new("run-a")?;
    let session = SessionId::new("session-a")?;
    let respond = async {
        let (id, _) = peer.request().await?;
        peer.frame(event(
            &session,
            &run,
            StepIndex::FIRST,
            text("delivered", 1),
        ))?;
        peer.respond(
            id,
            Ok(VelaReply::RunCancelled(RunCancelAck { accepted: true })),
        )
    };
    let (ack, simulated) = tokio::join!(client.cancel_run(run.clone(), deadline()), respond);
    simulated?;
    let ack = ack?;
    assert!(ack.reply.accepted);
    let observed = client
        .wait_for_event(ack.cursor, &EventFilter::default(), deadline())
        .await?;
    assert!(matches!(
        observed.event.kind,
        VelaEventKind::ModelTextDelta(_)
    ));
    assert!(matches!(
        timeout(Duration::from_secs(1), report.wait_for_failure()).await?,
        ReportError::QueueFull {
            kind: BatchEventKind::ClientRequest,
            ..
        }
    ));
    release.send(())?;
    first.wait().await?;
    client.close().await?;
    batch.shutdown().await?;
    Ok(())
}

struct GatedWriter {
    entered: Option<oneshot::Sender<()>>,
    gate: mpsc::Receiver<()>,
}

impl Write for GatedWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(signal) = self.entered.take() {
            let _ = signal.send(());
            self.gate.recv().map_err(io::Error::other)?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
