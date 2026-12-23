use std::time::Duration;

use hyper::StatusCode;

use super::{TestResult, deadline, exchange, post, start, user};
use crate::{ModelMockError, ModelResponse, ModelStreamEnd};

#[tokio::test]
async fn paused_response_can_release_while_other_requests_progress() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (mock, batch, client) = start(
        directory.path(),
        vec![
            exchange(
                "hold",
                "pause",
                ModelResponse::pause_after(["prefix"], "continue"),
            ),
            exchange("parallel", "next", ModelResponse::text_sse(["other"])),
        ],
    )
    .await?;
    let mut waiting = post(&client, &mock, user("pause")).await?;
    let prefix = waiting
        .chunk()
        .await?
        .ok_or("missing paused response prefix")?;
    assert!(String::from_utf8_lossy(&prefix).contains("prefix"));
    assert!(
        mock.wait_for_model_call("hold", deadline())
            .await?
            .stream_end
            .is_none()
    );

    let other = post(&client, &mock, user("next")).await?.text().await?;
    assert!(other.contains("\"content\":\"other\""));
    mock.release_gate("continue")?;
    let ending = waiting.text().await?;
    assert!(ending.contains("\"finish_reason\":\"stop\""));
    assert!(ending.ends_with("data: [DONE]\n\n"));
    assert_eq!(
        mock.wait_for_stream_end("hold", deadline())
            .await?
            .stream_end,
        Some(ModelStreamEnd::GateReleased)
    );
    assert!(mock.shutdown().await?.is_clean());
    batch.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn dropping_a_paused_body_records_peer_close_without_gate_release() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (mock, batch, client) = start(
        directory.path(),
        vec![
            exchange(
                "canceled",
                "pause",
                ModelResponse::pause_after(["prefix"], "never-release"),
            ),
            exchange("recovery", "again", ModelResponse::text_sse(["recovered"])),
        ],
    )
    .await?;
    let mut response = post(&client, &mock, user("pause")).await?;
    assert!(response.chunk().await?.is_some());
    drop(response);
    let closed = mock
        .wait_for_model_peer_close("canceled", deadline())
        .await?;
    assert_eq!(closed.stream_end, Some(ModelStreamEnd::PeerClosed));
    let recovery = post(&client, &mock, user("again")).await?;
    assert!(recovery.text().await?.contains("recovered"));
    assert!(mock.shutdown().await?.is_clean());
    batch.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn disconnect_delivers_prefix_then_http_body_error() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (mock, batch, client) = start(
        directory.path(),
        vec![
            exchange("cut", "retry", ModelResponse::disconnect_after(2)),
            exchange("retry", "retry", ModelResponse::text_sse(["complete"])),
        ],
    )
    .await?;
    let mut response = post(&client, &mock, user("retry")).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let mut prefix = Vec::new();
    let error = loop {
        match response.chunk().await {
            Ok(Some(bytes)) => prefix.extend_from_slice(&bytes),
            Ok(None) => return Err("expected interrupted HTTP chunked body".into()),
            Err(error) => break error,
        }
    };
    assert!(error.is_body() || error.is_decode());
    let prefix = std::str::from_utf8(&prefix)?;
    assert_eq!(prefix.matches("\"content\":\"interrupted\"").count(), 2);
    assert!(!prefix.contains("[DONE]"));
    assert_eq!(
        mock.wait_for_stream_end("cut", deadline())
            .await?
            .stream_end,
        Some(ModelStreamEnd::Disconnected)
    );
    assert!(
        post(&client, &mock, user("retry"))
            .await?
            .text()
            .await?
            .contains("complete")
    );
    assert!(mock.shutdown().await?.is_clean());
    batch.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn timeout_and_shutdown_are_distinct_response_endings() -> TestResult {
    let directory = tempfile::tempdir()?;
    let (mock, batch, client) = start(
        directory.path(),
        vec![
            exchange(
                "expires",
                "one",
                ModelResponse::pause_after(["first"], "closed"),
            )
            .with_timeout(Duration::from_millis(300)),
            exchange(
                "stops",
                "two",
                ModelResponse::pause_after(["second"], "closed"),
            ),
            exchange("missing", "three", ModelResponse::text_sse(["unused"])),
        ],
    )
    .await?;
    let mut timed = post(&client, &mock, user("one")).await?;
    assert!(timed.chunk().await?.is_some());
    assert!(matches!(
        mock.wait_for_model_peer_close("expires", deadline()).await,
        Err(ModelMockError::UnexpectedStreamEnd {
            end: ModelStreamEnd::TimedOut,
            ..
        })
    ));
    assert!(timed.chunk().await.is_err());
    let mut stopped = post(&client, &mock, user("two")).await?;
    assert!(stopped.chunk().await?.is_some());
    let result = mock.shutdown().await?;
    assert_eq!(result.calls[1].stream_end, Some(ModelStreamEnd::Shutdown));
    assert_eq!(result.unconsumed, ["missing"]);
    assert!(!result.is_clean());
    assert!(stopped.chunk().await.is_err());
    batch.shutdown().await?;
    Ok(())
}
