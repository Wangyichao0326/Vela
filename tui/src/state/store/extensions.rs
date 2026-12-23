//! Non-sensitive data shared by the extension pickers and skill completion.

use std::sync::Arc;
use vela_core::McpServerState;
use vela_protocol::contracts::config::SkillSummary;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Current extension picker page.
pub enum Section {
    /// Local and project skills.
    Skills,
    /// Local invalid or shadowed skills.
    Diagnostics,
    /// Skill sources and controls.
    SkillInfo,
    /// Configured MCP servers.
    Servers,
    /// Available MCP tools.
    Tools,
    /// MCP resource references.
    Resources,
    /// MCP prompt templates.
    Prompts,
    /// Waiting for a requested draft.
    Rendering,
    /// Service diagnostics.
    Health,
}

/// Item shown in an extension list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Stable name used for selection.
    pub name: String,
    /// Human-readable description.
    pub description: String,
    /// The connection status for a server entry.
    pub status: Option<McpServerState>,
    /// Preformatted reference or prompt command, separate from the display label.
    pub insert: Option<String>,
}

/// A snapshot of the active profile's extensions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    /// Available skill metadata in catalog order, sorted by name.
    pub skills: Arc<[Entry]>,
    /// Read-only skill diagnostics.
    pub diagnostics: Arc<[Entry]>,
    /// Local skill details including disabled names.
    pub skill_details: Arc<[Entry]>,
    /// Available tool names and descriptions.
    pub tools: Arc<[Entry]>,
    /// Configured servers and their current status.
    pub servers: Arc<[Entry]>,
    /// Current explicitly requested MCP content.
    pub content: Arc<[Entry]>,
    /// Latest MCP diagnostics.
    pub health: Arc<[Entry]>,
}

impl From<SkillSummary> for Entry {
    fn from(value: SkillSummary) -> Self {
        Self {
            name: value.name,
            description: value.description,
            status: None,
            insert: None,
        }
    }
}

impl Catalog {
    /// Filter entries by all query terms.
    pub fn matches<'a>(&'a self, section: Section, query: &str) -> impl Iterator<Item = &'a Entry> {
        let rows = match section {
            Section::Health => &self.health,
            Section::Resources | Section::Prompts | Section::Rendering => &self.content,
            Section::Servers => &self.servers,
            Section::Tools => &self.tools,
            Section::Skills => &self.skills,
            Section::SkillInfo => &self.skill_details,
            Section::Diagnostics => &self.diagnostics,
        };
        let terms: Vec<_> = query.split_whitespace().map(str::to_lowercase).collect();
        rows.iter().filter(move |row| {
            terms.is_empty() || {
                let text = format!("{} {}", row.name, row.description).to_lowercase();
                terms.iter().all(|term| text.contains(term))
            }
        })
    }
}
