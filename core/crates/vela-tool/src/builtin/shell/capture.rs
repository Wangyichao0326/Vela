//! Per-stream capture with in-memory head/tail windows and optional line limits.

use std::fmt::Write as _;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::task::JoinHandle;

use super::format::apply_combined_budget;
use super::{DRAIN_GRACE_MS, elapsed_ms};

/// Stream capture policy derived from `ShellArgs` and runtime limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CaptureMode {
    HeadTail,
    HeadOnly(usize),
    TailOnly(usize),
    HeadAndTailLines { head: usize, tail: usize },
}

/// Capture sizing and line-selection configuration for [`OutputStreams`].
#[derive(Clone, Copy, Debug)]
pub(super) struct CaptureConfig {
    pub(super) per_stream_cap: usize,
    pub(super) combined_cap: Option<usize>,
    pub(super) mode: CaptureMode,
}

/// Both output pumps plus the buffers they fill for one invocation.
pub(super) struct OutputStreams {
    stdout_task: Option<JoinHandle<()>>,
    stderr_task: Option<JoinHandle<()>>,
    stdout: Arc<Mutex<StreamBuffer>>,
    stderr: Arc<Mutex<StreamBuffer>>,
    combined_cap: Option<usize>,
    pub(super) last_output_ms: Arc<AtomicU64>,
    pub(super) started: Instant,
}

impl OutputStreams {
    pub(super) fn start(
        stdout: Option<impl AsyncRead + Unpin + Send + 'static>,
        stderr: Option<impl AsyncRead + Unpin + Send + 'static>,
        config: CaptureConfig,
    ) -> Self {
        let started = Instant::now();
        let last_output_ms = Arc::new(AtomicU64::new(0));
        let buffer = |stream| {
            Arc::new(Mutex::new(StreamBuffer::new(
                stream,
                config.per_stream_cap,
                config.mode,
            )))
        };
        let stdout_buffer = buffer("stdout");
        let stderr_buffer = buffer("stderr");
        let stdout_task = stdout.map(|reader| {
            tokio::spawn(pump(
                reader,
                Arc::clone(&stdout_buffer),
                Arc::clone(&last_output_ms),
                started,
            ))
        });
        let stderr_task = stderr.map(|reader| {
            tokio::spawn(pump(
                reader,
                Arc::clone(&stderr_buffer),
                Arc::clone(&last_output_ms),
                started,
            ))
        });
        Self {
            stdout_task,
            stderr_task,
            stdout: stdout_buffer,
            stderr: stderr_buffer,
            combined_cap: config.combined_cap,
            last_output_ms,
            started,
        }
    }

    /// Milliseconds since the last stdout/stderr byte.
    pub(super) fn idle_ms(&self) -> u64 {
        elapsed_ms(self.started).saturating_sub(self.last_output_ms.load(Ordering::Relaxed))
    }

    /// Waits briefly for both pumps, then gives up if a child still holds an output pipe.
    ///
    /// This keeps output capture bounded after the shell leader exits or the process group is
    /// stopped, even when a descendant inherited a pipe.
    pub(super) async fn drain(mut self) -> (String, String, bool) {
        let mut stdout_task = self.stdout_task.take();
        let mut stderr_task = self.stderr_task.take();
        let drained = tokio::time::timeout(Duration::from_millis(DRAIN_GRACE_MS), async {
            if let Some(task) = stdout_task.as_mut() {
                let _ = task.await;
            }
            if let Some(task) = stderr_task.as_mut() {
                let _ = task.await;
            }
        })
        .await
        .is_ok();

        if !drained {
            for task in [stdout_task.as_ref(), stderr_task.as_ref()]
                .into_iter()
                .flatten()
            {
                task.abort();
            }
            let note = "a child process kept the pipe open after the shell leader exited; capture stopped early";
            for buffer in [&self.stdout, &self.stderr] {
                if let Ok(mut buffer) = buffer.lock() {
                    buffer.record_note(note);
                }
            }
        }
        let mut stdout = render_buffer(&self.stdout);
        let mut stderr = render_buffer(&self.stderr);
        if let Some(cap) = self.combined_cap {
            apply_combined_budget(&mut stdout, &mut stderr, cap);
        }
        (stdout, stderr, drained)
    }
}

fn render_buffer(buffer: &Arc<Mutex<StreamBuffer>>) -> String {
    buffer
        .lock()
        .map_or_else(|_| String::new(), |buffer| buffer.render())
}

/// Reads one stream to EOF into `capture`, tracking liveness for the silence watchdog.
async fn pump<R: AsyncRead + Unpin>(
    mut reader: R,
    capture: Arc<Mutex<StreamBuffer>>,
    last_output_ms: Arc<AtomicU64>,
    started: Instant,
) {
    let mut chunk = [0_u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                last_output_ms.store(elapsed_ms(started), Ordering::Relaxed);
                if let Ok(mut capture) = capture.lock() {
                    capture.absorb(&chunk[..n]);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => {
                // Never report a short result as a complete one.
                if let Ok(mut capture) = capture.lock() {
                    capture.record_note(format!("read error: {err}"));
                }
                break;
            }
        }
    }
    if let Ok(mut capture) = capture.lock() {
        capture.finish();
    }
}

/// One stream's capture window: an in-memory head/tail.
struct StreamBuffer {
    stream: &'static str,
    mode: CaptureMode,
    head_cap: usize,
    tail_cap: usize,
    head: Vec<u8>,
    tail: Vec<u8>,
    head_lines_seen: usize,
    /// Bytes dropped from the window.
    omitted: usize,
    /// Set once the head stops absorbing (line limit reached or first tail eviction).
    head_sealed: bool,
    /// True if bytes were dropped due to the hard in-memory cap rather than user line limits.
    hit_capture_cap: bool,
    /// Reason the stream may be incomplete (read error, abandoned pipe).
    stream_note: Option<String>,
}

impl StreamBuffer {
    fn new(stream: &'static str, cap: usize, mode: CaptureMode) -> Self {
        let (head_cap, tail_cap, head_sealed) = match mode {
            CaptureMode::HeadOnly(_) => (cap, 0, false),
            CaptureMode::TailOnly(_) => (0, cap, true),
            CaptureMode::HeadTail | CaptureMode::HeadAndTailLines { .. } => {
                let head = cap / 2;
                (head, cap - head, false)
            }
        };
        Self {
            stream,
            mode,
            head_cap,
            tail_cap,
            head: Vec::new(),
            tail: Vec::new(),
            head_lines_seen: 0,
            omitted: 0,
            head_sealed,
            hit_capture_cap: false,
            stream_note: None,
        }
    }

    fn absorb(&mut self, data: &[u8]) {
        if self.head_sealed || self.head.len() >= self.head_cap {
            self.settle_tail(data);
            return;
        }
        let head_limit = match self.mode {
            CaptureMode::HeadOnly(limit) | CaptureMode::HeadAndTailLines { head: limit, .. } => {
                Some(limit)
            }
            CaptureMode::HeadTail | CaptureMode::TailOnly(_) => None,
        };
        let room = self.head_cap - self.head.len();
        let take = take_head_prefix(
            &data[..data.len().min(room)],
            head_limit,
            &mut self.head_lines_seen,
        );
        self.head.extend_from_slice(&data[..take]);
        if let Some(limit) = head_limit
            && self.head_lines_seen >= limit
        {
            self.head_sealed = true;
        }
        self.settle_tail(&data[take..]);
    }

    /// Appends to the tail window, counting omitted bytes.
    fn settle_tail(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if self.tail_cap == 0 {
            if !self.head_sealed {
                self.hit_capture_cap = true;
                self.seal_head();
            } else if matches!(self.mode, CaptureMode::HeadTail) || self.head.len() >= self.head_cap
            {
                self.hit_capture_cap = true;
            }
            self.omit(data);
        } else if data.len() >= self.tail_cap {
            self.hit_capture_cap = true;
            self.seal_head();
            let keep_from = data.len() - self.tail_cap;
            let evicted = std::mem::take(&mut self.tail);
            self.omit(&evicted);
            self.omit(&data[..keep_from]);
            self.tail.extend_from_slice(&data[keep_from..]);
        } else if self.tail.len() + data.len() > self.tail_cap {
            self.hit_capture_cap = true;
            self.seal_head();
            let drop_len = self.tail.len() + data.len() - self.tail_cap;
            let evicted: Vec<u8> = self.tail.drain(..drop_len).collect();
            self.omit(&evicted);
            self.tail.extend_from_slice(data);
        } else {
            self.tail.extend_from_slice(data);
        }
    }

    /// Cut at the last line boundary on first eviction.
    fn seal_head(&mut self) {
        if self.head_sealed {
            return;
        }
        self.head_sealed = true;
        if let Some(last_newline) = self.head.iter().rposition(|byte| *byte == b'\n') {
            let partial = self.head.split_off(last_newline + 1);
            self.omit(&partial);
        }
    }

    fn omit(&mut self, bytes: &[u8]) {
        self.omitted = self.omitted.saturating_add(bytes.len());
    }

    /// Keep omission markers on line boundaries and enforce any `tail_lines` cap.
    fn finish(&mut self) {
        if self.omitted > 0
            && let Some(first_newline) = self.tail.iter().position(|byte| *byte == b'\n')
        {
            let tail = std::mem::take(&mut self.tail);
            self.omit(&tail[..=first_newline]);
            self.tail = tail[first_newline + 1..].to_vec();
        }
        if let CaptureMode::TailOnly(max) | CaptureMode::HeadAndTailLines { tail: max, .. } =
            self.mode
        {
            keep_last_lines(&mut self.tail, max, &mut self.omitted);
        }
    }

    fn record_note(&mut self, note: impl Into<String>) {
        self.stream_note.get_or_insert_with(|| note.into());
    }

    fn render(&self) -> String {
        let mut out;
        if self.omitted == 0 {
            let bytes = [self.head.as_slice(), self.tail.as_slice()].concat();
            out = String::from_utf8_lossy(&bytes).into_owned();
        } else {
            out = String::from_utf8_lossy(&self.head).into_owned();
            let note = if self.hit_capture_cap {
                "; capture_limit — narrow output with grep/sed or pass tail_lines/head_lines/max_output_bytes"
            } else {
                "; truncated to requested line limit (increase or omit limit to see more)"
            };
            let prefix = if out.is_empty() { "" } else { "\n" };
            let _ = write!(
                out,
                "{prefix}... [{} bytes omitted{note}] ...\n{}",
                self.omitted,
                String::from_utf8_lossy(&self.tail)
            );
        }
        if let Some(note) = &self.stream_note {
            let _ = write!(out, "\n... [{} may be incomplete: {note}] ...", self.stream);
        }
        out
    }
}

fn take_head_prefix(chunk: &[u8], line_limit: Option<usize>, seen: &mut usize) -> usize {
    let Some(limit) = line_limit else {
        return chunk.len();
    };
    if *seen >= limit {
        return 0;
    }
    for (idx, byte) in chunk.iter().enumerate() {
        if *byte == b'\n' {
            *seen += 1;
            if *seen >= limit {
                return idx + 1;
            }
        }
    }
    chunk.len()
}

fn keep_last_lines(tail: &mut Vec<u8>, max_lines: usize, omitted: &mut usize) {
    let search_end = tail.strip_suffix(b"\n").map_or(tail.len(), <[u8]>::len);
    let mut count = 0usize;
    for (idx, byte) in tail[..search_end].iter().enumerate().rev() {
        if *byte == b'\n' {
            count += 1;
            if count == max_lines {
                let cut = idx + 1;
                *omitted = omitted.saturating_add(cut);
                tail.drain(..cut);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{CaptureMode, StreamBuffer};

    fn buffer(cap: usize) -> StreamBuffer {
        StreamBuffer::new("stdout", cap, CaptureMode::HeadTail)
    }

    #[test]
    fn keeps_output_that_fits_intact() {
        let mut buf = buffer(8);
        buf.absorb(b"1234");
        buf.absorb(b"5678");
        buf.finish();
        assert_eq!(buf.render(), "12345678");
    }

    #[test]
    fn paged_capture_never_opens_spill_and_decodes_across_boundary() {
        let mut buf = buffer(8);
        buf.absorb("abc文xy".as_bytes());
        assert_eq!(buf.render(), "abc文xy");
        buf.absorb(b"0123456789");
        buf.finish();
        assert!(buf.render().contains("capture_limit") && !buf.render().contains("spill"));
    }

    #[test]
    fn preserves_head_tail_and_omission_count() {
        let mut buf = buffer(8);
        buf.absorb(b"abcdefghijkl");
        buf.finish();
        let text = buf.render();
        assert!(
            text.starts_with("abcd") && text.ends_with("ijkl") && text.contains("4 bytes omitted")
        );
    }

    #[test]
    fn head_and_tail_line_modes_trim_cleanly() {
        let mut head = StreamBuffer::new("stdout", 1024, CaptureMode::HeadOnly(2));
        head.absorb(b"l1\nl2\nl3\nl4\n");
        head.finish();
        let out = head.render();
        assert!(out.starts_with("l1\nl2\n"), "{out}");
        assert!(
            !out.contains("l3") && out.contains("6 bytes omitted"),
            "{out}"
        );

        let mut tail = StreamBuffer::new("stdout", 1024, CaptureMode::TailOnly(2));
        tail.absorb(b"l1\nl2\nl3\nl4\n");
        tail.finish();
        let out = tail.render();
        assert!(out.ends_with("l3\nl4\n"), "{out}");
        assert!(
            !out.contains("l1") && out.contains("6 bytes omitted"),
            "{out}"
        );

        let mut both = StreamBuffer::new(
            "stdout",
            1024,
            CaptureMode::HeadAndTailLines { head: 1, tail: 1 },
        );
        both.absorb(b"l1\nl2\nl3\n");
        both.finish();
        let out = both.render();
        assert!(out.starts_with("l1\n") && out.ends_with("l3\n"), "{out}");
        assert!(
            !out.contains("l2") && out.contains("3 bytes omitted"),
            "{out}"
        );
    }
}
