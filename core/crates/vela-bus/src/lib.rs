//! In-process zero-serialization message routing bus, dual-lane priority mailboxes,
//! dynamic/static `Opcode` registry, and two-phase module runtime for Vela.

pub mod bus;
pub mod dispatch;
pub mod mailbox;
pub mod opcode;
pub mod reply;
pub mod runtime;

pub use bus::{BusHandle, BusMetricsSnapshot};
pub use dispatch::DispatchTable;
pub use mailbox::{
    DEFAULT_HIGH_LANE_CAPACITY, DEFAULT_NORMAL_LANE_CAPACITY, DEFAULT_SEND_TIMEOUT, DeliveryLane,
    EventPushOutcome, MailboxConfig, MailboxMetricsSnapshot, MailboxReceiver, MailboxSender,
    priority_mailbox,
};
pub use opcode::{ModuleId, OpcodeRegistry};
pub use reply::{DynamicReplyHandle, ReplyHandle};
pub use runtime::{
    BusRuntime, DEFAULT_SLOW_HANDLER_THRESHOLD, ModuleContext, ModuleSpec, ShutdownReport,
};
pub use vela_protocol::{Opcode, OpcodeKind};
