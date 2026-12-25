//! Chrome native messaging framing: each message is a 32-bit length in native
//! byte order (little-endian on every platform stepcast supports) followed by
//! that many bytes of UTF-8 JSON.
//!
//! Reading is split in two so callers can tell a broken stream (fatal: the
//! next length prefix cannot be found) from one message that does not parse
//! or is too large (the stream is still in step, so the message can be skipped).

use anyhow::{Context, Result, bail};
use serde::{Serialize, de::DeserializeOwned};
use std::io::{self, ErrorKind, Read, Write};

/// Messages from the extension to the host may be up to 64 MiB (Chrome allows 4 GiB).
pub const MAX_INCOMING: usize = 64 * 1024 * 1024;
/// Chrome rejects messages larger than 1 MiB sent from the host to the extension.
pub const MAX_OUTGOING: usize = 1024 * 1024;

/// One message read from the stream.
#[derive(Debug, PartialEq, Eq)]
pub enum Frame {
    /// The message's bytes.
    Body(Vec<u8>),
    /// A message larger than [`MAX_INCOMING`], of this many bytes. It was read
    /// past without being kept, so the stream is still in step.
    TooLarge(usize),
}

/// A buffer [`read_frame_into`] keeps from one message to the next is let go
/// once a message larger than this has passed, so one large replay batch
/// does not hold its size for the rest of the session.
pub const KEPT_BUFFER: usize = 4 * 1024 * 1024;

/// What [`read_frame_into`] read.
#[derive(Debug, PartialEq, Eq)]
pub enum Framed {
    /// A message, now in the buffer.
    Body,
    /// See [`Frame::TooLarge`].
    TooLarge(usize),
}

/// Reads one message; `Ok(None)` when the browser closed the connection
/// between messages. An error means the stream can no longer be read.
pub fn read_frame(input: &mut impl Read) -> Result<Option<Frame>> {
    let mut body = Vec::new();
    Ok(read_frame_into(input, &mut body)?.map(|read| match read {
        Framed::Body => Frame::Body(body),
        Framed::TooLarge(len) => Frame::TooLarge(len),
    }))
}

/// [`read_frame`] into `body`, which is reused from one message to the next,
/// so reading a stream does not allocate (and zero) a buffer per message.
pub fn read_frame_into(input: &mut impl Read, body: &mut Vec<u8>) -> Result<Option<Framed>> {
    if body.capacity() > KEPT_BUFFER {
        *body = Vec::new();
    }
    body.clear();
    let mut len = [0u8; 4];
    match input.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e).context("reading message length"),
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_INCOMING {
        let skipped =
            io::copy(&mut input.take(len as u64), &mut io::sink()).context("reading message body")?;
        if skipped < len as u64 {
            bail!("reading message body: the stream ended {skipped} bytes into a {len}-byte message");
        }
        return Ok(Some(Framed::TooLarge(len)));
    }
    // Read into the buffer's spare room, without zeroing it first.
    body.reserve(len);
    let read = input
        .take(len as u64)
        .read_to_end(body)
        .context("reading message body")?;
    if read < len {
        bail!("reading message body: the stream ended {read} bytes into a {len}-byte message");
    }
    Ok(Some(Framed::Body))
}

/// Reads and parses one message; `Ok(None)` when the browser closed the
/// connection. A message too large to read is an error.
pub fn read<T: DeserializeOwned>(input: &mut impl Read) -> Result<Option<T>> {
    match read_frame(input)? {
        None => Ok(None),
        Some(Frame::TooLarge(len)) => bail!("incoming message of {len} bytes is larger than {MAX_INCOMING}"),
        Some(Frame::Body(body)) => Ok(Some(
            serde_json::from_slice(&body).context("parsing message JSON")?,
        )),
    }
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
    // The whole frame is built first, so a message that cannot be encoded
    // writes nothing. Stdout is line-buffered and may hand the frame to the
    // system in more than one write; frames still never interleave, since
    // every writer holds the outbox lock until its frame is flushed.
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
    fn an_oversized_message_is_read_past() {
        let len = MAX_INCOMING + 1;
        let mut buf = (len as u32).to_le_bytes().to_vec();
        buf.resize(4 + len, b'x');
        write(&mut buf, &json!({"type": "stop"})).unwrap();
        let mut input = Cursor::new(buf);
        assert_eq!(read_frame(&mut input).unwrap(), Some(Frame::TooLarge(len)));
        let next: Value = read(&mut input).unwrap().unwrap();
        assert_eq!(next["type"], "stop");
    }

    #[test]
    fn an_oversized_message_cut_short_is_an_error() {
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
        let Some(Frame::Body(bad)) = read_frame(&mut input).unwrap() else {
            panic!("no message")
        };
        assert!(serde_json::from_slice::<Value>(&bad).is_err());
        let next: Value = read(&mut input).unwrap().unwrap();
        assert_eq!(next["type"], "stop");
    }

    #[test]
    fn one_buffer_reads_every_message() {
        let mut buf = Vec::new();
        write(
            &mut buf,
            &json!({"type": "hello", "version": "a longer message first"}),
        )
        .unwrap();
        write(&mut buf, &json!({"type": "stop"})).unwrap();
        let big = KEPT_BUFFER + 1;
        buf.extend_from_slice(&(big as u32).to_le_bytes());
        buf.resize(buf.len() + big, b' ');
        write(&mut buf, &json!({"type": "stop"})).unwrap();
        let mut input = Cursor::new(buf);
        let mut body = Vec::new();
        assert_eq!(
            read_frame_into(&mut input, &mut body).unwrap(),
            Some(Framed::Body)
        );
        assert_eq!(body, br#"{"type":"hello","version":"a longer message first"}"#);
        assert_eq!(
            read_frame_into(&mut input, &mut body).unwrap(),
            Some(Framed::Body)
        );
        assert_eq!(
            body, br#"{"type":"stop"}"#,
            "nothing of the longer message is left"
        );
        assert_eq!(
            read_frame_into(&mut input, &mut body).unwrap(),
            Some(Framed::Body)
        );
        assert_eq!(body.len(), big);
        assert_eq!(
            read_frame_into(&mut input, &mut body).unwrap(),
            Some(Framed::Body)
        );
        assert_eq!(body, br#"{"type":"stop"}"#);
        assert!(body.capacity() <= KEPT_BUFFER, "a large buffer is let go");
        assert_eq!(read_frame_into(&mut input, &mut body).unwrap(), None);
    }

    #[test]
    fn empty_message_is_a_frame() {
        let input = 0u32.to_le_bytes().to_vec();
        assert_eq!(
            read_frame(&mut Cursor::new(input)).unwrap(),
            Some(Frame::Body(Vec::new()))
        );
    }

    #[test]
    fn rejects_oversized_outgoing() {
        let big = "x".repeat(MAX_OUTGOING);
        let mut buf = Vec::new();
        assert!(write(&mut buf, &json!({ "text": big })).is_err());
        assert!(buf.is_empty());
    }
}
