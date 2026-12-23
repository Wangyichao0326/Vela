//! Producer handles and write confirmations for a batch journal.

mod redact;
mod worker;

#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Instant;

use tokio::sync::{Semaphore, mpsc, oneshot, watch};

use super::{BatchEventData, ReportError};
use crate::FieldDifference;

type Acknowledgement = oneshot::Sender<Result<(), ReportError>>;
type FailureState = watch::Receiver<Option<ReportError>>;

enum Command {
    Record(Box<Record>),
    Flush(Acknowledgement),
    Shutdown,
}

struct Record {
    case: Arc<CaseState>,
    data: BatchEventData,
    observed_us: u64,
    acknowledgement: Option<Acknowledgement>,
}

struct CaseState {
    id: Arc<str>,
    protected_values: Box<[String]>,
    failure: watch::Sender<Option<ReportError>>,
}

impl CaseState {
    fn note_failure(&self, error: ReportError) {
        self.failure.send_if_modified(|failure| {
            if failure.is_some() {
                return false;
            }
            *failure = Some(error);
            true
        });
    }
}

/// Owner of the dedicated writer for one batch's `events.jsonl`.
#[derive(Debug)]
pub struct BatchReporter {
    queue: mpsc::Sender<Command>,
    batch_failure: FailureState,
    finished: oneshot::Receiver<Result<(), ReportError>>,
    claimed: Mutex<HashSet<String>>,
    started_at: Instant,
}

impl BatchReporter {
    /// Creates an exclusive, empty journal and starts its writer thread.
    ///
    /// The caller supplies a generated, non-secret batch identifier and owns the batch
    /// directory. An existing journal is preserved.
    ///
    /// # Errors
    ///
    /// Returns an error if the capacity is unsupported, the journal cannot be created,
    /// or the writer thread cannot be started.
    pub fn start(
        batch_dir: &Path,
        batch_id: impl Into<String>,
        capacity: NonZeroUsize,
    ) -> Result<Self, ReportError> {
        validate_capacity(capacity)?;
        let path = batch_dir.join("events.jsonl");
        let file = fs::create_dir_all(batch_dir)
            .and_then(|()| File::options().write(true).create_new(true).open(&path))
            .map_err(|error| ReportError::Open {
                path,
                source: Arc::new(error),
            })?;
        Self::start_with_output(JournalFile(file), batch_id.into(), capacity)
    }

    /// Creates the handle to share among a single case's producers.
    ///
    /// Supply known literal credential values before any events are emitted. Empty
    /// protected values are ignored. The case identifier should be non-secret and unique
    /// in the batch. All producers for that case share clones of this handle.
    #[must_use]
    pub fn case(&self, case_id: impl Into<String>, protected_values: &[&str]) -> CaseReporter {
        let protected_values: Box<[String]> = protected_values
            .iter()
            .filter(|value| !value.is_empty())
            .map(|value| (*value).to_owned())
            .collect();
        let id = redact::summary(case_id.into(), &protected_values).into();
        CaseReporter {
            case: Arc::new(CaseState {
                id,
                protected_values,
                failure: watch::channel(None).0,
            }),
            queue: self.queue.clone(),
            batch_failure: self.batch_failure.clone(),
            started_at: self.started_at,
        }
    }

    /// Closes submissions, drains accepted commands, and waits for a final file sync.
    ///
    /// Existing case handles can outlive this call. The writer stops accepting new
    /// commands when it receives the shutdown command.
    ///
    /// # Errors
    ///
    /// Returns the first fatal writer error or a closed error if the worker exits
    /// without reporting its result.
    pub async fn shutdown(self) -> Result<(), ReportError> {
        let _ = self.queue.send(Command::Shutdown).await;
        self.finished
            .await
            .unwrap_or_else(|_| Err(closed_error(&self.batch_failure)))
    }

    pub(crate) fn claim_case_id(&self, id: &str) -> bool {
        self.claimed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.into())
    }

    pub(crate) fn start_with_output(
        output: impl Write + Send + 'static,
        batch_id: String,
        capacity: NonZeroUsize,
    ) -> Result<Self, ReportError> {
        let (queue, receiver) = mpsc::channel(capacity.get());
        let (failure, batch_failure) = watch::channel(None);
        let (done, finished) = oneshot::channel();
        let started_at = Instant::now();
        let batch_id = redact::summary(batch_id, &[]);
        thread::Builder::new()
            .name("core-e2e-report".into())
            .spawn(move || {
                let result = worker::write_batch(output, batch_id, receiver, failure);
                let _ = done.send(result);
            })
            .map_err(|error| ReportError::Start(Arc::new(error)))?;
        Ok(Self {
            queue,
            batch_failure,
            finished,
            claimed: Mutex::default(),
            started_at,
        })
    }
}

/// Cloneable input and failure observer for one case.
#[derive(Clone)]
pub struct CaseReporter {
    case: Arc<CaseState>,
    queue: mpsc::Sender<Command>,
    batch_failure: FailureState,
    started_at: Instant,
}

impl std::fmt::Debug for CaseReporter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CaseReporter")
            .field("case_id", &self.case.id)
            .finish_non_exhaustive()
    }
}

impl CaseReporter {
    /// Submits a process event without waiting for queue capacity or disk I/O.
    ///
    /// # Errors
    ///
    /// Returns the first batch write error, a closed error, or a full-queue error.
    /// The first overflow for this case is also published through its failure observer.
    pub fn try_record(&self, data: BatchEventData) -> Result<(), ReportError> {
        self.try_record_at(data, Instant::now())
    }

    pub(crate) fn try_record_at(
        &self,
        data: BatchEventData,
        observed_at: Instant,
    ) -> Result<(), ReportError> {
        let kind = data.kind();
        let command = self.record_command(data, observed_at, None);
        match self.queue.try_send(command) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                let error = ReportError::QueueFull {
                    case_id: self.case.id.clone(),
                    kind,
                };
                self.case.note_failure(error.clone());
                Err(error)
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err(closed_error(&self.batch_failure)),
        }
    }

    /// Waits to enqueue an event and returns its separate disk confirmation.
    ///
    /// Use for lifecycle events. A caller can impose its deadline on enqueueing
    /// and then await the receipt independently. Canceling submission before a
    /// receipt is returned leaves the event unqueued.
    ///
    /// # Errors
    ///
    /// Returns a fatal writer error or a closed error if the queue has shut down.
    pub async fn submit(&self, data: BatchEventData) -> Result<WriteReceipt, ReportError> {
        let (acknowledgement, receipt) = self.confirmation();
        self.queue
            .send(self.record_command(data, Instant::now(), Some(acknowledgement)))
            .await
            .map_err(|_| closed_error(&self.batch_failure))?;
        Ok(receipt)
    }

    /// Synchronizes all earlier queued records and checks this case's report health.
    ///
    /// Stop the case's producers before calling this barrier to include all of their
    /// accepted events. Case-specific failures are returned after the file is synced.
    ///
    /// # Errors
    ///
    /// Returns a case reporting failure, a fatal writer error, or a closed error.
    pub async fn flush_case(&self) -> Result<(), ReportError> {
        let (acknowledgement, receipt) = self.confirmation();
        self.queue
            .send(Command::Flush(acknowledgement))
            .await
            .map_err(|_| closed_error(&self.batch_failure))?;
        receipt.wait().await?;
        self.failure().map_or(Ok(()), Err)
    }

    /// Returns this case's first reporting failure, or a fatal batch failure if present.
    #[must_use]
    pub fn failure(&self) -> Option<ReportError> {
        self.case
            .failure
            .borrow()
            .clone()
            .or_else(|| self.batch_failure.borrow().clone())
    }

    /// Waits for a case or batch failure independently of event queue capacity.
    ///
    /// Returns a closed error if the writer shuts down without a failure.
    pub async fn wait_for_failure(&self) -> ReportError {
        let mut case = self.case.failure.subscribe();
        let mut batch = self.batch_failure.clone();
        tokio::select! {
            biased;
            error = wait_for_failure(&mut case) => error,
            error = wait_for_failure(&mut batch) => error,
        }
    }

    pub(crate) fn safe_summary(&self, value: String) -> String {
        let mut summary = redact::summary(value, &self.case.protected_values);
        if summary.len() > 1024 {
            summary.truncate(summary.floor_char_boundary(1024));
            summary.push('…');
        }
        summary
    }

    pub(crate) fn redact_difference(&self, difference: &mut FieldDifference) {
        redact::difference(difference, &self.case.protected_values);
    }

    fn record_command(
        &self,
        data: BatchEventData,
        observed_at: Instant,
        acknowledgement: Option<Acknowledgement>,
    ) -> Command {
        let observed_us = u64::try_from(
            observed_at
                .saturating_duration_since(self.started_at)
                .as_micros(),
        )
        .unwrap_or(u64::MAX);
        Command::Record(Box::new(Record {
            case: self.case.clone(),
            data,
            observed_us,
            acknowledgement,
        }))
    }

    fn confirmation(&self) -> (Acknowledgement, WriteReceipt) {
        let (acknowledgement, receiver) = oneshot::channel();
        (
            acknowledgement,
            WriteReceipt {
                receiver,
                batch_failure: self.batch_failure.clone(),
            },
        )
    }
}

/// Confirmation for an accepted event.
#[derive(Debug)]
#[must_use = "an accepted event is confirmed by waiting for its receipt"]
pub struct WriteReceipt {
    receiver: oneshot::Receiver<Result<(), ReportError>>,
    batch_failure: FailureState,
}

impl WriteReceipt {
    /// Waits until the event and all earlier accepted records have been synchronized.
    ///
    /// # Errors
    ///
    /// Returns the encoding or writer failure, or a closed error if the writer exits
    /// without acknowledging the event.
    pub async fn wait(self) -> Result<(), ReportError> {
        self.receiver
            .await
            .unwrap_or_else(|_| Err(closed_error(&self.batch_failure)))
    }
}

struct JournalFile(File);

impl Write for JournalFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.sync_data()
    }
}

fn validate_capacity(capacity: NonZeroUsize) -> Result<(), ReportError> {
    if capacity.get() > Semaphore::MAX_PERMITS {
        return Err(ReportError::InvalidCapacity(capacity.get()));
    }
    Ok(())
}

fn closed_error(failure: &FailureState) -> ReportError {
    failure.borrow().clone().unwrap_or(ReportError::Closed)
}

async fn wait_for_failure(failure: &mut FailureState) -> ReportError {
    let error = match failure.wait_for(Option::is_some).await {
        Ok(current) => current.clone(),
        Err(_) => None,
    };
    error.unwrap_or_else(|| closed_error(failure))
}
