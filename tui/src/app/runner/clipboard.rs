//! Host clipboard transport. Keep the native owner alive between copies on Linux.

use std::io::{self, Write};

use crossterm::{Command, clipboard::CopyToClipboard};
use unicode_segmentation::UnicodeSegmentation;

use crate::config::ClipboardBackend;
use crate::state::ClipboardResult;

#[derive(Default)]
pub(super) struct ClipboardService {
    native: Option<arboard::Clipboard>,
}

impl ClipboardService {
    pub fn copy(&mut self, text: &str, backend: ClipboardBackend) -> ClipboardResult {
        if use_native(backend) {
            let result = self.write_native(text);
            if result.is_ok() {
                return ClipboardResult::Copied(text.graphemes(true).count());
            }
            self.native = None;
            if backend == ClipboardBackend::System {
                return ClipboardResult::Failed;
            }
        }
        send_to_terminal(io::stdout().lock(), text)
    }

    fn write_native(&mut self, text: &str) -> Result<(), arboard::Error> {
        let clipboard = match self.native.as_mut() {
            Some(clipboard) => clipboard,
            None => self.native.insert(arboard::Clipboard::new()?),
        };
        clipboard.set_text(text)
    }
}

pub(super) fn use_native(backend: ClipboardBackend) -> bool {
    backend == ClipboardBackend::System
        || (backend == ClipboardBackend::Auto && !crate::path_link::is_ssh())
}

fn send_to_terminal(mut writer: impl Write, text: &str) -> ClipboardResult {
    let mut sequence = String::new();
    if CopyToClipboard::to_clipboard_from(text)
        .write_ansi(&mut sequence)
        .is_ok()
        && writer
            .write_all(sequence.as_bytes())
            .and_then(|()| writer.flush())
            .is_ok()
    {
        ClipboardResult::Sent
    } else {
        ClipboardResult::Failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc52_encodes_contents_and_reports_only_transmission() {
        let mut out = Vec::new();
        assert_eq!(send_to_terminal(&mut out, "abc"), ClipboardResult::Sent);
        assert!(out.starts_with(b"\x1b]52;c;YWJj"));
    }
}
