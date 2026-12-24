//! Chrome native messaging framing: each message is a 32-bit length in native
//! byte order (little-endian on every platform stepcast supports) followed by
//! that many bytes of UTF-8 JSON.
//!
//! Reading is split in two so callers can tell a broken stream (fatal: the
//! next length prefix cannot be found) from one message that does not parse
//! (the stream is still in step, so the message can be skipped).

use anyhow::{Context, Result, bail};
use serde::{Serialize, de::DeserializeOwned};
use std::io::{ErrorKind, Read, Write};

/// Messages from the extension to the host may be up to 64 MiB (Chrome allows 4 GiB).
pub const MAX_INCOMING: usize = 64 * 1024 * 1024;
/// Chrome rejects messages larger than 1 MiB sent from the host to the extension.
pub const MAX_OUTGOING: usize = 1024 * 1024;

/// Reads the body of one message; `Ok(None)` when the browser closed the
/// connection between messages. An error means the stream can no longer be read.
pub fn read_frame(input: &mut impl Read) -> Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match input.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e).context("reading message length"),
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_INCOMING {
        bail!("incoming message of {len} bytes is larger than {MAX_INCOMING}");
    }
    let mut body = vec![0u8; len];
    input.read_exact(&mut body).context("reading message body")?;
    Ok(Some(body))
}

/// Reads and parses one message; `Ok(None)` when the browser closed the connection.
pub fn read<T: DeserializeOwned>(input: &mut impl Read) -> Result<Option<T>> {
    let Some(body) = read_frame(input)? else {
        return Ok(None);
    };
    let msg = serde_json::from_slice(&body).context("parsing message JSON")?;
    Ok(Some(msg))
}

/// Writes one message and flushes it.
pub fn write<T: Serialize, W: Write + ?Sized>(output: &mut W, msg: &T) -> Result<()> {
    let body = serde_json::to_vec(msg)?;
    if body.len() > MAX_OUTGOING {
        bail!(
            "outgoing message of {} bytes is larger than {MAX_OUTGOING}",
            body.len()
        );
    }
    // One buffer, one write: a partial frame never reaches the browser on its own.
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(&body);
    output.write_all(&frame)?;
    output.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::io::Cursor;

    #[test]
    fn round_trip() {
        let mut buf = Vec::new();
        write(&mut buf, &json!({"type": "hello", "version": "1"})).unwrap();
        write(&mut buf, &json!({"type": "stop"})).unwrap();
        let mut input = Cursor::new(buf);
        let first: Value = read(&mut input).unwrap().unwrap();
        let second: Value = read(&mut input).unwrap().unwrap();
        assert_eq!(first["type"], "hello");
        assert_eq!(second["type"], "stop");
        assert!(read::<Value>(&mut input).unwrap().is_none());
    }

    #[test]
    fn rejects_oversized_length() {
        let mut input = Cursor::new(u32::MAX.to_le_bytes().to_vec());
        assert!(read_frame(&mut input).is_err());
    }

    #[test]
    fn truncated_body_is_an_error() {
        let mut buf = 10u32.to_le_bytes().to_vec();
        buf.extend_from_slice(b"{}");
        assert!(read_frame(&mut Cursor::new(buf)).is_err());
    }

    #[test]
    fn a_message_that_does_not_parse_leaves_the_stream_in_step() {
        let mut buf = 3u32.to_le_bytes().to_vec();
        buf.extend_from_slice(b"{x}");
        write(&mut buf, &json!({"type": "stop"})).unwrap();
        let mut input = Cursor::new(buf);
        let bad = read_frame(&mut input).unwrap().unwrap();
        assert!(serde_json::from_slice::<Value>(&bad).is_err());
        let next: Value = read(&mut input).unwrap().unwrap();
        assert_eq!(next["type"], "stop");
    }

    #[test]
    fn empty_message_is_a_frame() {
        let input = 0u32.to_le_bytes().to_vec();
        assert_eq!(read_frame(&mut Cursor::new(input)).unwrap(), Some(Vec::new()));
    }

    #[test]
    fn rejects_oversized_outgoing() {
        let big = "x".repeat(MAX_OUTGOING);
        let mut buf = Vec::new();
        assert!(write(&mut buf, &json!({ "text": big })).is_err());
        assert!(buf.is_empty());
    }
}
