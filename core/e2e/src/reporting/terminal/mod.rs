//! Terminal report reconstruction and formatting.

mod render;
mod replay;

#[cfg(test)]
mod tests;

pub use render::{TerminalReportOptions, render_batch_list, render_batch_report};
pub use replay::{
    BatchReplay, CaseSnapshot, CaseStatus, ConcurrentWave, LatencyPercentiles, MessageTiming,
    StreamOutput, latency_percentiles,
};
