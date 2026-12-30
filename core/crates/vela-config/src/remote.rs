//! Bounded conditional GET. Neither provider credentials nor workspace settings are used.
use std::{
    error::Error,
    time::{Duration, SystemTime},
};

use reqwest::{
    Client, StatusCode,
    header::{ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED},
};
use vela_protocol::contracts::config::PresetError;

use crate::{
    cache::Cache,
    models_dev,
    signed::{self, Channel, Document},
};

pub(crate) const SOURCE: &str = "https://models.dev/api.json";
const MAX_BYTES: usize = 32 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Idle budget per read, so a stalled feed fails instead of holding the operation.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound for the whole transfer, so a slow but live feed still terminates.
const TOTAL_TIMEOUT: Duration = Duration::from_secs(90);

fn network_error(stage: &str, err: &reqwest::Error) -> PresetError {
    PresetError(format!("models.dev: {stage}: {}", cause(err)))
}

/// reqwest's `Display` only names the layer that failed, such as
/// "error decoding response body"; the actual cause, like a timeout or a
/// truncated stream, sits at the end of the `source` chain.
fn cause(err: &reqwest::Error) -> String {
    let mut cause: &(dyn Error + 'static) = err;
    while let Some(next) = cause.source() {
        cause = next;
    }
    cause.to_string()
}

fn client() -> Result<Client, reqwest::Error> {
    Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .timeout(TOTAL_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("Vela/", env!("CARGO_PKG_VERSION")))
        .build()
}

pub(crate) async fn published(channel: Option<Channel>) -> Result<Option<Document>, PresetError> {
    let Some(channel) = channel else {
        return Ok(None);
    };
    let error = |err: reqwest::Error| PresetError(format!("provider catalog: {}", cause(&err)));
    let mut response = client()
        .map_err(error)?
        .get(&channel.url)
        .send()
        .await
        .map_err(error)?;
    if response.status() != StatusCode::OK {
        return Err(PresetError(format!(
            "provider catalog HTTP {}",
            response.status()
        )));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(error)? {
        if bytes.len().saturating_add(chunk.len()) > signed::LIMIT {
            return Err(PresetError("provider catalog exceeds size limit".into()));
        }
        bytes.extend_from_slice(&chunk);
    }
    let doc = serde_json::from_slice(&bytes)
        .map_err(|_| PresetError("invalid provider catalog envelope".into()))?;
    channel.verify(&doc)?;
    Ok(Some(doc))
}

/// None means the previously validated cache remains current.
pub(crate) async fn fetch(
    url: &str,
    remote_ids: std::collections::BTreeSet<String>,
    validators: Option<(Option<String>, Option<String>)>,
) -> Result<Option<Cache>, PresetError> {
    let client = client().map_err(|e| network_error("client", &e))?;
    let mut request = client.get(url);
    if let Some(etag) = validators.as_ref().and_then(|c| c.0.as_ref()) {
        request = request.header(IF_NONE_MATCH, etag);
    }
    if let Some(modified) = validators.as_ref().and_then(|c| c.1.as_ref()) {
        request = request.header(IF_MODIFIED_SINCE, modified);
    }
    let mut response = request
        .send()
        .await
        .map_err(|e| network_error("request", &e))?;
    match response.status() {
        StatusCode::NOT_MODIFIED if validators.is_some() => return Ok(None),
        StatusCode::OK => (),
        status => return Err(PresetError(format!("models.dev HTTP {status}"))),
    }
    let header = |key: reqwest::header::HeaderName| {
        response
            .headers()
            .get(key)?
            .to_str()
            .ok()
            .map(str::to_owned)
    };
    let etag = header(ETAG);
    let modified = header(LAST_MODIFIED);
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| network_error("transfer", &e))?
    {
        if bytes.len().saturating_add(chunk.len()) > MAX_BYTES {
            return Err(PresetError("models.dev response exceeds size limit".into()));
        }
        bytes.extend_from_slice(&chunk);
    }
    let feed = models_dev::parse(&bytes, remote_ids.iter().map(String::as_str))?;
    Ok(Some(Cache {
        version: crate::cache::CACHE_VERSION,
        signed: None,
        checked_at: SystemTime::now(),
        etag,
        modified,
        remote_ids,
        feed,
    }))
}
