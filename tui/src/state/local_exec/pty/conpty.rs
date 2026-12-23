//! Windows `ConPTY` cursor inheritance handshake.

use std::io::{ErrorKind, Read};

use tokio::sync::oneshot;

const CURSOR_POSITION_QUERY: &[u8] = b"\x1b[6n";
pub(super) const CURSOR_POSITION_REPLY: &[u8] = b"\x1b[1;1R";

/// Consumes the leading `ConPTY` cursor query, or returns the bytes read as ordinary output.
pub(super) fn read_startup_output(
    reader: &mut dyn Read,
    cursor_query_tx: oneshot::Sender<()>,
) -> Vec<u8> {
    // portable-pty enables cursor inheritance. Each inline PTY starts at row 1, column 1.
    let mut prefix = [0_u8; CURSOR_POSITION_QUERY.len()];
    let mut len = 0;
    while len < prefix.len() {
        match reader.read(&mut prefix[len..]) {
            Ok(0) => break,
            Ok(n) => len += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
        if !CURSOR_POSITION_QUERY.starts_with(&prefix[..len]) {
            break;
        }
    }

    if prefix == CURSOR_POSITION_QUERY {
        let _ = cursor_query_tx.send(());
        Vec::new()
    } else {
        prefix[..len].to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_a_query_split_across_reads() {
        let (tx, mut rx) = oneshot::channel();
        let mut reader = b"\x1b[".as_slice().chain(b"6nhello".as_slice());
        assert_eq!(read_startup_output(&mut reader, tx), b"");
        assert!(rx.try_recv().is_ok());

        let mut output = Vec::new();
        assert_eq!(reader.read_to_end(&mut output).ok(), Some(5));
        assert_eq!(output, b"hello");
    }

    #[test]
    fn preserves_output_that_is_not_a_cursor_query() {
        for bytes in [b"\x1b[31mhello".as_slice(), b"\x1b[", b"hello", b""] {
            let (tx, mut rx) = oneshot::channel();
            let mut reader = bytes;
            let mut output = read_startup_output(&mut reader, tx);
            assert!(reader.read_to_end(&mut output).is_ok());
            assert_eq!(output, bytes);
            assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Closed));
        }
    }
}
