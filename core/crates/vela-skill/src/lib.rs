//! Vela `Skill` module: bounded Agent Skills metadata index, run-scoped activation,
//! and explicit `$name` mention extraction.

mod activation;
mod config;
mod discovery;
mod handle;
mod handlers;
mod metrics;
mod service;
mod worker;

pub use activation::mentions;
pub use config::{DEFAULT_SCAN_QUEUE_CAPACITY, SkillModuleConfig};
pub use handle::SkillHandle;
pub use metrics::{SkillMetrics, SkillMetricsSnapshot};
pub use service::{SKILL_MODULE_ID, spawn_skill_module};
