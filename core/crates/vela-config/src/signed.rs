//! Signed, deployment-controlled corrections to bundled provider defaults.
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use vela_protocol::contracts::config::PresetError;

use crate::loader::EnvSource;
use crate::pipeline::{
    models::{ModelSettings, ProviderPatch},
    presets::bundled,
};

pub(crate) const LIMIT: usize = 1024 * 1024;

#[derive(Clone)]
pub(crate) struct Channel {
    pub url: String,
    key: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Document {
    pub payload: String,
    pub signature: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    version: u32,
    revision: u64,
    providers: Vec<ProviderPatch>,
}

pub(crate) struct Release {
    pub revision: u64,
    pub providers: Vec<ProviderPatch>,
}

impl Channel {
    pub fn from_env(env: &dyn EnvSource) -> Result<Option<Self>, PresetError> {
        let url = env.get_var("VELA_PRESET_URL");
        let key = env.get_var("VELA_PRESET_PUBLIC_KEY");
        let (url, key) = match (url, key) {
            (None, None) => return Ok(None),
            (Some(url), Some(key)) => (url, key),
            _ => return Err(incomplete_channel()),
        };
        let parsed =
            url::Url::parse(&url).map_err(|_| PresetError("invalid VELA_PRESET_URL".into()))?;
        if !(parsed.scheme() == "https"
            || cfg!(test) && parsed.scheme() == "http" && parsed.host_str() == Some("127.0.0.1"))
            || !parsed.has_host()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.fragment().is_some()
            || parsed.query().is_some()
        {
            return Err(PresetError(
                "VELA_PRESET_URL requires HTTPS without credentials, query or fragment".into(),
            ));
        }
        let key = STANDARD
            .decode(key.trim())
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| PresetError("invalid VELA_PRESET_PUBLIC_KEY".into()))?;
        Ok(Some(Self { url, key }))
    }

    pub fn cache_name(&self) -> String {
        use ring::digest::{SHA256, digest};
        let id = digest(
            &SHA256,
            &[self.key.as_slice(), self.url.as_bytes()].concat(),
        );
        format!(
            "providers-{}.json",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(id)
        )
    }

    pub fn check_revision(
        &self,
        document: &Document,
        previous: Option<&Document>,
    ) -> Result<(), PresetError> {
        if let Some(old) = previous
            && document != old
            && self.verify(document)?.revision <= self.verify(old)?.revision
        {
            return Err(PresetError("provider catalog revision must advance".into()));
        }
        Ok(())
    }

    pub fn verify(&self, document: &Document) -> Result<Release, PresetError> {
        if document.payload.len() > LIMIT {
            return Err(PresetError("provider catalog exceeds size limit".into()));
        }
        let invalid = || PresetError("invalid provider catalog signature".into());
        let signature = STANDARD
            .decode(&document.signature)
            .map_err(|_| invalid())?;
        UnparsedPublicKey::new(&ED25519, self.key)
            .verify(document.payload.as_bytes(), &signature)
            .map_err(|_| invalid())?;
        parse_release(&document.payload)
    }
}

/// Validate a provider release before publishing its signed JSON envelope.
///
/// # Errors
/// Returns a diagnostic for invalid payloads, routes or unsupported providers.
pub fn validate_preset_release(payload: &str) -> Result<(), PresetError> {
    let release = parse_release(payload)?;
    crate::pipeline::presets::directory(None, &ModelSettings::default(), &release.providers, true)?;
    Ok(())
}

fn parse_release(payload: &str) -> Result<Release, PresetError> {
    let data: Payload = toml::from_str(payload)
        .map_err(|_| PresetError("invalid provider catalog payload".into()))?;
    if data.version != 1 || data.revision == 0 {
        return Err(PresetError(
            "invalid provider catalog version or revision".into(),
        ));
    }
    let settings = ModelSettings {
        presets: data.providers,
        ..Default::default()
    };
    settings.validate()?;
    for patch in &settings.presets {
        check_provider(patch)?;
    }
    Ok(Release {
        revision: data.revision,
        providers: settings.presets,
    })
}

fn incomplete_channel() -> PresetError {
    PresetError("set VELA_PRESET_URL and VELA_PRESET_PUBLIC_KEY together".into())
}

fn check_provider(patch: &ProviderPatch) -> Result<(), PresetError> {
    let provider = bundled()?
        .providers
        .iter()
        .find(|p| p.id == patch.id && p.available)
        .ok_or_else(|| PresetError(format!("unknown provider {}", patch.id)))?;
    if patch.api_key_env.is_some() || patch.remote_id.is_some() || patch.hidden {
        return Err(PresetError(
            "provider updates cannot change credentials, discovery IDs or hide providers".into(),
        ));
    }
    if let Some(target) = &patch.base_url {
        let parse =
            |s: &str| url::Url::parse(s).map_err(|_| PresetError("invalid provider URL".into()));
        let url = parse(target)?;
        if url.scheme() != "https"
            || url.origin() != parse(&provider.base_url)?.origin()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || url.query().is_some()
        {
            return Err(PresetError(format!(
                "provider update may only change the HTTPS path for {}",
                provider.id
            )));
        }
    }
    Ok(())
}
