//! A single Config executor. HTTP waits yield to local reloads, edits and shutdown.
mod refresh;
use refresh::Refresh;
use std::path::PathBuf;
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};

use tokio::sync::mpsc;
use tokio::time::Instant;
use vela_bus::{BusHandle, MailboxSender, ReplyHandle};
use vela_protocol::contracts::config::{
    AuthResolveToken, ConfigRefreshPresets, ConfigReloadError, ModelConfigEdit, ModelPresets,
    PresetError, ResolvedBearerToken,
};
use vela_protocol::{Command, Envelope, PolicyMode, SystemError, TraceContext};

use crate::{
    auth::{AuthStore, refresh::AuthRefresher},
    cache::Cache,
    loader::ConfigLoader,
    pipeline::presets::{compose, download_ids},
    signed::{Channel, Document},
    state::ConfigState,
};

pub(crate) struct ApplyReloadResult {
    pub(crate) result: Result<ConfigState, ConfigReloadError>,
    pub(crate) presets: Option<PresetData>,
}

impl Command for ApplyReloadResult {
    type Reply = ();
}

pub(crate) struct ApplyPresetResult(pub Result<(PresetData, ConfigState), PresetError>);
impl Command for ApplyPresetResult {
    type Reply = ();
}

pub(crate) struct PresetData {
    pub auto_update: bool,
    pub templates: ModelPresets,
    pub checked_at: Option<SystemTime>,
    pub error: Option<PresetError>,
}

pub(crate) struct AuthJob {
    pub(crate) request: AuthResolveToken,
    pub(crate) reply: ReplyHandle<Result<ResolvedBearerToken, SystemError>>,
}

pub(crate) struct ConfigWorker {
    tx: Option<mpsc::Sender<ConfigOperation>>,
    auth_tx: Option<mpsc::Sender<AuthJob>>,
    thread: Option<JoinHandle<()>>,
}

pub(crate) enum ConfigOperation {
    Reload,
    EditModels(ModelConfigEdit, std::sync::Arc<ModelPresets>),
    SetPolicyMode(PolicyMode),
    Refresh,
}

impl ConfigWorker {
    pub(crate) fn spawn(
        (bus, mailbox): (BusHandle, MailboxSender),
        loader: ConfigLoader,
        inputs: PresetInputs,
        url: String,
        auth_store: Option<AuthStore>,
    ) -> Self {
        // The main loop admits one local transaction and one coalesced refresh.
        let (tx, rx) = mpsc::channel(2);
        let (auth_tx, auth_rx) = mpsc::channel(32);
        let thread = thread::Builder::new()
            .name("vela-config-loader".to_owned())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        tracing::error!(%error, "Config executor unavailable");
                        return;
                    }
                };
                runtime.block_on(async move {
                    spawn_auth_loop(auth_rx, auth_store);
                    run((&bus, &mailbox), &loader, rx, inputs, &url).await;
                });
                runtime.shutdown_timeout(Duration::from_millis(250));
            })
            .ok();
        Self {
            tx: thread.as_ref().map(|_| tx),
            auth_tx: thread.as_ref().map(|_| auth_tx),
            thread,
        }
    }

    pub(crate) fn trigger(&self, operation: ConfigOperation) -> Result<(), &'static str> {
        self.tx
            .as_ref()
            .ok_or("config worker is unavailable")?
            .try_send(operation)
            .map_err(|_| "config worker unavailable or busy")
    }

    pub(crate) fn submit_auth(&self, job: AuthJob) {
        let Some(tx) = self.auth_tx.as_ref() else {
            job.reply.reply(Err(SystemError::model_provider(
                "config auth worker unavailable",
            )));
            return;
        };
        if let Err(err) = tx.try_send(job) {
            err.into_inner()
                .reply
                .reply(Err(SystemError::model_provider(
                    "config auth worker unavailable or busy",
                )));
        }
    }

    pub(crate) fn stop_accepting(&mut self) {
        self.tx.take();
        self.auth_tx.take();
    }
}

impl Drop for ConfigWorker {
    fn drop(&mut self) {
        self.tx.take();
        self.auth_tx.take();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_auth_loop(mut rx: mpsc::Receiver<AuthJob>, store: Option<AuthStore>) {
    let refresher = store.map(|s| std::sync::Arc::new(AuthRefresher::new(s)));
    tokio::spawn(async move {
        while let Some(job) = rx.recv().await {
            let Some(refresher) = refresher.clone() else {
                job.reply.reply(Err(SystemError::model_provider(
                    "no user-global config path is available for auth.toml",
                )));
                continue;
            };
            tokio::spawn(async move {
                let res = refresher
                    .resolve(&job.request)
                    .await
                    .map_err(SystemError::from);
                job.reply.reply(res);
            });
        }
    });
}

/// All updates and user edits are serialized in the worker. Recompute against
/// its last validated snapshot even if local edits completed during HTTP I/O.
pub(crate) struct PresetInputs {
    path: Option<PathBuf>,
    cache: Option<Cache>,
    active: ConfigState,
    channel: Option<Channel>,
}

impl PresetInputs {
    pub fn open(loader: &ConfigLoader, active: ConfigState) -> (Self, PresetData) {
        let channel = loader.channel().ok().flatten();
        let mut inputs = Self {
            path: loader.cache_path(channel.as_ref()),
            cache: None,
            active,
            channel,
        };
        let data = inputs.read_local();
        (inputs, data)
    }

    fn auto_update(&self) -> bool {
        self.path.is_some() && self.active.model_settings.auto_update.unwrap_or(true)
    }

    fn read_local(&mut self) -> PresetData {
        let settings = &self.active.model_settings;
        let result = Cache::read(self.path.as_deref()).and_then(|cache| {
            let templates = if let Some(cache) = &cache {
                let (runtime, picker) = cache.compose(self.channel.as_ref(), settings)?;
                if runtime != *self.active.catalog {
                    return Err(PresetError(
                        "cached catalog does not match the active configuration".into(),
                    ));
                }
                picker
            } else if self.cache.is_some() {
                return Err(PresetError(
                    "preset cache missing; keeping the active directory".into(),
                ));
            } else {
                compose(None, settings)?
            };
            self.cache = cache;
            Ok(templates)
        });
        let (templates, error) = match result {
            Ok(templates) => (templates, None),
            Err(error) => {
                let templates = self
                    .cache
                    .as_ref()
                    .and_then(|c| c.compose(self.channel.as_ref(), settings).ok())
                    .map(|(_, picker)| picker)
                    .or_else(|| compose(None, settings).ok())
                    .unwrap_or_default();
                (templates, Some(error))
            }
        };
        PresetData {
            auto_update: self.auto_update(),
            templates,
            checked_at: self.cache.as_ref().map(|c| c.checked_at),
            error,
        }
    }

    fn next_check(&self) -> Option<Instant> {
        if !self.auto_update() {
            return None;
        }
        let interval = Duration::from_secs(
            self.active
                .model_settings
                .refresh_interval_hours
                .unwrap_or(24)
                * 3600,
        );
        let ids = download_ids(&self.active.model_settings).ok()?;
        let age = self
            .cache
            .as_ref()
            .filter(|cache| cache.is_current())
            .filter(|cache| self.channel.is_none() || cache.signed.is_some())
            .filter(|cache| ids.is_subset(&cache.remote_ids))
            .and_then(|c| c.checked_at.elapsed().ok())
            .unwrap_or(interval);
        Some(Instant::now() + interval.saturating_sub(age).max(Duration::from_secs(5)))
    }

    fn complete_refresh(
        &mut self,
        result: Result<Refresh, PresetError>,
    ) -> Result<(PresetData, ConfigState), PresetError> {
        match result? {
            Refresh::Shared(cache) => self.install(cache, None, false),
            Refresh::Download {
                guard: _guard,
                feed,
                published,
            } => self.commit(feed, published),
        }
    }

    fn commit(
        &mut self,
        feed: Result<Option<Cache>, PresetError>,
        published: Result<Option<Document>, PresetError>,
    ) -> Result<(PresetData, ConfigState), PresetError> {
        let mut warning = None;
        let mut cache = match feed {
            Ok(Some(mut cache)) => {
                if let Some(old) = &self.cache {
                    cache.retain_selected(old, &self.active)?;
                }
                cache
            }
            Ok(None) => self
                .cache
                .clone()
                .ok_or_else(|| PresetError("304 without cache".into()))?,
            Err(error) if matches!(published, Ok(Some(_))) => {
                warning = Some(error);
                self.cache.clone().unwrap_or_else(Cache::empty)
            }
            Err(error) => return Err(error),
        };
        cache.signed = match published {
            Ok(document) => document,
            Err(error) => {
                warning = Some(error);
                self.cache.as_ref().and_then(|c| c.signed.clone())
            }
        };
        cache.checked_at = SystemTime::now();
        self.install(cache, warning, true)
    }

    fn install(
        &mut self,
        cache: Cache,
        warning: Option<PresetError>,
        persist: bool,
    ) -> Result<(PresetData, ConfigState), PresetError> {
        if let (Some(channel), Some(doc)) = (&self.channel, &cache.signed) {
            channel.check_revision(doc, self.cache.as_ref().and_then(|c| c.signed.as_ref()))?;
        }
        let (catalog, templates) =
            cache.compose(self.channel.as_ref(), &self.active.model_settings)?;
        let candidate = crate::validate::config::refresh_catalog(&self.active, catalog)
            .map_err(|err| PresetError(format!("provider update rejected: {err}")))?;
        if persist {
            cache.save(self.path.as_deref(), self.channel.as_ref())?;
        }
        let data = PresetData {
            auto_update: self.auto_update(),
            templates,
            checked_at: Some(cache.checked_at),
            error: warning,
        };
        self.cache = Some(cache);
        self.active = candidate.clone();
        Ok((data, candidate))
    }
}

async fn run(
    (bus, mailbox): (&BusHandle, &MailboxSender),
    loader: &ConfigLoader,
    mut rx: mpsc::Receiver<ConfigOperation>,
    mut inputs: PresetInputs,
    url: &str,
) {
    let mut loader = loader.clone();
    let mut next = inputs.next_check();
    let mut fetch = None;
    loop {
        tokio::select! {
            operation = rx.recv() => {
                let Some(operation) = operation else { return };
                let reload = matches!(operation, ConfigOperation::Reload);
                loader.catalog = Some(inputs.active.catalog.clone());
                let result = match operation {
                    ConfigOperation::Refresh => {
                        let ids = match download_ids(&inputs.active.model_settings) {
                            Ok(ids) => ids,
                            Err(error) => {
                                let _ = bus.send_command(mailbox, Envelope::new(TraceContext::new(), ApplyPresetResult(Err(error))));
                                continue;
                            }
                        };
                        // A 304 only covers the subset of providers retained in this cache
                        // at the current layout version.
                        let validators = inputs
                            .cache
                            .as_ref()
                            .filter(|c| c.is_current() && ids.is_subset(&c.remote_ids))
                            .map(|c| (c.etag.clone(), c.modified.clone()));
                        let previous = inputs.cache.as_ref().map(|c| c.checked_at);
                        fetch = Some(Box::pin(refresh::fetch((inputs.path.clone(), previous), inputs.channel.clone(), url, ids, validators)));
                        next = None;
                        continue;
                    }
                    ConfigOperation::Reload => loader.load(),
                    ConfigOperation::EditModels(edit, presets) => crate::model_edit::apply_with_presets(&loader, &edit, &presets),
                    ConfigOperation::SetPolicyMode(mode) => crate::model_edit::apply_policy_mode(&loader, mode),
                };
                let mut presets = None;
                if let Ok(state) = &result {
                    let changed = state.model_settings != inputs.active.model_settings;
                    inputs.active = state.clone();
                    if reload || changed {
                        presets = Some(inputs.read_local());
                        if fetch.is_none() {
                            next = inputs.next_check();
                        }
                    }
                }
                let outcome = ApplyReloadResult { result, presets };
                let _ = bus.send_command(mailbox, Envelope::new(TraceContext::new(), outcome));
            }
            result = async {
                match &mut fetch {
                    Some(pending) => pending.await,
                    None => std::future::pending().await,
                }
            } => {
                fetch = None;
                let result = inputs.complete_refresh(result);
                next = inputs.next_check();
                if next.is_some() && !matches!(&result, Ok((data, _)) if data.error.is_none()) {
                    next = Some(Instant::now() + Duration::from_secs(3600));
                }
                let outcome = ApplyPresetResult(result);
                let _ = bus.send_command(mailbox, Envelope::new(TraceContext::new(), outcome));
            }
            () = tokio::time::sleep_until(next.unwrap_or_else(Instant::now)), if next.is_some() => {
                // Automatic and manual refreshes share the same coalescing handler.
                next = Some(Instant::now() + Duration::from_secs(3600));
                let _ = bus.send_command(mailbox, Envelope::new(TraceContext::new(), ConfigRefreshPresets));
            }
        }
    }
}
