//! Boundary protocol translation (`v1` JSON DTOs, typed internal frames, and error mapping).

pub(crate) mod encode;
pub(crate) mod error;
pub(crate) mod translate;
pub(crate) mod v1;

pub use encode::{encode_v1_event, encode_v1_response};
pub use error::{GatewayError, GatewayErrorCode};
pub use translate::{
    GatewayEventKind, GatewayRequest, GatewayResult, OutboundEvent, OutboundResponse,
    SessionSnapshot, decode_v1_request,
};
pub use v1::{ClientRequest, ExternalTrace, PROTOCOL_VERSION_V1, ServerEvent, ServerResponse};
