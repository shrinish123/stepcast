//! The page replay of a session: rrweb events, redacted, one per line of
//! `replay.jsonl` next to `events.jsonl`, written as they arrive.
//!
//! The extension records each document the tab shows as a segment, in
//! numbered batches. A segment starts with a full snapshot of the page, and
//! every later event changes what came before it, so batches are applied in
//! order: one that comes early (the last batch of a page can arrive after the
//! first of the next, from another process) is held until the ones before it
//! come. A batch that went missing (too large to send, say) leaves the
//! segment's next changes with nothing to apply to: they are left out until
//! the page's next full snapshot, by [`ReplayPage`], which also drops changes
//! before the first.
//!
//! The replay has a size limit of its own, apart from the session's: once an
//! event does not fit, the replay stops there for the rest of the session,
//! and `meta.json` says when, so the report can say so.
//!
//! The page's assets (images, fonts and stylesheets it showed, see
//! `redact::replay`) are saved once a session each, by URL, within
//! [`MAX_ASSET_BYTES`] of the replay; one that does not fit is left out
//! without stopping the replay, which then shows an empty box for it.

use super::log;
use crate::protocol::Millis;
use crate::redact::{Redactor, ReplayPage, asset_parts, asset_url};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// The replay events of a session, one JSON rrweb event per line.
pub const REPLAY_FILE: &str = "replay.jsonl";

/// The most a session's replay may take on disk. Compressed in the report,
/// this is some megabytes; a long session on a busy page reaches it in about
/// an hour.
pub const MAX_REPLAY_BYTES: u64 = 64 << 20;

/// The most of the replay a session's assets take on disk, base64 and all:
/// about 6 MB of images and fonts, an eighth of the replay's limit, so the
/// page's own changes keep room.
pub const MAX_ASSET_BYTES: u64 = 8 << 20;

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

/// Segments kept at once. The last batch of a page (sent as it is left) can
/// arrive after the first of the next, which comes from another process.
const KEPT_SEGMENTS: usize = 4;
/// Batches of a segment held while one before them is still on its way;
/// past this, the one awaited is taken as lost.
const HELD_BATCHES: usize = 4;
/// Bytes of JSON a segment holds that way at most; past this, too, the one
/// awaited is taken as lost. A batch can be one large snapshot (up to 8 Mi
/// UTF-16 units in content/replay.js), so the count alone let the segments
/// hold over a hundred MiB.
const HELD_BYTES: usize = 16 << 20;
/// Longest segment name the extension sends.
const MAX_SEGMENT_ID: usize = 64;

/// One recording of one document.
struct Segment {
    id: String,
    /// The batch expected next.
    next_seq: u64,
    page: ReplayPage,
    /// Batches that came before the one expected, by number, and their size in bytes of JSON.
    held: BTreeMap<u64, (Vec<Value>, usize)>,
    /// The bytes of JSON of the batches held.
    held_bytes: usize,
    /// Whether a batch of it was lost.
    broken: bool,
}

/// A batch to apply, and whether a batch before it was lost.
struct Ready {
    after_gap: bool,
    events: Vec<Value>,
}

impl Segment {
    fn new(id: &str) -> Self {
        Self {
            id: id.to_string(),
            next_seq: 0,
            page: ReplayPage::new(),
            held: BTreeMap::new(),
            held_bytes: 0,
            broken: false,
        }
    }

    /// Whether a batch of it was lost, or is still awaited.
    fn lost_any(&self) -> bool {
        self.broken || !self.held.is_empty()
    }

    /// Takes batch `seq` and returns the batches to apply now, in order: it
    /// and those held after it, once the batches before it have come. A
    /// batch that comes after its turn was given up (or is a repeat), and is
    /// dropped.
    fn arrive(&mut self, seq: u64, events: Vec<Value>) -> Vec<Ready> {
        if seq < self.next_seq {
            self.broken = true;
            return Vec::new();
        }
        // Only a batch that waits is measured.
        let bytes = if seq == self.next_seq {
            0
        } else {
            serde_json::to_vec(&events).map_or(0, |json| json.len())
        };
        if let Some((_, before)) = self.held.insert(seq, (events, bytes)) {
            self.held_bytes -= before;
        }
        self.held_bytes += bytes;
        let mut ready = self.take_in_turn(false);
        while self.held.len() > HELD_BATCHES || self.held_bytes > HELD_BYTES {
            // The batch awaited is lost: go on from the first one held.
            self.next_seq = *self.held.keys().next().expect("held is not empty");
            self.broken = true;
            ready.extend(self.take_in_turn(true));
        }
        ready
    }

    /// Takes the held batches that are next in turn; `after_gap` marks the
    /// first as following a lost batch. The last batch number a segment can
    /// have ends it: nothing after it can be in turn.
    fn take_in_turn(&mut self, after_gap: bool) -> Vec<Ready> {
        let mut ready = Vec::new();
        while let Some((events, bytes)) = self.held.remove(&self.next_seq) {
            self.held_bytes -= bytes;
            ready.push(Ready {
                after_gap: after_gap && ready.is_empty(),
                events,
            });
            let Some(next) = self.next_seq.checked_add(1) else {
                self.held.clear();
                self.held_bytes = 0;
                break;
            };
            self.next_seq = next;
        }
        ready
    }
}

/// Where the replay is written, and what it holds so far.
struct Writer {
    path: PathBuf,
    /// Created with the first event saved, so a session without a replay has no file.
    file: Option<BufWriter<File>>,
    max_bytes: u64,
    meta: ReplayMeta,
    /// The URLs of the assets saved, and the bytes they take.
    assets: HashSet<String>,
    asset_bytes: u64,
    /// The line being written, reused from one event to the next.
    line: Vec<u8>,
    /// When `file` was last written out ([`super::store::flush_if_due`]).
    flushed_at: Instant,
}

impl Writer {
    /// Redacts `events` of `page` and appends them while the replay and the
    /// session (`room` more bytes) have room; the first that does not fit
    /// stops the replay. Returns the bytes written.
    fn append(
        &mut self,
        redactor: &mut Redactor,
        page: &mut ReplayPage,
        events: Vec<Value>,
        room: u64,
        unsaved: &mut usize,
    ) -> Result<u64> {
        let mut written = 0u64;
        for event in events {
            // An asset saved already, or past the budget by its size alone, is
            // left out before any work on it.
            if let Some((url, carried)) = asset_parts(&event)
                && (self.assets.contains(url) || self.asset_bytes + carried as u64 > MAX_ASSET_BYTES)
            {
                continue;
            }
            let timestamp = event.get("timestamp").and_then(Value::as_f64);
            // Text typed into editors that settled before this event.
            if let Some(timestamp) = timestamp
                && !self.settle(redactor, page, timestamp, room, &mut written, unsaved)?
            {
                break;
            }
            let before = redactor.count();
            let Some(event) = redactor.redact_replay_event(page, event) else {
                *unsaved += redactor.count() - before;
                continue;
            };
            if !self.put(
                &event,
                timestamp,
                redactor.count() - before,
                room,
                &mut written,
                unsaved,
            )? {
                break;
            }
        }
        Ok(written)
    }

    /// Appends the text of `page`'s editors that settled by `until`
    /// ([`Redactor::settle_replay_edits`]) while there is room, as
    /// [`Writer::put`] does. Returns whether the replay goes on.
    fn settle(
        &mut self,
        redactor: &mut Redactor,
        page: &mut ReplayPage,
        until: f64,
        room: u64,
        written: &mut u64,
        unsaved: &mut usize,
    ) -> Result<bool> {
        if self.meta.stopped_at.is_some() {
            return Ok(false);
        }
        let before = redactor.count();
        let Some(event) = redactor.settle_replay_edits(page, until) else {
            return Ok(true);
        };
        let timestamp = event.get("timestamp").and_then(Value::as_f64);
        self.put(
            &event,
            timestamp,
            redactor.count() - before,
            room,
            written,
            unsaved,
        )
    }

    /// Appends a redacted `event` (of time `timestamp`, whose redaction made
    /// `masks` masks) while the replay and the session (`room` more bytes
    /// than `written`) have room; the first that does not fit stops the
    /// replay, and an asset that does not fit is left out. Returns whether
    /// the replay goes on.
    fn put(
        &mut self,
        event: &Value,
        timestamp: Option<f64>,
        masks: usize,
        room: u64,
        written: &mut u64,
        unsaved: &mut usize,
    ) -> Result<bool> {
        super::store::encode_into(&mut self.line, event)?;
        let len = self.line.len() as u64;
        let fits = self.meta.bytes + len <= self.max_bytes && *written + len <= room;
        if let Some(url) = asset_url(event) {
            // Saved once; one that does not fit is left out, and the
            // replay goes on without it.
            if !fits || self.assets.contains(url) || self.asset_bytes + len > MAX_ASSET_BYTES {
                *unsaved += masks;
                return Ok(true);
            }
            self.assets.insert(url.to_string());
            self.asset_bytes += len;
        } else if !fits {
            *unsaved += masks;
            self.meta.stopped_at = Some(timestamp.unwrap_or_default());
            log::info(&format!(
                "the replay in {} reached its size limit; later page changes are not saved",
                self.path.display()
            ));
            return Ok(false);
        }
        let file = match &mut self.file {
            Some(file) => file,
            None => self.file.insert(BufWriter::with_capacity(
                super::store::WRITE_BUFFER,
                File::create_new(&self.path).context("creating replay.jsonl")?,
            )),
        };
        file.write_all(&self.line).context("writing replay.jsonl")?;
        self.meta.bytes += len;
        self.meta.events += 1;
        *written += len;
        Ok(true)
    }
}

/// The replay of one open session.
pub(super) struct ReplayLog {
    writer: Writer,
    /// Whether any replay batch arrived.
    received: bool,
    /// The latest segments, oldest first.
    segments: VecDeque<Segment>,
}

impl ReplayLog {
    pub(super) fn new(session_dir: &Path, max_bytes: u64) -> Self {
        Self {
            writer: Writer {
                path: session_dir.join(REPLAY_FILE),
                file: None,
                max_bytes,
                meta: ReplayMeta::default(),
                assets: HashSet::new(),
                asset_bytes: 0,
                line: Vec::new(),
                flushed_at: Instant::now(),
            },
            received: false,
            segments: VecDeque::new(),
        }
    }

    /// Redacts and saves a batch of `segment`'s events, in turn, while the
    /// replay and the session (`session_room` more bytes) have room. A batch
    /// that comes early is held until the ones before it come; one that
    /// follows a lost batch finds the page lost track, until its next full
    /// snapshot. Returns the bytes written; masks made in events not saved
    /// are added to `unsaved`.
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
        let valid = !segment.is_empty()
            && segment.len() <= MAX_SEGMENT_ID
            && segment.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        if self.writer.meta.stopped_at.is_some() || !valid {
            return Ok(0);
        }
        let (index, mut written) = self.segment(redactor, segment, session_room, unsaved)?;
        let current = &mut self.segments[index];
        for ready in current.arrive(seq, events) {
            if self.writer.meta.stopped_at.is_some() {
                break;
            }
            if ready.after_gap {
                current.page.lose_track();
            }
            written += self.writer.append(
                redactor,
                &mut current.page,
                ready.events,
                session_room - written,
                unsaved,
            )?;
        }
        Ok(written)
    }

    /// The index of the segment called `id`, a new one if it is not among
    /// the latest, and the bytes written for the oldest one, which a new one
    /// pushes out: the text of its editors, which settles as it goes.
    fn segment(
        &mut self,
        redactor: &mut Redactor,
        id: &str,
        room: u64,
        unsaved: &mut usize,
    ) -> Result<(usize, u64)> {
        if let Some(index) = self.segments.iter().position(|segment| segment.id == id) {
            return Ok((index, 0));
        }
        let mut written = 0;
        if self.segments.len() == KEPT_SEGMENTS
            && let Some(mut oldest) = self.segments.pop_front()
        {
            self.writer.meta.broken_segments += usize::from(oldest.lost_any());
            self.writer.settle(
                redactor,
                &mut oldest.page,
                f64::INFINITY,
                room,
                &mut written,
                unsaved,
            )?;
        }
        self.segments.push_back(Segment::new(id));
        Ok((self.segments.len() - 1, written))
    }

    /// Whether the replay reached its size limit and saves no more.
    pub(super) fn stopped(&self) -> bool {
        self.writer.meta.stopped_at.is_some()
    }

    /// Writes what is buffered to disk.
    pub(super) fn flush(&mut self, now: Instant) -> Result<()> {
        if let Some(file) = &mut self.writer.file {
            file.flush().context("writing replay.jsonl")?;
        }
        self.writer.flushed_at = now;
        Ok(())
    }

    /// Writes what is buffered if it is due ([`super::store::flush_if_due`]).
    pub(super) fn flush_due(&mut self, now: Instant) -> Result<()> {
        if let Some(file) = &mut self.writer.file {
            super::store::flush_if_due(file, &mut self.writer.flushed_at, now)
                .context("writing replay.jsonl")?;
        }
        Ok(())
    }

    /// Saves the text of the editors still being typed into, as it is,
    /// then flushes and syncs the file, for a session that ends, and says
    /// what it holds: `None` when no replay was recorded at all. A segment
    /// still waiting for a batch lost it. The session has `room` more bytes;
    /// the bytes written are returned too.
    pub(super) fn finish(
        &mut self,
        redactor: &mut Redactor,
        room: u64,
        unsaved: &mut usize,
    ) -> Result<(Option<ReplayMeta>, u64)> {
        let mut written = 0;
        for segment in &mut self.segments {
            self.writer.settle(
                redactor,
                &mut segment.page,
                f64::INFINITY,
                room,
                &mut written,
                unsaved,
            )?;
        }
        if let Some(file) = &mut self.writer.file {
            file.flush().context("writing replay.jsonl")?;
            file.get_ref().sync_all().context("writing replay.jsonl")?;
        }
        for segment in self.segments.drain(..) {
            self.writer.meta.broken_segments += usize::from(segment.lost_any());
        }
        Ok((self.received.then(|| self.writer.meta.clone()), written))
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

    fn finish(log: &mut ReplayLog, r: &mut Redactor) -> Option<ReplayMeta> {
        let mut unsaved = 0;
        log.finish(r, u64::MAX, &mut unsaved).unwrap().0
    }

    fn save(log: &mut ReplayLog, r: &mut Redactor, segment: &str, seq: u64, events: Vec<Value>) -> u64 {
        let mut unsaved = 0;
        log.save(r, segment, seq, events, u64::MAX, &mut unsaved).unwrap()
    }

    fn times(dir: &Path) -> Vec<u64> {
        lines(dir)
            .iter()
            .map(|e| e["timestamp"].as_u64().unwrap())
            .collect()
    }

    #[test]
    fn saves_batches_in_turn_and_holds_one_that_comes_early() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = ReplayLog::new(tmp.path(), MAX_REPLAY_BYTES);
        let mut r = Redactor::new();
        save(&mut log, &mut r, "a", 0, snapshot(1));
        // Batch 2 comes before batch 1: held until 1 comes.
        save(&mut log, &mut r, "a", 2, vec![scroll(3)]);
        log.flush(Instant::now()).unwrap();
        assert_eq!(times(tmp.path()), [1, 1]);
        save(&mut log, &mut r, "a", 1, vec![scroll(2)]);
        let meta = finish(&mut log, &mut r).unwrap();
        assert_eq!(times(tmp.path()), [1, 1, 2, 3]);
        assert_eq!((meta.events, meta.broken_segments), (4, 0));
        assert_eq!(
            meta.bytes,
            fs::metadata(tmp.path().join(REPLAY_FILE)).unwrap().len()
        );
    }

    #[test]
    fn the_batch_awaited_is_kept_when_as_many_as_can_be_held_came_first() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = ReplayLog::new(tmp.path(), MAX_REPLAY_BYTES);
        let mut r = Redactor::new();
        save(&mut log, &mut r, "a", 0, snapshot(1));
        for seq in 2..=HELD_BATCHES as u64 + 1 {
            save(&mut log, &mut r, "a", seq, vec![scroll(seq + 1)]);
        }
        save(&mut log, &mut r, "a", 1, vec![scroll(2)]);
        let meta = finish(&mut log, &mut r).unwrap();
        let expected: Vec<u64> = [1, 1].into_iter().chain(2..=HELD_BATCHES as u64 + 2).collect();
        assert_eq!(times(tmp.path()), expected);
        assert_eq!(meta.broken_segments, 0);
    }

    #[test]
    fn the_batch_awaited_is_given_up_once_the_batches_held_pass_their_bytes() {
        let mut segment = Segment::new("a");
        assert_eq!(segment.arrive(0, vec![scroll(1)]).len(), 1);
        let large = |t: u64| {
            vec![json!({"type": 3, "timestamp": t, "data": {"source": 3, "pad": "x".repeat(HELD_BYTES / 2)}})]
        };
        // Batch 1 is late; the first large batch after it is held, the
        // second passes the bytes held, far below the number of batches.
        assert!(segment.arrive(2, large(2)).is_empty());
        let ready = segment.arrive(3, large(3));
        assert_eq!(ready.len(), 2);
        assert!(ready[0].after_gap && !ready[1].after_gap);
        assert_eq!(
            (segment.held.len(), segment.held_bytes, segment.next_seq),
            (0, 0, 4)
        );
        // A small batch in turn is not held, nor measured.
        assert_eq!(segment.arrive(4, vec![scroll(5)]).len(), 1);
        assert_eq!(segment.held_bytes, 0);
    }

    #[test]
    fn the_last_batch_number_ends_a_segment() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = ReplayLog::new(tmp.path(), MAX_REPLAY_BYTES);
        let mut r = Redactor::new();
        for seq in [
            u64::MAX - 3,
            u64::MAX - 2,
            u64::MAX - 1,
            u64::MAX,
            u64::MAX - 4,
            0,
        ] {
            save(&mut log, &mut r, "a", seq, snapshot(1));
        }
        assert!(finish(&mut log, &mut r).unwrap().broken_segments <= 1);
    }

    #[test]
    fn a_late_batch_of_the_last_page_does_not_break_the_next() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = ReplayLog::new(tmp.path(), MAX_REPLAY_BYTES);
        let mut r = Redactor::new();
        save(&mut log, &mut r, "a", 0, snapshot(10));
        save(&mut log, &mut r, "b", 0, snapshot(20));
        // The last page's flush as it was left, after the next page's first batch.
        save(&mut log, &mut r, "a", 1, vec![scroll(15)]);
        save(&mut log, &mut r, "b", 1, vec![scroll(21)]);
        save(&mut log, &mut r, "b", 2, vec![scroll(22)]);
        let meta = finish(&mut log, &mut r).unwrap();
        assert_eq!(times(tmp.path()), [10, 10, 20, 20, 15, 21, 22]);
        assert_eq!(meta.broken_segments, 0);
    }

    #[test]
    fn what_follows_a_lost_batch_waits_for_the_next_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = ReplayLog::new(tmp.path(), MAX_REPLAY_BYTES);
        let mut r = Redactor::new();
        save(&mut log, &mut r, "a", 0, snapshot(1));
        // Batch 1 never comes; past the batches held, it is taken as lost.
        for seq in 2..=HELD_BATCHES as u64 + 1 {
            save(&mut log, &mut r, "a", seq, vec![scroll(seq)]);
        }
        log.flush(Instant::now()).unwrap();
        assert_eq!(times(tmp.path()), [1, 1], "held");
        let next = HELD_BATCHES as u64 + 2;
        save(
            &mut log,
            &mut r,
            "a",
            next,
            [snapshot(50), vec![scroll(51)]].concat(),
        );
        // A late batch 1 is dropped, as is a segment that never got its first.
        save(&mut log, &mut r, "a", 1, vec![scroll(60)]);
        save(&mut log, &mut r, "c", 1, vec![scroll(70)]);
        let meta = finish(&mut log, &mut r).unwrap();
        assert_eq!(
            times(tmp.path()),
            [1, 1, 50, 50, 51],
            "changes without a document are left out"
        );
        assert_eq!(meta.broken_segments, 2);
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
        let meta = finish(&mut log, &mut r).unwrap();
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
        assert_eq!(finish(&mut log, &mut r).unwrap().stopped_at, Some(1.0));
    }

    #[test]
    fn editor_text_is_saved_once_it_settles_and_at_the_end() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = ReplayLog::new(tmp.path(), MAX_REPLAY_BYTES);
        let mut r = Redactor::new();
        let editor = |t: u64| {
            json!({"type": 2, "timestamp": t, "data": {"node": {"type": 0, "id": 1, "childNodes": [
                {"type": 2, "tagName": "div", "attributes": {"contenteditable": "true"}, "id": 2, "childNodes": [
                    {"type": 3, "textContent": "", "id": 3}
                ]}
            ]}, "initialOffset": {"top": 0, "left": 0}}})
        };
        let typed = |t: u64, text: &str| {
            json!({"type": 3, "timestamp": t, "data": {"source": 0, "texts": [{"id": 3, "value": text}],
                "attributes": [], "removes": [], "adds": []}})
        };
        let secret = "MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";
        let token = format!("whsec_{secret}");
        save(&mut log, &mut r, "a", 0, vec![editor(10)]);
        // Typed one key at a time, over two batches.
        let keys: Vec<Value> = (1..=token.len())
            .map(|n| typed(100 + n as u64, &token[..n]))
            .collect();
        let (first, second) = keys.split_at(10);
        save(&mut log, &mut r, "a", 1, first.to_vec());
        save(&mut log, &mut r, "a", 2, second.to_vec());
        let last = 100 + token.len() as u64;
        save(
            &mut log,
            &mut r,
            "a",
            3,
            vec![scroll(last + 500), scroll(last + 2500)],
        );
        // Typed again, and the session ends before it settles.
        save(&mut log, &mut r, "a", 4, vec![typed(last + 3000, "all done")]);
        let meta = finish(&mut log, &mut r).unwrap();
        let saved = lines(tmp.path());
        assert_eq!(meta.events, saved.len());
        let file = fs::read_to_string(tmp.path().join(REPLAY_FILE)).unwrap();
        for start in 0..secret.len() - 3 {
            assert!(
                !file.contains(&secret[start..start + 4]),
                "{}",
                &secret[start..start + 4]
            );
        }
        assert!(!file.contains("whsec_M"), "{file}");
        let shown: Vec<(u64, String)> = saved
            .iter()
            .filter_map(|e| {
                let value = e["data"]["texts"].get(0)?["value"].as_str()?;
                (!value.chars().all(|c| c == '*' || c == ' '))
                    .then(|| (e["timestamp"].as_u64().unwrap(), value.to_string()))
            })
            .collect();
        assert_eq!(shown.len(), 2, "{shown:?}");
        // Settled two seconds after the last key, at the next point of the
        // half-second grid, before the scroll after it.
        assert_eq!(shown[0].0, (last + 2000).div_ceil(500) * 500);
        assert_eq!(shown[1], (last + 3000, "all done".to_string()));
        let times = times(tmp.path());
        assert!(times.windows(2).all(|w| w[0] <= w[1]), "in order: {times:?}");
    }

    #[test]
    fn editor_text_held_when_a_batch_is_lost_is_still_saved() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = ReplayLog::new(tmp.path(), MAX_REPLAY_BYTES);
        let mut r = Redactor::new();
        let editor = json!({"type": 2, "timestamp": 10, "data": {"node": {"type": 0, "id": 1, "childNodes": [
            {"type": 2, "tagName": "div", "attributes": {"contenteditable": "true"}, "id": 2, "childNodes": [
                {"type": 3, "textContent": "", "id": 3}
            ]}
        ]}, "initialOffset": {"top": 0, "left": 0}}});
        let typed = json!({"type": 3, "timestamp": 100, "data": {"source": 0, "texts": [{"id": 3, "value": "typed in one go"}],
            "attributes": [], "removes": [], "adds": []}});
        save(&mut log, &mut r, "a", 0, vec![editor]);
        save(&mut log, &mut r, "a", 1, vec![typed]);
        // Batch 2 never comes; past the batches held, it is taken as lost.
        for seq in 3..=HELD_BATCHES as u64 + 2 {
            save(&mut log, &mut r, "a", seq, vec![scroll(200 + seq)]);
        }
        finish(&mut log, &mut r).unwrap();
        let saved = lines(tmp.path());
        let settled: Vec<&Value> = saved
            .iter()
            .filter(|e| {
                e["data"]["texts"]
                    .get(0)
                    .is_some_and(|t| t["value"] == "typed in one go")
            })
            .collect();
        assert_eq!(settled.len(), 1, "{saved:?}");
        assert_eq!(settled[0]["timestamp"], json!(100));
    }

    #[test]
    fn no_replay_means_no_file_and_no_meta() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = ReplayLog::new(tmp.path(), MAX_REPLAY_BYTES);
        let mut r = Redactor::new();
        assert_eq!(finish(&mut log, &mut r), None);
        assert!(!tmp.path().join(REPLAY_FILE).exists());
        // Received, but nothing to save: a change before any snapshot.
        save(&mut log, &mut r, "a", 0, vec![scroll(1)]);
        assert_eq!(finish(&mut log, &mut r).map(|m| m.events), Some(0));
        assert!(!tmp.path().join(REPLAY_FILE).exists());
    }

    /// A full snapshot showing `urls` as images, then an asset for each, `size` bytes of PNG.
    fn page_with_assets(t: u64, urls: &[&str], size: usize) -> Vec<Value> {
        use base64::Engine;
        let images: Vec<Value> = urls
            .iter()
            .enumerate()
            .map(|(i, url)| json!({"type": 2, "id": 10 + i, "tagName": "img", "attributes": {"src": url}, "childNodes": []}))
            .collect();
        // A PNG of `size` bytes: its signature, an IDAT chunk, its end.
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        let idat = size.saturating_sub(8 + 12 + 12);
        png.extend_from_slice(&(idat as u32).to_be_bytes());
        png.extend_from_slice(b"IDAT");
        png.resize(png.len() + idat + 4, 0);
        png.extend_from_slice(b"\0\0\0\0IEND\0\0\0\0");
        let data = base64::engine::general_purpose::STANDARD.encode(&png);
        let mut events = vec![
            json!({"type": 2, "timestamp": t, "data": {"node": {"type": 0, "id": 1, "childNodes": images}}}),
        ];
        for url in urls {
            events.push(
                json!({"type": 5, "timestamp": t, "data": {"tag": "stepcast-asset",
                "payload": {"url": url, "type": "image/png", "data": data}}}),
            );
        }
        events
    }

    fn asset_urls(dir: &Path) -> Vec<String> {
        lines(dir)
            .iter()
            .filter_map(|e| asset_url(e).map(str::to_string))
            .collect()
    }

    #[test]
    fn an_asset_is_saved_once_a_session() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = ReplayLog::new(tmp.path(), MAX_REPLAY_BYTES);
        let mut r = Redactor::new();
        save(
            &mut log,
            &mut r,
            "a",
            0,
            page_with_assets(1, &["https://a.test/x.png"], 100),
        );
        // The next document shows it again, and a new one.
        save(
            &mut log,
            &mut r,
            "b",
            0,
            page_with_assets(2, &["https://a.test/x.png", "https://a.test/y.png"], 100),
        );
        finish(&mut log, &mut r).unwrap();
        assert_eq!(
            asset_urls(tmp.path()),
            ["https://a.test/x.png", "https://a.test/y.png"]
        );
    }

    #[test]
    fn assets_past_their_budget_are_left_out_and_the_replay_goes_on() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = ReplayLog::new(tmp.path(), MAX_REPLAY_BYTES);
        let mut r = Redactor::new();
        // Each about 2.7 MB as base64: six fit in the budget, the rest do not.
        let urls: Vec<String> = (0..9).map(|i| format!("https://a.test/{i}.png")).collect();
        let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
        save(
            &mut log,
            &mut r,
            "a",
            0,
            page_with_assets(1, &urls, crate::redact::MAX_ASSET_BYTES),
        );
        save(&mut log, &mut r, "a", 1, vec![scroll(5)]);
        let meta = finish(&mut log, &mut r).unwrap();
        let kept = asset_urls(tmp.path()).len();
        assert!((1..9).contains(&kept), "{kept}");
        let asset_bytes: usize = fs::read_to_string(tmp.path().join(REPLAY_FILE))
            .unwrap()
            .lines()
            .filter(|line| line.contains("stepcast-asset"))
            .map(|line| line.len() + 1)
            .sum();
        assert!(asset_bytes as u64 <= MAX_ASSET_BYTES, "{asset_bytes}");
        assert_eq!(meta.stopped_at, None);
        assert_eq!(
            times(tmp.path()).last(),
            Some(&5),
            "the page's changes are still saved"
        );
    }

    #[test]
    fn an_asset_that_does_not_fit_the_replay_does_not_stop_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = ReplayLog::new(tmp.path(), 20_000);
        let mut r = Redactor::new();
        save(
            &mut log,
            &mut r,
            "a",
            0,
            page_with_assets(1, &["https://a.test/big.png"], 50_000),
        );
        save(&mut log, &mut r, "a", 1, vec![scroll(5)]);
        let meta = finish(&mut log, &mut r).unwrap();
        assert!(asset_urls(tmp.path()).is_empty());
        assert_eq!(meta.stopped_at, None);
        assert_eq!(times(tmp.path()), [1, 5]);
    }

    #[test]
    fn segment_names_are_checked() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = ReplayLog::new(tmp.path(), MAX_REPLAY_BYTES);
        let mut r = Redactor::new();
        for bad in ["", "../x", &"a".repeat(65), "a b"] {
            save(&mut log, &mut r, bad, 0, snapshot(1));
        }
        assert_eq!(finish(&mut log, &mut r).unwrap().events, 0);
    }
}
