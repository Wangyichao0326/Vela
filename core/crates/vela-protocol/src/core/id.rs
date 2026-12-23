//! Validated global identifiers, step ordinals, and redacted secrets.

use std::fmt;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Error returned when constructing a validated identifier or step index fails.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProtocolIdError {
    /// Identifier string was empty or whitespace-only.
    #[error("{kind} identifier must not be empty")]
    EmptyIdentifier {
        /// Name of the identifier type.
        kind: &'static str,
    },
    /// Step index was zero (step indices start at 1).
    #[error("step index must be >= 1")]
    ZeroStepIndex,
}

macro_rules! define_str_id {
    ($(#[$meta:meta])* $name:ident, $kind:literal) => {
        $(#[$meta])*
        #[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(Arc<str>);

        impl $name {
            /// Creates a new validated identifier.
            ///
            /// # Errors
            ///
            /// Returns [`ProtocolIdError::EmptyIdentifier`] if `value` is empty or
            /// contains only whitespace.
            pub fn new(value: impl AsRef<str>) -> Result<Self, ProtocolIdError> {
                let raw = value.as_ref();
                if raw.trim().is_empty() {
                    return Err(ProtocolIdError::EmptyIdentifier { kind: $kind });
                }
                Ok(Self(Arc::from(raw)))
            }

            /// Returns the underlying string slice.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({:?})", stringify!($name), self.0)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<&str> for $name {
            type Error = ProtocolIdError;

            fn try_from(value: &str) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }

        impl TryFrom<String> for $name {
            type Error = ProtocolIdError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }

        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(
                deserializer: D,
            ) -> Result<Self, D::Error> {
                let raw = String::deserialize(deserializer)?;
                Self::new(raw).map_err(serde::de::Error::custom)
            }
        }
    };
}

define_str_id!(
    /// Globally unique identifier for a conversation session.
    SessionId,
    "session"
);

define_str_id!(
    /// Globally unique identifier for a single agent run.
    RunId,
    "run"
);

define_str_id!(
    /// Identifier for a single tool call parsed from model output.
    ToolCallId,
    "tool_call"
);

define_str_id!(
    /// Identifier for a pending human approval request.
    ApprovalId,
    "approval"
);

define_str_id!(
    /// Identifier for a named agent configuration profile.
    ProfileId,
    "profile"
);

impl Default for ProfileId {
    fn default() -> Self {
        Self(Arc::from("default"))
    }
}

define_str_id!(
    /// Globally unique immutable identifier for a session folder.
    FolderId,
    "folder"
);

define_str_id!(
    /// Batch identifier grouping items moved to trash together.
    TrashBatchId,
    "trash_batch"
);

/// Parent run identifier injected when spawning single-level sub-agent runs.
pub type ParentRunId = RunId;

/// Monotonically increasing process-local identifier for a `Bus` message envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MessageId(u64);

static NEXT_MESSAGE_ID: AtomicU64 = AtomicU64::new(1);

impl MessageId {
    /// Allocates the next globally unique process-local [`MessageId`].
    #[must_use]
    pub fn next() -> Self {
        Self(NEXT_MESSAGE_ID.fetch_add(1, Ordering::Relaxed))
    }

    /// Creates a [`MessageId`] from a raw `u64` value.
    #[must_use]
    pub const fn from_raw(value: u64) -> Self {
        Self(value)
    }

    /// Returns the raw numeric identifier.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

impl fmt::Display for MessageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "msg-{}", self.0)
    }
}

/// One-based step ordinal within a single run (`1..=max_steps`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StepIndex(NonZeroU32);

impl StepIndex {
    /// The first step index (`1`).
    pub const FIRST: Self = Self(NonZeroU32::MIN);

    /// Creates a validated [`StepIndex`] from a `u32` (`>= 1`).
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolIdError::ZeroStepIndex`] when `value == 0`.
    pub fn new(value: u32) -> Result<Self, ProtocolIdError> {
        NonZeroU32::new(value)
            .map(Self)
            .ok_or(ProtocolIdError::ZeroStepIndex)
    }

    /// Returns the underlying `u32` value.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0.get()
    }

    /// Returns the next consecutive [`StepIndex`], or `None` on overflow.
    #[must_use]
    pub fn next(self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }
}

impl fmt::Display for StepIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<NonZeroU32> for StepIndex {
    fn from(value: NonZeroU32) -> Self {
        Self(value)
    }
}

impl TryFrom<u32> for StepIndex {
    type Error = ProtocolIdError;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

/// Sensitive credential wrapper whose [`fmt::Debug`] output is always redacted.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(Arc<str>);

impl SecretString {
    /// Wraps a sensitive secret string value.
    #[must_use]
    pub fn new(secret: impl AsRef<str>) -> Self {
        Self(Arc::from(secret.as_ref()))
    }

    /// Exposes the underlying secret slice for authorized transport authentication.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString(\"***\")")
    }
}
