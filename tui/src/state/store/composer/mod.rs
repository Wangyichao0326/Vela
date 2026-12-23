//! Composer input buffer, stashed approval draft, completion, and history slice.

mod buffer;
mod completion;
mod file_index;
mod file_reference;

use std::collections::VecDeque;

pub use buffer::{ComposerMode, LARGE_PASTE_CHAR_THRESHOLD, TextBuffer};
pub use completion::{CompletionItem, CompletionState, CompletionTrigger, MAX_COMPLETION_VISIBLE};
pub use file_index::{FILE_INDEX_TTL, WorkingDirectoryFileIndex};
pub(crate) use file_reference::{
    decode_file_prefix, escaped_reference, file_reference_escape, file_reference_ranges,
};

/// Maximum number of submitted prompts/commands retained in local input history.
pub const DEFAULT_INPUT_HISTORY_CAPACITY: usize = 200;

/// Bounded local history of submitted prompts and `!cmd` lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputHistory {
    entries: VecDeque<String>,
    capacity: usize,
    cursor: Option<usize>,
    draft_before_recall: Option<String>,
}

impl Default for InputHistory {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_INPUT_HISTORY_CAPACITY)
    }
}

impl InputHistory {
    /// Creates an [`InputHistory`] bounded to `capacity` entries.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            capacity,
            cursor: None,
            draft_before_recall: None,
        }
    }

    /// Returns all stored history entries from oldest to newest.
    #[must_use]
    pub fn entries(&self) -> &VecDeque<String> {
        &self.entries
    }

    /// Records a submitted line (ignoring empty lines and consecutive duplicates).
    pub fn push(&mut self, line: String) {
        self.cursor = None;
        self.draft_before_recall = None;
        if line.trim().is_empty() || self.capacity == 0 {
            return;
        }
        if self.entries.back().is_some_and(|last| last == &line) {
            return;
        }
        while self.entries.len() >= self.capacity {
            let _ = self.entries.pop_front();
        }
        self.entries.push_back(line);
    }

    /// Resets active history recall navigation without altering stored entries.
    pub fn reset_recall(&mut self) {
        self.cursor = None;
        self.draft_before_recall = None;
    }

    /// Returns `true` while `current_text` still holds the entry the recall cursor points at.
    ///
    /// History browsing stays live only until the recalled line is edited, so the first
    /// keystroke hands `Up`/`Down` back to in-draft cursor movement.
    #[must_use]
    pub fn is_browsing(&self, current_text: &str) -> bool {
        self.cursor
            .and_then(|idx| self.entries.get(idx))
            .is_some_and(|entry| entry == current_text)
    }

    /// Moves backward toward older entries, saving the current draft on first step.
    #[must_use]
    pub fn recall_prev(&mut self, current_text: &str) -> Option<String> {
        if self.entries.is_empty() {
            return None;
        }
        let next_idx = match self.cursor {
            None => {
                self.draft_before_recall = Some(current_text.to_owned());
                self.entries.len() - 1
            }
            Some(0) => return None,
            Some(idx) => idx - 1,
        };
        self.cursor = Some(next_idx);
        self.entries.get(next_idx).cloned()
    }

    /// Moves forward toward newer entries, restoring the original draft past the end.
    #[must_use]
    pub fn recall_next(&mut self) -> Option<String> {
        let idx = self.cursor?;
        if idx + 1 < self.entries.len() {
            let next_idx = idx + 1;
            self.cursor = Some(next_idx);
            self.entries.get(next_idx).cloned()
        } else {
            self.cursor = None;
            self.draft_before_recall.take()
        }
    }
}

/// Composer input, stashed approval draft, completion, and history slice (`Store.composer`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComposerSlice {
    /// Primary multiline composer buffer.
    pub buffer: TextBuffer,
    /// Draft stashed while `SessionActivity::WaitingApproval` locks the composer.
    pub stashed_draft: Option<TextBuffer>,
    /// Active inline completion popup.
    pub completion: Option<CompletionState>,
    /// Cached workspace file index feeding `@` completion without per-keystroke walks.
    pub file_index: WorkingDirectoryFileIndex,
    /// Local submitted input history.
    pub history: InputHistory,
}

impl ComposerSlice {
    /// Stashes the current composer buffer when entering `WaitingApproval`.
    pub fn stash_for_approval(&mut self) {
        if self.stashed_draft.is_none() && !self.buffer.is_empty() {
            self.stashed_draft = Some(self.buffer.take());
        }
        self.completion = None;
    }

    /// Restores any previously stashed draft after exiting `WaitingApproval`.
    pub fn restore_after_approval(&mut self) {
        if let Some(draft) = self.stashed_draft.take()
            && self.buffer.is_empty()
        {
            self.buffer = draft;
        }
    }
}
