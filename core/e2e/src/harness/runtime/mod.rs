//! Own case resources from their first successful setup through teardown.

mod config_file;
mod deadline;

#[cfg(test)]
mod tests;

use std::error::Error;
use std::path::{Path, PathBuf};

use tempfile::TempDir;
use thiserror::Error;
use tokio::sync::MutexGuard;
use tokio::task::{JoinError, spawn_blocking};
use vela_core::VelaOptions;

use crate::adapters::{CORE_SLOT, CoreHost};
use crate::{
    BatchEventData, CaseReporter, ModelExchange, ModelMock, ModelVerification, TestClient,
};

pub(super) use deadline::{DEFAULT_CLEANUP_TIMEOUT, DEFAULT_STEP_TIMEOUT, millis, step_deadline};

pub(super) type BoxError = Box<dyn Error + Send + Sync>;

#[derive(Debug, Error)]
pub(super) enum ResourceError {
    #[error("cannot {operation}: {source}")]
    Io {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot join {operation}: {source}")]
    Join {
        operation: &'static str,
        #[source]
        source: JoinError,
    },
    #[error("case resource {0} is unavailable")]
    Unavailable(&'static str),
}

#[derive(Default)]
pub(super) struct Resources {
    directory: Option<TempDir>,
    file_setup: Option<config_file::FileTask>,
    options: Option<VelaOptions>,
    mock: Option<ModelMock>,
    slot: Option<MutexGuard<'static, ()>>,
    host: CoreHost,
    client: Option<TestClient>,
}

impl Resources {
    pub(super) async fn prepare(
        &mut self,
        parent: Option<PathBuf>,
        config: toml::Table,
        script: Vec<ModelExchange>,
        reports: &CaseReporter,
    ) -> Result<(), BoxError> {
        let mock = ModelMock::start(script, reports.clone()).await?;
        let endpoint = mock.base_url();
        self.mock = Some(mock);
        self.file_setup = Some(spawn_blocking(move || {
            config_file::prepare(parent.as_deref(), config, endpoint)
        }));
        self.finish_files().await
    }

    pub(super) async fn acquire_core_slot(&mut self) {
        self.slot = Some(CORE_SLOT.lock().await);
    }

    pub(super) fn client(&self) -> Result<&TestClient, ResourceError> {
        self.client
            .as_ref()
            .ok_or(ResourceError::Unavailable("client"))
    }

    pub(super) fn mock(&self) -> Result<&ModelMock, ResourceError> {
        self.mock
            .as_ref()
            .ok_or(ResourceError::Unavailable("model mock"))
    }

    pub(super) fn workspace(&self) -> Result<&Path, ResourceError> {
        self.options
            .as_ref()
            .and_then(|options| options.working_directory.as_deref())
            .ok_or(ResourceError::Unavailable("workspace"))
    }

    pub(super) async fn reopen(&mut self, reports: &CaseReporter) -> Result<(), BoxError> {
        self.close_client().await?;
        self.host.shutdown().await?;
        self.start_core(reports).await
    }

    pub(super) async fn teardown(&mut self, result: &mut Teardown) {
        result.record(self.finish_files().await);
        result.record(self.close_client().await);
        result.record(self.host.shutdown().await);
        self.slot.take();
        if let Some(mock) = self.mock.take() {
            match mock.shutdown().await {
                Ok(ledger) => result.ledger = Some(ledger),
                Err(error) => result.errors.push(Box::new(error)),
            }
        }
        if let Some(directory) = self.directory.take() {
            result.record(close_dir(directory).await);
        }
    }

    async fn finish_files(&mut self) -> Result<(), BoxError> {
        let Some(task) = &mut self.file_setup else {
            return Ok(());
        };
        let prepared = task.await;
        self.file_setup = None;
        let prepared = prepared.map_err(|source| ResourceError::Join {
            operation: "file setup",
            source,
        })??;
        self.directory = Some(prepared.directory);
        self.options = Some(prepared.options?);
        Ok(())
    }

    pub(super) async fn start_core(&mut self, reports: &CaseReporter) -> Result<(), BoxError> {
        let options = self
            .options
            .clone()
            .ok_or(ResourceError::Unavailable("core options"))?;
        let (core, sample) = self.host.boot(options).await?;
        reports.try_record(BatchEventData::CoreMemory(sample))?;
        self.client = Some(TestClient::start(core.open_client()?, reports.clone())?);
        Ok(())
    }

    async fn close_client(&mut self) -> Result<(), crate::ClientError> {
        let closed = match &self.client {
            Some(client) => client.close().await,
            None => Ok(()),
        };
        self.client.take();
        closed
    }
}

#[derive(Default)]
pub(super) struct Teardown {
    pub(super) errors: Vec<BoxError>,
    pub(super) ledger: Option<ModelVerification>,
}

impl Teardown {
    fn record(&mut self, result: Result<(), impl Into<BoxError>>) {
        if let Err(error) = result {
            self.errors.push(error.into());
        }
    }
}

async fn close_dir(directory: TempDir) -> Result<(), ResourceError> {
    spawn_blocking(|| directory.close())
        .await
        .map_err(|source| ResourceError::Join {
            operation: "case directory cleanup",
            source,
        })?
        .map_err(|source| ResourceError::Io {
            operation: "remove case directory",
            source,
        })
}
