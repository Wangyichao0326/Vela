//! TOML parsing, 4-layer merge, project security checks, and system prompt assembly.

pub(crate) mod capabilities;
pub(crate) mod merge;
pub(crate) mod merge_sections;
pub(crate) mod models;
pub(crate) mod presets;
pub(crate) mod project_merge;
pub(crate) mod prompt;
mod protocols;
pub(crate) mod raw;

pub(crate) use merge::{
    MergedConfig, MergedCore, MergedProfile, MergedProvider, RawCredential, merge_global_layer,
    reload_err,
};
pub(crate) use project_merge::merge_project_layer;
pub(crate) use prompt::resolve_system_prompt;
pub(crate) use raw::{RawConfig, parse_session_backend};
