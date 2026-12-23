//! Mode A/B dispatch helpers and event summarization for `Tool`.

pub(crate) mod mode_a;
pub(crate) mod mode_b;
pub(crate) mod summary;

pub(crate) use mode_a::{ModeADispatch, spawn_mode_a_task};
pub(crate) use mode_b::{BusEndpoints, ModeBDispatch, ModeBTracker};
pub(crate) use summary::{StartedNotice, publish_started};
