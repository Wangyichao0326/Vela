//! Builtin command registry driving `/` completion, execution, and `Ctrl+K` palette.

mod builtins;

use crate::state::store::SessionActivity;

pub use builtins::BUILTIN_COMMANDS;

/// Canonical strongly-typed identifier for builtin slash/palette commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandId {
    /// `/model` (`/m`) — open model picker or switch model/profile by argument.
    Model,
    /// `/provider` — open provider management.
    Provider,
    /// `/session` (`/s`) — open session sidebar or switch/filter session.
    Session,
    /// `/new` (`/n`) — open blank welcome screen or create named session.
    New,
    /// `/policy` — choose or set the permission mode.
    Policy,
    /// Browse available skills.
    Skills,
    /// Inspect MCP connections and tools.
    Mcp,
    /// `/reload` — parallel hot-reload of `core.toml` and `tui.toml`.
    Reload,
    /// `/language` (`/lang`) — cycle or set the UI language (`en` / `zh`).
    Language,
    /// `/mouse` — toggle or set terminal mouse capture.
    Mouse,
    /// `/help` (`/?`) — open read-only command and keybinding reference modal.
    Help,
    /// `/quit` (`/exit`, `/q`) — initiate graceful shutdown.
    Quit,
}

/// Origin category for command specs (extensible for future custom commands).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandSource {
    /// Compiled-in phase 1 command.
    Builtin,
}

/// Execution policy across session activity states (`commands.md §4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandAvailability {
    /// Executable in both `Welcome`/`Idle` and `Busy` (`AgentRunning` / `InlineShellRunning`).
    AlwaysWhenUnlocked,
    /// Executable only in `Welcome` or `Idle`; rejected with toast when session is busy.
    IdleOnly,
}

/// Single metadata record shared by `/` completion, `/` dispatch, and `Ctrl+K` palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    /// Canonical identifier.
    pub id: CommandId,
    /// Primary name without leading `/` (e.g. `"model"`).
    pub name: &'static str,
    /// Alias names without leading `/` (e.g. `&["m"]`).
    pub aliases: &'static [&'static str],
    /// Localized description shared by completion, command palette, and help.
    pub description_key: &'static str,
    /// Optional argument syntax for this command.
    pub args_hint: Option<&'static str>,
    /// Equivalent keybinding hint if one exists.
    pub shortcut_hint: Option<&'static str>,
    /// Execution policy under busy session states.
    pub availability: CommandAvailability,
    /// Source tag.
    pub source: CommandSource,
}

impl CommandSpec {
    /// Returns `true` if `activity` allows executing this command immediately.
    #[must_use]
    pub const fn is_allowed_in(&self, activity: &SessionActivity) -> bool {
        match activity {
            SessionActivity::WaitingApproval { .. } => false,
            SessionActivity::Idle => true,
            SessionActivity::AgentRunning { .. } | SessionActivity::InlineShellRunning { .. } => {
                matches!(self.availability, CommandAvailability::AlwaysWhenUnlocked)
            }
        }
    }

    /// Returns `true` if `query` matches command name, alias, or description (case-insensitive).
    #[must_use]
    pub fn matches_query(&self, query: &str) -> bool {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return true;
        }
        let needle = trimmed.to_ascii_lowercase();
        self.name.contains(&needle)
            || self.aliases.iter().any(|alias| alias.contains(&needle))
            || [
                crate::config::UiLanguage::English,
                crate::config::UiLanguage::Chinese,
            ]
            .into_iter()
            .any(|language| {
                crate::i18n::text(language, self.description_key)
                    .to_ascii_lowercase()
                    .contains(&needle)
            })
    }
}

/// Parsed slash command invocation extracted from composer text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSlashCommand<'a> {
    /// Matched command specification.
    pub spec: &'static CommandSpec,
    /// Raw trailing argument slice after the command token, if non-empty.
    pub args: Option<&'a str>,
}

/// Result of classifying submitted composer text against [`CommandRegistry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashParseOutcome<'a> {
    /// Recognized command and optional arguments.
    Command(ParsedSlashCommand<'a>),
    /// Input looked like a slash command (`/foo`) but matched no registered name/alias.
    UnknownCommand {
        /// Unknown command name without leading `/`.
        name: &'a str,
    },
    /// Input should pass through as a normal LLM prompt (e.g. `/etc/hosts`, multiline, pasted).
    PassThroughPrompt,
}

/// Read-only registry holding all built-in commands.
#[derive(Debug, Clone, Copy, Default)]
pub struct CommandRegistry;

impl CommandRegistry {
    /// Creates a registry backed by the built-in phase 1 command table.
    #[must_use]
    pub const fn builtin() -> Self {
        Self
    }

    /// Returns all registered command specifications in display order.
    #[must_use]
    pub const fn specs(&self) -> &'static [CommandSpec] {
        BUILTIN_COMMANDS
    }

    /// Looks up a command specification by [`CommandId`].
    #[must_use]
    pub fn find_by_id(&self, id: CommandId) -> Option<&'static CommandSpec> {
        BUILTIN_COMMANDS.iter().find(|spec| spec.id == id)
    }

    /// Looks up a command specification by primary name or alias (without leading `/`).
    #[must_use]
    pub fn find_by_name(&self, name: &str) -> Option<&'static CommandSpec> {
        let lower = name.to_ascii_lowercase();
        BUILTIN_COMMANDS
            .iter()
            .find(|spec| spec.name == lower || spec.aliases.contains(&lower.as_str()))
    }

    /// Filters commands matching `query` for `/` completion or `Ctrl+K` palette.
    #[must_use]
    pub fn filter(&self, query: &str) -> Vec<&'static CommandSpec> {
        BUILTIN_COMMANDS
            .iter()
            .filter(|spec| spec.matches_query(query))
            .collect()
    }

    /// Parses single-line manual input with leading `/` while avoiding false positives on Unix paths.
    #[must_use]
    pub fn parse_submission<'a>(
        &self,
        raw: &'a str,
        slash_suppressed_by_paste: bool,
    ) -> SlashParseOutcome<'a> {
        if slash_suppressed_by_paste || !raw.starts_with('/') || raw.contains('\n') {
            return SlashParseOutcome::PassThroughPrompt;
        }
        let body = raw[1..].trim_start();
        if body.is_empty() {
            return SlashParseOutcome::UnknownCommand { name: "" };
        }
        let (token, rest) = match body.split_once(char::is_whitespace) {
            Some((head, tail)) => (head, Some(tail.trim()).filter(|s| !s.is_empty())),
            None => (body, None),
        };
        if token.contains('/') {
            return SlashParseOutcome::PassThroughPrompt;
        }
        match self.find_by_name(token) {
            Some(spec) => SlashParseOutcome::Command(ParsedSlashCommand { spec, args: rest }),
            None => SlashParseOutcome::UnknownCommand { name: token },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_registry_contains_twelve_commands_and_parses_paths_safely() {
        let reg = CommandRegistry::builtin();
        assert_eq!(reg.specs().len(), 12);
        assert_eq!(
            reg.parse_submission("/shell", false),
            SlashParseOutcome::UnknownCommand { name: "shell" }
        );

        assert_eq!(
            reg.parse_submission("/m anthropic/claude", false),
            SlashParseOutcome::Command(ParsedSlashCommand {
                spec: &BUILTIN_COMMANDS[0],
                args: Some("anthropic/claude"),
            })
        );
        assert_eq!(
            reg.parse_submission("/etc/hosts", false),
            SlashParseOutcome::PassThroughPrompt
        );
        assert_eq!(
            reg.parse_submission("/model", true),
            SlashParseOutcome::PassThroughPrompt
        );
        assert_eq!(
            reg.parse_submission("/clear", false),
            SlashParseOutcome::UnknownCommand { name: "clear" }
        );
    }
}
