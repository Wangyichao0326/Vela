//! Shared cross-module contracts between `input`, `state`, `ui`, and `app`.

mod hit_map;
mod ids;
mod input_context;
mod input_event;
pub mod selection;

pub use hit_map::{HitMap, HitRegion, HitTarget, RectArea, ScrollExtents};
pub use ids::TimelineItemId;
pub use input_context::{
    ActivityContext, ApprovalContext, CompletionKind, FocusArea, InputContext, OverlayKind,
    SceneMode,
};
pub use input_event::{
    ApprovalEvent, ClipboardItem, CompletionEvent, ComposerEvent, GlobalEvent, InputEvent,
    OverlayEvent, QueueEvent, SessionChoice, SidebarEvent, SidebarTab, SystemEvent, TimelineEvent,
};
