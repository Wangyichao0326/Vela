//! Some terminals (notably the Windows console input backend) deliver a paste
//! as individual key presses, including Enter. Collect those before key routing.

use std::io;
use std::time::Duration;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind};
use futures_util::{Stream, StreamExt};
use tokio::time::{Instant, timeout_at};

// Look ahead even on Enter: the first character of a paste can be a newline.
// Once a burst is underway, allow a little more time between terminal batches.
const FIRST_GAP: Duration = Duration::from_millis(8);
const BURST_GAP: Duration = Duration::from_millis(20);

/// Both the pending input and its absolute deadline survive cancelled reads
/// when the app's select loop draws a frame or processes a model update.
#[derive(Default)]
pub(super) struct PasteBuffer {
    run: Option<KeyRun>,
    deferred: Option<Event>,
}

struct KeyRun {
    first: KeyEvent,
    text: String,
    deadline: Instant,
}

impl KeyRun {
    fn finish(self) -> Event {
        if self.text.chars().nth(1).is_none()
            && !matches!(self.first.code, KeyCode::Char('\r' | '\n'))
        {
            Event::Key(self.first)
        } else {
            // Use the normal paste path for CRLF normalization, control filtering
            // and suppression of slash commands and completion actions.
            Event::Paste(self.text)
        }
    }
}

impl PasteBuffer {
    pub(super) async fn next(
        &mut self,
        stream: &mut (impl Stream<Item = io::Result<Event>> + Unpin),
        composing: bool,
    ) -> Option<io::Result<Event>> {
        if let Some(event) = self.deferred.take() {
            return Some(Ok(event));
        }
        if !composing {
            // A modal or approval may have taken over while waiting for more text.
            // Never route a buffered composer Enter into the new focus.
            self.run = None;
            return stream.next().await;
        }

        loop {
            let item = if let Some(run) = &self.run {
                timeout_at(run.deadline, stream.next())
                    .await
                    .unwrap_or(None)
            } else {
                stream.next().await
            };
            let event = match item {
                Some(Ok(event)) => event,
                Some(Err(error)) => return Some(Err(error)),
                None => return self.run.take().map(|run| Ok(run.finish())),
            };

            match event {
                Event::Key(key) if key.kind == KeyEventKind::Release => {}
                Event::Mouse(mouse) if mouse.kind == MouseEventKind::Moved => {}
                Event::Key(key) if let Some(ch) = text_key(key) => {
                    if let Some(run) = &mut self.run {
                        run.text.push(ch);
                        run.deadline = Instant::now() + BURST_GAP;
                    } else {
                        self.run = Some(KeyRun {
                            first: key,
                            text: ch.to_string(),
                            deadline: Instant::now() + FIRST_GAP,
                        });
                    }
                }
                _ => {
                    if let Some(run) = self.run.take() {
                        self.deferred = Some(event);
                        return Some(Ok(run.finish()));
                    }
                    return Some(Ok(event));
                }
            }
        }
    }
}

fn text_key(key: KeyEvent) -> Option<char> {
    if key.kind != KeyEventKind::Press {
        return None;
    }
    match (key.code, key.modifiers) {
        (KeyCode::Char(ch), KeyModifiers::NONE | KeyModifiers::SHIFT) => Some(ch),
        (KeyCode::Enter, KeyModifiers::NONE) => Some('\r'),
        (KeyCode::Tab, KeyModifiers::NONE) => Some('\t'),
        (KeyCode::Char('j'), KeyModifiers::CONTROL) => Some('\n'),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::{ComposerEvent, HitMap, InputEvent};
    use crate::input::{InputTranslator, RawInput};
    use crate::state::{AppStore, StateEvent, StateHandler};
    use futures_util::{FutureExt, StreamExt, stream};

    fn press(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn keys(text: &str) -> impl Iterator<Item = io::Result<Event>> + '_ {
        text.chars().map(|ch| {
            Ok(press(match ch {
                '\r' => KeyCode::Enter,
                '\t' => KeyCode::Tab,
                _ => KeyCode::Char(ch),
            }))
        })
    }

    #[tokio::test(start_paused = true)]
    async fn pasted_returns_edit_the_draft_and_only_a_later_enter_submits() -> io::Result<()> {
        for (raw, expected) in [
            ("第一行\r\n第二行\r\t第三行\r", "第一行\n第二行\n\t第三行\n"),
            ("\rstart\r\rend", "\nstart\n\nend"),
            ("a\r", "a\n"),
            ("/quit\rmore", "/quit\nmore"),
            ("!echo hello\rnext", "!echo hello\nnext"),
        ] {
            let mut input = PasteBuffer::default();
            let mut source = stream::iter(keys(raw)).chain(stream::pending());
            let event = input
                .next(&mut source, true)
                .await
                .transpose()?
                .ok_or(io::ErrorKind::UnexpectedEof)?;
            let mut store = AppStore::default();
            let map = HitMap::new();
            let (mut translator, _) = InputTranslator::new(store.config.tui_config.input.clone());
            let translated = translator.translate(
                RawInput::from_crossterm(event),
                &store.to_input_context(&map),
            );
            let Some(event) = translated else {
                return Err(io::ErrorKind::InvalidData.into());
            };
            assert_eq!(
                event,
                InputEvent::Composer(ComposerEvent::Paste(expected.to_owned()))
            );
            let effects = StateHandler::new().handle(&mut store, StateEvent::Input(event));
            assert_eq!(effects.len(), 0);
            assert_eq!(store.composer.buffer.as_str(), expected);

            let mut enter = stream::iter([Ok(press(KeyCode::Enter))]).chain(stream::pending());
            let event = input
                .next(&mut enter, true)
                .await
                .transpose()?
                .ok_or(io::ErrorKind::UnexpectedEof)?;
            assert_eq!(
                translator.translate(
                    RawInput::from_crossterm(event),
                    &store.to_input_context(&map)
                ),
                Some(InputEvent::Composer(ComposerEvent::Submit))
            );
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_read_keeps_the_burst_across_frames_and_release_events() -> io::Result<()> {
        let mut input = PasteBuffer::default();
        let mut first = stream::iter(keys("ab\r")).chain(stream::pending());
        assert!(input.next(&mut first, true).now_or_never().is_none());
        tokio::time::advance(Duration::from_millis(12)).await;
        let release = Event::Key(KeyEvent::new_with_kind(
            KeyCode::Enter,
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ));
        let mut rest = stream::iter([
            Ok(release),
            Ok(press(KeyCode::Char('c'))),
            Ok(press(KeyCode::Left)),
        ]);
        assert_eq!(
            input.next(&mut rest, true).await.transpose()?,
            Some(Event::Paste("ab\rc".to_owned()))
        );
        assert_eq!(
            input.next(&mut rest, true).await.transpose()?,
            Some(press(KeyCode::Left))
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn native_paste_shortcuts_and_other_surfaces_keep_their_boundaries() -> io::Result<()> {
        let mut input = PasteBuffer::default();
        let paste = Event::Paste("hello\r\n".to_owned());
        let shortcut = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        let events = [paste, press(KeyCode::Enter), shortcut];
        let mut stream = stream::iter(events.clone().map(Ok));
        for event in events {
            assert_eq!(
                input.next(&mut stream, true).await.transpose()?,
                Some(event)
            );
        }
        let mut other = stream::iter(keys("y\r"));
        for event in [press(KeyCode::Char('y')), press(KeyCode::Enter)] {
            assert_eq!(
                input.next(&mut other, false).await.transpose()?,
                Some(event)
            );
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn typing_after_a_pause_preserves_submit_and_shortcuts() -> io::Result<()> {
        let mut input = PasteBuffer::default();
        for key in [
            press(KeyCode::Char('/')),
            press(KeyCode::Char('h')),
            press(KeyCode::Enter),
            press(KeyCode::Tab),
            Event::Key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL)),
        ] {
            let mut single = stream::iter([Ok(key.clone())]).chain(stream::pending());
            assert_eq!(input.next(&mut single, true).await.transpose()?, Some(key));
        }
        let mut raw_cr = stream::iter([Ok(press(KeyCode::Char('\r')))]);
        assert_eq!(
            input.next(&mut raw_cr, true).await.transpose()?,
            Some(Event::Paste("\r".to_owned()))
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn pending_enter_cannot_answer_a_new_approval() -> io::Result<()> {
        let mut input = PasteBuffer::default();
        let mut draft = stream::iter(keys("\r")).chain(stream::pending());
        assert!(input.next(&mut draft, true).now_or_never().is_none());
        let mut approval = stream::iter(keys("n"));
        assert_eq!(
            input.next(&mut approval, false).await.transpose()?,
            Some(press(KeyCode::Char('n')))
        );
        Ok(())
    }
}
