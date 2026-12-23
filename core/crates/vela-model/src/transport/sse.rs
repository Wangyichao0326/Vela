//! Incremental SSE byte-stream reader built on `eventsource-stream`.

use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use eventsource_stream::Eventsource;
use futures_util::{Stream, StreamExt};
use reqwest::Response;
use tokio_util::sync::CancellationToken;

/// Single parsed Server-Sent Events frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SseFrame {
    pub(crate) event: Option<String>,
    pub(crate) data: String,
}

/// Outcome of reading the next frame from an SSE stream.
#[derive(Debug)]
pub(crate) enum NextSseFrame {
    Frame(SseFrame),
    Eof,
    Cancelled,
    StreamError(String),
}

pub(crate) type SseEventStream = Pin<
    Box<
        dyn Stream<
                Item = Result<
                    eventsource_stream::Event,
                    eventsource_stream::EventStreamError<reqwest::Error>,
                >,
            > + Send,
    >,
>;

pub(crate) fn into_sse_stream(response: Response) -> SseEventStream {
    Box::pin(response.bytes_stream().eventsource())
}

pub(crate) async fn next_sse_frame(
    stream: &mut SseEventStream,
    read_timeout: Duration,
    cancel: &CancellationToken,
) -> NextSseFrame {
    let next_fut = tokio::time::timeout(read_timeout, stream.next());
    tokio::select! {
        () = cancel.cancelled() => NextSseFrame::Cancelled,
        res = next_fut => match res {
            Err(_) => NextSseFrame::StreamError(format!(
                "SSE read timed out after {}s",
                read_timeout.as_secs()
            )),
            Ok(None) => NextSseFrame::Eof,
            Ok(Some(Ok(evt))) => {
                let event = if evt.event.is_empty() {
                    None
                } else {
                    Some(evt.event)
                };
                NextSseFrame::Frame(SseFrame {
                    event,
                    data: evt.data,
                })
            }
            Ok(Some(Err(err))) => NextSseFrame::StreamError(err.to_string()),
        }
    }
}

#[allow(dead_code)]
fn _assert_bytes_stream_send(_: Bytes) {}
