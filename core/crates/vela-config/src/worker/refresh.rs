//! Coordinate catalog downloads without blocking local configuration changes.
use std::collections::BTreeSet;
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tokio::time::Instant;
use vela_protocol::contracts::config::PresetError;

use crate::{
    cache::Cache,
    remote,
    signed::{Channel, Document},
};

pub(super) enum Refresh {
    Shared(Cache),
    Download {
        // Live until the worker has validated and published the new snapshot.
        guard: Option<File>,
        feed: Result<Option<Cache>, PresetError>,
        published: Result<Option<Document>, PresetError>,
    },
}

async fn acquire(path: &Path) -> Result<File, PresetError> {
    let error = |err| PresetError(format!("provider refresh lock: {err}"));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(error)?;
    }
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_added_extension("refresh.lock"))
        .map_err(error)?;
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if start.elapsed() < Duration::from_secs(90) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => return Err(error(e.into())),
        }
    }
}

pub(super) async fn fetch(
    source: (Option<PathBuf>, Option<SystemTime>),
    channel: Option<Channel>,
    url: &str,
    ids: BTreeSet<String>,
    validators: Option<(Option<String>, Option<String>)>,
) -> Result<Refresh, PresetError> {
    let (path, previous) = source;
    let guard = if let Some(path) = path {
        let file = acquire(&path).await?;
        // A peer may have completed the same refresh since our last read.
        if let Ok(Some(cache)) = Cache::read(Some(&path))
            && cache.is_current()
            && previous.is_none_or(|old| cache.checked_at > old)
            && ids.is_subset(&cache.remote_ids)
            && (channel.is_none() || cache.signed.is_some())
            && cache
                .checked_at
                .elapsed()
                .is_ok_and(|age| age < Duration::from_secs(90))
        {
            return Ok(Refresh::Shared(cache));
        }
        Some(file)
    } else {
        None
    };
    let (feed, published) = tokio::join!(
        remote::fetch(url, ids, validators),
        remote::published(channel)
    );
    Ok(Refresh::Download {
        guard,
        feed,
        published,
    })
}
