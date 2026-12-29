//! Provider and model preset directory contracts.

use std::collections::BTreeMap;
use std::time::SystemTime;

use crate::core::envelope::Command;

use super::protocol::{ModelSpec, ProviderProtocols};

/// One provider template and its curated model list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderPreset {
    /// Stable preset identifier.
    pub id: String,
    /// Label used in the provider picker.
    pub name: String,
    /// Whether the preset's protocol requirements are implemented.
    pub available: bool,
    /// Local routing defaults for this preset.
    pub protocols: ProviderProtocols,
    /// Default upstream URL.
    pub base_url: String,
    /// Suggested environment variable for the API key.
    pub api_key_env: Option<String>,
    /// Suggested models, in picker order.
    pub models: Vec<ModelSpec>,
}

/// Candidate templates for the model picker.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelPresets {
    /// Monotonic version of the directory within this kernel instance.
    pub revision: u64,
    /// Available templates in picker order, without user credentials.
    pub providers: Vec<ProviderPreset>,
    /// Model annotations keyed by preset ID and exact wire model ID.
    pub metadata: BTreeMap<String, BTreeMap<String, PresetModelInfo>>,
}

/// A preset source could not produce a valid snapshot.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("model presets: {0}")]
pub struct PresetError(pub String);

/// Highest-priority contributor to a model template.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PresetSource {
    /// Shipped with Vela.
    #[default]
    Builtin,
    /// Verified provider release from the deployment channel.
    Published,
    /// Validated models.dev data, including cached records.
    Remote,
    /// Local user override or custom model.
    User,
}

/// Metadata for the picker, never persisted as inference configuration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PresetModelInfo {
    /// Last source that contributed fields.
    pub source: PresetSource,
    /// Upstream has marked the model as deprecated.
    pub deprecated: bool,
}

/// Current directory health, including the last successful remote check.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PresetSyncStatus {
    /// Monotonic sequence for status updates, including failed checks.
    pub revision: u64,
    /// Whether a remote check is running.
    pub refreshing: bool,
    /// Enable automatic remote checks.
    pub auto_update: bool,
    /// Last successful HTTP validation, including 304 responses.
    pub checked_at: Option<SystemTime>,
    /// Number of visible providers.
    pub providers: usize,
    /// Number of visible models.
    pub models: usize,
    /// Number of visible models marked deprecated.
    pub deprecated: usize,
    /// Most recent load or synchronization failure.
    pub last_error: Option<PresetError>,
}

/// Explicitly check configured preset sources, even if automatic checks are disabled.
#[derive(Debug, Clone, Copy)]
pub struct ConfigRefreshPresets;
impl Command for ConfigRefreshPresets {
    type Reply = Result<PresetSyncStatus, PresetError>;
}
