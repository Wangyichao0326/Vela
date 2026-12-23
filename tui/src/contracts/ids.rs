//! TUI-local strongly typed identifiers.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

/// Monotonically increasing identifier for a timeline item within a TUI session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TimelineItemId(u64);

static NEXT_TIMELINE_ITEM_ID: AtomicU64 = AtomicU64::new(1);

impl TimelineItemId {
    /// Allocates the next process-local [`TimelineItemId`].
    #[must_use]
    pub fn next() -> Self {
        Self(NEXT_TIMELINE_ITEM_ID.fetch_add(1, Ordering::Relaxed))
    }

    /// Creates a [`TimelineItemId`] from a raw `u64` value.
    #[must_use]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Returns the underlying `u64` value.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

impl fmt::Display for TimelineItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "timeline-{}", self.0)
    }
}
