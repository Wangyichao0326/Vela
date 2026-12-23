//! `VelaInbound` (`CoreResponse` / `CoreEvent`) and `ManagementEvent` reducers.

mod events;
pub(super) mod management;
mod presets;
mod reply;
mod shared_sessions;

pub(super) use events::handle_core_event;
pub(super) use management::handle_management;
pub(super) use reply::handle_core_response;
