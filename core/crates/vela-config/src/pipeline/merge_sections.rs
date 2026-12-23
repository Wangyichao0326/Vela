//! Field-level merge helpers for `context`, `session`, `gateway`, and `extensions` sections.

use std::collections::BTreeMap;

use vela_protocol::contracts::config::ContextConfig;

use super::raw::{
    RawContextConfig, RawExtensionsConfig, RawGatewayConfig, RawMcpServerConfig, RawSessionConfig,
};
use crate::state::{ExtensionsConfig, GatewayConfig, McpServerConfig, SessionConfig};

pub(crate) fn merge_context(target: &mut ContextConfig, raw: &RawContextConfig) {
    if let Some(val) = raw.mask_watermark_ratio {
        target.mask_watermark_ratio = val;
    }
    if let Some(val) = raw.compact_watermark_ratio {
        target.compact_watermark_ratio = val;
    }
    if let Some(val) = raw.protected_recent_steps_mask {
        target.protected_recent_steps_mask = val;
    }
    if let Some(val) = raw.protected_recent_steps_compact {
        target.protected_recent_steps_compact = val;
    }
    if let Some(val) = raw.max_cached_sessions {
        target.max_cached_sessions = val;
    }
}

pub(crate) fn merge_session(target: &mut SessionConfig, raw: RawSessionConfig) {
    if let Some(backend) = raw.backend {
        target.backend = backend.0;
    }
    if let Some(data_dir) = raw.data_dir {
        target.data_dir = Some(data_dir);
    }
    if let Some(sync_mode) = raw.sqlite_synchronous {
        target.sqlite_synchronous = sync_mode.0;
    }
}

pub(crate) fn merge_gateway(target: &mut GatewayConfig, raw: RawGatewayConfig) {
    if let Some(addr) = raw.ws_bind_addr {
        target.ws_bind_addr = addr;
    }
    if let Some(max_bytes) = raw.max_frame_bytes {
        target.max_frame_bytes = max_bytes;
    }
    if let Some(cap) = raw.connection_queue_capacity {
        target.connection_queue_capacity = cap;
    }
}

pub(crate) fn merge_extensions(target: &mut ExtensionsConfig, raw: RawExtensionsConfig) {
    if let Some(val) = raw.default_tool_timeout_ms {
        target.default_tool_timeout_ms = val;
    }
    if let Some(val) = raw.max_tool_timeout_ms {
        target.max_tool_timeout_ms = val;
    }
    if let Some(dirs) = raw.skill_dirs {
        target.skill_dirs = dirs;
    }
    if let Some(servers) = raw.mcp_servers {
        for (name, server) in servers {
            merge_mcp_server(target, name, server);
        }
    }
}

fn merge_mcp_server(target: &mut ExtensionsConfig, name: String, raw: RawMcpServerConfig) {
    let entry = target
        .mcp_servers
        .entry(name)
        .or_insert_with(|| McpServerConfig {
            url: None,
            bearer_token_env: None,
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            timeout_ms: None,
            enabled: true,
        });
    entry.url = raw.url;
    entry.bearer_token_env = raw.bearer_token_env;
    if let Some(command) = raw.command {
        entry.command = command;
    }
    if let Some(args) = raw.args {
        entry.args = args;
    }
    if let Some(env) = raw.env {
        entry.env.extend(env);
    }
    if let Some(timeout_ms) = raw.timeout_ms {
        entry.timeout_ms = Some(timeout_ms);
    }
    if let Some(enabled) = raw.enabled {
        entry.enabled = enabled;
    }
}
