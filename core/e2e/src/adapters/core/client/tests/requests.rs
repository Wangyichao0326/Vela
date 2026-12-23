use std::fs;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::spawn_blocking;
use tokio::time::{Instant, resume};
use vela_core::prelude::{
    CancelReason, MapEnv, RunCancel, RunId, SessionBackend, VelaCallError, VelaCallErrorCode,
    VelaCore, VelaError, VelaOptions, VelaReply,
};
use vela_core::protocol::contracts::orchestrator::RunCancelAck;

use super::{TestResult, connect, deadline, recorded, reports};
use crate::{BatchEventData, CaseReporter, ClientError, TestClient};

fn cancel(run: &RunId) -> RunCancel {
    RunCancel {
        run_id: run.clone(),
        reason: CancelReason::Timeout,
    }
}

fn canceled(accepted: bool) -> VelaReply {
    VelaReply::RunCancelled(RunCancelAck { accepted })
}

#[tokio::test]
async fn replies_match_their_ids_even_when_reversed() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (batch, report) = reports(directory.path())?;
    let (client, mut peer) = connect(report, false)?;
    let run = RunId::new("run-a")?;
    let exercise = async {
        let (first, _) = peer.request().await?;
        let (second, _) = peer.request().await?;
        peer.respond(second.clone(), Ok(canceled(second == "second")))?;
        peer.respond(first.clone(), Ok(canceled(first == "second")))
    };
    let (first, second, peer_result) = tokio::join!(
        client.cancel_run_with("first", cancel(&run), deadline()),
        client.cancel_run_with("second", cancel(&run), deadline()),
        exercise
    );
    peer_result?;
    assert!(!first?.reply.accepted);
    assert!(second?.reply.accepted);
    client.close().await?;
    batch.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn failed_dispatch_releases_id_and_core_rejection_preserves_error() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (batch, report) = reports(directory.path())?;
    let (client, mut peer) = connect(report, true)?;
    let run = RunId::new("run-b")?;

    assert!(matches!(
        client.cancel_run_with("retry", cancel(&run), deadline()).await,
        Err(ClientError::Dispatch { request, source })
            if request.request_id == "retry" && matches!(*source, VelaError::ShuttingDown)
    ));
    let reject = async {
        let (id, payload) = peer.request().await?;
        assert_eq!(id, "retry");
        assert!(
            matches!(payload, super::Request::CancelRun(value) if value.reason == CancelReason::Timeout)
        );
        peer.respond(
            id,
            Err(VelaCallError {
                code: VelaCallErrorCode::InvalidRequest,
                message: "test-only raw gateway error".into(),
                retryable: false,
            }),
        )
    };
    let (retried, simulated) = tokio::join!(
        client.cancel_run_with("retry", cancel(&run), deadline()),
        reject
    );
    simulated?;
    assert!(matches!(
        retried,
        Err(ClientError::Reply { request, source })
            if request.request_id == "retry" && source.message == "test-only raw gateway error"
    ));
    assert!(matches!(
        client
            .cancel_run_with("retry", cancel(&run), deadline())
            .await,
        Err(ClientError::DuplicateRequest(_))
    ));
    client.close().await?;
    batch.shutdown().await?;
    let log = fs::read_to_string(directory.path().join("events.jsonl"))?;
    assert!(!log.contains("test-only raw gateway error"));
    assert!(log.contains("InvalidRequest"));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn timed_out_request_is_retired_but_its_late_reply_is_recorded() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (batch, report) = reports(directory.path())?;
    let (client, mut peer) = connect(report, false)?;
    let run = RunId::new("run-b")?;
    let (expired, sent) = tokio::join!(
        client.cancel_run_with(
            "late",
            cancel(&run),
            Instant::now() + Duration::from_secs(1)
        ),
        peer.request()
    );
    let (late_id, _) = sent?;
    assert!(
        matches!(expired, Err(ClientError::RequestTimeout(info)) if info.request_id == late_id)
    );
    resume();
    peer.respond(late_id, Ok(canceled(false)))?;
    let respond = async {
        let (id, _) = peer.request().await?;
        peer.respond(id, Ok(canceled(true)))
    };
    let (fresh, simulated) = tokio::join!(client.cancel_run(run, deadline()), respond);
    simulated?;
    assert!(fresh?.reply.accepted);
    client.close().await?;
    batch.shutdown().await?;

    assert!(recorded(directory.path())?.iter().any(|event| matches!(
        &event.event,
        BatchEventData::ClientResponse { operation, request_id, late: true, .. }
            if operation == "cancel_run" && request_id == "late"
    )));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_core_session_creation_and_load_use_public_client() -> TestResult {
    let _exclusive_core = crate::adapters::CORE_SLOT.lock().await;
    let directory = tempfile::tempdir()?;
    let (batch, report) = reports(&directory.path().join("reports"))?;
    let options = VelaOptions::new()
        .with_working_directory(directory.path())
        .with_session_backend(SessionBackend::InMemory)
        .with_env(Arc::new(MapEnv::new()));
    let core = spawn_blocking(move || VelaCore::boot(options)).await??;

    let result = exercise_core(&core, report).await;
    let shutdown = spawn_blocking(move || core.shutdown()).await?;
    batch.shutdown().await?;
    result?;
    assert_eq!(shutdown.timed_out.len(), 0);
    Ok(())
}

async fn exercise_core(core: &VelaCore, reports: CaseReporter) -> TestResult {
    let client = TestClient::start(core.open_client()?, reports)?;
    let exercised: TestResult = async {
        let created = client
            .create_session(Some("gateway adapter"), deadline())
            .await?;
        let loaded = client
            .load_session(created.reply.session_id.clone(), deadline())
            .await?;
        assert_eq!(
            loaded.reply.session.meta.session_id,
            created.reply.session_id
        );
        Ok(())
    }
    .await;
    client.close().await?;
    exercised
}
