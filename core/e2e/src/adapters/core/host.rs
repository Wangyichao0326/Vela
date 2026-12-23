//! Retain in-progress synchronous Core calls until their blocking tasks return.

use thiserror::Error;
use tokio::task::{JoinError, JoinHandle, spawn_blocking};
use vela_core::{ShutdownReport, VelaCore, VelaError, VelaOptions};

use crate::CoreMemorySample;

#[derive(Default)]
pub(crate) enum CoreHost {
    #[default]
    Empty,
    Booting(JoinHandle<Result<(VelaCore, CoreMemorySample), VelaError>>),
    Active(Box<VelaCore>),
    Stopping(JoinHandle<ShutdownReport>),
}

#[derive(Debug, Error)]
pub(crate) enum HostError {
    #[error("core boot failed: {0}")]
    Boot(#[source] Box<VelaError>),
    #[error("core {operation} task failed: {source}")]
    Task {
        operation: &'static str,
        #[source]
        source: JoinError,
    },
    #[error("core shutdown timed out for {0:?}")]
    Shutdown(Vec<String>),
    #[error("unexpected core lifecycle state")]
    State,
}

impl CoreHost {
    pub(crate) async fn boot(
        &mut self,
        options: VelaOptions,
    ) -> Result<(&VelaCore, CoreMemorySample), HostError> {
        if !matches!(self, Self::Empty) {
            return Err(HostError::State);
        }
        *self = Self::Booting(spawn_blocking(move || boot_with_sample(options)));
        let sample = self.finish_boot().await?.ok_or(HostError::State)?;
        if let Self::Active(core) = self {
            Ok((core, sample))
        } else {
            Err(HostError::State)
        }
    }

    async fn finish_boot(&mut self) -> Result<Option<CoreMemorySample>, HostError> {
        let Self::Booting(task) = self else {
            return Ok(None);
        };
        let result = task.await;
        *self = Self::Empty;
        let result = result.map_err(|source| HostError::Task {
            operation: "boot",
            source,
        })?;
        let (core, sample) = result.map_err(|error| HostError::Boot(Box::new(error)))?;
        *self = Self::Active(Box::new(core));
        Ok(Some(sample))
    }

    pub(crate) async fn shutdown(&mut self) -> Result<(), HostError> {
        let _ = self.finish_boot().await?;
        if matches!(self, Self::Active(_))
            && let Self::Active(core) = std::mem::take(self)
        {
            *self = Self::Stopping(spawn_blocking(move || core.shutdown()));
        }
        let Self::Stopping(task) = self else {
            return Ok(());
        };
        let stopped = task.await;
        *self = Self::Empty;
        let report = stopped.map_err(|source| HostError::Task {
            operation: "shutdown",
            source,
        })?;
        if report.timed_out.is_empty() {
            return Ok(());
        }
        Err(HostError::Shutdown(
            report.timed_out.iter().map(ToString::to_string).collect(),
        ))
    }
}

fn boot_with_sample(options: VelaOptions) -> Result<(VelaCore, CoreMemorySample), VelaError> {
    let before_boot_bytes = resident_bytes();
    let core = VelaCore::boot(options)?;
    let ready_bytes = resident_bytes();
    Ok((
        core,
        CoreMemorySample {
            before_boot_bytes,
            ready_bytes,
        },
    ))
}

pub(crate) fn resident_bytes() -> Option<u64> {
    u64::try_from(memory_stats::memory_stats()?.physical_mem).ok()
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::sync::oneshot;
    use tokio::task::spawn_blocking;
    use tokio::time::timeout;
    use vela_core::{MapEnv, SessionBackend, VelaOptions};

    use super::{CoreHost, boot_with_sample};
    use crate::adapters::CORE_SLOT;

    #[tokio::test]
    async fn cleanup_recovers_core_after_late_boot() -> Result<(), Box<dyn Error>> {
        let _exclusive = CORE_SLOT.lock().await;
        let directory = tempfile::tempdir()?;
        let options = VelaOptions::new()
            .with_working_directory(directory.path())
            .with_session_backend(SessionBackend::InMemory)
            .with_env(Arc::new(MapEnv::new()));
        let (release, gate) = oneshot::channel();
        let delayed_options = options.clone();
        let mut host = CoreHost::Booting(spawn_blocking(move || {
            let _ = gate.blocking_recv();
            boot_with_sample(delayed_options)
        }));

        assert!(
            timeout(Duration::from_millis(15), host.shutdown())
                .await
                .is_err()
        );
        assert!(matches!(host, CoreHost::Booting(_)));
        release.send(()).map_err(|()| "boot gate closed")?;
        host.shutdown().await?;
        assert!(matches!(host, CoreHost::Empty));

        host.boot(options).await?;
        host.shutdown().await?;
        Ok(())
    }
}
