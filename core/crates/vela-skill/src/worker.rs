//! Serialized background rescans. Readers keep the previous snapshot during IO.

use std::{
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

use arc_swap::ArcSwap;
use vela_bus::{BusHandle, ReplyHandle};
use vela_protocol::contracts::{config::ConfigGetSkillDirs, skill::SkillCatalog};
use vela_protocol::{BusError, Envelope, SystemError, TraceContext};

use crate::discovery::{Roots, scan};
use crate::metrics::SkillMetrics;

type Reply = ReplyHandle<Result<Arc<SkillCatalog>, SystemError>>;

/// Dedicated background scanner thread serializing skill directory rescans off the main loop.
pub(crate) struct Scanner {
    tx: Option<mpsc::SyncSender<Reply>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Scanner {
    pub(crate) fn spawn(
        bus: BusHandle,
        roots: Roots,
        catalog: Arc<ArcSwap<SkillCatalog>>,
        metrics: Arc<SkillMetrics>,
        queue_capacity: usize,
    ) -> Result<Self, BusError> {
        let (tx, rx) = mpsc::sync_channel::<Reply>(queue_capacity.max(1));
        let worker = thread::Builder::new()
            .name("vela-skill-scan".into())
            .spawn(move || {
                while let Ok(reply) = rx.recv() {
                    let result = bus
                        .send_command_wait(
                            Envelope::new(TraceContext::new(), ConfigGetSkillDirs),
                            Duration::from_secs(2),
                        )
                        .map(|dirs| {
                            let snapshot = Arc::new(scan(&roots, &dirs));
                            metrics.record_scan(snapshot.skills.len());
                            catalog.store(snapshot.clone());
                            snapshot
                        })
                        .map_err(SystemError::from);
                    reply.reply(result);
                }
            })
            .map_err(|e| BusError::MailboxClosed {
                target: format!("skill scanner: {e}"),
            })?;
        Ok(Self {
            tx: Some(tx),
            thread: Some(worker),
        })
    }

    pub(crate) fn reload(&self, reply: Reply) {
        let Some(tx) = &self.tx else {
            reply.reply(Err(BusError::MailboxClosed {
                target: "skill scanner".into(),
            }
            .into()));
            return;
        };
        match tx.try_send(reply) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(reply)) => {
                reply.reply(Err(BusError::BackpressureTimeout {
                    target: "skill scanner".into(),
                }
                .into()));
            }
            Err(mpsc::TrySendError::Disconnected(reply)) => {
                reply.reply(Err(BusError::MailboxClosed {
                    target: "skill scanner".into(),
                }
                .into()));
            }
        }
    }

    pub(crate) fn stop_accepting(&mut self) {
        self.tx.take();
    }
}

impl Drop for Scanner {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(worker) = self.thread.take() {
            let _ = worker.join();
        }
    }
}
