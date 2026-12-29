//! The page replay in the report: `replay.jsonl` read one line at a time,
//! each checked to be JSON, and packed into one gzip-compressed JSON array of
//! rrweb events. The page carries it base64-encoded in a data block, and its
//! script unpacks it with `DecompressionStream` and plays it with rrweb's
//! replayer. rrweb's JSON repeats itself a great deal, so the packed replay is
//! a tenth or less of the file.
//!
//! The host redacted every event before writing it; nothing here reads the
//! events beyond checking that each line parses, and noting when the page
//! changed its elements ([`Packed::changes`]), for where the players open.

use crate::host::files::open_regular;
use crate::host::replay::REPLAY_FILE;
use crate::json;
use askama::filters::HtmlSafe;
use base64::display::Base64Display;
use base64::engine::general_purpose::STANDARD;
use flate2::Compression;
use flate2::write::GzEncoder;
use serde::Deserialize;
use serde::de::IgnoredAny;
use std::fmt;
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

/// Changes of the page's elements kept for [`Packed::changes`]: the first
/// ones, which is all where the players open needs.
pub const MAX_CHANGES: usize = 10_000;

/// Elements a new document counts for in [`Change::nodes`]: it replaces
/// the whole page.
pub const NEW_DOCUMENT_NODES: u32 = 1_000;

/// The page added or removed elements: rrweb's mutation event with adds or
/// removes, or the full snapshot of a new document.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Change {
    /// When, in milliseconds since the Unix epoch, as rrweb times events.
    pub at: f64,
    /// How many nodes it added and removed.
    pub nodes: u32,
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
    /// The first [`MAX_CHANGES`] changes of the page's elements, in the
    /// order recorded. The full snapshot each segment starts with counts as
    /// one, but for the first: it is the page as recording began.
    pub changes: Vec<Change>,
    /// Pages too large to record, which the replay names in their place
    /// (`stepcast-too-large`, from `extension/content/replay.js`).
    pub too_large: usize,
}

impl Packed {
    /// Characters the events take in the report, as base64.
    pub fn embedded_len(&self) -> usize {
        self.gzip.len().div_ceil(3) * 4
    }
}

/// What [`pack`] reads of an event: its kind and time, and for a mutation
/// how many nodes it adds and removes. Anything else in it is skipped.
#[derive(Deserialize)]
struct EventHead {
    #[serde(rename = "type", default)]
    kind: Option<u64>,
    #[serde(default)]
    timestamp: Option<f64>,
    #[serde(default)]
    data: Option<DataHead>,
}

#[derive(Deserialize)]
struct DataHead {
    #[serde(default)]
    source: Option<u64>,
    #[serde(default)]
    adds: Vec<IgnoredAny>,
    #[serde(default)]
    removes: Vec<IgnoredAny>,
}

/// rrweb's event types and the mutation source.
const FULL_SNAPSHOT: u64 = 2;
const INCREMENTAL_SNAPSHOT: u64 = 3;
const MUTATION: u64 = 0;

impl EventHead {
    /// The change of the page's elements this event is, if any.
    fn change(&self) -> Option<Change> {
        let at = self.timestamp.filter(|t| t.is_finite())?;
        let nodes = match (self.kind?, &self.data) {
            (FULL_SNAPSHOT, _) => NEW_DOCUMENT_NODES,
            (INCREMENTAL_SNAPSHOT, Some(data)) if data.source == Some(MUTATION) => {
                u32::try_from(data.adds.len() + data.removes.len()).unwrap_or(u32::MAX)
            }
            _ => return None,
        };
        (nodes > 0).then_some(Change { at, nodes })
    }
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
    let file = match open_regular(&session_dir.join(REPLAY_FILE)) {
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

/// rrweb's custom event, and the tag of the one for a page too large to record.
const CUSTOM: u64 = 5;
const TOO_LARGE: &[u8] = br#""tag":"stepcast-too-large""#;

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
    let mut changes = Vec::new();
    let mut snapshots = 0;
    let mut too_large = 0;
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
        // An event of a shape rrweb never sends is packed as it is.
        match json::from_slice::<EventHead>(event) {
            Ok(head) => {
                let change = head.change();
                too_large += usize::from(
                    head.kind == Some(CUSTOM) && event.windows(TOO_LARGE.len()).any(|w| w == TOO_LARGE),
                );
                let first_snapshot = head.kind == Some(FULL_SNAPSHOT) && {
                    snapshots += 1;
                    snapshots == 1
                };
                if let Some(change) = change
                    && !first_snapshot
                    && changes.len() < MAX_CHANGES
                {
                    changes.push(change);
                }
            }
            Err(_) if json::from_slice::<IgnoredAny>(event).is_ok() => {}
            Err(_) => {
                skipped += 1;
                continue;
            }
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
        changes,
        too_large,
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
    fn pages_too_large_to_record_are_counted() {
        let packed = packed(
            "{\"type\":2,\"timestamp\":1}\n{\"type\":5,\"timestamp\":2,\"data\":{\"tag\":\"stepcast-too-large\",\"payload\":{}}}\n{\"type\":5,\"timestamp\":3,\"data\":{\"tag\":\"stepcast-asset\",\"payload\":{\"url\":\"stepcast-too-large\"}}}\n",
        );
        assert_eq!((packed.events, packed.too_large), (3, 1));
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
    fn the_changes_of_the_page_are_noted_but_its_first_snapshot() {
        let packed = packed(concat!(
            "{\"type\":4,\"timestamp\":1,\"data\":{\"href\":\"https://a.test/\"}}\n",
            "{\"type\":2,\"timestamp\":2,\"data\":{\"node\":{\"id\":1}}}\n",
            // Text and attribute changes, scrolls and input add no element.
            "{\"type\":3,\"timestamp\":3,\"data\":{\"source\":0,\"texts\":[{\"id\":2}],\"adds\":[],\"removes\":[]}}\n",
            "{\"type\":3,\"timestamp\":4,\"data\":{\"source\":3,\"id\":1,\"x\":0,\"y\":5}}\n",
            "{\"type\":3,\"timestamp\":5,\"data\":{\"source\":0,\"adds\":[{},{},{}],\"removes\":[{\"id\":3}]}}\n",
            // An event rrweb would not send is packed all the same.
            "{\"type\":\"odd\",\"timestamp\":6}\n",
            "[1,2]\n",
            "{\"type\":2,\"timestamp\":7,\"data\":{\"node\":{\"id\":1}}}\n",
        ));
        assert_eq!((packed.events, packed.skipped), (8, 0));
        assert_eq!(
            packed.changes,
            [
                Change { at: 5.0, nodes: 4 },
                Change {
                    at: 7.0,
                    nodes: NEW_DOCUMENT_NODES
                }
            ]
        );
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
