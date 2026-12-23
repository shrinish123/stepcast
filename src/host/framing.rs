//! Chrome native messaging framing: each message is a 32-bit length in native
//! byte order (little-endian on every platform stepcast supports) followed by
//! that many bytes of UTF-8 JSON.

use anyhow::{Context, Result, bail};
use serde::{Serialize, de::DeserializeOwned};
use std::io::{ErrorKind, Read, Write};

/// Messages from the extension to the host may be up to 64 MiB (Chrome allows 4 GiB).
pub const MAX_INCOMING: usize = 64 * 1024 * 1024;
/// Chrome rejects messages larger than 1 MiB sent from the host to the extension.
pub const MAX_OUTGOING: usize = 1024 * 1024;

/// Reads one message; `Ok(None)` when the browser closed the connection.
pub fn read<T: DeserializeOwned>(input: &mut impl Read) -> Result<Option<T>> {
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
    output.write_all(&(body.len() as u32).to_le_bytes())?;
    output.write_all(&body)?;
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
        assert!(read::<Value>(&mut input).is_err());
    }

    #[test]
    fn truncated_body_is_an_error() {
        let mut buf = 10u32.to_le_bytes().to_vec();
        buf.extend_from_slice(b"{}");
        assert!(read::<Value>(&mut Cursor::new(buf)).is_err());
    }
}
