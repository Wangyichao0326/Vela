//! RAII terminal lifecycle guard (`AlternateScreen`, raw mode, and panic restoration).

use std::io::{self, BufWriter, Stdout, Write};
use std::sync::Once;

use crossterm::cursor::{Hide, MoveRight, MoveTo, RestorePosition, SavePosition, Show};
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableFocusChange,
    PopKeyboardEnhancementFlags,
};
use crossterm::style::{
    Attribute as CrosstermAttribute, Color as CrosstermColor, Print, SetAttribute,
    SetBackgroundColor, SetForegroundColor, SetUnderlineColor,
};
use crossterm::terminal::{
    BeginSynchronizedUpdate, Clear, ClearType as CrosstermClearType, EndSynchronizedUpdate,
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use crossterm::{execute, queue};
use ratatui::Terminal;
use ratatui::backend::{Backend, ClearType, CrosstermBackend, IntoCrossterm, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Size};
use ratatui::style::{Color, Modifier};

const TERMINAL_OUTPUT_BUFFER_BYTES: usize = 128 * 1024;
const INLINE_PROMPT_ROWS: u16 = 3;

static PANIC_HOOK_ONCE: Once = Once::new();

/// Installs a one-time panic hook that restores the terminal before printing panic details.
pub fn install_panic_hook() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal_best_effort();
            prev(info);
        }));
    });
}

/// Best-effort restoration of raw mode, alternate screen, cursor visibility, and input modes.
pub fn restore_terminal_best_effort() {
    let mut stdout = io::stdout();
    let _ = execute!(stdout, EndSynchronizedUpdate);
    #[cfg(unix)]
    let _ = stdout.write_all(b"\x1b[r");
    let _ = execute!(
        stdout,
        DisableMouseCapture,
        DisableBracketedPaste,
        DisableFocusChange
    );
    let _ = execute!(stdout, PopKeyboardEnhancementFlags);
    let _ = execute!(stdout, Show, LeaveAlternateScreen);
    let _ = stdout.flush();
    let _ = disable_raw_mode();
}

/// `CrosstermBackend` wrapper that buffers frame writes, keeps the hardware cursor hidden for
/// Vela's soft cursor, and queues hardware cursor positioning into the same atomic flush.
#[derive(Debug)]
pub struct SoftCursorBackend<W: Write> {
    inner: CrosstermBackend<W>,
    in_synchronized_update: bool,
    cursor_position: Position,
    inline_prompt_row: Option<u16>,
}

impl<W: Write> SoftCursorBackend<W> {
    /// Creates a new [`SoftCursorBackend`] wrapping `writer`.
    pub const fn new(writer: W) -> Self {
        Self {
            inner: CrosstermBackend::new(writer),
            in_synchronized_update: false,
            cursor_position: Position::ORIGIN,
            inline_prompt_row: None,
        }
    }

    /// Queues DEC 2026 synchronized update begin and defers flushes until [`Self::end_synchronized`].
    pub fn begin_synchronized(&mut self) {
        self.in_synchronized_update = true;
        let _ = queue!(self.inner, BeginSynchronizedUpdate);
        if self.inline_prompt_row.is_some() {
            let _ = queue!(self.inner, SavePosition);
        }
    }

    /// Queues DEC 2026 synchronized update end and flushes all buffered frame output at once.
    pub fn end_synchronized(&mut self) {
        self.in_synchronized_update = false;
        if self.inline_prompt_row.is_some() {
            let _ = queue!(self.inner, RestorePosition);
        }
        let _ = queue!(self.inner, EndSynchronizedUpdate);
        let _ = Backend::flush(&mut self.inner);
    }
}

impl<W: Write> Backend for SoftCursorBackend<W> {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let mut fg = Color::Reset;
        let mut bg = Color::Reset;
        let mut underline_color = Color::Reset;
        let mut modifier = Modifier::empty();
        let mut last_cursor: Option<(u16, u16, bool)> = None;

        let first_prompt_row = self.inline_prompt_row.map(|row| {
            self.inner.size().map_or(row, |size| {
                row.min(size.height.saturating_sub(INLINE_PROMPT_ROWS))
            })
        });
        for (x, y, cell) in content {
            if first_prompt_row.is_some_and(|row| y >= row) {
                continue;
            }
            match last_cursor {
                Some((px, py, true)) if y == py && x == px.saturating_add(1) => {}
                Some((px, py, true)) if y == py && x > px.saturating_add(1) => {
                    queue!(self.inner, MoveRight(x - px - 1))?;
                }
                _ => {
                    queue!(self.inner, MoveTo(x, y))?;
                }
            }
            last_cursor = Some((x, y, is_single_cell_glyph(cell.symbol())));
            if cell.modifier != modifier {
                queue_modifier_diff(&mut self.inner, modifier, cell.modifier)?;
                modifier = cell.modifier;
            }
            if cell.fg != fg {
                queue!(self.inner, SetForegroundColor(cell.fg.into_crossterm()))?;
                fg = cell.fg;
            }
            if cell.bg != bg {
                queue!(self.inner, SetBackgroundColor(cell.bg.into_crossterm()))?;
                bg = cell.bg;
            }
            if cell.underline_color != underline_color {
                queue!(
                    self.inner,
                    SetUnderlineColor(cell.underline_color.into_crossterm())
                )?;
                underline_color = cell.underline_color;
            }
            queue!(self.inner, Print(cell.symbol()))?;
        }

        if fg != Color::Reset {
            queue!(self.inner, SetForegroundColor(CrosstermColor::Reset))?;
        }
        if bg != Color::Reset {
            queue!(self.inner, SetBackgroundColor(CrosstermColor::Reset))?;
        }
        if underline_color != Color::Reset {
            queue!(self.inner, SetUnderlineColor(CrosstermColor::Reset))?;
        }
        if !modifier.is_empty() {
            queue!(self.inner, SetAttribute(CrosstermAttribute::Reset))?;
        }
        Ok(())
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.inner.append_lines(n)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        // Hardware cursor stays hidden via TerminalGuard::enter/resume; avoid per-frame CSI ? 25 l.
        Ok(())
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        // Keep hardware cursor hidden so terminal cursor shapes do not obscure Vela's soft `│`.
        Ok(())
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        // Full-screen rendering owns the cursor position. Querying the terminal while
        // clearing or resizing can block on a reply, including during a synchronized frame.
        Ok(self.cursor_position)
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        let position = position.into();
        if self.inline_prompt_row.is_none() {
            queue!(self.inner, MoveTo(position.x, position.y))?;
            self.cursor_position = position;
        }
        Ok(())
    }

    fn clear(&mut self) -> io::Result<()> {
        self.clear_region(ClearType::All)
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        if self.inline_prompt_row.is_some() {
            return Ok(());
        }
        self.inner.clear_region(clear_type)
    }

    fn size(&self) -> io::Result<Size> {
        self.inner.size()
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.in_synchronized_update {
            Ok(())
        } else {
            Backend::flush(&mut self.inner)
        }
    }
}

fn is_single_cell_glyph(sym: &str) -> bool {
    let mut chars = sym.chars();
    let Some(ch) = chars.next() else {
        return false;
    };
    if chars.next().is_some() {
        return false;
    }
    ch.is_ascii_graphic() || ch == ' ' || matches!(ch, '·' | '∙' | '\u{2800}'..='\u{28FF}')
}

fn queue_modifier_diff(w: &mut impl Write, from: Modifier, to: Modifier) -> io::Result<()> {
    const SINGLE_FLAGS: &[(Modifier, CrosstermAttribute, CrosstermAttribute)] = &[
        (
            Modifier::REVERSED,
            CrosstermAttribute::Reverse,
            CrosstermAttribute::NoReverse,
        ),
        (
            Modifier::ITALIC,
            CrosstermAttribute::Italic,
            CrosstermAttribute::NoItalic,
        ),
        (
            Modifier::UNDERLINED,
            CrosstermAttribute::Underlined,
            CrosstermAttribute::NoUnderline,
        ),
        (
            Modifier::CROSSED_OUT,
            CrosstermAttribute::CrossedOut,
            CrosstermAttribute::NotCrossedOut,
        ),
        (
            Modifier::HIDDEN,
            CrosstermAttribute::Hidden,
            CrosstermAttribute::NoHidden,
        ),
    ];

    let removed = from - to;
    let added = to - from;
    let reset_intensity = removed.contains(Modifier::BOLD) || removed.contains(Modifier::DIM);
    if reset_intensity {
        queue!(w, SetAttribute(CrosstermAttribute::NormalIntensity))?;
        if to.contains(Modifier::DIM) {
            queue!(w, SetAttribute(CrosstermAttribute::Dim))?;
        }
        if to.contains(Modifier::BOLD) {
            queue!(w, SetAttribute(CrosstermAttribute::Bold))?;
        }
    } else {
        if added.contains(Modifier::BOLD) {
            queue!(w, SetAttribute(CrosstermAttribute::Bold))?;
        }
        if added.contains(Modifier::DIM) {
            queue!(w, SetAttribute(CrosstermAttribute::Dim))?;
        }
    }

    if removed.intersects(Modifier::SLOW_BLINK | Modifier::RAPID_BLINK) {
        queue!(w, SetAttribute(CrosstermAttribute::NoBlink))?;
    }
    if added.contains(Modifier::SLOW_BLINK) {
        queue!(w, SetAttribute(CrosstermAttribute::SlowBlink))?;
    }
    if added.contains(Modifier::RAPID_BLINK) {
        queue!(w, SetAttribute(CrosstermAttribute::RapidBlink))?;
    }

    for &(flag, on_attr, off_attr) in SINGLE_FLAGS {
        if removed.contains(flag) {
            queue!(w, SetAttribute(off_attr))?;
        } else if added.contains(flag) {
            queue!(w, SetAttribute(on_attr))?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalMode {
    Active,
    InlinePrompt,
}

/// RAII guard owning the full-screen `ratatui::Terminal` and raw-mode lifecycle.
#[derive(Debug)]
pub struct TerminalGuard {
    terminal: Terminal<SoftCursorBackend<BufWriter<Stdout>>>,
    mode: TerminalMode,
}

impl TerminalGuard {
    /// Installs the panic hook, enables raw mode, enters `AlternateScreen`, and hides the cursor.
    ///
    /// # Errors
    /// Returns [`io::Error`] if configuring raw mode, alternate screen, or `Terminal` fails.
    pub fn enter() -> Result<Self, io::Error> {
        install_panic_hook();
        enable_raw_mode()?;

        let mut stdout = io::stdout();
        if let Err(err) = execute!(stdout, EnterAlternateScreen, Hide, EnableFocusChange) {
            restore_terminal_best_effort();
            return Err(err);
        }

        let writer = BufWriter::with_capacity(TERMINAL_OUTPUT_BUFFER_BYTES, io::stdout());
        let backend = SoftCursorBackend::new(writer);
        let mut terminal = match Terminal::new(backend) {
            Ok(term) => term,
            Err(err) => {
                restore_terminal_best_effort();
                return Err(err);
            }
        };
        if let Err(err) = terminal.clear() {
            restore_terminal_best_effort();
            return Err(err);
        }
        if let Err(err) = terminal.backend_mut().flush() {
            restore_terminal_best_effort();
            return Err(err);
        }

        Ok(Self {
            terminal,
            mode: TerminalMode::Active,
        })
    }

    /// Returns mutable access to the wrapped `ratatui::Terminal`.
    pub fn terminal_mut(&mut self) -> &mut Terminal<SoftCursorBackend<BufWriter<Stdout>>> {
        &mut self.terminal
    }

    /// Runs `draw_fn` wrapped in DEC 2026 synchronized output (`Begin/EndSynchronizedUpdate`)
    /// so frame diffs and cursor positioning flush in one atomic write without tearing.
    pub fn draw_synchronized<F, T>(&mut self, draw_fn: F) -> T
    where
        F: FnOnce(&mut Terminal<SoftCursorBackend<BufWriter<Stdout>>>) -> T,
    {
        self.terminal.backend_mut().begin_synchronized();
        let result = draw_fn(&mut self.terminal);
        self.terminal.backend_mut().end_synchronized();
        result
    }

    /// Returns `true` when the terminal is currently in raw alternate-screen mode.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        matches!(self.mode, TerminalMode::Active)
    }

    /// Yields terminal input to a child command while keeping the TUI screen visible.
    pub(super) fn suspend_for_inline_prompt(&mut self) -> Result<(), io::Error> {
        if !self.is_active() {
            return Ok(());
        }

        self.terminal.backend_mut().flush()?;
        let mut stdout = io::stdout();
        let height = self.terminal.size()?.height;
        let row = height.saturating_sub(INLINE_PROMPT_ROWS);
        // Keep authentication retries and long prompts from scrolling the TUI.
        #[cfg(unix)]
        if row > 0 {
            write!(stdout, "\x1b[{};{height}r", row + 1)?;
        }
        execute!(
            stdout,
            DisableFocusChange,
            MoveTo(0, row),
            Clear(CrosstermClearType::FromCursorDown),
            Show
        )?;
        self.terminal.backend_mut().inline_prompt_row = Some(row);
        disable_raw_mode()?;
        self.mode = TerminalMode::InlinePrompt;
        Ok(())
    }

    /// Restores full-screen rendering and raw mode after a child releases the terminal.
    ///
    /// # Errors
    /// Returns [`io::Error`] if restoring raw mode, the screen, or the drawing surface fails.
    pub fn resume(&mut self) -> Result<(), io::Error> {
        if self.is_active() {
            return Ok(());
        }
        let result = self.restore_screen();
        if result.is_err() {
            restore_terminal_best_effort();
        }
        result
    }

    fn restore_screen(&mut self) -> Result<(), io::Error> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        #[cfg(unix)]
        stdout.write_all(b"\x1b[r")?;
        self.terminal.backend_mut().inline_prompt_row = None;
        execute!(stdout, Hide, EnableFocusChange)?;
        self.terminal.set_cursor_position(Position::ORIGIN)?;
        self.terminal.clear()?;
        self.terminal.backend_mut().flush()?;
        self.mode = TerminalMode::Active;
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal_best_effort();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use ratatui::layout::Rect;
    use ratatui::{TerminalOptions, Viewport};

    use super::*;
    use crate::config::TuiConfig;
    use crate::state::store::AppStore;
    use crate::ui::{ColorDepth, DEFAULT_STARFIELD_SEED, VisualRuntime, render_frame};

    #[derive(Clone, Default)]
    struct SharedSink(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut guard = self
                .0
                .lock()
                .map_err(|_| io::Error::other("sink lock poisoned"))?;
            guard.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn clear_preserves_the_assigned_cursor_without_querying_the_terminal() -> io::Result<()> {
        let mut terminal = Terminal::with_options(
            SoftCursorBackend::new(Vec::new()),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::ZERO),
            },
        )?;
        let position = Position::new(4, 7);
        terminal.set_cursor_position(position)?;

        terminal.backend_mut().begin_synchronized();
        terminal.clear()?;
        terminal.backend_mut().end_synchronized();

        assert_eq!(terminal.get_cursor_position()?, position);
        Ok(())
    }

    #[test]
    fn welcome_frames_do_not_spam_cursor_visibility_and_end_at_composer_cursor() {
        let sink = SharedSink::default();
        let backend = SoftCursorBackend::new(BufWriter::with_capacity(
            TERMINAL_OUTPUT_BUFFER_BYTES,
            sink.clone(),
        ));
        let Ok(mut terminal) = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 100, 32)),
            },
        ) else {
            return;
        };

        let origin = Instant::now();
        let store = AppStore::with_tui_config(TuiConfig::default());
        let mut visual = VisualRuntime::with_seed_and_origin(
            DEFAULT_STARFIELD_SEED,
            origin,
            ColorDepth::TrueColor,
        );

        let first = terminal.draw(|frame| {
            let _ = render_frame(frame, &store, &mut visual, origin);
        });
        assert!(first.is_ok());

        if let Ok(mut guard) = sink.0.lock() {
            guard.clear();
        }

        let second = terminal.draw(|frame| {
            let _ = render_frame(
                frame,
                &store,
                &mut visual,
                origin + Duration::from_millis(16),
            );
        });
        assert!(second.is_ok());

        let bytes = sink.0.lock().map_or_default(|g| g.clone());
        let ansi = String::from_utf8_lossy(&bytes);
        assert!(
            !ansi.contains("\x1b[?25l"),
            "frame draw must not spam Hide (CSI ? 25 l): {ansi:?}"
        );
        assert!(
            !ansi.contains("\x1b[?25h"),
            "frame draw must not emit Show (CSI ? 25 h): {ansi:?}"
        );
        assert!(
            ansi.ends_with("\x1b[15;50H"),
            "welcome frame must return cursor to centered composer (col=49,row=14 -> 15;50H): tail={:?}",
            &ansi[ansi.len().saturating_sub(32)..]
        );
        assert!(
            bytes.len() <= 3500,
            "paced welcome delta ({} bytes) must stay below 4KB PTY split threshold",
            bytes.len()
        );
    }

    #[test]
    fn draw_synchronized_batches_bsu_and_esu_into_single_flush() {
        let sink = SharedSink::default();
        let backend = SoftCursorBackend::new(BufWriter::with_capacity(
            TERMINAL_OUTPUT_BUFFER_BYTES,
            sink.clone(),
        ));
        let Ok(mut terminal) = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 80, 24)),
            },
        ) else {
            return;
        };

        let origin = Instant::now();
        let store = AppStore::with_tui_config(TuiConfig::default());
        let mut visual = VisualRuntime::with_seed_and_origin(
            DEFAULT_STARFIELD_SEED,
            origin,
            ColorDepth::TrueColor,
        );

        terminal.backend_mut().begin_synchronized();
        let res = terminal.draw(|frame| {
            let _ = render_frame(frame, &store, &mut visual, origin);
        });
        assert!(res.is_ok());
        assert!(
            sink.0.lock().is_ok_and(|g| g.is_empty()),
            "synchronized frame should remain buffered until end_synchronized"
        );
        terminal.backend_mut().end_synchronized();

        let bytes = sink.0.lock().map_or_default(|g| g.clone());
        let ansi = String::from_utf8_lossy(&bytes);
        assert!(ansi.starts_with("\x1b[?2026h"));
        assert!(ansi.ends_with("\x1b[?2026l"));
    }
}
