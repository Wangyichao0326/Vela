//! Single-connection test client for the public Vela Core facade.

mod connection;
mod error;
mod events;
mod operations;
mod output;
mod report;
mod requests;

#[cfg(test)]
mod tests;

use std::fmt;
use std::sync::Arc;

use tokio::runtime::Handle;
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::task::{JoinError, JoinHandle};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;
use vela_core::{VelaClient, VelaReply};

use self::connection::{Connection, Transport};
use self::events::EventReader;
use self::requests::Dispatch;
use crate::CaseReporter;

pub use error::{ClientError, ConnectionEnd};
pub use events::{EventCursor, EventFilter, EventKind, EventMatch, EventWait, ObservedEvent};
pub use output::RunOutput;
pub use requests::{ClientReply, RequestInfo, RequestOperation};

const COMMAND_CAPACITY: usize = 64;

enum Task {
    Running(JoinHandle<()>),
    Joined(Result<(), Arc<JoinError>>),
}

/// Test operations and observations on one in-process Core connection.
pub struct TestClient {
    commands: mpsc::Sender<Dispatch>,
    events: EventReader,
    stop: watch::Sender<bool>,
    task: Mutex<Task>,
}

impl fmt::Debug for TestClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TestClient")
            .field("cursor", &self.cursor())
            .finish_non_exhaustive()
    }
}

impl TestClient {
    /// Takes ownership of the client returned by `VelaCore::open_client`.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no current Tokio runtime.
    pub fn start(client: VelaClient, reports: CaseReporter) -> Result<Self, ClientError> {
        Self::start_with_transport(client, reports)
    }

    /// Returns a cursor before the first event of this connection.
    #[must_use]
    pub const fn beginning(&self) -> EventCursor {
        self.events.beginning()
    }

    /// Returns the current tail of the connection's event history.
    #[must_use]
    pub fn cursor(&self) -> EventCursor {
        self.events.cursor()
    }

    /// Finds the first matching event strictly after the cursor.
    ///
    /// Buffered events are available for replay even after the connection closes.
    ///
    /// # Errors
    ///
    /// Returns diagnostics for a foreign cursor, a deadline, or a closed connection.
    pub async fn wait_for_event(
        &self,
        cursor: EventCursor,
        filter: &EventFilter,
        deadline: Instant,
    ) -> Result<EventMatch, ClientError> {
        self.events.wait(cursor, filter, deadline).await
    }

    /// Closes the connection, wakes pending operations, and joins its task.
    ///
    /// # Errors
    ///
    /// Returns an error if the task terminated abnormally.
    pub async fn close(&self) -> Result<(), ClientError> {
        self.stop.send_replace(true);
        let mut task = self.task.lock().await;
        match &mut *task {
            Task::Running(running) => {
                let result = running.await.map_err(Arc::new);
                *task = Task::Joined(result.clone());
                result.map_err(ClientError::Join)
            }
            Task::Joined(result) => result.clone().map_err(ClientError::Join),
        }
    }

    fn start_with_transport(
        transport: impl Transport,
        reports: CaseReporter,
    ) -> Result<Self, ClientError> {
        let runtime = Handle::try_current().map_err(ClientError::Runtime)?;
        let id = Uuid::new_v4();
        let (events, event_writer) = EventReader::new(id);
        let (commands, receiver) = mpsc::channel(COMMAND_CAPACITY);
        let (stop, stop_requested) = watch::channel(false);
        let connection = Connection {
            id,
            commands: receiver,
            stop: stop_requested,
            events: event_writer,
            reports,
        };
        let task = Mutex::new(Task::Running(runtime.spawn(connection.run(transport))));
        Ok(Self {
            commands,
            events,
            stop,
            task,
        })
    }

    async fn call(
        &self,
        id: String,
        payload: requests::Request,
        deadline: Instant,
    ) -> Result<ClientReply<VelaReply>, ClientError> {
        let request = RequestInfo {
            operation: payload.operation(),
            request_id: id,
        };
        if Instant::now() >= deadline {
            return Err(ClientError::RequestTimeout(request));
        }
        let (reply, response) = oneshot::channel();
        let command = Dispatch {
            request: request.clone(),
            payload,
            deadline,
            reply,
        };
        timeout_at(deadline, self.commands.send(command))
            .await
            .map_err(|_| ClientError::RequestTimeout(request.clone()))?
            .map_err(|_| self.request_closed(request.clone()))?;
        timeout_at(deadline, response)
            .await
            .map_err(|_| ClientError::RequestTimeout(request.clone()))?
            .map_err(|_| self.request_closed(request))?
    }

    fn request_closed(&self, request: RequestInfo) -> ClientError {
        ClientError::RequestClosed {
            request,
            reason: self.events.end(),
        }
    }
}
