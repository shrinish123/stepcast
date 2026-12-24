//! The page replay of a session: rrweb events, redacted, one per line of
//! `replay.jsonl` next to `events.jsonl`, written as they arrive.
//!
//! The extension records each document the tab shows as a segment, in
//! numbered batches. A segment starts with a full snapshot of the page, and
//! every later event changes what came before it, so a batch that went
//! missing (too large to send, say) leaves the segment's next changes with
//! nothing to apply to: they are left out until the page's next full
//! snapshot, by [`ReplayPage`], which also drops changes before the first.
//!
//! The replay has a size limit of its own, apart from the session's: once an
//! event does not fit, the replay stops there for the rest of the session,
//! and `meta.json` says when, so the report can say so.

use super::log;
use crate::protocol::Millis;
use crate::redact::{Redactor, ReplayPage};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

/// The replay events of a session, one JSON rrweb event per line.
pub const REPLAY_FILE: &str = "replay.jsonl";

/// The most a session's replay may take on disk. Compressed in the report,
/// this is some megabytes; a long session on a busy page reaches it in about
/// an hour.
pub const MAX_REPLAY_BYTES: u64 = 64 << 20;

/// What the replay of a session holds, in `meta.json`.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplayMeta {
    /// Events saved.
    pub events: usize,
    /// Bytes of `replay.jsonl`.
    pub bytes: u64,
    /// When the replay reached its size limit and stopped, if it did: the
    /// time of the first event not saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_at: Option<Millis>,
    /// Segments some of whose batches were lost, so that part of them could
    /// not be replayed.
    #[serde(default)]
    pub broken_segments: usize,
}

/// The segment being recorded.
struct Segment {
    id: String,
    /// The batch expected next.
    next_seq: u64,
    page: ReplayPage,
    /// Whether a batch of it was lost.
    broken: bool,
}

/// The replay of one open session.
pub(super) struct ReplayLog {
    path: PathBuf,
    /// Created with the first event saved, so a session without a replay has no file.
    file: Option<BufWriter<File>>,
    max_bytes: u64,
    meta: ReplayMeta,
    /// Whether any replay batch arrived.
    received: bool,
    segment: Option<Segment>,
}

/// Longest segment name the extension sends.
const MAX_SEGMENT_ID: usize = 64;

impl ReplayLog {
    pub(super) fn new(session_dir: &Path, max_bytes: u64) -> Self {
        Self {
            path: session_dir.join(REPLAY_FILE),
            file: None,
            max_bytes,
            meta: ReplayMeta::default(),
            received: false,
            segment: None,
        }
    }

    /// Redacts and saves a batch of `segment`'s events, while the replay
    /// and the session (`session_room` more bytes) have room. Returns the
    /// bytes written; masks made in events not saved are added to `unsaved`.
    pub(super) fn save(
        &mut self,
        redactor: &mut Redactor,
        segment: &str,
        seq: u64,
        events: Vec<Value>,
        session_room: u64,
        unsaved: &mut usize,
    ) -> Result<u64> {
        self.received = true;
        if self.meta.stopped_at.is_some() {
            return Ok(0);
        }
        let Some(page) = Self::page_for(&mut self.segment, &mut self.meta, segment, seq) else {
            return Ok(0);
        };
        let mut written = 0u64;
        for event in events {
            let timestamp = event.get("timestamp").and_then(Value::as_f64);
            let before = redactor.count();
            let Some(event) = redactor.redact_replay_event(page, event) else {
                *unsaved += redactor.count() - before;
                continue;
            };
            let mut line = serde_json::to_vec(&event)?;
            line.push(b'\n');
            let len = line.len() as u64;
            let fits = self.meta.bytes + len <= self.max_bytes && written + len <= session_room;
            if !fits {
                *unsaved += redactor.count() - before;
                self.meta.stopped_at = Some(timestamp.unwrap_or_default());
                log::info(&format!(
                    "the replay in {} reached its size limit; later page changes are not saved",
                    self.path.display()
                ));
                break;
            }
            let file = match &mut self.file {
                Some(file) => file,
                None => self.file.insert(BufWriter::new(
                    File::create_new(&self.path).context("creating replay.jsonl")?,
                )),
            };
            file.write_all(&line).context("writing replay.jsonl")?;
            self.meta.bytes += len;
            self.meta.events += 1;
            written += len;
        }
        Ok(written)
    }

    /// The page of `segment`, given that its batch `seq` arrived: a new
    /// segment replaces the last one, and a batch out of turn means one was
    /// lost, so the page loses track until its next full snapshot. `None`
    /// for a segment name the extension would not send.
    fn page_for<'a>(
        current: &'a mut Option<Segment>,
        meta: &mut ReplayMeta,
        segment: &str,
        seq: u64,
    ) -> Option<&'a mut ReplayPage> {
        let valid = !segment.is_empty()
            && segment.len() <= MAX_SEGMENT_ID
            && segment.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        if !valid {
            return None;
        }
        if current.as_ref().is_none_or(|current| current.id != segment) {
            *current = Some(Segment {
                id: segment.to_string(),
                next_seq: 0,
                page: ReplayPage::new(),
                broken: false,
            });
        }
        let current = current.as_mut()?;
        if seq != current.next_seq {
            current.page.lose_track();
            if !current.broken {
                current.broken = true;
                meta.broken_segments += 1;
            }
        }
        current.next_seq = seq.saturating_add(1);
        Some(&mut current.page)
    }

    /// Writes what is buffered to disk.
    pub(super) fn flush(&mut self) -> Result<()> {
        if let Some(file) = &mut self.file {
            file.flush().context("writing replay.jsonl")?;
        }
        Ok(())
    }

    /// Flushes and syncs the file, for a session that ends, and says what it
    /// holds: `None` when no replay was recorded at all.
    pub(super) fn finish(&mut self) -> Result<Option<ReplayMeta>> {
        if let Some(file) = &mut self.file {
            file.flush().context("writing replay.jsonl")?;
            file.get_ref().sync_all().context("writing replay.jsonl")?;
        }
        Ok(self.received.then(|| self.meta.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn snapshot(t: u64) -> Vec<Value> {
        vec![
            json!({"type": 4, "timestamp": t, "data": {"href": "https://app.test/", "width": 800, "height": 600}}),
            json!({"type": 2, "timestamp": t, "data": {"node": {"type": 0, "id": 1, "childNodes": []}, "initialOffset": {"top": 0, "left": 0}}}),
        ]
    }

    fn scroll(t: u64) -> Value {
        json!({"type": 3, "timestamp": t, "data": {"source": 3, "id": 1, "x": 0, "y": t}})
    }

    fn lines(dir: &Path) -> Vec<Value> {
        fs::read_to_string(dir.join(REPLAY_FILE))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn save(log: &mut ReplayLog, r: &mut Redactor, segment: &str, seq: u64, events: Vec<Value>) -> u64 {
        let mut unsaved = 0;
        log.save(r, segment, seq, events, u64::MAX, &mut unsaved).unwrap()
    }

    #[test]
    fn saves_segments_in_turn_and_drops_what_follows_a_lost_batch() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = ReplayLog::new(tmp.path(), MAX_REPLAY_BYTES);
        let mut r = Redactor::new();
        save(&mut log, &mut r, "a", 0, snapshot(1));
        save(&mut log, &mut r, "a", 1, vec![scroll(2)]);
        // Batch 2 was lost: batch 3's change has nothing to apply to.
        save(&mut log, &mut r, "a", 3, vec![scroll(4)]);
        // Until a new full snapshot of the page.
        save(&mut log, &mut r, "a", 4, [snapshot(5), vec![scroll(6)]].concat());
        // The next document.
        save(&mut log, &mut r, "b", 0, [snapshot(7), vec![scroll(8)]].concat());
        // A segment whose first batch was lost.
        save(&mut log, &mut r, "c", 1, vec![scroll(9)]);
        let meta = log.finish().unwrap().unwrap();
        let times: Vec<_> = lines(tmp.path())
            .iter()
            .map(|e| e["timestamp"].as_u64().unwrap())
            .collect();
        assert_eq!(times, [1, 1, 2, 5, 5, 6, 7, 7, 8]);
        assert_eq!(meta.events, 9);
        assert_eq!(meta.broken_segments, 2);
        assert_eq!(meta.stopped_at, None);
        assert_eq!(
            meta.bytes,
            fs::metadata(tmp.path().join(REPLAY_FILE)).unwrap().len()
        );
    }

    #[test]
    fn stops_for_good_at_the_size_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = ReplayLog::new(tmp.path(), 400);
        let mut r = Redactor::new();
        save(&mut log, &mut r, "a", 0, snapshot(1));
        let events: Vec<Value> = (10..30).map(scroll).collect();
        save(&mut log, &mut r, "a", 1, events);
        save(&mut log, &mut r, "b", 0, snapshot(40));
        let meta = log.finish().unwrap().unwrap();
        let saved = lines(tmp.path());
        assert!(saved.len() > 2 && saved.len() < 22, "{}", saved.len());
        let next = saved.last().unwrap()["timestamp"].as_u64().unwrap() + 1;
        assert_eq!(meta.stopped_at, Some(next as f64));
        assert!(meta.bytes <= 400);
        assert!(
            saved.iter().all(|e| e["timestamp"].as_u64().unwrap() < 40),
            "nothing after the stop"
        );
    }

    #[test]
    fn the_session_limit_stops_the_replay_too() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = ReplayLog::new(tmp.path(), MAX_REPLAY_BYTES);
        let mut r = Redactor::new();
        let mut unsaved = 0;
        let written = log.save(&mut r, "a", 0, snapshot(1), 10, &mut unsaved).unwrap();
        assert_eq!(written, 0);
        assert_eq!(log.finish().unwrap().unwrap().stopped_at, Some(1.0));
    }

    #[test]
    fn no_replay_means_no_file_and_no_meta() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = ReplayLog::new(tmp.path(), MAX_REPLAY_BYTES);
        assert_eq!(log.finish().unwrap(), None);
        assert!(!tmp.path().join(REPLAY_FILE).exists());
        let mut r = Redactor::new();
        // Received, but nothing to save: a change before any snapshot.
        save(&mut log, &mut r, "a", 0, vec![scroll(1)]);
        assert_eq!(log.finish().unwrap().map(|m| m.events), Some(0));
        assert!(!tmp.path().join(REPLAY_FILE).exists());
    }

    #[test]
    fn segment_names_are_checked() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = ReplayLog::new(tmp.path(), MAX_REPLAY_BYTES);
        let mut r = Redactor::new();
        for bad in ["", "../x", &"a".repeat(65), "a b"] {
            save(&mut log, &mut r, bad, 0, snapshot(1));
        }
        assert_eq!(log.finish().unwrap().unwrap().events, 0);
    }
}
