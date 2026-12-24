//! The page replay in the report: `replay.jsonl` read one line at a time,
//! each checked to be JSON, and packed into one gzip-compressed JSON array of
//! rrweb events. The page carries it base64-encoded in a data block, and its
//! script unpacks it with `DecompressionStream` and plays it with rrweb's
//! replayer. rrweb's JSON repeats itself a great deal, so the packed replay is
//! a tenth or less of the file.
//!
//! The host redacted every event before writing it; nothing here reads the
//! events beyond checking that each line parses.

use crate::host::replay::REPLAY_FILE;
use crate::json;
use askama::filters::HtmlSafe;
use base64::display::Base64Display;
use base64::engine::general_purpose::STANDARD;
use flate2::Compression;
use flate2::write::GzEncoder;
use serde::de::IgnoredAny;
use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;

/// The most compressed replay a report embeds, about 43 MB once
/// base64-encoded. A replay that compresses to more stays in the session
/// folder only, and the report says so.
pub const MAX_EMBEDDED_BYTES: usize = 32 << 20;

/// What the report can show of a session's replay.
#[derive(Debug)]
pub enum Replay {
    /// None was recorded: an older session, a page that could not be
    /// scripted, or one that never sent an event.
    None,
    Packed(Packed),
    /// It compresses to more than [`MAX_EMBEDDED_BYTES`]: at least this many bytes.
    TooLarge {
        compressed: usize,
    },
    /// `replay.jsonl` is there but could not be read: why, without quoting it.
    Unreadable(String),
}

/// The replay's events as a gzip-compressed JSON array, which displays as
/// its base64 text.
#[derive(Debug)]
pub struct Packed {
    gzip: Vec<u8>,
    /// Events packed.
    pub events: usize,
    /// Lines of `replay.jsonl` left out because they did not parse.
    pub skipped: usize,
}

impl Packed {
    /// Bytes once compressed, before base64 makes them a third larger.
    pub fn size(&self) -> usize {
        self.gzip.len()
    }
}

impl fmt::Display for Packed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", Base64Display::new(&self.gzip, &STANDARD))
    }
}

/// The base64 alphabet (`A-Za-z0-9+/=`) holds nothing HTML escapes, so
/// askama can skip escaping it.
impl HtmlSafe for Packed {}

/// Reads and packs the replay of the session in `session_dir`.
pub fn load(session_dir: &Path) -> Replay {
    let file = match File::open(session_dir.join(REPLAY_FILE)) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Replay::None,
        Err(err) => return Replay::Unreadable(format!("{REPLAY_FILE} could not be opened ({})", err.kind())),
    };
    match pack(BufReader::new(file), MAX_EMBEDDED_BYTES) {
        Ok(Packing::Done(packed)) if packed.events == 0 => Replay::None,
        Ok(Packing::Done(packed)) => Replay::Packed(packed),
        Ok(Packing::TooLarge(compressed)) => Replay::TooLarge { compressed },
        Err(err) => Replay::Unreadable(format!("{REPLAY_FILE} could not be read ({})", err.kind())),
    }
}

enum Packing {
    Done(Packed),
    /// Compressed, the replay reached at least this many bytes, past the limit.
    TooLarge(usize),
}

/// Packs the JSON lines of `reader` into a gzip-compressed array, giving up
/// once the compressed bytes pass `limit`. A line that does not parse is left
/// out: the last one may have been cut off when the host stopped.
fn pack(mut reader: impl BufRead, limit: usize) -> io::Result<Packing> {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    gzip.write_all(b"[")?;
    let (mut events, mut skipped) = (0, 0);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        let event = line.trim_ascii();
        if event.is_empty() {
            continue;
        }
        // Deep, as the page's DOM is; the host read it with the same limit.
        if json::from_slice::<IgnoredAny>(event).is_err() {
            skipped += 1;
            continue;
        }
        if events > 0 {
            gzip.write_all(b",")?;
        }
        gzip.write_all(event)?;
        events += 1;
        if gzip.get_ref().len() > limit {
            return Ok(Packing::TooLarge(gzip.get_ref().len()));
        }
    }
    gzip.write_all(b"]")?;
    let gzip = gzip.finish()?;
    if gzip.len() > limit {
        return Ok(Packing::TooLarge(gzip.len()));
    }
    Ok(Packing::Done(Packed {
        gzip,
        events,
        skipped,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use serde_json::Value;
    use std::io::Read;

    fn unpack(packed: &Packed) -> Value {
        let mut text = String::new();
        GzDecoder::new(packed.gzip.as_slice())
            .read_to_string(&mut text)
            .unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn packed(text: &str) -> Packed {
        match pack(text.as_bytes(), MAX_EMBEDDED_BYTES).unwrap() {
            Packing::Done(packed) => packed,
            Packing::TooLarge(_) => panic!("too large"),
        }
    }

    #[test]
    fn packs_the_lines_into_one_array() {
        let packed = packed("{\"type\":4,\"timestamp\":1}\n\n{\"type\":2,\"timestamp\":1}\r\n");
        assert_eq!(packed.events, 2);
        assert_eq!(packed.skipped, 0);
        assert_eq!(
            unpack(&packed),
            serde_json::json!([{"type": 4, "timestamp": 1}, {"type": 2, "timestamp": 1}])
        );
        let base64 = packed.to_string();
        assert!(
            base64
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
        );
    }

    #[test]
    fn lines_that_do_not_parse_are_left_out() {
        let packed = packed("{\"type\":4}\nnot json\n{\"type\":3,\"timest");
        assert_eq!((packed.events, packed.skipped), (1, 2));
        assert_eq!(unpack(&packed), serde_json::json!([{"type": 4}]));
    }

    #[test]
    fn a_replay_too_large_to_embed_is_not_packed() {
        // Text that does not compress: each line holds different digits.
        let text: String = (0..20_000u64)
            .map(|i| format!("{{\"n\":\"{}\"}}\n", i.wrapping_mul(0x9E37_79B9_7F4A_7C15)))
            .collect();
        assert!(matches!(pack(text.as_bytes(), 50_000).unwrap(), Packing::TooLarge(n) if n > 50_000));
    }

    #[test]
    fn no_file_or_no_event_is_no_replay() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(matches!(load(tmp.path()), Replay::None));
        std::fs::write(tmp.path().join(REPLAY_FILE), "\n").unwrap();
        assert!(matches!(load(tmp.path()), Replay::None));
        std::fs::write(tmp.path().join(REPLAY_FILE), "{\"type\":4}\n").unwrap();
        assert!(matches!(load(tmp.path()), Replay::Packed(p) if p.events == 1));
    }
}
