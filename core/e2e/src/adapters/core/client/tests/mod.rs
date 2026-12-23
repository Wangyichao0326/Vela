mod events;
mod requests;

use std::cell::Cell;
use std::error::Error;
use std::fs;
use std::num::NonZeroUsize;
use std::path::Path;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::{Instant, timeout};
use vela_core::{VelaCallError, VelaError, VelaInbound, VelaReply};

use super::TestClient;
use super::connection::Transport;
use super::requests::Request;
use crate::{BatchEvent, BatchReporter, CaseReporter};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;
const LIMIT: Duration = Duration::from_secs(5);

fn deadline() -> Instant {
    Instant::now() + LIMIT
}

fn reports(path: &Path) -> TestResult<(BatchReporter, CaseReporter)> {
    let batch = BatchReporter::start(path, "client-tests", NonZeroUsize::MIN.saturating_add(255))?;
    let case = batch.case("connection", &[]);
    Ok((batch, case))
}

fn recorded(path: &Path) -> TestResult<Vec<BatchEvent>> {
    fs::read_to_string(path.join("events.jsonl"))?
        .lines()
        .map(|line| serde_json::from_str(line).map_err(Into::into))
        .collect()
}

struct Socket {
    incoming: mpsc::UnboundedReceiver<VelaInbound>,
    outgoing: mpsc::UnboundedSender<(String, Request)>,
    fail_first: Cell<bool>,
}

struct Peer {
    incoming: mpsc::UnboundedSender<VelaInbound>,
    outgoing: mpsc::UnboundedReceiver<(String, Request)>,
}

fn connect(reports: CaseReporter, fail_first: bool) -> TestResult<(TestClient, Peer)> {
    let (mock_inbound, incoming) = mpsc::unbounded_channel();
    let (outgoing, mock_requests) = mpsc::unbounded_channel();
    let socket = Socket {
        incoming,
        outgoing,
        fail_first: Cell::new(fail_first),
    };
    let client = TestClient::start_with_transport(socket, reports)?;
    Ok((
        client,
        Peer {
            incoming: mock_inbound,
            outgoing: mock_requests,
        },
    ))
}

impl Transport for Socket {
    fn submit(&self, id: &str, request: Request) -> Result<(), VelaError> {
        if self.fail_first.replace(false) {
            return Err(VelaError::ShuttingDown);
        }
        self.outgoing
            .send((id.into(), request))
            .map_err(|_| VelaError::ShuttingDown)
    }

    fn recv(&mut self) -> impl Future<Output = Option<VelaInbound>> + Send {
        self.incoming.recv()
    }

    fn close(self) {}
}

impl Peer {
    async fn request(&mut self) -> TestResult<(String, Request)> {
        timeout(LIMIT, self.outgoing.recv())
            .await?
            .ok_or_else(|| "missing mock request".into())
    }

    fn frame(&self, frame: VelaInbound) -> TestResult {
        self.incoming
            .send(frame)
            .map_err(|_| "mock connection closed".into())
    }

    fn respond(&self, id: String, outcome: Result<VelaReply, VelaCallError>) -> TestResult {
        self.frame(VelaInbound::Response {
            request_id: id,
            outcome,
        })
    }
}
