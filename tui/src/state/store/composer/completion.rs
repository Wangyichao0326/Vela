//! Inline command and file completion popup state types.

use std::ops::Range;

use crate::state::commands::CommandId;

/// Default maximum number of visible rows in the inline completion popup (2 above, 1 centered, 2 below).
pub const MAX_COMPLETION_VISIBLE: usize = 5;

/// Trigger mode for the inline completion popup anchored above the divider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionTrigger {
    /// Leading `/` command completion.
    Slash,
    /// Inline `@` workspace file reference completion starting at `anchor_byte`.
    AtFile {
        /// Byte offset of the `@` character inside `TextBuffer`.
        anchor_byte: usize,
    },
    /// Choose a same-named file to open without editing the draft.
    OpenFile {
        /// The session workspace in which the candidates were found.
        root: std::path::PathBuf,
    },
    /// Skill name at the cursor.
    Skill {
        /// Full range including the dollar sign.
        range: Range<usize>,
    },
    /// Inline shell word completion.
    Shell {
        /// Full byte range of the word being completed.
        range: Range<usize>,
    },
}

/// Candidate entry rendered inside [`CompletionState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionItem {
    /// Builtin slash command candidate.
    SlashCommand {
        /// Canonical command identifier.
        id: CommandId,
        /// Primary command name (without `/`).
        name: &'static str,
        /// Whether accepting the command should leave a space for an argument.
        args_hint: Option<&'static str>,
        /// Message ID for the command description.
        description_key: &'static str,
    },
    /// Skill reference and single-line summary.
    Skill {
        /// Unprefixed name.
        name: String,
        /// Text shown in the completion menu.
        label: String,
    },
    /// Workspace file or directory candidate for `@` completion or a timeline link.
    FilePath {
        /// Workspace-relative display path.
        relative_path: String,
        /// Whether this entry is a directory.
        is_dir: bool,
    },
    /// Shell command, argument, or filesystem path candidate.
    ShellWord {
        /// Unquoted candidate shown in the menu.
        word: String,
        /// Candidate escaped for the inline shell.
        replacement: String,
        /// Whether accepting the item should advance to the next shell word.
        append_space: bool,
    },
}

/// Active state of the inline completion bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionState {
    /// Trigger origin.
    pub trigger: CompletionTrigger,
    /// Current filter query following `/` or `@`.
    pub query: String,
    /// Filtered candidate list.
    pub items: Vec<CompletionItem>,
    /// Currently highlighted candidate index.
    pub selected: usize,
    /// First visible candidate index inside the bounded viewport window.
    pub scroll_offset: usize,
}

impl CompletionState {
    /// True for a timeline link whose selection opens a file instead of editing input.
    #[must_use]
    pub const fn is_file_picker(&self) -> bool {
        matches!(self.trigger, CompletionTrigger::OpenFile { .. })
    }

    /// Computes the window anchor index (`0` when all items fit, or top circular index when centered).
    #[must_use]
    pub const fn visible_start(&self, max_vis: usize) -> usize {
        compute_visible_start(self.items.len(), self.selected, max_vis)
    }

    /// Updates [`Self::scroll_offset`] to match [`Self::selected`] under `max_vis`.
    pub fn ensure_selected_visible(&mut self, max_vis: usize) {
        self.scroll_offset = self.visible_start(max_vis);
    }

    /// Rotates/scrolls the completion selection by `delta` lines while keeping it centered when overflowing.
    pub fn scroll_by(&mut self, delta: i16, max_vis: usize) {
        let len = self.items.len();
        if len == 0 || max_vis == 0 {
            self.selected = 0;
            self.scroll_offset = 0;
            return;
        }
        if len <= max_vis {
            self.scroll_offset = 0;
            self.selected = if delta < 0 {
                self.selected.saturating_sub(delta.unsigned_abs() as usize)
            } else {
                self.selected
                    .saturating_add(usize::try_from(delta).unwrap_or(0))
                    .min(len.saturating_sub(1))
            };
            return;
        }

        let step = delta.unsigned_abs() as usize % len;
        self.selected = if delta < 0 {
            (self.selected + len - step) % len
        } else {
            (self.selected + step) % len
        };
        self.scroll_offset = self.visible_start(max_vis);
    }
}

const fn compute_visible_start(len: usize, selected: usize, max_vis: usize) -> usize {
    if len == 0 || max_vis == 0 || len <= max_vis {
        return 0;
    }
    let selected_clamped = if selected >= len { len - 1 } else { selected };
    let center_slot = max_vis / 2;
    (selected_clamped + len - center_slot) % len
}
