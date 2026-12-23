//! Accept HTTP requests and supervise the corresponding response connections.

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::sync::Mutex;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{self, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioTimer;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};
use tokio::task::{JoinError, JoinSet};
use tokio::time;
use tokio_util::sync::CancellationToken;

use super::super::protocol::openai_chat::{self, Rejection};
use super::super::{ModelExchange, ModelResponse};
use super::Gates;
use super::io::{FlushSignal, ResponseIo};
use super::ledger::{Decision, Ledger, ModelStreamEnd};
use super::stream::{ResponseBody, StreamWriter};
use crate::FieldDifference;

const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

type MatchSender = oneshot::Sender<(usize, Option<Script>)>;

pub(super) async fn run(
    listener: TcpListener,
    ledger: watch::Sender<Ledger>,
    gates: Gates,
    stop: CancellationToken,
) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => break,
            joined = connections.join_next(), if !connections.is_empty() => {
                note_join(joined, &ledger);
            }
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    connections.spawn(connect(stream, ledger.clone(), gates.clone(), stop.clone()));
                }
                Err(error) => {
                    ledger.send_modify(|log| log.service_error(format!("accept failed: {error}")));
                    break;
                }
            }
        }
    }
    drop(listener);
    stop.cancel();
    while let Some(joined) = connections.join_next().await {
        note_join(Some(joined), &ledger);
    }
    ledger.send_modify(|log| log.closed = true);
}

fn note_join(joined: Option<Result<(), JoinError>>, ledger: &watch::Sender<Ledger>) {
    if let Some(Err(error)) = joined {
        let message = if error.is_panic() {
            "connection task panicked"
        } else {
            "connection task was canceled"
        };
        ledger.send_modify(|log| log.service_error(message.into()));
    }
}

async fn connect(
    stream: TcpStream,
    ledger: watch::Sender<Ledger>,
    gates: Gates,
    stop: CancellationToken,
) {
    let (sender, mut matched) = oneshot::channel();
    let sender = Mutex::new(Some(sender));
    let flush = FlushSignal::default();
    let service = service_fn(|request| {
        let sender = sender.lock().ok().and_then(|mut sender| sender.take());
        prepare(request, &ledger, sender, flush.clone())
    });
    let http = http1::Builder::new()
        .keep_alive(false)
        .timer(TokioTimer::new())
        .header_read_timeout(HTTP_TIMEOUT)
        .serve_connection(ResponseIo::new(stream, flush.clone()), service);
    tokio::pin!(http);
    let arrived = tokio::select! {
        biased;
        () = stop.cancelled() => {
            if let Ok((index, Some(script))) = matched.try_recv() {
                finish(&ledger, index, ModelStreamEnd::Shutdown, script.expectation());
            }
            return;
        }
        matched = &mut matched => matched,
        finished = &mut http => {
            if let Ok(matched) = matched.try_recv() {
                finish_early(matched, &finished, &ledger);
            } else if finished.is_err_and(|error| error.is_parse() || error.is_timeout()) {
                ledger.send_modify(|log| log.service_error("invalid or timed out HTTP request headers".into()));
            }
            return;
        }
    };
    let Ok((index, script)) = arrived else { return };
    if let Some(script) = script {
        let expectation = script.expectation();
        let end = drive(http, script, &gates, &stop, &flush).await;
        finish(&ledger, index, end, expectation);
    } else {
        let _ = tokio::select! {
            () = stop.cancelled() => None,
            finished = time::timeout(HTTP_TIMEOUT, http) => Some(finished),
        };
    }
}

fn finish_early(
    (index, script): (usize, Option<Script>),
    finished: &Result<(), hyper::Error>,
    ledger: &watch::Sender<Ledger>,
) {
    if let Some(script) = script {
        let end = if script.body.is_some() {
            connection_end(finished, ModelStreamEnd::Failed)
        } else {
            connection_end(finished, ModelStreamEnd::HttpError)
        };
        finish(ledger, index, end, script.expectation());
    }
}

fn finish(
    ledger: &watch::Sender<Ledger>,
    index: usize,
    end: ModelStreamEnd,
    expectation: ExpectedEnd,
) {
    ledger.send_modify(|log| log.finish(index, end, expectation.allows(end)));
}

async fn prepare(
    request: Request<Incoming>,
    ledger: &watch::Sender<Ledger>,
    sender: Option<MatchSender>,
    flush: FlushSignal,
) -> Result<Response<ResponseBody>, Infallible> {
    let mut request_read = RequestRead {
        ledger,
        finished: false,
    };
    let request = time::timeout(HTTP_TIMEOUT, openai_chat::decode(request))
        .await
        .unwrap_or_else(|_| {
            Err(body_rejection(
                StatusCode::REQUEST_TIMEOUT,
                "body deadline elapsed",
            ))
        });
    let (index, decision) = request_read.finish(request);
    let (response, script) = match decision {
        Decision::Respond(exchange) => {
            let (response, script) = setup_response(*exchange, flush);
            (response, Some(script))
        }
        Decision::Reject(status) => (reject(status), None),
    };
    if let Some(sender) = sender {
        let _ = sender.send((index, script));
    }
    Ok(response)
}

struct RequestRead<'a> {
    ledger: &'a watch::Sender<Ledger>,
    finished: bool,
}

impl RequestRead<'_> {
    fn finish(&mut self, request: Result<serde_json::Value, Rejection>) -> (usize, Decision) {
        self.finished = true;
        let mut decision = (0, Decision::Reject(StatusCode::INTERNAL_SERVER_ERROR));
        self.ledger
            .send_modify(|log| decision = log.decide(request));
        decision
    }
}

impl Drop for RequestRead<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.finish(Err(body_rejection(
                StatusCode::BAD_REQUEST,
                "connection ended before matching",
            )));
        }
    }
}

fn body_rejection(status: StatusCode, actual: &str) -> Rejection {
    Rejection {
        status,
        difference: FieldDifference {
            path: "$".into(),
            expected: "complete HTTP body".into(),
            actual: actual.into(),
        },
    }
}

struct Script {
    timeout: Duration,
    response: ModelResponse,
    body: Option<StreamWriter>,
}

impl Script {
    const fn expectation(&self) -> ExpectedEnd {
        match self.response {
            ModelResponse::TextSse { .. } | ModelResponse::ToolCallsSse { .. } => {
                ExpectedEnd::Exact(ModelStreamEnd::Completed)
            }
            ModelResponse::HttpError { .. } => ExpectedEnd::Exact(ModelStreamEnd::HttpError),
            ModelResponse::Disconnect { .. } => ExpectedEnd::Exact(ModelStreamEnd::Disconnected),
            ModelResponse::PausedStream { .. } => ExpectedEnd::Pause,
        }
    }
}

enum ExpectedEnd {
    Exact(ModelStreamEnd),
    Pause,
}

impl ExpectedEnd {
    const fn normal_end(&self) -> ModelStreamEnd {
        match self {
            Self::Exact(end) => *end,
            Self::Pause => ModelStreamEnd::GateReleased,
        }
    }

    fn allows(self, end: ModelStreamEnd) -> bool {
        match self {
            Self::Exact(expected) => expected == end,
            Self::Pause => matches!(
                end,
                ModelStreamEnd::GateReleased
                    | ModelStreamEnd::PeerClosed
                    | ModelStreamEnd::Shutdown
            ),
        }
    }
}

fn setup_response(exchange: ModelExchange, flush: FlushSignal) -> (Response<ResponseBody>, Script) {
    let (response, body) = if let ModelResponse::HttpError {
        status,
        body,
        headers,
    } = &exchange.response
    {
        let mut response = full(*status, Bytes::copy_from_slice(body.as_bytes()));
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        response.headers_mut().extend(headers.clone());
        (response, None)
    } else {
        let (writer, body) = StreamWriter::channel(flush);
        let mut response = Response::new(body);
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        (response, Some(writer))
    };
    (
        response,
        Script {
            timeout: exchange.timeout,
            response: exchange.response,
            body,
        },
    )
}

fn reject(status: StatusCode) -> Response<ResponseBody> {
    let message = status.canonical_reason().unwrap_or("request rejected");
    let mut response = full(status, Bytes::from_static(message.as_bytes()));
    if status == StatusCode::METHOD_NOT_ALLOWED {
        response
            .headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("POST"));
    }
    response
}

fn full(status: StatusCode, bytes: Bytes) -> Response<ResponseBody> {
    let mut response = Response::new(
        Full::new(bytes)
            .map_err(|never| match never {})
            .boxed_unsync(),
    );
    *response.status_mut() = status;
    response
}

async fn drive(
    mut http: std::pin::Pin<&mut impl Future<Output = Result<(), hyper::Error>>>,
    script: Script,
    gates: &Gates,
    stop: &CancellationToken,
    flush: &FlushSignal,
) -> ModelStreamEnd {
    let completion = script.expectation().normal_end();
    let cutoff = time::sleep(script.timeout);
    tokio::pin!(cutoff);
    let Some(body) = script.body else {
        return tokio::select! {
            biased;
            () = stop.cancelled() => ModelStreamEnd::Shutdown,
            finished = http => connection_end(&finished, ModelStreamEnd::HttpError),
            () = &mut cutoff => ModelStreamEnd::TimedOut,
        };
    };
    // The producer marks the final frame so Hyper flushes [DONE] and the HTTP
    // terminator together. For a deliberate disconnect the connection is dropped
    // after the last prefix frame, with the HTTP body still open.
    let end = tokio::select! {
        biased;
        () = stop.cancelled() => ModelStreamEnd::Shutdown,
        finished = &mut http => connection_end(&finished, ModelStreamEnd::Failed),
        () = &mut cutoff => ModelStreamEnd::TimedOut,
        result = super::stream::play(&body, script.response, gates) => result.unwrap_or(ModelStreamEnd::Failed),
    };
    if flush.finished() { completion } else { end }
}

fn connection_end(result: &Result<(), hyper::Error>, normal: ModelStreamEnd) -> ModelStreamEnd {
    match result {
        Ok(()) => normal,
        Err(error) if error.is_incomplete_message() || peer_io(error) => ModelStreamEnd::PeerClosed,
        Err(_) => ModelStreamEnd::Failed,
    }
}

fn peer_io(error: &hyper::Error) -> bool {
    use std::error::Error as _;
    error
        .source()
        .and_then(|source| source.downcast_ref::<io::Error>())
        .is_some_and(|error| {
            matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::ConnectionReset
            )
        })
}
