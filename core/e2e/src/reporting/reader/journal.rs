//! Replay complete newline-delimited records with explicit byte positions.

use std::io::BufRead;
use std::path::Path;

use crate::BatchEvent;

use super::{ReadError, io_error};

pub(super) fn events(
    mut reader: impl BufRead,
    path: &Path,
    batch_id: &str,
    after_seq: u64,
    case_id: Option<&str>,
) -> Result<Vec<BatchEvent>, ReadError> {
    let mut output = Vec::new();
    let mut bytes = Vec::new();
    let (mut number, mut offset, mut previous) = (1, 0, 0);
    while read_line(&mut reader, &mut bytes).map_err(|source| io_error(path, source))? {
        let invalid = |message| ReadError::CorruptLine {
            line: number,
            offset,
            message,
        };
        let event: BatchEvent =
            serde_json::from_slice(&bytes).map_err(|error| invalid(error.to_string()))?;
        if event.batch_id != batch_id {
            return Err(invalid("event belongs to a different batch".into()));
        }
        if event.seq <= previous {
            return Err(invalid(format!(
                "sequence {} does not advance past {previous}",
                event.seq
            )));
        }
        previous = event.seq;
        if event.seq > after_seq && case_id.is_none_or(|id| event.case_id == id) {
            output.push(event);
        }
        number += 1;
        offset += u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    }
    Ok(output)
}

pub(super) fn first_id(mut reader: impl BufRead) -> Option<String> {
    let mut bytes = Vec::new();
    if !read_line(&mut reader, &mut bytes).ok()? {
        return None;
    }
    serde_json::from_slice::<BatchEvent>(&bytes)
        .ok()
        .map(|event| event.batch_id)
}

fn read_line(reader: &mut impl BufRead, bytes: &mut Vec<u8>) -> std::io::Result<bool> {
    bytes.clear();
    reader.read_until(b'\n', bytes)?;
    Ok(bytes.last() == Some(&b'\n'))
}
