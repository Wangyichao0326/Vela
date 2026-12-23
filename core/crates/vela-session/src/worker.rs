//! Dedicated single-writer and concurrent-reader IO worker threads for `Session`.

use std::sync::{Arc, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use tracing::warn;
use vela_bus::{BusHandle, MailboxSender};
use vela_protocol::contracts::session::{
    SessionList, SessionLoad, SessionLoadResult, SessionMeta, SessionOpError,
};
use vela_protocol::contracts::session_folder::{FolderList, SessionFolder};
use vela_protocol::{Command, Envelope, SystemError, TraceContext};

use crate::config::{SessionModuleConfig, SessionStorageBackend};
use crate::metrics::{SessionMetricOp, SessionMetrics};
use crate::store::memory::InMemoryStore;
use crate::store::sqlite::SqliteStore;
use crate::store::{SessionReadStore, SessionStore};

pub(crate) struct IoTaskCompleted {
    pub(crate) job_id: u64,
}

impl Command for IoTaskCompleted {
    type Reply = ();
}

pub(crate) type WriteJobFn = Box<dyn FnOnce(&mut dyn SessionStore, &BusHandle) -> bool + Send>;
pub(crate) type ReadJobFn = Box<dyn FnOnce(&mut dyn SessionReadStore) -> bool + Send>;

enum WriterMessage {
    Write {
        job_id: u64,
        op: SessionMetricOp,
        task: WriteJobFn,
    },
    ReadFallback {
        job_id: u64,
        op: SessionMetricOp,
        task: ReadJobFn,
    },
}

struct ReaderMessage {
    job_id: u64,
    op: SessionMetricOp,
    task: ReadJobFn,
}

struct StoreAsReader<'a>(&'a mut dyn SessionStore);

impl SessionReadStore for StoreAsReader<'_> {
    fn load_session(&mut self, cmd: &SessionLoad) -> Result<SessionLoadResult, SystemError> {
        self.0.load_session(cmd)
    }

    fn list_sessions(&mut self, cmd: &SessionList) -> Result<Vec<SessionMeta>, SystemError> {
        self.0.list_sessions(cmd)
    }

    fn list_folders(&mut self, cmd: &FolderList) -> Result<Vec<SessionFolder>, SessionOpError> {
        self.0.list_folders(cmd)
    }
}

#[derive(Clone)]
struct WorkerEndpoints {
    bus: BusHandle,
    mailbox: MailboxSender,
}

struct WorkerRuntimeDeps {
    endpoints: Arc<OnceLock<WorkerEndpoints>>,
    metrics: Arc<SessionMetrics>,
}

pub(crate) struct SessionWorker {
    endpoints: Arc<OnceLock<WorkerEndpoints>>,
    write_tx: Option<mpsc::Sender<WriterMessage>>,
    read_tx: Option<mpsc::Sender<ReaderMessage>>,
    writer_thread: Option<JoinHandle<()>>,
    reader_thread: Option<JoinHandle<()>>,
}

impl SessionWorker {
    pub(crate) fn build(
        config: &SessionModuleConfig,
        metrics: Arc<SessionMetrics>,
    ) -> Result<Self, SystemError> {
        let mut store: Box<dyn SessionStore> = match config.backend {
            SessionStorageBackend::InMemory => {
                Box::new(InMemoryStore::new(config.default_working_directory.clone()))
            }
            SessionStorageBackend::Sqlite => {
                let resolved_path = config.resolved_sqlite_path();
                Box::new(SqliteStore::open(
                    resolved_path.as_deref(),
                    config.sync_mode,
                    config.default_working_directory.clone(),
                )?)
            }
        };

        metrics.set_counts(store.collect_counts());
        let reader = store.open_reader();
        let endpoints = Arc::new(OnceLock::new());

        let (write_tx, write_rx) = mpsc::channel();
        let writer_deps = WorkerRuntimeDeps {
            endpoints: Arc::clone(&endpoints),
            metrics: Arc::clone(&metrics),
        };
        let writer_thread = thread::Builder::new()
            .name("vela-session-writer".to_owned())
            .spawn(move || run_writer_loop(store, &writer_deps, &write_rx))
            .map_err(|err| SystemError::StorageError(format!("failed to spawn writer: {err}")))?;

        let (read_tx, reader_thread) = if let Some(reader_store) = reader {
            let (rtx, rrx) = mpsc::channel();
            let reader_deps = WorkerRuntimeDeps {
                endpoints: Arc::clone(&endpoints),
                metrics,
            };
            let handle = thread::Builder::new()
                .name("vela-session-reader".to_owned())
                .spawn(move || run_reader_loop(reader_store, &reader_deps, &rrx))
                .map_err(|err| {
                    SystemError::StorageError(format!("failed to spawn reader: {err}"))
                })?;
            (Some(rtx), Some(handle))
        } else {
            (None, None)
        };

        Ok(Self {
            endpoints,
            write_tx: Some(write_tx),
            read_tx,
            writer_thread: Some(writer_thread),
            reader_thread,
        })
    }

    pub(crate) fn bind_endpoints(&self, bus: BusHandle, mailbox: MailboxSender) {
        let _ = self.endpoints.set(WorkerEndpoints { bus, mailbox });
    }

    pub(crate) fn submit_write(&self, job_id: u64, op: SessionMetricOp, task: WriteJobFn) -> bool {
        let Some(tx) = self.write_tx.as_ref() else {
            return false;
        };
        tx.send(WriterMessage::Write { job_id, op, task }).is_ok()
    }

    pub(crate) fn submit_read(&self, job_id: u64, op: SessionMetricOp, task: ReadJobFn) -> bool {
        if let Some(tx) = self.read_tx.as_ref() {
            return tx.send(ReaderMessage { job_id, op, task }).is_ok();
        }
        let Some(tx) = self.write_tx.as_ref() else {
            return false;
        };
        tx.send(WriterMessage::ReadFallback { job_id, op, task })
            .is_ok()
    }

    pub(crate) fn stop_accepting(&mut self) {
        self.write_tx.take();
        self.read_tx.take();
    }
}

impl Drop for SessionWorker {
    fn drop(&mut self) {
        self.stop_accepting();
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.writer_thread.take() {
            let _ = handle.join();
        }
    }
}

fn run_writer_loop(
    mut store: Box<dyn SessionStore>,
    deps: &WorkerRuntimeDeps,
    rx: &mpsc::Receiver<WriterMessage>,
) {
    let interval = std::time::Duration::from_secs(3);
    let mut next_check = Instant::now() + interval;
    loop {
        if Instant::now() >= next_check {
            if let Err(error) = store.recover_abandoned() {
                warn!(%error, "could not check for abandoned sessions");
            }
            next_check = Instant::now() + interval;
        }
        let msg = match rx.recv_timeout(next_check.saturating_duration_since(Instant::now())) {
            Ok(msg) => msg,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let started = Instant::now();
        let fallback_bus = BusHandle::new();
        let bus_ref = deps.endpoints.get().map_or(&fallback_bus, |ep| &ep.bus);

        let (job_id, op, ok, refresh_counts) = match msg {
            WriterMessage::Write { job_id, op, task } => {
                let ok = task(store.as_mut(), bus_ref);
                (job_id, op, ok, true)
            }
            WriterMessage::ReadFallback { job_id, op, task } => {
                let mut adapter = StoreAsReader(store.as_mut());
                let ok = task(&mut adapter);
                (job_id, op, ok, false)
            }
        };

        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        deps.metrics.record_op(op, elapsed_ms, ok);
        if refresh_counts {
            deps.metrics.set_counts(store.collect_counts());
        }
        notify_completion(deps.endpoints.get(), job_id);
    }
}

fn run_reader_loop(
    mut store: Box<dyn SessionReadStore>,
    deps: &WorkerRuntimeDeps,
    rx: &mpsc::Receiver<ReaderMessage>,
) {
    while let Ok(msg) = rx.recv() {
        let job_id = msg.job_id;
        let op = msg.op;
        let started = Instant::now();
        let ok = (msg.task)(store.as_mut());
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        deps.metrics.record_op(op, elapsed_ms, ok);
        notify_completion(deps.endpoints.get(), job_id);
    }
}

fn notify_completion(endpoints: Option<&WorkerEndpoints>, job_id: u64) {
    let Some(ep) = endpoints else {
        warn!(job_id, "session worker endpoints unbound on job completion");
        return;
    };
    let env = Envelope::new(TraceContext::new(), IoTaskCompleted { job_id });
    if let Err(err) = ep.bus.send_command(&ep.mailbox, env) {
        warn!(job_id, error = %err, "failed to deliver IoTaskCompleted to session mailbox");
    }
}
