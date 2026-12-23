//! Independent TUI configuration model (`tui.toml`) shared across `ui`, `input`, and `state`.

mod input;
mod shell;
mod ui;

use serde::{Deserialize, Serialize};

pub use input::{
    ApprovalKeymapConfig, ClipboardBackend, CompletionKeymapConfig, ComposerKeymapConfig,
    DEFAULT_DOUBLE_CLICK_MS, DEFAULT_WHEEL_SCROLL_LINES, GlobalKeymapConfig, InputConfig,
    KeymapConfig, KittyProtocolMode, OverlayKeymapConfig, PathLinkModifier,
    QueuePausedKeymapConfig, SidebarKeymapConfig, TimelineKeymapConfig,
};
pub use shell::{DEFAULT_SHELL_CARD_MAX_LINES, ShellConfig};
pub use ui::{
    DEFAULT_FPS, DEFAULT_MAX_READING_WIDTH, DEFAULT_SHELL_CARD_COLLAPSE_LINES, ReadingAlignment,
    UiConfig, UiLanguage,
};

/// Root configuration model deserialized from `tui.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TuiConfig {
    /// Rendering and visual preferences (`[ui]`).
    pub ui: UiConfig,
    /// Input capture, mouse, and keybinding overrides (`[input]`).
    pub input: InputConfig,
    /// Inline `ShellCard` retention preferences (`[shell]`).
    pub shell: ShellConfig,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_tui_toml_with_partial_overrides() {
        assert_eq!(TuiConfig::default().ui.language, UiLanguage::English);

        let raw = r#"
[ui]
fps = 120
language = "zh"
show_context_usage = true

[input]
mouse_enabled = false
path_link_modifier = "shift"
wheel_scroll_lines = 5

[input.keymap.global]
toggle_sidebar = ["alt+b"]
toggle_external_shell = ["alt+t"]

[shell]
external_mode = "suspend"
popup_width_percent = 90
shell_card_max_lines = 500
"#;
        let parsed: Result<TuiConfig, _> = toml::from_str(raw);
        let Ok(cfg) = parsed else {
            assert!(parsed.is_ok(), "tui.toml should parse");
            return;
        };

        assert_eq!(cfg.ui.fps, 120);
        assert_eq!(cfg.ui.language, UiLanguage::Chinese);
        assert!(cfg.ui.show_context_usage);
        assert_eq!(cfg.ui.max_reading_width, DEFAULT_MAX_READING_WIDTH);

        assert!(!cfg.input.mouse_enabled);
        assert_eq!(cfg.input.path_link_modifier, PathLinkModifier::Shift);
        assert_eq!(cfg.input.wheel_scroll_lines, 5);
        assert_eq!(
            cfg.input.keymap.global.toggle_sidebar,
            Some(vec!["alt+b".to_owned()])
        );

        // Obsolete external-terminal keys are ignored with other unknown keys.
        assert_eq!(cfg.shell.shell_card_max_lines, 500);
    }

    #[test]
    fn path_link_modifier_defaults_around_terminal_reserved_keys() {
        // macOS terminals keep Option for cursor movement and mouse-reporting bypass.
        let expected = if cfg!(target_os = "macos") {
            PathLinkModifier::Shift
        } else {
            PathLinkModifier::Ctrl
        };
        assert_eq!(InputConfig::default().path_link_modifier, expected);
    }
}
