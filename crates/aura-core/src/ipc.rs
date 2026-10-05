//! Newline-delimited JSON framing for the daemon's Unix socket.
//!
//! One JSON value per line, UTF-8, `\n`-terminated. Deliberately not a length
//! prefix: the message volume here is tiny (a handful of events per second at
//! peak), `split('\n')` is trivially correct, and it keeps a `cat`-able socket
//! debuggable.
//!
//! `unix_socket` is threaded through as a generic so the framing logic is
//! testable against an in-memory buffer.

use std::io::{self, BufRead, Write};

use serde::{Serialize, de::DeserializeOwned};

/// Maximum accepted line length, guarding against an unbounded buffer if a
/// peer never sends a newline.
///
/// Public because both sides have to size their own buffers against the same
/// number: a limit only the writer knows about is a limit the reader cannot
/// enforce, and a mismatch is how a stream desynchronises.
pub const MAX_LINE: usize = 8 * 1024 * 1024;

/// Writes one JSON value followed by a newline, then flushes.
///
/// The flush matters: the daemon writes events as they happen and the TUI is
/// blocked on a read, so sitting in a buffer means a message appears minutes
/// late.
pub fn write_line<W: Write, T: Serialize>(writer: &mut W, value: &T) -> io::Result<()> {
    let encoded = serde_json::to_vec(value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if encoded.len() > MAX_LINE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "outbound message is {} bytes, limit is {MAX_LINE}",
                encoded.len()
            ),
        ));
    }

    writer.write_all(&encoded)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

/// Reads one JSON value, transparently consuming newline-separated peers.
pub fn read_line<R: BufRead, T: DeserializeOwned>(reader: &mut R) -> io::Result<T> {
    loop {
        let mut line = Vec::new();
        let read = read_capped(reader, &mut line)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "peer closed the connection",
            ));
        }

        let trimmed = trim_ascii(&line);
        if trimmed.is_empty() {
            continue;
        }

        return serde_json::from_slice(trimmed)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error));
    }
}

fn read_capped<R: BufRead>(reader: &mut R, out: &mut Vec<u8>) -> io::Result<usize> {
    let read = reader.read_until(b'\n', out)?;
    if read > MAX_LINE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("inbound message exceeds {MAX_LINE} bytes"),
        ));
    }
    Ok(read)
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map_or(start, |index| index + 1);
    &bytes[start..end]
}

#[cfg(test)]
mod tests {
    use super::{read_line, write_line};
    use crate::state::Status;
    use std::io::{BufReader, Cursor};

    #[test]
    fn round_trips_a_status() {
        let status = Status {
            connected: true,
            last_sync: 42,
            ..Status::default()
        };
        let mut buffer = Vec::new();
        write_line(&mut buffer, &status).unwrap();

        let parsed: Status = read_line(&mut BufReader::new(Cursor::new(buffer))).unwrap();
        assert_eq!(parsed, status);
    }

    #[test]
    fn writes_one_value_per_line() {
        let mut buffer = Vec::new();
        write_line(&mut buffer, &Status::default()).unwrap();
        write_line(&mut buffer, &Status::default()).unwrap();
        let text = String::from_utf8(buffer).unwrap();
        assert_eq!(text.matches('\n').count(), 2);
        assert!(text.ends_with('\n'));
    }

    #[test]
    fn skips_blank_lines_between_messages() {
        let mut reader = BufReader::new(Cursor::new(b"\n\n{\"revision\":5}\n".to_vec()));
        let parsed: Status = read_line(&mut reader).unwrap();
        assert_eq!(parsed.revision, 5);
    }

    #[test]
    fn reports_eof_rather_than_hanging() {
        let mut empty = BufReader::new(Cursor::new(Vec::new()));
        let error = read_line::<_, Status>(&mut empty).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn rejects_oversized_line() {
        // A peer that never sends a newline must not be able to grow the
        // buffer without bound.
        let mut reader = BufReader::new(Cursor::new(vec![b'x'; 9 * 1024 * 1024]));
        let error = read_line::<_, Status>(&mut reader).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_malformed_json() {
        let mut reader = BufReader::new(Cursor::new(b"{not json}\n".to_vec()));
        let error = read_line::<_, Status>(&mut reader).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }
}
