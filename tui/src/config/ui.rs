//! `[ui]` configuration model for `tui.toml`.

use serde::{Deserialize, Serialize};

/// Default render loop refresh rate in frames per second.
pub const DEFAULT_FPS: u16 = 60;
/// Default maximum reading width in terminal columns for timeline markdown and code blocks.
pub const DEFAULT_MAX_READING_WIDTH: u16 = 88;
/// Default line count threshold above which a shell card collapses in the timeline.
pub const DEFAULT_SHELL_CARD_COLLAPSE_LINES: u16 = 6;

/// Language of Vela's built-in interface and CLI text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum UiLanguage {
    /// English command descriptions.
    #[default]
    #[serde(rename = "en", alias = "english")]
    English,
    /// Simplified Chinese command descriptions.
    #[serde(rename = "zh", alias = "chinese", alias = "zh-CN")]
    Chinese,
}

impl UiLanguage {
    /// Parses the supported command-line and interactive language names.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "en" | "english" => Some(Self::English),
            "zh" | "zh-cn" | "cn" | "chinese" => Some(Self::Chinese),
            _ => None,
        }
    }

    /// Returns the language code used in configuration and translation resources.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::Chinese => "zh",
        }
    }
}

/// Alignment preference for width-constrained timeline prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadingAlignment {
    /// Left-aligned within the reading width ceiling.
    Left,
    /// Centered within wider viewports.
    #[default]
    Center,
}

/// Top-level `[ui]` configuration section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// Target render loop frame rate (Hz).
    pub fps: u16,
    /// Preferred language for Vela's built-in text.
    pub language: UiLanguage,
    /// Whether continuous animations (breathing divider, transitions) are enabled.
    pub animations: bool,
    /// Whether the welcome screen pixel starfield is enabled.
    pub starfield: bool,
    /// Whether bottom-right status badge displays context token usage.
    pub show_context_usage: bool,
    /// Maximum column width for timeline text and code blocks.
    pub max_reading_width: u16,
    /// Alignment tendency for timeline reading columns.
    pub reading_alignment: ReadingAlignment,
    /// Line threshold before inline shell card previews collapse.
    pub shell_card_collapse_lines: u16,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            fps: DEFAULT_FPS,
            language: UiLanguage::English,
            animations: true,
            starfield: true,
            show_context_usage: false,
            max_reading_width: DEFAULT_MAX_READING_WIDTH,
            reading_alignment: ReadingAlignment::Center,
            shell_card_collapse_lines: DEFAULT_SHELL_CARD_COLLAPSE_LINES,
        }
    }
}
