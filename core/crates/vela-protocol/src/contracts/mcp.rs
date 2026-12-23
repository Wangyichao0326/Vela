//! User-authorized MCP service configuration.
use crate::Command;
use std::collections::BTreeMap;

/// Static configuration for a single external MCP server extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerConfig {
    /// Streamable HTTP endpoint, mutually exclusive with a local executable.
    pub url: Option<String>,
    /// Name of a process environment variable holding an HTTP bearer token.
    pub bearer_token_env: Option<String>,
    /// Executable command used to spawn the MCP server.
    pub command: String,
    /// Command-line arguments passed to the MCP executable.
    pub args: Vec<String>,
    /// Extra environment variables injected when spawning the server.
    pub env: BTreeMap<String, String>,
    /// Optional per-server tool invocation timeout override in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Whether this server is enabled during startup.
    pub enabled: bool,
}

/// Validated settings for the MCP runtime only.
pub struct ConfigGetMcpServers;
impl Command for ConfigGetMcpServers {
    type Reply = (u64, BTreeMap<String, McpServerConfig>);
}

/// Keep names within the model limit and reserve an unambiguous namespace for long server IDs.
#[must_use]
pub fn tool_prefix(server: &str) -> String {
    if server.len() > 36 {
        format!("mcp____{}__", digest(server))
    } else {
        format!("mcp__{server}__")
    }
}

/// Map unsupported names to deterministic aliases. Reserve the alias prefix to prevent shadowing.
#[must_use]
pub fn tool_name(server: &str, remote: &str) -> String {
    let prefix = tool_prefix(server);
    if prefix.len() + remote.len() <= 64
        && !remote.starts_with("vmap_")
        && !matches!(
            remote,
            "vela_read_resource" | "vela_list_resources" | "vela_get_prompt"
        )
        && remote
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return format!("{prefix}{remote}");
    }
    format!("{prefix}vmap_{}", digest(remote))
}

fn digest(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(text.as_bytes());
    format!("{hash:x}")[..16].to_owned()
}

/// On-demand requests from the user-facing MCP browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Browse {
    /// Enumerate resources without reading their contents.
    Resources,
    /// Enumerate prompt names and argument specifications.
    Prompts,
    /// Expand a prompt selected by a user.
    Render {
        /// Configured server name.
        server: String,
        /// Original MCP prompt name.
        name: String,
        /// User supplied text values.
        arguments: BTreeMap<String, String>,
    },
}

/// A resource reference or user-selectable prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// Server namespace.
    pub server: String,
    /// Resource URI or prompt name.
    pub key: String,
    /// Display text.
    pub description: String,
    /// Prompt argument names with required flags.
    pub arguments: BTreeMap<String, bool>,
}

/// Result for the local browser. Draft text is never automatically executed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Page {
    /// Available items.
    pub items: Vec<Item>,
    /// Unavailable services when other servers succeeded.
    pub failed: Vec<String>,
    /// Expanded prompt for review.
    pub draft: Option<String>,
}

/// Management query scoped to the current profile.
pub struct McpBrowse {
    /// User-requested operation.
    pub request: Browse,
    /// Effective profile restrictions.
    pub filter: crate::ToolFilter,
}
impl Command for McpBrowse {
    type Reply = Result<Page, &'static str>;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aliases_stay_in_namespace_and_cannot_shadow_literal_names() {
        assert_eq!(tool_name("docs", "read"), "mcp__docs__read");
        let alias = tool_name("docs", "docs.read");
        assert_ne!(alias, tool_name("docs", &alias[11..]));
        assert_ne!(alias, tool_name("docs", "docs-read"));
        assert!(tool_name(&"s".repeat(56), &"x".repeat(128)).len() <= 64);
    }
}
