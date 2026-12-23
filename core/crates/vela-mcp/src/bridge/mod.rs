//! MCP server connection supervision, protocol client, tool catalog sync, and content browsing.

pub(crate) mod client;
pub(crate) mod content;
pub(crate) mod lifecycle;
pub(crate) mod supervisor;
pub(crate) mod tools;

use std::collections::BTreeMap;
use std::sync::Arc;

use rmcp::{Peer, RoleClient};
use tokio::sync::RwLock;
use vela_bus::BusHandle;
use vela_protocol::contracts::mcp::McpServerConfig;
use vela_protocol::{BusError, Opcode};

pub use lifecycle::{ServerState, Status};

pub(crate) type Routes = Arc<RwLock<BTreeMap<String, content::Target>>>;

#[derive(Clone)]
pub(crate) struct Connection {
    pub(crate) prefix: String,
    pub(crate) peer: Peer<RoleClient>,
    pub(crate) names: Routes,
}

pub(crate) type Servers = Arc<RwLock<BTreeMap<String, Connection>>>;
pub(crate) type Settings = BTreeMap<String, McpServerConfig>;

#[derive(Clone)]
pub(crate) struct Bridge {
    pub(crate) bus: BusHandle,
    pub(crate) opcode: Opcode,
    pub(crate) peers: Servers,
}

pub(crate) fn closed() -> BusError {
    BusError::MailboxClosed {
        target: "plugin.mcp".into(),
    }
}
