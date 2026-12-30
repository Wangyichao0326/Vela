//! `[input]` and `[input.keymap.*]` configuration models for `tui.toml`.

use serde::{Deserialize, Serialize};

/// Default double-click threshold in milliseconds.
pub const DEFAULT_DOUBLE_CLICK_MS: u64 = 350;
/// Default number of lines scrolled per mouse wheel notch.
pub const DEFAULT_WHEEL_SCROLL_LINES: u16 = 3;

/// Kitty keyboard enhancement protocol policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KittyProtocolMode {
    /// Probe terminal support at startup and enable when supported.
    #[default]
    Auto,
    /// Force-enable Kitty keyboard enhancement flags.
    Enable,
    /// Never enable Kitty keyboard enhancement flags.
    Disable,
}

/// Destination for copied selections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardBackend {
    /// Prefer the local clipboard, or the terminal over SSH.
    #[default]
    Auto,
    /// Use the system clipboard of the machine running Vela.
    System,
    /// Ask the terminal host to copy via OSC 52.
    Osc52,
}

/// Modifier for a left click on a local file or directory link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathLinkModifier {
    /// Control, the default on Windows and Linux.
    #[cfg_attr(not(target_os = "macos"), default)]
    Ctrl,
    /// Alt/Option. Terminals keep Option for themselves on macOS: iTerm2 uses it to
    /// bypass mouse reporting and Terminal.app to move the cursor.
    Alt,
    /// Shift, the default on macOS: every keyboard has it and iTerm2 forwards it.
    #[cfg_attr(target_os = "macos", default)]
    Shift,
    /// Disable path links.
    Off,
}

/// Top-level `[input]` configuration section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InputConfig {
    /// Whether terminal mouse capture is enabled.
    pub mouse_enabled: bool,
    /// Modified left click used to open paths in the timeline.
    pub path_link_modifier: PathLinkModifier,
    /// Copy nonempty mouse selections on release.
    pub copy_on_select: bool,
    /// Clipboard transport.
    pub clipboard_backend: ClipboardBackend,
    /// Maximum interval in milliseconds between clicks to recognize a double click.
    pub double_click_ms: u64,
    /// Lines to scroll per mouse wheel tick.
    pub wheel_scroll_lines: u16,
    /// Kitty keyboard enhancement protocol handling.
    pub kitty_keyboard_protocol: KittyProtocolMode,
    /// Per-scope keybinding overrides.
    pub keymap: KeymapConfig,
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            mouse_enabled: true,
            path_link_modifier: PathLinkModifier::default(),
            copy_on_select: true,
            clipboard_backend: ClipboardBackend::Auto,
            double_click_ms: DEFAULT_DOUBLE_CLICK_MS,
            wheel_scroll_lines: DEFAULT_WHEEL_SCROLL_LINES,
            kitty_keyboard_protocol: KittyProtocolMode::Auto,
            keymap: KeymapConfig::default(),
        }
    }
}

/// Per-scope keybinding override tables under `[input.keymap]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeymapConfig {
    /// Global shortcut overrides.
    pub global: GlobalKeymapConfig,
    /// Composer shortcut overrides.
    pub composer: ComposerKeymapConfig,
    /// Inline completion shortcut overrides.
    pub completion: CompletionKeymapConfig,
    /// Approval prompt shortcut overrides.
    pub approval: ApprovalKeymapConfig,
    /// Paused queue confirmation shortcut overrides.
    pub queue_paused: QueuePausedKeymapConfig,
    /// Modal overlay shortcut overrides.
    pub overlay: OverlayKeymapConfig,
    /// Session sidebar shortcut overrides.
    pub sidebar: SidebarKeymapConfig,
    /// Main timeline shortcut overrides.
    pub timeline: TimelineKeymapConfig,
}

/// `[input.keymap.global]` overrides (`None` inherits built-in defaults).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GlobalKeymapConfig {
    /// Interrupt active task or quit when idle.
    pub interrupt_or_quit: Option<Vec<String>>,
    /// Fallback cancel/dismiss action.
    pub cancel_or_dismiss: Option<Vec<String>>,
    /// Toggle left session sidebar.
    pub toggle_sidebar: Option<Vec<String>>,
    /// Open centered command palette.
    pub open_command_palette: Option<Vec<String>>,
    /// Cycle local policy mode.
    pub cycle_policy_mode: Option<Vec<String>>,
    /// Force a full terminal clear and redraw.
    pub redraw_screen: Option<Vec<String>>,
}

/// `[input.keymap.composer]` overrides (`None` inherits built-in defaults).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ComposerKeymapConfig {
    /// Paste local images, file references, or text.
    pub paste: Option<Vec<String>>,
    /// Clear the entire draft without submitting it.
    pub clear: Option<Vec<String>>,
    /// Submit composer text.
    pub submit: Option<Vec<String>>,
    /// Insert newline without submitting.
    pub newline: Option<Vec<String>>,
    /// Delete word backwards.
    pub delete_word_back: Option<Vec<String>>,
    /// Move cursor left by one word.
    pub move_word_left: Option<Vec<String>>,
    /// Move cursor right by one word.
    pub move_word_right: Option<Vec<String>>,
    /// Move cursor to start of line.
    pub move_line_start: Option<Vec<String>>,
    /// Move cursor to end of line.
    pub move_line_end: Option<Vec<String>>,
}

/// `[input.keymap.completion]` overrides (`None` inherits built-in defaults).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompletionKeymapConfig {
    /// Select previous completion item.
    pub select_prev: Option<Vec<String>>,
    /// Select next completion item.
    pub select_next: Option<Vec<String>>,
    /// Accept highlighted completion item.
    pub accept: Option<Vec<String>>,
    /// Dismiss completion popup.
    pub dismiss: Option<Vec<String>>,
}

/// `[input.keymap.approval]` overrides (`None` inherits built-in defaults).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ApprovalKeymapConfig {
    /// Allow tool execution once.
    pub allow_once: Option<Vec<String>>,
    /// Deny tool execution.
    pub deny: Option<Vec<String>>,
    /// Allow for the session when scopes exist.
    pub allow_for_session: Option<Vec<String>>,
    /// Enter inline deny-with-reason input mode.
    pub deny_with_note: Option<Vec<String>>,
    /// Inspect approval details/diff.
    pub inspect_detail: Option<Vec<String>>,
    /// Move focus to the previous approval action.
    pub select_prev: Option<Vec<String>>,
    /// Move focus to the next approval action.
    pub select_next: Option<Vec<String>>,
    /// Confirm the currently focused approval action.
    pub confirm: Option<Vec<String>>,
}

/// `[input.keymap.queue_paused]` overrides (`None` inherits built-in defaults).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QueuePausedKeymapConfig {
    /// Resume executing paused turns.
    pub resume: Option<Vec<String>>,
    /// Clear paused turns.
    pub clear: Option<Vec<String>>,
}

/// `[input.keymap.overlay]` overrides (`None` inherits built-in defaults).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayKeymapConfig {
    /// Close active overlay.
    pub close: Option<Vec<String>>,
    /// Select previous item in picker overlays.
    pub select_prev: Option<Vec<String>>,
    /// Select next item in picker overlays.
    pub select_next: Option<Vec<String>>,
    /// Scroll up in viewer overlays.
    pub scroll_up: Option<Vec<String>>,
    /// Scroll down in viewer overlays.
    pub scroll_down: Option<Vec<String>>,
    /// Page up inside overlays.
    pub page_up: Option<Vec<String>>,
    /// Page down inside overlays.
    pub page_down: Option<Vec<String>>,
    /// Confirm highlighted item in picker overlays.
    pub confirm: Option<Vec<String>>,
}

/// `[input.keymap.sidebar]` overrides (`None` inherits built-in defaults).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SidebarKeymapConfig {
    /// Select previous session row.
    pub select_prev: Option<Vec<String>>,
    /// Select next session row.
    pub select_next: Option<Vec<String>>,
    /// Open selected session.
    pub open_session: Option<Vec<String>>,
    /// Close the sidebar and return focus to the composer.
    pub close: Option<Vec<String>>,
    /// Return focus to composer.
    pub focus_composer: Option<Vec<String>>,
    /// Toggle between the sessions and trash tabs.
    pub toggle_tab: Option<Vec<String>>,
    /// Move to trash, or prompt for permanent deletion in the trash tab.
    pub delete_selected: Option<Vec<String>>,
    /// Restore the selected trashed session.
    pub restore_selected: Option<Vec<String>>,
    /// Open the confirmation for clearing the recycle bin.
    pub empty_trash: Option<Vec<String>>,
    /// Start a new session (equivalent to `/new` without a title).
    pub new_session: Option<Vec<String>>,
}

/// `[input.keymap.timeline]` overrides (`None` inherits built-in defaults).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TimelineKeymapConfig {
    /// Scroll timeline up.
    pub scroll_up: Option<Vec<String>>,
    /// Scroll timeline down.
    pub scroll_down: Option<Vec<String>>,
    /// Page up in timeline.
    pub page_up: Option<Vec<String>>,
    /// Page down in timeline.
    pub page_down: Option<Vec<String>>,
    /// Toggle or inspect selected timeline card.
    pub toggle_or_inspect: Option<Vec<String>>,
    /// Return focus to composer.
    pub focus_composer: Option<Vec<String>>,
}
