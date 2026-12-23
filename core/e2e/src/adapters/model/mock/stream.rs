//! Response streaming with a flush boundary between successive SSE frames.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::Bytes;
use http_body_util::BodyExt;
use http_body_util::combinators::UnsyncBoxBody;
use hyper::body::{Body, Frame};
use tokio::sync::{mpsc, oneshot};
use vela_core::protocol::FinishReason;

use super::super::ModelResponse;
use super::super::protocol::openai_chat;
use super::io::FlushSignal;
use super::{Gates, ModelStreamEnd};

pub(super) type ResponseBody = UnsyncBoxBody<Bytes, io::Error>;

pub(super) struct StreamWriter(mpsc::Sender<Chunk>);

struct StreamBody {
    frames: mpsc::Receiver<Chunk>,
    flush: FlushSignal,
    ended: bool,
}

struct Chunk {
    data: Bytes,
    written: oneshot::Sender<()>,
    last: bool,
}

impl StreamWriter {
    pub(super) fn channel(flush: FlushSignal) -> (Self, ResponseBody) {
        let (writer, frames) = mpsc::channel(1);
        (
            Self(writer),
            StreamBody {
                frames,
                flush,
                ended: false,
            }
            .boxed_unsync(),
        )
    }

    async fn send(&self, data: Bytes, last: bool) -> Result<(), io::Error> {
        let (written, flushed) = oneshot::channel();
        self.0
            .send(Chunk {
                data,
                written,
                last,
            })
            .await
            .map_err(|_| closed())?;
        flushed.await.map_err(|_| closed())
    }
}

impl Body for StreamBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let frame = ready!(self.frames.poll_recv(context));
        Poll::Ready(frame.map(|frame| {
            self.ended = frame.last;
            self.flush.arm(frame.written, frame.last);
            Ok(Frame::data(frame.data))
        }))
    }

    fn is_end_stream(&self) -> bool {
        self.ended
    }
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "model response body closed")
}

/// Play a response while the connection task independently polls HTTP and the deadline.
pub(super) async fn play(
    writer: &StreamWriter,
    response: ModelResponse,
    gates: &Gates,
) -> io::Result<ModelStreamEnd> {
    let (finish, end) = match response {
        ModelResponse::TextSse {
            chunks,
            finish_reason,
        } => {
            send_text(writer, chunks).await?;
            (finish_reason, ModelStreamEnd::Completed)
        }
        ModelResponse::ToolCallsSse { calls } => {
            for frame in openai_chat::tool_frames(calls) {
                writer.send(frame, false).await?;
            }
            (FinishReason::ToolCalls, ModelStreamEnd::Completed)
        }
        ModelResponse::PausedStream {
            initial_chunks,
            gate_id,
        } => {
            send_text(writer, initial_chunks).await?;
            let gate = gates
                .get(&gate_id)
                .ok_or_else(|| io::Error::other("missing response gate"))?;
            gate.cancelled().await;
            (FinishReason::Stop, ModelStreamEnd::GateReleased)
        }
        ModelResponse::Disconnect { after_chunks } => {
            for _ in 0..after_chunks {
                writer.send(openai_chat::text("interrupted"), false).await?;
            }
            return Ok(ModelStreamEnd::Disconnected);
        }
        ModelResponse::HttpError { .. } => return Err(io::Error::other("expected an SSE script")),
    };
    let [reason, done] = openai_chat::finish(&finish);
    writer.send(reason, false).await?;
    writer.send(done, true).await?;
    Ok(end)
}

async fn send_text(writer: &StreamWriter, chunks: Vec<String>) -> io::Result<()> {
    for chunk in chunks {
        writer.send(openai_chat::text(&chunk), false).await?;
    }
    Ok(())
}
