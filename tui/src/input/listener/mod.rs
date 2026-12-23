//! Asynchronous terminal event stream listener with suspend and resume support.

mod paste;
pub(crate) mod protocol;

use crossterm::event::EventStream;
use tokio_util::sync::CancellationToken;

use crate::config::InputConfig;

use self::protocol::ProtocolController;
use super::InputError;
use super::translator::RawInput;

/// Owns `crossterm::EventStream` and terminal input protocol flags.
pub(crate) struct InputListener {
    stream: Option<EventStream>,
    paste: paste::PasteBuffer,
    protocol: ProtocolController,
    cancel: CancellationToken,
    suspended: bool,
}

impl InputListener {
    /// Activates terminal input protocols and starts the async `EventStream`.
    pub(crate) fn start(config: &InputConfig) -> Result<Self, InputError> {
        let mut protocol = ProtocolController::default();
        protocol.activate(config)?;
        Ok(Self {
            stream: Some(EventStream::new()),
            paste: paste::PasteBuffer::default(),
            protocol,
            cancel: CancellationToken::new(),
            suspended: false,
        })
    }

    /// Awaits the next raw terminal event, returning `Ok(None)` when cancelled, suspended, or EOF.
    pub(crate) async fn next_raw(
        &mut self,
        composing: bool,
    ) -> Result<Option<RawInput>, InputError> {
        if self.suspended {
            return Ok(None);
        }
        let Some(stream) = self.stream.as_mut() else {
            return Ok(None);
        };

        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Ok(None),
            item = self.paste.next(stream, composing) => match item {
                Some(Ok(event)) => Ok(Some(RawInput::from_crossterm(event))),
                Some(Err(err)) => Err(InputError::Io(err)),
                None => Ok(None),
            }
        }
    }

    /// Applies updated input configuration when active.
    pub(crate) fn apply_config(&mut self, config: &InputConfig) -> Result<(), InputError> {
        if !self.suspended {
            self.protocol.apply_config(config)?;
        }
        Ok(())
    }

    /// Cancels and drops `EventStream`, then disables terminal input protocols before handing
    /// `stdin` over to a foreground inline command.
    pub(crate) fn suspend(&mut self) -> Result<(), InputError> {
        self.cancel.cancel();
        self.paste = paste::PasteBuffer::default();
        drop(self.stream.take());
        self.protocol.deactivate()?;
        self.suspended = true;
        Ok(())
    }

    /// Re-enables terminal input protocols and rebuilds `EventStream` after child shell exit.
    pub(crate) fn resume(&mut self, config: &InputConfig) -> Result<(), InputError> {
        if !self.suspended {
            return self.protocol.apply_config(config);
        }
        self.cancel = CancellationToken::new();
        self.protocol.activate(config)?;
        self.stream = Some(EventStream::new());
        self.suspended = false;
        Ok(())
    }
}

impl Drop for InputListener {
    fn drop(&mut self) {
        self.cancel.cancel();
        drop(self.stream.take());
        let _ = self.protocol.deactivate();
    }
}
