//! Acknowledge body frames when Hyper has flushed them to the socket.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, ready};

use hyper::rt::{Read, ReadBufCursor, Write};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio::sync::oneshot;

#[derive(Default)]
struct FlushState {
    pending: Option<(oneshot::Sender<()>, bool)>,
    finished: bool,
}

#[derive(Clone, Default)]
pub(super) struct FlushSignal(Arc<Mutex<FlushState>>);

impl FlushSignal {
    pub(super) fn arm(&self, written: oneshot::Sender<()>, last: bool) {
        // The body producer awaits this acknowledgement before offering another frame.
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending = Some((written, last));
    }

    pub(super) fn finished(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .finished
    }

    fn flushed(&self) {
        let written = {
            let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            let Some((written, last)) = state.pending.take() else {
                return;
            };
            state.finished = last;
            written
        };
        let _ = written.send(());
    }
}

pub(super) struct ResponseIo {
    socket: TokioIo<TcpStream>,
    flush: FlushSignal,
}

impl ResponseIo {
    pub(super) fn new(socket: TcpStream, flush: FlushSignal) -> Self {
        Self {
            socket: TokioIo::new(socket),
            flush,
        }
    }
}

impl Read for ResponseIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_read(context, buffer)
    }
}

impl Write for ResponseIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.socket).poll_write(context, buffer)
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(Pin::new(&mut self.socket).poll_flush(context))?;
        self.flush.flushed();
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(context)
    }
}
