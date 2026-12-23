//! Lightweight allocation-free routing keys used by the `Bus`.

use std::fmt;

/// Classification of a `Bus` routing [`Opcode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OpcodeKind {
    /// Point-to-point request delivered to a single registered command handler.
    Command,
    /// Asynchronous reply routed back to the command initiator.
    Reply,
    /// Broadcast publication delivered to zero or more subscribers.
    Event,
    /// Control-plane signal (e.g., shutdown or lifecycle management).
    Control,
}

impl fmt::Display for OpcodeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Command => "command",
            Self::Reply => "reply",
            Self::Event => "event",
            Self::Control => "control",
        };
        f.write_str(label)
    }
}

/// Lightweight, allocation-free routing key used by `Bus` dispatch tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Opcode {
    id: u64,
    kind: OpcodeKind,
}

impl Opcode {
    /// Creates an [`Opcode`] from its numeric identifier and [`OpcodeKind`].
    #[must_use]
    pub const fn new(id: u64, kind: OpcodeKind) -> Self {
        Self { id, kind }
    }

    /// Returns the numeric identifier.
    #[must_use]
    pub const fn id(self) -> u64 {
        self.id
    }

    /// Returns the [`OpcodeKind`].
    #[must_use]
    pub const fn kind(self) -> OpcodeKind {
        self.kind
    }
}

impl fmt::Display for Opcode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.kind, self.id)
    }
}
