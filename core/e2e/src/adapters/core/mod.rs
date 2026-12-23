//! Test access to the public Vela Core facade.

mod client;
mod host;

pub(crate) use host::{CoreHost, resident_bytes};

pub use client::{
    ClientError, ClientReply, ConnectionEnd, EventCursor, EventFilter, EventKind, EventMatch,
    EventWait, ObservedEvent, RequestInfo, RequestOperation, RunOutput, TestClient,
};
