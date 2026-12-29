//! Writes each recording to `sessions/<id>/`: redacted events in
//! `events.jsonl`, screenshots in `shots/`, the page replay in
//! `replay.jsonl` (see [`super::replay`]), the tab's video in `video.webm`
//! when one was recorded (see [`super::video`]), and a summary in `meta.json`.
//!
//! Everything the extension sends is untrusted page data: every text field is
//! redacted before it is written, session IDs are checked before they become
//! folder names, and each session has a size limit so a busy page cannot fill
//! the disk.

use super::files::{sync_dir, write_atomic};
use super::log;
use super::noise::NoiseFilter;
use super::replay::{MAX_REPLAY_BYTES, ReplayLog, ReplayMeta};
use super::video::{self, Appended, MAX_VIDEO_BYTES, VIDEO_FILE, Video};
use crate::image::ImageFormat;
use crate::protocol::{
    Connection, Element, Environment, FIRST_TAB, FromExtension, MAX_CLASSIFY_CHARS, MAX_CLASSIFY_VALUES,
    Millis, Navigation, NavigationSource, Record, ShotWait, Software, StepKind, VideoSource, scoped_session,
};
use crate::redact::{MASK, Redactor, Verdict};
use anyhow::{Context, Result, bail};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The events of a session, one JSON [`Record`] per line.
pub const EVENTS_FILE: &str = "events.jsonl";
/// The [`SessionMeta`] of a session, written when it ends.
pub const META_FILE: &str = "meta.json";
/// The folder of a session's screenshots.
pub const SHOTS_DIR: &str = "shots";

/// The most a single session may take on disk (events, screenshots and
/// replay; the video has a limit of its own, [`MAX_VIDEO_BYTES`]).
pub const MAX_SESSION_BYTES: u64 = 1024 * 1024 * 1024;

/// The most of a session's events file the events of the tab's frames on
/// other sites and its workers may take (those whose params carry the
/// extension's `stepcastTarget`), so a page of ad frames cannot fill the
/// session with them and leave no room for its own events; past it they are
/// counted, not saved. The extension limits how fast it sends them too.
pub const MAX_CHILD_EVENT_BYTES: u64 = 128 * 1024 * 1024;

/// Written when a session ends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    /// Values masked in the records that were saved; masks in records the
    /// size limit dropped are not counted.
    pub redactions: usize,
    pub screenshots: usize,
    /// Events and screenshots not saved because the session reached its size limit.
    #[serde(default)]
    pub dropped: usize,
    /// Events of the tab's frames on other sites and its workers not saved
    /// because they reached their share of the session
    /// ([`MAX_CHILD_EVENT_BYTES`]).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub child_events_dropped: usize,
    /// The page replay, when one was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<ReplayMeta>,
    /// The replays of the tabs the session followed, by tab number, for
    /// those that recorded one (see [`super::replay::tab_replay_file`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tab_replays: BTreeMap<u32, ReplayMeta>,
    /// Whether the session was redacted: `false` for one recorded with
    /// redaction off, which saved what the tab sent as it is. Left out when
    /// true, so meta.json reads as it did before the field.
    #[serde(default = "redacted_by_default", skip_serializing_if = "is_redacted")]
    pub redacted: bool,
    /// The host redacted the session although the extension said redaction
    /// was off (its `start` asked for it on): the extension may have taken
    /// the screenshots without covering any field.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shots_uncovered: bool,
    /// Screenshots that could not be written to the drive as the session
    /// was saved, and were removed: the report shows them as missing.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub shots_lost: usize,
}

impl Default for SessionMeta {
    fn default() -> Self {
        Self {
            redactions: 0,
            screenshots: 0,
            dropped: 0,
            child_events_dropped: 0,
            replay: None,
            tab_replays: BTreeMap::new(),
            redacted: true,
            shots_uncovered: false,
            shots_lost: 0,
        }
    }
}

fn redacted_by_default() -> bool {
    true
}

fn is_redacted(redacted: &bool) -> bool {
    *redacted
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

struct OpenSession {
    id: String,
    /// Counts the sessions started by this host, to save them in that order.
    started: u64,
    dir: PathBuf,
    events: BufWriter<File>,
    redactor: Redactor,
    /// Masks made in records that were then not saved.
    unsaved_redactions: usize,
    screenshots: usize,
    bytes_written: u64,
    max_bytes: u64,
    dropped: usize,
    /// Bytes of the events of frames on other sites and workers written, of
    /// `max_child_bytes` at most; those past it are counted in `child_dropped`.
    child_bytes: u64,
    max_child_bytes: u64,
    child_dropped: usize,
    replay: ReplayLog,
    max_replay_bytes: u64,
    last_shot: LastShot,
    /// The tab the message being handled is of (see [`scoped_session`]),
    /// and the tab of the last record written: an [`Record::InTab`] goes
    /// between records of different tabs.
    tab: u32,
    written_tab: u32,
    /// The followed tabs open, by number, with what is kept for each apart
    /// from the first tab's: the last screenshot an unchanged one of the
    /// tab stands for, and its replay.
    tabs: BTreeMap<u32, TabState>,
    /// Tabs that left; their replays are kept to the end.
    closed_tabs: Vec<(u32, ReplayLog)>,
    video: VideoState,
    max_video_bytes: u64,
    noise: NoiseFilter,
    /// See [`SessionMeta::shots_uncovered`].
    shots_uncovered: bool,
    /// The line being written, reused from one record to the next.
    line: Vec<u8>,
    /// When `events` was last written out ([`flush_if_due`]).
    events_flushed: Instant,
}

/// Where a session's video is.
enum VideoState {
    /// None was started.
    None,
    Recording(Video),
    /// It ended, or never started; pieces still on their way are ignored.
    Ended,
}

/// What a session keeps of a tab it follows (see [`OpenSession::tabs`]).
struct TabState {
    last_shot: LastShot,
    replay: ReplayLog,
}

/// The most tabs a session follows; the extension follows no more
/// (MAX_TABS in extension/src/recorder.js).
pub const MAX_TABS: u32 = 16;

/// What became of the last screenshot the extension sent, which an
/// unchanged one stands for.
#[derive(Debug, Clone, PartialEq)]
enum LastShot {
    /// None came yet, or the last one was refused.
    None,
    /// Saved as this file, inside the session folder.
    Saved(String),
    /// Not saved: the session had reached its size limit.
    Dropped,
}

/// How much the files a session writes line by line buffer: a busy page
/// sends a few hundred events a second, written in a few large writes.
pub(super) const WRITE_BUFFER: usize = 64 * 1024;
/// While the extension keeps the host busy, a file's buffer is written once
/// it holds this much...
pub(super) const FLUSH_BYTES: usize = 8 * 1024;
/// ...or once what it holds has waited this long. When the host has handled
/// all the input it has read, every buffer is written. A host that is killed
/// so loses at most a few KiB, a quarter of a second of events.
pub(super) const FLUSH_AGE: Duration = Duration::from_millis(250);

/// Writes `file`'s buffer when [`FLUSH_BYTES`] or more wait in it, or any
/// bytes when it was last written [`FLUSH_AGE`] or more before `now`.
pub(super) fn flush_if_due(
    file: &mut BufWriter<File>,
    flushed_at: &mut Instant,
    now: Instant,
) -> std::io::Result<()> {
    let waiting = file.buffer().len();
    if waiting >= FLUSH_BYTES || (waiting > 0 && now.duration_since(*flushed_at) >= FLUSH_AGE) {
        file.flush()?;
        *flushed_at = now;
    }
    Ok(())
}
/// Hands every file in `dir` to the drive. This is
/// `fsync`, not `File::sync_all`, which on macOS also waits for the drive to
/// empty its cache (`F_FULLFSYNC`, several milliseconds each time): the
/// caller's next `sync_all` does that once for all of them. On Linux `fsync`
/// is durable by itself.
///
/// A file the drive will not take (a write the system deferred, which then
/// failed) is removed and returned, rather than failing the whole folder:
/// one lost screenshot must not cost the session. A session never names a
/// picture that may be partly written; its report shows it as missing. A
/// file that cannot even be opened fails the folder, as nothing is known
/// about it; one gone already has nothing to sync.
fn sync_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut lost = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        if let Err(err) = fsync(&file, &path) {
            log::info(&format!(
                "error: writing {}: {err}; leaving it out",
                path.display()
            ));
            let _ = fs::remove_file(&path);
            lost.push(path);
        }
    }
    Ok(lost)
}

#[cfg(test)]
thread_local! {
    /// The file name whose sync fails, for tests: no drive fails on cue.
    static FAILING_SYNC: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

fn fsync(file: &File, path: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if FAILING_SYNC.with_borrow(|name| name.as_deref() == path.file_name().and_then(|n| n.to_str())) {
        return Err(std::io::Error::other("deferred write failed"));
    }
    let _ = path;
    // SAFETY: fsync only takes a descriptor, which `file` keeps open for the call.
    if unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
/// A line buffer kept from one record to the next is let go once a record
/// larger than this has passed, so one large body does not hold its size.
pub(super) const KEPT_LINE: usize = 2 * 1024 * 1024;

/// A record as one line of `events.jsonl`.
fn encode(record: &Record) -> Result<Vec<u8>> {
    let mut line = Vec::new();
    encode_into(&mut line, record)?;
    Ok(line)
}

/// [`encode`] into `line`, which is reused from one record to the next.
pub(super) fn encode_into(line: &mut Vec<u8>, record: &impl Serialize) -> Result<()> {
    if line.capacity() > KEPT_LINE {
        *line = Vec::new();
    }
    line.clear();
    serde_json::to_writer(&mut *line, record)?;
    line.push(b'\n');
    Ok(())
}

impl OpenSession {
    /// Appends a record whatever the size limit; for the start and end records.
    fn append(&mut self, record: &Record) -> Result<()> {
        let line = encode(record)?;
        self.write_line(&line)
    }

    /// Redacts a record with `redact` and appends it, unless `redact` drops
    /// it or the session has reached its size limit. Masks made in a record
    /// that is not saved are not counted in the session's redactions.
    fn append_redacted(&mut self, redact: impl FnOnce(&mut Redactor) -> Option<Record>) -> Result<()> {
        self.append_redacted_from(false, redact)
    }

    /// [`Self::append_redacted`], for an event of a frame on another site or
    /// a worker when `child` is set, which must also fit in their share of
    /// the session ([`MAX_CHILD_EVENT_BYTES`]).
    fn append_redacted_from(
        &mut self,
        child: bool,
        redact: impl FnOnce(&mut Redactor) -> Option<Record>,
    ) -> Result<()> {
        let before = self.redactor.count();
        let saved = match redact(&mut self.redactor) {
            Some(record) => {
                let mut line = std::mem::take(&mut self.line);
                encode_into(&mut line, &record)?;
                let len = line.len() as u64;
                let fits = (!child || self.reserve_child(len)) && self.reserve(len);
                if fits {
                    self.write_line(&line)?;
                    if child {
                        self.child_bytes += len;
                    }
                }
                self.line = line;
                fits
            }
            None => false,
        };
        if !saved {
            self.unsaved_redactions += self.redactor.count() - before;
        }
        Ok(())
    }

    fn write_line(&mut self, line: &[u8]) -> Result<()> {
        if self.tab != self.written_tab {
            // Small enough to go whatever the size limit, with the record it goes before.
            let marker = encode(&Record::InTab { tab: self.tab })?;
            self.events.write_all(&marker).context("writing events.jsonl")?;
            self.bytes_written += marker.len() as u64;
            self.written_tab = self.tab;
        }
        self.events.write_all(line).context("writing events.jsonl")?;
        self.bytes_written += line.len() as u64;
        Ok(())
    }

    /// The last screenshot of the tab being handled.
    fn last_shot_mut(&mut self) -> &mut LastShot {
        match self.tabs.get_mut(&self.tab) {
            Some(tab) => &mut tab.last_shot,
            None => &mut self.last_shot,
        }
    }

    /// A tab joins the session: from then on its messages are taken.
    /// Refused for a number taken already, or past [`MAX_TABS`].
    fn open_tab(
        &mut self,
        t: Millis,
        tab: u32,
        (url, title): (&str, &str),
        opener: Option<u32>,
        missed: u32,
    ) -> Result<()> {
        let taken = tab == FIRST_TAB
            || self.tabs.contains_key(&tab)
            || self.closed_tabs.iter().any(|(n, _)| *n == tab);
        if taken || tab > MAX_TABS {
            bail!("session {}: tab {tab} cannot join it", self.id);
        }
        let replay = ReplayLog::of_tab(&self.dir, tab, self.max_replay_bytes);
        self.tabs.insert(
            tab,
            TabState {
                last_shot: LastShot::None,
                replay,
            },
        );
        self.tab = FIRST_TAB;
        let url = self.redactor.redact_url(url);
        let title = self.redactor.redact_text(title);
        // An opener the session does not know is left out.
        let opener = opener.filter(|n| {
            *n == FIRST_TAB || self.tabs.contains_key(n) || self.closed_tabs.iter().any(|(c, _)| c == n)
        });
        self.append(&Record::TabOpen {
            t,
            tab,
            url,
            title,
            opener,
            missed,
        })
    }

    /// A followed tab leaves the session: nothing more is taken of it.
    fn close_tab(&mut self, t: Millis, tab: u32, reason: &str, title: &str) -> Result<()> {
        let Some(state) = self.tabs.remove(&tab) else {
            return Ok(());
        };
        self.closed_tabs.push((tab, state.replay));
        self.tab = FIRST_TAB;
        let reason = self.redactor.redact_text(reason);
        let title = self.redactor.redact_text(title);
        self.append(&Record::TabClose {
            t,
            tab,
            reason,
            title,
        })
    }

    /// Whether `bytes` more still fit in the session; counts what does not.
    fn reserve(&mut self, bytes: u64) -> bool {
        if self.bytes_written.saturating_add(bytes) <= self.max_bytes {
            return true;
        }
        if self.dropped == 0 {
            log::info(&format!(
                "session {} reached {} bytes; later events are not saved",
                self.id, self.max_bytes
            ));
        }
        self.dropped += 1;
        false
    }

    /// Whether an event of a frame on another site or a worker of `bytes`
    /// still fits in their share of the session; counts what does not.
    fn reserve_child(&mut self, bytes: u64) -> bool {
        if self.child_bytes.saturating_add(bytes) <= self.max_child_bytes {
            return true;
        }
        if self.child_dropped == 0 {
            log::info(&format!(
                "session {}: the events of its frames and workers reached {} bytes; later ones are not saved",
                self.id, self.max_child_bytes
            ));
        }
        self.child_dropped += 1;
        false
    }

    /// Saves a screenshot, a WebP or a JPEG, with its record.
    fn save_screenshot(
        &mut self,
        t: Millis,
        label: &str,
        base64: &str,
        wait: Option<ShotWait>,
    ) -> Result<()> {
        // Refused or dropped, it is not the screenshot an unchanged one stands for.
        *self.last_shot_mut() = LastShot::None;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(base64)
            .context("decoding screenshot")?;
        let Some(format) = ImageFormat::sniff(&bytes) else {
            bail!("screenshot is neither a WebP nor a JPEG");
        };
        let file = format!("{SHOTS_DIR}/{:04}.{}", self.screenshots + 1, format.extension());
        let path = self.dir.join(&file);
        let before = self.redactor.count();
        let label = self.redactor.redact_text(label);
        let line = encode(&Record::Shot {
            t,
            label,
            file: file.clone(),
            unchanged: false,
            wait,
        })?;
        // The picture and its record fit together, or neither is kept.
        if !self.reserve(bytes.len() as u64 + line.len() as u64) {
            self.unsaved_redactions += self.redactor.count() - before;
            *self.last_shot_mut() = LastShot::Dropped;
            return Ok(());
        }
        // Not synced here, under the host lock: `finish` syncs every picture
        // before meta.json (see `sync_files`). `fs::write` creates or
        // replaces: a write that failed is tried again by the next shot.
        fs::write(&path, &bytes).with_context(|| format!("writing {}", path.display()))?;
        self.screenshots += 1;
        self.bytes_written += bytes.len() as u64;
        self.write_line(&line)?;
        *self.last_shot_mut() = LastShot::Saved(file);
        Ok(())
    }

    /// Records a screenshot the extension did not send because it looked the
    /// same as the last one, naming that one's file. It is dropped with that
    /// one, and refused when that one was refused.
    fn save_unchanged_screenshot(&mut self, t: Millis, label: &str, wait: Option<ShotWait>) -> Result<()> {
        let file = match self.last_shot_mut() {
            LastShot::Saved(file) => file.clone(),
            LastShot::Dropped => {
                self.dropped += 1;
                return Ok(());
            }
            LastShot::None => bail!("an unchanged screenshot came with no saved screenshot before it"),
        };
        self.append_redacted(|redactor| {
            let label = redactor.redact_text(label);
            Some(Record::Shot {
                t,
                label,
                file,
                unchanged: true,
                wait,
            })
        })
    }

    /// Starts the session's video, saved as [`VIDEO_FILE`]. A session has
    /// one video at most. A video whose file cannot be created is ended at
    /// once, with why, which is returned so the extension stops sending it.
    fn start_video(&mut self, t: Millis, source: VideoSource, mime: &str) -> Result<Option<String>> {
        if !matches!(self.video, VideoState::None) {
            bail!("session {} already has a video", self.id);
        }
        let video = match Video::create(&self.dir, self.max_video_bytes) {
            Ok(video) => video,
            Err(err) => {
                let reason = format!("{err:#}");
                log::info(&format!("session {}: error {reason}", self.id));
                self.end_video(t, &reason)?;
                return Ok(Some(reason));
            }
        };
        self.video = VideoState::Recording(video);
        self.append(&Record::Video {
            t,
            file: VIDEO_FILE.to_string(),
            source,
            mime: video::checked_mime(mime),
        })?;
        Ok(None)
    }

    /// Appends a piece of the video. Returns why the video stopped, when
    /// this piece stopped it; a piece of a video that is not being recorded
    /// is ignored.
    fn add_video(&mut self, t: Millis, seq: u64, data: &str) -> Result<Option<&'static str>> {
        let VideoState::Recording(video) = &mut self.video else {
            return Ok(None);
        };
        match video.append(seq, data)? {
            Appended::Saved => Ok(None),
            Appended::Stopped(reason) => {
                log::info(&format!(
                    "session {}: {reason} at {} bytes; the video stops there",
                    self.id,
                    video.bytes()
                ));
                self.end_video(t, reason)?;
                Ok(Some(reason))
            }
        }
    }

    /// Ends the video, recording why. An end without a start says why a
    /// video that was asked for did not start; a second end is ignored.
    fn end_video(&mut self, t: Millis, reason: &str) -> Result<()> {
        let bytes = match std::mem::replace(&mut self.video, VideoState::Ended) {
            VideoState::Recording(video) => video.finish(),
            VideoState::None => 0,
            VideoState::Ended => return Ok(()),
        };
        let reason = self.redactor.redact_text(reason);
        self.append(&Record::VideoEnd { t, reason, bytes })
    }

    /// Redacts and saves a batch of replay events, within the session's
    /// size limit as well as the replay's own.
    fn save_replay(&mut self, segment: &str, seq: u64, events: Vec<serde_json::Value>) -> Result<()> {
        let room = self.max_bytes.saturating_sub(self.bytes_written);
        let replay = match self.tabs.get_mut(&self.tab) {
            Some(tab) => &mut tab.replay,
            None => &mut self.replay,
        };
        let written = replay.save(
            &mut self.redactor,
            segment,
            seq,
            events,
            room,
            &mut self.unsaved_redactions,
        )?;
        self.bytes_written += written;
        Ok(())
    }

    fn finish(mut self, t: Millis, reason: &str) -> Result<PathBuf> {
        self.tab = FIRST_TAB;
        if matches!(self.video, VideoState::Recording(_)) {
            self.end_video(t, video::SESSION_ENDED)?;
        }
        let reason = self.redactor.redact_text(reason);
        self.append(&Record::SessionEnd { t, reason })?;
        self.events.flush().context("writing events.jsonl")?;
        // A session with a meta.json has every picture its events name. The
        // pictures go first: the sync of events.jsonl that follows empties
        // the drive's cache, so theirs does not have to.
        let lost = sync_files(&self.dir.join(SHOTS_DIR))
            .context("writing the screenshots")?
            .len();
        // Synced before meta.json is written: a session with a meta.json is complete.
        self.events.get_ref().sync_all().context("writing events.jsonl")?;
        let replay = self.replay.finish()?;
        let mut tab_replays = BTreeMap::new();
        let open = std::mem::take(&mut self.tabs)
            .into_iter()
            .map(|(n, tab)| (n, tab.replay));
        for (n, mut log) in std::mem::take(&mut self.closed_tabs).into_iter().chain(open) {
            if let Some(meta) = log.finish()? {
                tab_replays.insert(n, meta);
            }
        }
        // And the names of the pictures in their folder; meta.json's own
        // write syncs the session folder, with events.jsonl and shots/ in it.
        sync_dir(&self.dir.join(SHOTS_DIR));
        let meta = SessionMeta {
            redactions: self.redactor.count() - self.unsaved_redactions,
            screenshots: self.screenshots - lost.min(self.screenshots),
            dropped: self.dropped,
            child_events_dropped: self.child_dropped,
            replay,
            tab_replays,
            redacted: !self.redactor.is_off(),
            shots_uncovered: self.shots_uncovered,
            shots_lost: lost,
        };
        write_atomic(&self.dir.join(META_FILE), &serde_json::to_vec_pretty(&meta)?)
            .context("writing meta.json")?;
        Ok(self.dir)
    }
}

/// The sessions currently being recorded.
pub struct SessionStore {
    sessions_dir: PathBuf,
    max_session_bytes: u64,
    max_child_event_bytes: u64,
    max_replay_bytes: u64,
    max_video_bytes: u64,
    open: HashMap<String, OpenSession>,
    /// How many sessions this host has started.
    started: u64,
    /// Makes the host panic while it starts ("session-start") or saves
    /// ("session-end") a session, as a bug could, after the store has
    /// changed: a started session is not open yet, a saved one no longer is.
    #[cfg(test)]
    pub(crate) panic_in: Option<&'static str>,
}

impl SessionStore {
    pub fn new(sessions_dir: impl Into<PathBuf>) -> Self {
        Self {
            sessions_dir: sessions_dir.into(),
            max_session_bytes: MAX_SESSION_BYTES,
            max_child_event_bytes: MAX_CHILD_EVENT_BYTES,
            max_replay_bytes: MAX_REPLAY_BYTES,
            max_video_bytes: MAX_VIDEO_BYTES,
            open: HashMap::new(),
            started: 0,
            #[cfg(test)]
            panic_in: None,
        }
    }

    /// Sets the most each session may take on disk (default [`MAX_SESSION_BYTES`]).
    pub fn with_size_limit(mut self, bytes: u64) -> Self {
        self.max_session_bytes = bytes;
        self
    }

    /// Sets the most the events of each session's frames on other sites and
    /// workers may take (default [`MAX_CHILD_EVENT_BYTES`]).
    pub fn with_child_event_limit(mut self, bytes: u64) -> Self {
        self.max_child_event_bytes = bytes;
        self
    }

    /// Sets the most each session's replay may take on disk (default [`MAX_REPLAY_BYTES`]).
    pub fn with_replay_limit(mut self, bytes: u64) -> Self {
        self.max_replay_bytes = bytes;
        self
    }

    /// Sets the most each session's video may take on disk (default [`MAX_VIDEO_BYTES`]).
    pub fn with_video_limit(mut self, bytes: u64) -> Self {
        self.max_video_bytes = bytes;
        self
    }

    /// Handles one message from the extension. Returns the folder of a session
    /// that just ended, so the caller can build its report. Messages for a
    /// session that is not open are ignored, its end included: the extension
    /// ends every tab it records, even one whose start the host refused.
    pub fn handle(&mut self, msg: FromExtension) -> Result<Option<PathBuf>> {
        match msg {
            FromExtension::SessionStart {
                session,
                t,
                url,
                title,
                redact,
                ..
            } => {
                self.start(&session, t, &url, &title, redact)?;
            }
            FromExtension::Cdp {
                session,
                t,
                method,
                mut params,
            } => {
                if let Some(s) = self.in_tab(&session)
                    && s.noise.keep(&method, &params)
                {
                    let child = params.get("stepcastTarget").is_some();
                    s.append_redacted_from(child, |redactor| {
                        // Event types without a redaction rule are never stored.
                        let keep = redactor.redact_cdp_event(&method, &mut params) == Verdict::Keep;
                        keep.then_some(Record::Cdp { t, method, params })
                    })?;
                }
            }
            FromExtension::Step {
                session,
                t,
                kind,
                element,
                url,
                value,
                navigation,
                source,
            } => {
                if let Some(s) = self.in_tab(&session) {
                    s.append_redacted(|redactor| {
                        Some(redact_step(
                            redactor,
                            t,
                            kind,
                            element,
                            &url,
                            value,
                            (navigation, source),
                        ))
                    })?;
                }
            }
            FromExtension::Mark { session, t, text } => {
                if let Some(s) = self.in_tab(&session) {
                    s.append_redacted(|redactor| {
                        let text = redactor.redact_text(&text);
                        Some(Record::Mark { t, text })
                    })?;
                }
            }
            FromExtension::Details {
                session,
                t,
                title,
                description,
            } => {
                if let Some(s) = self.in_tab(&session).filter(|s| s.tab == FIRST_TAB) {
                    s.append_redacted(|redactor| {
                        let (title, description) = redact_details(redactor, &title, &description);
                        (!title.is_empty() || !description.is_empty()).then_some(Record::Details {
                            t,
                            title,
                            description,
                        })
                    })?;
                }
            }
            FromExtension::Shot {
                session,
                t,
                label,
                data,
                unchanged,
                wait,
            } => {
                if let Some(s) = self.in_tab(&session) {
                    if unchanged {
                        s.save_unchanged_screenshot(t, &label, wait)?;
                    } else {
                        s.save_screenshot(t, &label, &data, wait)?;
                    }
                }
            }
            FromExtension::VideoStart {
                session,
                t,
                source,
                mime,
            } => {
                self.start_video(&session, t, source, &mime)?;
            }
            FromExtension::VideoChunk {
                session,
                t,
                seq,
                data,
            } => {
                self.add_video(&session, t, seq, &data)?;
            }
            FromExtension::VideoEnd { session, t, reason } => {
                if let Some(s) = self.in_tab(&session).filter(|s| s.tab == FIRST_TAB) {
                    s.end_video(t, &reason)?;
                }
            }
            FromExtension::CaptureMode {
                session,
                t,
                mode,
                reason,
            } => {
                if let Some(s) = self.in_tab(&session) {
                    s.append_redacted(|redactor| {
                        let reason = redactor.redact_text(&reason);
                        Some(Record::CaptureMode { t, mode, reason })
                    })?;
                }
            }
            FromExtension::ShotSkipped {
                session,
                t,
                label,
                reason,
            } => {
                if let Some(s) = self.in_tab(&session) {
                    s.append_redacted(|redactor| {
                        let label = redactor.redact_text(&label);
                        let reason = redactor.redact_text(&reason);
                        Some(Record::ShotSkipped { t, label, reason })
                    })?;
                }
            }
            FromExtension::Environment {
                session,
                t,
                phase,
                info,
            } => {
                if let Some(s) = self.in_tab(&session).filter(|s| s.tab == FIRST_TAB) {
                    s.append_redacted(|redactor| {
                        Some(Record::Environment {
                            t,
                            phase,
                            info: redact_environment(redactor, info),
                            host: env!("CARGO_PKG_VERSION").to_string(),
                        })
                    })?;
                }
            }
            FromExtension::Replay {
                session,
                segment,
                seq,
                events,
            } => {
                if let Some(s) = self.in_tab(&session) {
                    s.save_replay(&segment, seq, events)?;
                }
            }
            FromExtension::TabOpen {
                session,
                t,
                tab,
                url,
                title,
                opener,
                missed,
            } => {
                if let Some(s) = self.open.get_mut(&session) {
                    s.open_tab(t, tab, (&url, &title), opener, missed)?;
                }
            }
            FromExtension::TabClose {
                session,
                t,
                tab,
                reason,
                title,
            } => {
                if let Some(s) = self.open.get_mut(&session) {
                    s.close_tab(t, tab, &reason, &title)?;
                }
            }
            FromExtension::TabSkipped {
                session,
                t,
                url,
                reason,
            } => {
                if let Some(s) = self.in_tab(&session).filter(|s| s.tab == FIRST_TAB) {
                    s.append_redacted(|redactor| {
                        Some(Record::TabSkipped {
                            t,
                            url: redactor.redact_url(&url),
                            reason: redactor.redact_text(&reason),
                        })
                    })?;
                }
            }
            FromExtension::SessionEnd { session, t, reason } => {
                if self.open.contains_key(&session) {
                    return self.finish(&session, t, &reason).map(Some);
                }
                log::info("ignored the end of a session that is not being recorded");
            }
            FromExtension::Hello { .. } | FromExtension::Error { .. } | FromExtension::Classify { .. } => {}
        }
        Ok(None)
    }

    /// The open session a message of `scoped` is about, set to take the
    /// records of its tab (see [`scoped_session`]): a followed tab's only
    /// while it is open, so nothing comes from a tab that never joined, or
    /// once it left.
    fn in_tab(&mut self, scoped: &str) -> Option<&mut OpenSession> {
        let (id, tab) = scoped_session(scoped)?;
        let session = self.open.get_mut(id)?;
        if tab != FIRST_TAB && !session.tabs.contains_key(&tab) {
            return None;
        }
        session.tab = tab;
        Some(session)
    }

    /// Which of `values` (what a screenshot of `session` would show in its
    /// ordinary fields) the session's redactor masks, as it masks a step's
    /// value: a screenshot covers what the steps hide. Every value is masked
    /// for a session that is not open, past [`MAX_CLASSIFY_VALUES`], and
    /// over [`MAX_CLASSIFY_CHARS`]; none with redaction off. What is masked
    /// here is not counted among the session's redactions (nothing is
    /// saved), though a token seen here is remembered, as it would be in a
    /// step. A followed tab's `<session>:<n>` is its recording's session, the
    /// tab's while it is open (see [`Self::in_tab`]).
    pub fn classify(&mut self, session: &str, values: &[String]) -> Vec<bool> {
        let Some(s) = self.in_tab(session) else {
            return vec![true; values.len()];
        };
        if s.redactor.is_off() {
            return vec![false; values.len()];
        }
        let before = s.redactor.count();
        let masked = values
            .iter()
            .enumerate()
            .map(|(i, value)| {
                i >= MAX_CLASSIFY_VALUES
                    || value.chars().count() > MAX_CLASSIFY_CHARS
                    || s.redactor.redact_text(value) != *value
            })
            .collect();
        s.unsaved_redactions += s.redactor.count() - before;
        masked
    }

    /// Starts a session's video. Returns why it stopped at once, when its
    /// file could not be created, so the extension can be told to stop it.
    pub fn start_video(
        &mut self,
        session: &str,
        t: Millis,
        source: VideoSource,
        mime: &str,
    ) -> Result<Option<String>> {
        match self.in_tab(session).filter(|s| s.tab == FIRST_TAB) {
            Some(s) => s.start_video(t, source, mime),
            None => Ok(None),
        }
    }

    /// Appends piece `seq` of a session's video. Returns why the video
    /// stopped, when this piece stopped it, so the extension can be told to
    /// stop sending it.
    pub fn add_video(
        &mut self,
        session: &str,
        t: Millis,
        seq: u64,
        data: &str,
    ) -> Result<Option<&'static str>> {
        match self.in_tab(session).filter(|s| s.tab == FIRST_TAB) {
            Some(s) => s.add_video(t, seq, data),
            None => Ok(None),
        }
    }

    /// Ends every open session, for when the extension goes away without
    /// ending them, in the order they started. Returns each session's name
    /// with its folder, or why it could not be saved.
    pub fn finish_all(&mut self, t: Millis, reason: &str) -> Vec<(String, Result<PathBuf>)> {
        let mut ids: Vec<(u64, String)> = self.open.values().map(|s| (s.started, s.id.clone())).collect();
        ids.sort();
        ids.into_iter()
            .map(|(_, id)| {
                let saved = self.finish(&id, t, reason);
                (id, saved)
            })
            .collect()
    }

    /// Notes that session `id` was redacted against what the extension
    /// said (see [`SessionMeta::shots_uncovered`]).
    pub fn note_shots_uncovered(&mut self, id: &str) {
        if let Some(session) = self.open.get_mut(id) {
            session.shots_uncovered = true;
        }
    }

    pub fn is_recording(&self) -> bool {
        !self.open.is_empty()
    }

    /// Whether the session `id` is being recorded.
    pub fn is_open(&self, id: &str) -> bool {
        self.open.contains_key(id)
    }

    /// The sessions being recorded.
    pub fn open_ids(&self) -> Vec<String> {
        self.open.keys().cloned().collect()
    }

    /// Stops recording the session `id` without ending it, when the host
    /// can no longer trust its state; what it has written stays on disk.
    /// Whether it was open.
    pub fn abandon(&mut self, id: &str) -> bool {
        self.open.remove(id).is_some()
    }

    /// Writes every open session's buffered events to disk, so a host that
    /// is killed loses at most what it has not handled yet.
    pub fn flush(&mut self) -> Result<()> {
        let now = Instant::now();
        for session in self.open.values_mut() {
            session
                .events
                .flush()
                .with_context(|| format!("writing events.jsonl of session {}", session.id))?;
            session.events_flushed = now;
            session
                .replay
                .flush(now)
                .with_context(|| format!("session {}", session.id))?;
            for tab in session.tabs.values_mut() {
                tab.replay
                    .flush(now)
                    .with_context(|| format!("session {}", session.id))?;
            }
        }
        Ok(())
    }

    /// Writes the buffers of the open sessions that are due ([`flush_if_due`]),
    /// for a host that has more input to handle before it is idle.
    pub fn flush_due(&mut self, now: Instant) -> Result<()> {
        for session in self.open.values_mut() {
            flush_if_due(&mut session.events, &mut session.events_flushed, now)
                .with_context(|| format!("writing events.jsonl of session {}", session.id))?;
            session
                .replay
                .flush_due(now)
                .with_context(|| format!("session {}", session.id))?;
            for tab in session.tabs.values_mut() {
                tab.replay
                    .flush_due(now)
                    .with_context(|| format!("session {}", session.id))?;
            }
        }
        Ok(())
    }

    /// Opens session `id`; `redact` false records it with redaction off
    /// ([`Redactor::off`]).
    fn start(&mut self, id: &str, t: Millis, url: &str, title: &str, redact: bool) -> Result<()> {
        if self.open.contains_key(id) {
            bail!("session {id} is already being recorded");
        }
        let dir = self.session_dir(id)?;
        fs::create_dir_all(&self.sessions_dir)
            .with_context(|| format!("creating {}", self.sessions_dir.display()))?;
        // `create_dir`, not `create_dir_all`: never write into an earlier session's folder.
        // Private like the sessions folder, which an older install or the
        // user may have made readable to others.
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("creating {}", dir.display()))?;
        // The folder is this session's from here on. A start that fails or
        // panics after this removes it: it holds no more than the start, and
        // a folder without meta.json would look like a recording forever.
        let opened = panic::catch_unwind(AssertUnwindSafe(|| {
            self.open_session(id, &dir, t, url, title, redact)
        }));
        match opened {
            Ok(Ok(session)) => {
                self.open.insert(id.to_string(), session);
                Ok(())
            }
            Ok(Err(err)) => {
                remove_unstarted(&dir);
                Err(err)
            }
            Err(panicked) => {
                remove_unstarted(&dir);
                panic::resume_unwind(panicked)
            }
        }
    }

    /// Fills the new folder `dir` of session `id` and writes its first record.
    fn open_session(
        &mut self,
        id: &str,
        dir: &Path,
        t: Millis,
        url: &str,
        title: &str,
        redact: bool,
    ) -> Result<OpenSession> {
        // The new folder's name lasts through a crash of the system, as its files do.
        sync_dir(&self.sessions_dir);
        fs::create_dir(dir.join(SHOTS_DIR)).context("creating the shots folder")?;
        let events = File::create_new(dir.join(EVENTS_FILE)).context("creating events.jsonl")?;
        self.started += 1;
        let mut session = OpenSession {
            id: id.to_string(),
            started: self.started,
            dir: dir.to_path_buf(),
            events: BufWriter::with_capacity(WRITE_BUFFER, events),
            redactor: if redact { Redactor::new() } else { Redactor::off() },
            unsaved_redactions: 0,
            screenshots: 0,
            bytes_written: 0,
            max_bytes: self.max_session_bytes,
            dropped: 0,
            child_bytes: 0,
            max_child_bytes: self.max_child_event_bytes,
            child_dropped: 0,
            replay: ReplayLog::new(dir, self.max_replay_bytes),
            max_replay_bytes: self.max_replay_bytes,
            last_shot: LastShot::None,
            tab: FIRST_TAB,
            written_tab: FIRST_TAB,
            tabs: BTreeMap::new(),
            closed_tabs: Vec::new(),
            video: VideoState::None,
            max_video_bytes: self.max_video_bytes,
            noise: NoiseFilter::default(),
            shots_uncovered: false,
            line: Vec::new(),
            events_flushed: Instant::now(),
        };
        let url = session.redactor.redact_url(url);
        let title = session.redactor.redact_text(title);
        session.append(&Record::SessionStart {
            t,
            url,
            title,
            redacted: redact,
        })?;
        #[cfg(test)]
        if self.panic_in == Some("session-start") {
            panic!("a bug while starting a session");
        }
        Ok(session)
    }

    fn finish(&mut self, id: &str, t: Millis, reason: &str) -> Result<PathBuf> {
        let Some(session) = self.open.remove(id) else {
            bail!("session {id} is not being recorded");
        };
        #[cfg(test)]
        if self.panic_in == Some("session-end") {
            panic!("a bug while saving a session");
        }
        session
            .finish(t, reason)
            .with_context(|| format!("saving session {id}"))
    }

    /// Session IDs come from the extension; keep them to a safe file name.
    fn session_dir(&self, id: &str) -> Result<PathBuf> {
        if !is_session_name(id) {
            bail!("invalid session id {}", log::quote(id));
        }
        Ok(self.sessions_dir.join(id))
    }
}

/// The rule for session IDs, which become folder names: 1 to 64 ASCII
/// letters, digits, `.`, `_` or `-`, not starting with `.`. The CLI accepts
/// only such names too.
pub(crate) fn is_session_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !name.starts_with('.')
}

/// Removes the folder of a session that did not start, logging what happens.
fn remove_unstarted(dir: &Path) {
    match fs::remove_dir_all(dir) {
        Ok(()) => log::info(&format!(
            "removed {} of a session that could not start",
            dir.display()
        )),
        Err(err) => log::info(&format!(
            "error removing {} of a session that could not start: {err}",
            dir.display()
        )),
    }
}

/// Redacts a step: its URL, its value and every text field the page gave for
/// the element, its tag, role and type included. Values typed into password
/// fields are never kept, whatever the extension sent. Only a page-change
/// step says what it did, an `open` when the extension did not say.
fn redact_step(
    redactor: &mut Redactor,
    t: Millis,
    kind: StepKind,
    element: Element,
    url: &str,
    value: Option<String>,
    (navigation, source): (Option<Navigation>, Option<NavigationSource>),
) -> Record {
    let (navigation, source) = match kind {
        StepKind::Navigate => (Some(navigation.unwrap_or(Navigation::Open)), source),
        _ => (None, None),
    };
    let is_password = !redactor.is_off() && element.input_type.eq_ignore_ascii_case("password");
    let value = value.map(|v| {
        if is_password {
            MASK.to_string()
        } else {
            redactor.redact_text(&v)
        }
    });
    let mut text = |field: String| redactor.redact_text(&field);
    let element = Element {
        tag: text(element.tag),
        role: text(element.role),
        name: text(element.name),
        testid: text(element.testid),
        testid_attr: text(element.testid_attr),
        id: text(element.id),
        input_type: text(element.input_type),
        placeholder: text(element.placeholder),
        ordinal: element.ordinal,
    };
    Record::Step {
        t,
        kind,
        element,
        url: redactor.redact_url(url),
        value,
        navigation,
        source,
    }
}

/// The most of a title and of a description kept, in characters: a title
/// is a line, a description a few paragraphs (the report keeps as much).
pub const MAX_DETAILS_TITLE: usize = 200;
pub const MAX_DETAILS_DESCRIPTION: usize = 4000;
/// The most of each taken in, twice what is kept: the text is redacted
/// before it is cut to its size, so a token that runs past the cut is masked
/// whole, not saved in part. The extension and the CLI send no more.
pub const MAX_DETAILS_TITLE_SENT: usize = 2 * MAX_DETAILS_TITLE;
pub const MAX_DETAILS_DESCRIPTION_SENT: usize = 2 * MAX_DETAILS_DESCRIPTION;

/// A stop's title and description, trimmed, redacted as free text (a token
/// pasted into a description is masked as one typed in a page would be),
/// then cut to their size. The title is one line.
fn redact_details(redactor: &mut Redactor, title: &str, description: &str) -> (String, String) {
    let clip = |text: &str, max: usize| -> String { text.trim_matches(is_space).chars().take(max).collect() };
    let title = cut_between_words(
        &title
            .split(is_space)
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        MAX_DETAILS_TITLE_SENT,
    );
    let description = cut_between_words(description, MAX_DETAILS_DESCRIPTION_SENT);
    let title = clip(&redactor.redact_text(&title), MAX_DETAILS_TITLE);
    let description = clip(&redactor.redact_text(&description), MAX_DETAILS_DESCRIPTION);
    (title, description)
}

/// What the title, the description and their cuts take for a space: Rust's
/// whitespace and U+FEFF, the same set as `SPACE` in
/// extension/src/messages.js (JavaScript's `\s` and U+0085), so the
/// extension, the CLI and the host cut and join in the same places.
pub fn is_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

/// The most characters [`cut_between_words`] gives up to cut between words
/// rather than through one.
const MAX_WORD_LOSS: usize = 100;
/// A run of token characters longer than this, cut through, is cut at its
/// start instead (when that loses at most [`MAX_WORD_LOSS`]).
const TOKEN_RUN: usize = 16;

/// `text`, trimmed, cut to at most `max` characters, so that a token cut in
/// half is not redacted as a shorter one that no rule recognises: a cut
/// through a word drops that word, if that loses at most 100 characters;
/// else a cut through a run of token characters (letters, digits, `_-.~+%`)
/// longer than 16 drops that run, under the same limit; else (Chinese or
/// Japanese, one long address) it cuts at `max`.
pub fn cut_between_words(text: &str, max: usize) -> String {
    let text = text.trim_matches(is_space);
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        return text.to_string();
    }
    let token = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '~' | '+' | '%');
    let end = if is_space(chars[max]) {
        max
    } else {
        let word = (0..max).rev().take_while(|&i| !is_space(chars[i])).count();
        let run_back = (0..max).rev().take_while(|&i| token(chars[i])).count();
        let run_on = chars[max..].iter().take_while(|&&c| token(c)).count();
        if word <= MAX_WORD_LOSS {
            max - word
        } else if run_back > 0 && run_on > 0 && run_back + run_on > TOKEN_RUN && run_back <= MAX_WORD_LOSS {
            max - run_back
        } else {
            max
        }
    };
    chars[..end]
        .iter()
        .collect::<String>()
        .trim_end_matches(is_space)
        .to_string()
}

/// The longest text kept of an environment's names and versions.
const MAX_ENVIRONMENT_TEXT: usize = 200;

/// A size a viewport or a screen can have, in CSS pixels.
fn is_size(size: &crate::protocol::Size) -> bool {
    (1..=100_000).contains(&size.width) && (1..=100_000).contains(&size.height)
}

/// Redacts where a session was recorded: the address gets the URL pass, the
/// title and every name the text pass, each cut to a size such a value has.
/// Sizes and ratios that are no sizes (negative, not finite) are left out.
fn redact_environment(redactor: &mut Redactor, info: Environment) -> Environment {
    let mut text = |value: Option<String>| {
        value
            .map(|v| redactor.redact_text(&v.chars().take(MAX_ENVIRONMENT_TEXT).collect::<String>()))
            .filter(|v| !v.is_empty())
    };
    let software = |s: Option<Software>, text: &mut dyn FnMut(Option<String>) -> Option<String>| {
        s.map(|s| Software {
            name: text(Some(s.name)).unwrap_or_default(),
            version: text(Some(s.version)).unwrap_or_default(),
        })
        .filter(|s| !s.name.is_empty() || !s.version.is_empty())
    };
    let ratio = |n: Option<f64>| n.filter(|n| n.is_finite() && *n > 0.0 && *n < 100.0);
    let browser = software(info.browser, &mut text);
    let os = software(info.os, &mut text);
    let language = text(info.language);
    let timezone = text(info.timezone);
    let title = text(info.title);
    let extension_version = text(info.extension_version);
    let connection = info.connection.map(|c| Connection {
        effective_type: text(c.effective_type),
        downlink: c.downlink.filter(|n| n.is_finite() && *n >= 0.0),
        rtt: c.rtt.filter(|n| n.is_finite() && *n >= 0.0),
    });
    let url = info.url.map(|url| {
        redactor.redact_url(
            &url.chars()
                .take(crate::report::model::MAX_TEXT)
                .collect::<String>(),
        )
    });
    Environment {
        browser,
        os,
        viewport: info.viewport.filter(is_size),
        screen: info.screen.filter(is_size),
        device_pixel_ratio: ratio(info.device_pixel_ratio),
        zoom: ratio(info.zoom),
        language,
        timezone,
        utc_offset_minutes: info.utc_offset_minutes.filter(|m| m.unsigned_abs() <= 18 * 60),
        connection,
        url,
        title,
        extension_version,
    }
}

/// Reads a session's records back from its events file, whole, so it suits
/// tests and small sessions; the report streams the file instead. Lines that
/// cannot be read are skipped: a host killed mid-write leaves a cut-off last
/// line, and a newer stepcast may write records this one does not know.
pub fn read_records(dir: &Path) -> Result<Vec<Record>> {
    let path = dir.join(EVENTS_FILE);
    // Bytes, not a string: a cut-off line can end inside a UTF-8 character.
    let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    Ok(bytes
        .split(|&b| b == b'\n')
        .filter(|line| !line.trim_ascii().is_empty())
        .filter_map(|line| crate::json::from_slice(line).ok())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::CaptureMode;
    use serde_json::json;

    /// The first bytes of a JPEG, base64.
    const JPEG: &str = "/9j/4AAQ";

    fn end(id: &str) -> FromExtension {
        FromExtension::SessionEnd {
            session: id.into(),
            t: 2.0,
            reason: "stopped".into(),
        }
    }

    fn start(id: &str) -> FromExtension {
        FromExtension::SessionStart {
            limits: Vec::new(),
            session: id.into(),
            t: 1000.0,
            url: "https://app.test/login?token=abc".into(),
            title: "Login".into(),
            request: None,
            redact: true,
        }
    }

    #[test]
    fn records_a_session_with_redaction() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        store
            .handle(FromExtension::Cdp {
                session: "s1".into(),
                t: 1100.0,
                method: "Network.requestWillBeSent".into(),
                params: json!({"requestId": "1", "request": {"url": "https://app.test/api", "method": "POST",
                    "headers": {"Authorization": "Bearer secret-token-123"}}}),
            })
            .unwrap();
        store
            .handle(FromExtension::Step {
                session: "s1".into(),
                t: 1200.0,
                kind: StepKind::Input,
                element: Element::default(),
                url: "https://app.test/login".into(),
                value: Some("Bearer abc123def456ghi".into()),
                navigation: None,
                source: None,
            })
            .unwrap();
        store
            .handle(FromExtension::Shot {
                session: "s1".into(),
                t: 1300.0,
                label: "start".into(),
                data: "/9j/4AAQ".into(),
                unchanged: false,
                wait: None,
            })
            .unwrap();
        assert!(store.is_recording());
        let dir = store
            .handle(FromExtension::SessionEnd {
                session: "s1".into(),
                t: 2000.0,
                reason: "stopped".into(),
            })
            .unwrap()
            .expect("session folder");
        assert!(!store.is_recording());

        let raw = fs::read_to_string(dir.join("events.jsonl")).unwrap();
        assert!(!raw.contains("secret-token-123"));
        assert!(!raw.contains("token=abc"));
        let records = read_records(&dir).unwrap();
        assert_eq!(records.len(), 5);
        assert!(matches!(&records[3], Record::Shot { file, .. } if file == "shots/0001.jpg"));
        assert!(dir.join("shots/0001.jpg").exists());

        let meta: SessionMeta = serde_json::from_slice(&fs::read(dir.join("meta.json")).unwrap()).unwrap();
        assert_eq!(meta.screenshots, 1);
        assert_eq!(meta.redactions, 3);
    }

    /// Starts a session `s1`, with redaction on or off, hands it `messages`
    /// and ends it; returns its records.
    fn saved(redact: bool, messages: Vec<FromExtension>) -> Vec<Record> {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        let FromExtension::SessionStart {
            session,
            t,
            url,
            title,
            request,
            limits,
            ..
        } = start("s1")
        else {
            unreachable!()
        };
        store
            .handle(FromExtension::SessionStart {
                session,
                t,
                url,
                title,
                request,
                limits,
                redact,
            })
            .unwrap();
        for message in messages {
            store.handle(message).unwrap();
        }
        let dir = store
            .handle(FromExtension::SessionEnd {
                session: "s1".into(),
                t: 9000.0,
                reason: "stopped".into(),
            })
            .unwrap()
            .expect("session folder");
        read_records(&dir).unwrap()
    }

    fn details(title: &str, description: &str) -> FromExtension {
        FromExtension::Details {
            session: "s1".into(),
            t: 8000.0,
            title: title.into(),
            description: description.into(),
        }
    }

    fn saved_details(records: &[Record]) -> Vec<(String, String)> {
        records
            .iter()
            .filter_map(|r| match r {
                Record::Details {
                    title, description, ..
                } => Some((title.clone(), description.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_stops_title_and_description_are_saved_redacted_as_free_text() {
        let records = saved(
            true,
            vec![details(
                "Login fails with\n token ghp_abcdefghijklmnopqrstuvwxyz0123456789",
                "  Pasted: Authorization: Bearer abc123def456ghi789\nThen <b>nothing</b>.  ",
            )],
        );
        let kept = saved_details(&records);
        assert_eq!(kept.len(), 1);
        let (title, description) = &kept[0];
        // One line, the token masked.
        assert!(title.starts_with("Login fails with token "), "{title}");
        assert!(
            !title.contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789"),
            "{title}"
        );
        assert!(!description.contains("abc123def456ghi789"), "{description}");
        // Kept as text: the report escapes it.
        assert!(description.ends_with("\nThen <b>nothing</b>."), "{description}");
        assert!(description.starts_with("Pasted:"), "{description}");
        // Saved just before the end.
        assert!(matches!(records[records.len() - 2], Record::Details { .. }));
    }

    /// The field values the reviews of the screenshot cover listed, as
    /// secrets that showed and as plain text that was covered.
    fn cover_values() -> Vec<String> {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/screenshot-cover-values.json")).unwrap();
        serde_json::from_value(fixture["values"].clone()).unwrap()
    }

    fn open_store(redact: bool) -> (tempfile::TempDir, SessionStore) {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        let FromExtension::SessionStart {
            session,
            t,
            url,
            title,
            request,
            limits,
            ..
        } = start("s1")
        else {
            unreachable!()
        };
        store
            .handle(FromExtension::SessionStart {
                session,
                t,
                url,
                title,
                request,
                limits,
                redact,
            })
            .unwrap();
        (tmp, store)
    }

    #[test]
    fn a_screenshot_covers_a_field_value_exactly_when_its_step_would_mask_it() {
        let values = cover_values();
        assert!(values.len() > 300);
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        // Each value in a session of its own, so what one remembers (a
        // token seen before) does not decide another: typed (its step) and
        // then asked about for a screenshot of the field.
        for (i, value) in values.iter().enumerate() {
            let id = format!("v{i}");
            store.handle(start(&id)).unwrap();
            let masked = store.classify(&id, std::slice::from_ref(value));
            store
                .handle(FromExtension::Step {
                    session: id.clone(),
                    t: 2000.0,
                    kind: StepKind::Input,
                    element: Element {
                        tag: "input".into(),
                        input_type: "text".into(),
                        ..Element::default()
                    },
                    url: "https://app.test/".into(),
                    value: Some(value.clone()),
                    navigation: None,
                    source: None,
                })
                .unwrap();
            let end = FromExtension::SessionEnd {
                session: id,
                t: 9000.0,
                reason: "stopped".into(),
            };
            let dir = store.handle(end).unwrap().unwrap();
            let saved = read_records(&dir)
                .unwrap()
                .into_iter()
                .find_map(|r| match r {
                    Record::Step { value, .. } => value,
                    _ => None,
                })
                .unwrap();
            assert_eq!(masked, [saved != *value], "{value:?} is saved as {saved:?}");
        }
    }

    #[test]
    fn classifying_fails_closed_and_saves_nothing() {
        let values = vec!["blue mug".to_string(), "password=hunter2sunshine".to_string()];
        // A session the host does not record: everything is covered.
        let (_tmp, mut store) = open_store(true);
        assert_eq!(store.classify("other", &values), [true, true]);
        assert_eq!(store.classify("s1", &values), [false, true]);
        // Past the caps.
        let many = vec!["blue mug".to_string(); MAX_CLASSIFY_VALUES + 1];
        assert_eq!(store.classify("s1", &many).last(), Some(&true));
        assert_eq!(
            store.classify("s1", &["x".repeat(MAX_CLASSIFY_CHARS + 1)]),
            [true]
        );
        // Not counted among the session's redactions.
        let redactions = |store: &mut SessionStore| {
            let end = FromExtension::SessionEnd {
                session: "s1".into(),
                t: 9000.0,
                reason: "stopped".into(),
            };
            let dir = store.handle(end).unwrap().unwrap();
            let meta: SessionMeta =
                serde_json::from_slice(&fs::read(dir.join("meta.json")).unwrap()).unwrap();
            meta.redactions
        };
        let (_other, mut untouched) = open_store(true);
        assert_eq!(redactions(&mut store), redactions(&mut untouched));
        // Redaction off: nothing is covered.
        let (_tmp, mut store) = open_store(false);
        assert_eq!(store.classify("s1", &values), [false, false]);
    }

    /// A followed tab's screenshot is covered as its recording's first tab's
    /// is: its scoped name is the recording's session, while the tab is open;
    /// a tab that never joined, or left, is covered whole.
    #[test]
    fn a_followed_tabs_fields_are_classified_by_its_recordings_redactor() {
        let values = vec!["blue mug".to_string(), "password=hunter2sunshine".to_string()];
        let (_tmp, mut store) = open_store(true);
        assert_eq!(store.classify("s1:2", &values), [true, true], "not joined yet");
        store
            .handle(FromExtension::TabOpen {
                session: "s1".into(),
                t: 1500.0,
                tab: 2,
                url: "https://auth.test/".into(),
                title: String::new(),
                opener: Some(1),
                missed: 0,
            })
            .unwrap();
        assert_eq!(store.classify("s1:2", &values), store.classify("s1", &values));
        assert_eq!(store.classify("s1:2", &values), [false, true]);
        assert_eq!(store.classify("s1:3", &values), [true, true], "another tab");
        store
            .handle(FromExtension::TabClose {
                session: "s1".into(),
                t: 1600.0,
                tab: 2,
                reason: "target_closed".into(),
                title: String::new(),
            })
            .unwrap();
        assert_eq!(store.classify("s1:2", &values), [true, true], "left");
        // With redaction off, its tabs cover nothing either.
        let (_tmp, mut store) = open_store(false);
        store
            .handle(FromExtension::TabOpen {
                session: "s1".into(),
                t: 1500.0,
                tab: 2,
                url: String::new(),
                title: String::new(),
                opener: None,
                missed: 0,
            })
            .unwrap();
        assert_eq!(store.classify("s1:2", &values), [false, false]);
    }

    #[test]
    fn a_cut_through_a_word_drops_that_word() {
        assert_eq!(cut_between_words("  short  ", 10), "short");
        assert_eq!(cut_between_words("one two three", 7), "one two");
        assert_eq!(cut_between_words("one two three", 8), "one two");
        assert_eq!(cut_between_words("one two three", 6), "one");
        // A word cut through goes, unless that loses over 100 characters.
        assert_eq!(cut_between_words("ghp_abcdefghij", 5), "");
        assert_eq!(cut_between_words("日本語のテキスト", 3), "");
        let cjk = "日".repeat(300);
        assert_eq!(cut_between_words(&cjk, 200), "日".repeat(200));
        // One early space, then no other: a hard cut, not nearly nothing.
        let long = format!("a {}", "b".repeat(300));
        assert_eq!(cut_between_words(&long, 200).chars().count(), 200);
        // A long address: cut where the token the cut goes through starts.
        let url = format!(
            "https://x.test/{}/ghp_abcdefghijklmnopqrstuvwxyz0123",
            "p".repeat(150)
        );
        assert_eq!(
            cut_between_words(&url, 180),
            format!("https://x.test/{}/", "p".repeat(150))
        );
        assert_eq!(cut_between_words("é é é", 3), "é é");
        // U+0085 and U+FEFF are spaces here, as in the extension.
        assert_eq!(cut_between_words("one\u{85}two three", 6), "one");
        assert_eq!(cut_between_words("one\u{feff}two three", 6), "one");
        assert_eq!(cut_between_words("\u{feff} one \u{85}", 10), "one");
    }

    #[test]
    fn a_token_cut_where_the_host_stops_reading_is_not_saved_in_part() {
        // Past what the host takes in: the cut goes through the token, which goes whole.
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let description = format!("{}{token}", "x ".repeat((MAX_DETAILS_DESCRIPTION_SENT - 10) / 2));
        let records = saved(true, vec![details("t", &description)]);
        let (_, description) = &saved_details(&records)[0];
        assert!(!description.contains("ghp_"), "{description}");
    }

    #[test]
    fn a_token_the_size_of_a_title_or_description_cuts_is_masked_whole() {
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let title = format!("{} {token}", "y".repeat(MAX_DETAILS_TITLE - 12));
        let description = format!("{}{token}", "x ".repeat((MAX_DETAILS_DESCRIPTION - 10) / 2));
        let records = saved(true, vec![details(&title, &description)]);
        let (title, description) = &saved_details(&records)[0];
        assert!(!title.contains("ghp_abc"), "{title}");
        assert!(!description.contains("ghp_abc"), "{description}");
        assert!(title.ends_with(MASK), "{title}");
        assert_eq!(description.chars().count(), MAX_DETAILS_DESCRIPTION);
    }

    #[test]
    fn a_stops_details_are_kept_as_given_with_redaction_off_and_left_out_when_empty() {
        let secret = "token ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let records = saved(false, vec![details(secret, "")]);
        assert_eq!(saved_details(&records), [(secret.to_string(), String::new())]);
        let records = saved(true, vec![details("  ", "\n\t ")]);
        assert!(saved_details(&records).is_empty());
        // Cut to their size, by characters.
        let records = saved(true, vec![details(&"éé ".repeat(500), &"üü ".repeat(9000))]);
        let (title, description) = &saved_details(&records)[0];
        assert_eq!(title.chars().count(), MAX_DETAILS_TITLE);
        assert_eq!(description.chars().count(), MAX_DETAILS_DESCRIPTION);
    }

    #[test]
    fn a_page_change_step_keeps_how_it_came_and_other_steps_have_none() {
        let step = |kind, source| FromExtension::Step {
            session: "s1".into(),
            t: 1500.0,
            kind,
            element: Element::default(),
            url: "https://app.test/next".into(),
            value: None,
            navigation: (kind == StepKind::Navigate).then_some(Navigation::Open),
            source,
        };
        let records = saved(
            true,
            vec![
                step(StepKind::Navigate, Some(NavigationSource::Typed)),
                step(StepKind::Navigate, None),
                step(StepKind::Click, Some(NavigationSource::Link)),
            ],
        );
        let sources: Vec<_> = records
            .iter()
            .filter_map(|r| match r {
                Record::Step { kind, source, .. } => Some((*kind, *source)),
                _ => None,
            })
            .collect();
        assert_eq!(
            sources,
            [
                (StepKind::Navigate, Some(NavigationSource::Typed)),
                (StepKind::Navigate, None),
                (StepKind::Click, None),
            ]
        );
    }

    #[test]
    fn a_session_recorded_with_redaction_off_is_saved_as_it_came_and_says_so() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        let FromExtension::SessionStart {
            session,
            t,
            limits,
            request,
            ..
        } = start("s1")
        else {
            unreachable!()
        };
        store
            .handle(FromExtension::SessionStart {
                session,
                t,
                url: "https://app.test/cb?access_token=abc123secret".into(),
                title: "Token abc123secret".into(),
                request,
                limits,
                redact: false,
            })
            .unwrap();
        let params = json!({"requestId": "1", "request": {"url": "https://app.test/api?token=xyz789", "method": "POST",
            "headers": {"Authorization": "Bearer secret-token-123", "Cookie": "sid=s3cr3t"},
            "postData": "{\"password\":\"hunter2\"}"}});
        store
            .handle(FromExtension::Cdp {
                session: "s1".into(),
                t: 1100.0,
                method: "Network.requestWillBeSent".into(),
                params: params.clone(),
            })
            .unwrap();
        store
            .handle(FromExtension::Step {
                session: "s1".into(),
                t: 1200.0,
                kind: StepKind::Input,
                element: Element {
                    input_type: "password".into(),
                    name: "Password".into(),
                    ..Element::default()
                },
                url: "https://app.test/login?otp=123456".into(),
                value: Some("hunter2".into()),
                navigation: None,
                source: None,
            })
            .unwrap();
        let dir = store
            .handle(FromExtension::SessionEnd {
                session: "s1".into(),
                t: 2000.0,
                reason: "stopped".into(),
            })
            .unwrap()
            .expect("session folder");
        let records = read_records(&dir).unwrap();
        assert_eq!(
            records[0],
            Record::SessionStart {
                t: 1000.0,
                url: "https://app.test/cb?access_token=abc123secret".into(),
                title: "Token abc123secret".into(),
                redacted: false,
            }
        );
        assert!(matches!(&records[1], Record::Cdp { params: p, .. } if *p == params));
        assert!(matches!(&records[2], Record::Step { value: Some(v), url, .. }
            if v == "hunter2" && url == "https://app.test/login?otp=123456"));
        let raw = fs::read_to_string(dir.join(META_FILE)).unwrap();
        let meta: SessionMeta = serde_json::from_str(&raw).unwrap();
        assert!(!meta.redacted);
        assert_eq!(meta.redactions, 0);
        assert!(raw.contains("\"redacted\": false"), "{raw}");
    }

    #[test]
    fn a_session_recorded_as_usual_writes_meta_and_its_start_as_before() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        let dir = store
            .handle(FromExtension::SessionEnd {
                session: "s1".into(),
                t: 2000.0,
                reason: "stopped".into(),
            })
            .unwrap()
            .expect("session folder");
        let meta = fs::read_to_string(dir.join(META_FILE)).unwrap();
        assert!(!meta.contains("\"redacted\""), "{meta}");
        let events = fs::read_to_string(dir.join(EVENTS_FILE)).unwrap();
        assert!(!events.contains("\"redacted\""), "{events}");
    }

    #[test]
    fn page_change_steps_are_redacted_as_steps_are_and_only_they_say_what_they_did() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        let step = |t, kind, url: &str, navigation| FromExtension::Step {
            session: "s1".into(),
            t,
            kind,
            element: Element::default(),
            url: url.into(),
            value: None,
            navigation,
            source: None,
        };
        for message in [
            step(
                1100.0,
                StepKind::Navigate,
                "https://app.test/cb?code=4%2F0AX4XfWhabc123&state=x",
                Some(Navigation::Back),
            ),
            step(1200.0, StepKind::Navigate, "https://app.test/next", None),
            step(
                1300.0,
                StepKind::Click,
                "https://app.test/next",
                Some(Navigation::Reload),
            ),
        ] {
            store.handle(message).unwrap();
        }
        let dir = store
            .handle(FromExtension::SessionEnd {
                session: "s1".into(),
                t: 2000.0,
                reason: "stopped".into(),
            })
            .unwrap()
            .expect("session folder");
        let steps: Vec<_> = read_records(&dir)
            .unwrap()
            .into_iter()
            .filter_map(|record| match record {
                Record::Step { url, navigation, .. } => Some((url, navigation)),
                _ => None,
            })
            .collect();
        assert_eq!(
            steps,
            [
                (
                    "https://app.test/cb?code=[redacted]&state=x".to_string(),
                    Some(Navigation::Back)
                ),
                ("https://app.test/next".to_string(), Some(Navigation::Open)),
                ("https://app.test/next".to_string(), None),
            ]
        );
    }

    #[test]
    fn unknown_event_types_are_not_stored() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        store
            .handle(FromExtension::Cdp {
                session: "s1".into(),
                t: 1.5,
                method: "Network.eventSourceMessageReceived".into(),
                params: json!({"data": "token=abc"}),
            })
            .unwrap();
        let dir = store
            .handle(FromExtension::SessionEnd {
                session: "s1".into(),
                t: 2.0,
                reason: String::new(),
            })
            .unwrap()
            .unwrap();
        let records = read_records(&dir).unwrap();
        assert!(records.iter().all(|r| !matches!(r, Record::Cdp { .. })));
    }

    #[test]
    fn rejects_unsafe_session_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        for bad in ["../escape", "", ".hidden", "a/b"] {
            assert!(store.handle(start(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn events_for_unknown_sessions_are_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        let msg = FromExtension::Mark {
            session: "nope".into(),
            t: 1.0,
            text: "x".into(),
        };
        assert!(store.handle(msg).unwrap().is_none());
    }

    #[test]
    fn a_session_id_already_on_disk_is_not_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        let dir = store.handle(end("s1")).unwrap().unwrap();
        let before = fs::read_to_string(dir.join("events.jsonl")).unwrap();

        assert!(store.handle(start("s1")).is_err());
        assert!(!store.is_recording());
        assert_eq!(fs::read_to_string(dir.join("events.jsonl")).unwrap(), before);
    }

    #[test]
    fn step_text_is_redacted_and_password_values_are_never_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        let secret = "Bearer abc123def456ghi789";
        let step = |value: &str, input_type: &str| FromExtension::Step {
            session: "s1".into(),
            t: 1.0,
            kind: StepKind::Input,
            element: Element {
                name: format!("Key {secret}"),
                placeholder: format!("token={secret}"),
                input_type: input_type.into(),
                ..Element::default()
            },
            url: "https://app.test/".into(),
            value: Some(value.into()),
            navigation: None,
            source: None,
        };
        store.handle(step("hunter2", "password")).unwrap();
        store.handle(step("plain text", "text")).unwrap();
        let dir = store.handle(end("s1")).unwrap().unwrap();

        let raw = fs::read_to_string(dir.join("events.jsonl")).unwrap();
        assert!(!raw.contains("hunter2"));
        assert!(!raw.contains("abc123def456ghi789"));
        let values: Vec<_> = read_records(&dir)
            .unwrap()
            .into_iter()
            .filter_map(|r| match r {
                Record::Step { value, .. } => value,
                _ => None,
            })
            .collect();
        assert_eq!(values, vec![MASK.to_string(), "plain text".to_string()]);
    }

    #[test]
    fn the_environment_is_saved_redacted_with_the_host_version() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        let info: Environment = serde_json::from_value(json!({
            "browser": {"name": "Google Chrome", "version": "143.0.7499.40"},
            "os": {"name": "Windows", "version": "15.0.0"},
            "viewport": {"width": 1280, "height": 720},
            "screen": {"width": 0, "height": 4_000_000},
            "devicePixelRatio": 1.5, "zoom": -1.0, "utcOffsetMinutes": -2147483648i64,
            "language": "en-US", "timezone": "Asia/Kolkata",
            "connection": {"effectiveType": "4g", "downlink": -3.0, "rtt": 50.0},
            "url": "https://app.test/cb?token=env-secret-url", "title": "Reset for sam token=env-secret-title",
            "extensionVersion": "0.1.2"
        }))
        .unwrap();
        store
            .handle(FromExtension::Environment {
                session: "s1".into(),
                t: 1.0,
                phase: crate::protocol::EnvironmentPhase::Start,
                info,
            })
            .unwrap();
        let dir = store.handle(end("s1")).unwrap().unwrap();
        let raw = fs::read_to_string(dir.join("events.jsonl")).unwrap();
        assert!(!raw.contains("env-secret"), "{raw}");
        let records = read_records(&dir).unwrap();
        let Record::Environment { info, host, .. } = &records[1] else {
            panic!("no environment: {records:?}")
        };
        assert_eq!(host, env!("CARGO_PKG_VERSION"));
        assert_eq!(info.browser.as_ref().unwrap().version, "143.0.7499.40");
        assert_eq!(
            info.viewport,
            Some(crate::protocol::Size {
                width: 1280,
                height: 720
            })
        );
        assert_eq!(info.device_pixel_ratio, Some(1.5));
        assert_eq!(info.zoom, None, "no zoom is negative");
        assert_eq!(info.utc_offset_minutes, None, "no offset is 35,791,394 hours");
        assert_eq!(info.screen, None, "no screen is 0 pixels wide");
        let connection = info.connection.as_ref().unwrap();
        assert_eq!((connection.downlink, connection.rtt), (None, Some(50.0)));
        assert_eq!(info.timezone.as_deref(), Some("Asia/Kolkata"));
    }

    #[test]
    fn capture_modes_and_skipped_screenshots_are_saved_redacted() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        store
            .handle(FromExtension::CaptureMode {
                session: "s1".into(),
                t: 1.0,
                mode: CaptureMode::NoDebugger,
                reason: "Chrome refused the debugger (https://app.test/?token=mode-secret)".into(),
            })
            .unwrap();
        store
            .handle(FromExtension::ShotSkipped {
                session: "s1".into(),
                t: 1.5,
                label: "after input https://app.test/?token=label-secret".into(),
                reason: "the tab was not the one showing".into(),
            })
            .unwrap();
        let dir = store.handle(end("s1")).unwrap().unwrap();
        let raw = fs::read_to_string(dir.join("events.jsonl")).unwrap();
        assert!(
            !raw.contains("mode-secret") && !raw.contains("label-secret"),
            "{raw}"
        );
        let records = read_records(&dir).unwrap();
        assert!(matches!(
            &records[1],
            Record::CaptureMode { mode: CaptureMode::NoDebugger, reason, .. } if reason.starts_with("Chrome refused the debugger")
        ));
        assert!(
            matches!(&records[2], Record::ShotSkipped { reason, .. } if reason == "the tab was not the one showing")
        );
    }

    #[test]
    fn noise_requests_are_not_saved_with_their_later_events() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        let cdp = |method: &str, params: serde_json::Value| FromExtension::Cdp {
            session: "s1".into(),
            t: 1.0,
            method: method.into(),
            params,
        };
        let big = format!("data:image/png;base64,{}", "A".repeat(200_000));
        store
            .handle(cdp(
                "Network.requestWillBeSent",
                json!({"requestId": "1", "request": {"method": "GET", "url": big}}),
            ))
            .unwrap();
        store
            .handle(cdp("Network.loadingFinished", json!({"requestId": "1"})))
            .unwrap();
        store
            .handle(cdp(
                "Network.requestWillBeSent",
                json!({"requestId": "2", "request": {"method": "GET", "url": "chrome-extension://abc/x.png"}}),
            ))
            .unwrap();
        store
            .handle(cdp(
                "Network.requestWillBeSent",
                json!({"requestId": "3", "request": {"method": "GET", "url": "https://app.test/api"}}),
            ))
            .unwrap();
        store
            .handle(cdp("Network.loadingFinished", json!({"requestId": "3"})))
            .unwrap();
        let dir = store.handle(end("s1")).unwrap().unwrap();
        let ids: Vec<String> = read_records(&dir)
            .unwrap()
            .into_iter()
            .filter_map(|r| match r {
                Record::Cdp { params, .. } => Some(params["requestId"].as_str().unwrap().to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, ["3", "3"]);
    }

    #[test]
    fn end_reason_and_shot_label_are_redacted() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        store
            .handle(FromExtension::Shot {
                session: "s1".into(),
                t: 1.0,
                label: "at https://app.test/?token=label-secret".into(),
                data: JPEG.into(),
                unchanged: false,
                wait: None,
            })
            .unwrap();
        let dir = store
            .handle(FromExtension::SessionEnd {
                session: "s1".into(),
                t: 2.0,
                reason: "could not start: https://app.test/?token=reason-secret".into(),
            })
            .unwrap()
            .unwrap();
        let raw = fs::read_to_string(dir.join("events.jsonl")).unwrap();
        assert!(!raw.contains("label-secret"));
        assert!(!raw.contains("reason-secret"));
    }

    /// The first bytes of a WebP, base64.
    const WEBP: &str = "UklGRiQAAABXRUJQVlA4IA==";

    fn shot(data: &str, label: &str) -> FromExtension {
        FromExtension::Shot {
            session: "s1".into(),
            t: 1.0,
            label: label.into(),
            data: data.into(),
            unchanged: false,
            wait: None,
        }
    }

    fn unchanged_shot(label: &str) -> FromExtension {
        FromExtension::Shot {
            session: "s1".into(),
            t: 1.0,
            label: label.into(),
            data: String::new(),
            unchanged: true,
            wait: None,
        }
    }

    /// The `file` and `unchanged` of each screenshot record.
    fn shot_records(dir: &Path) -> Vec<(String, bool)> {
        read_records(dir)
            .unwrap()
            .into_iter()
            .filter_map(|r| match r {
                Record::Shot { file, unchanged, .. } => Some((file, unchanged)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn screenshots_that_are_neither_webp_nor_jpeg_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        let engine = base64::engine::general_purpose::STANDARD;
        for bad in [
            engine.encode("<html>"),
            engine.encode(b"\x89PNG\r\n\x1a\n"),
            engine.encode(b"RIFF\x24\0\0\0WAVEfmt "),
            "not base64!".into(),
            String::new(),
        ] {
            let err = store.handle(shot(&bad, "x")).unwrap_err();
            assert!(format!("{err:#}").contains("screenshot"), "{err:#}");
        }
        let dir = store.handle(end("s1")).unwrap().unwrap();
        assert_eq!(fs::read_dir(dir.join("shots")).unwrap().count(), 0);
        assert!(shot_records(&dir).is_empty());
    }

    #[test]
    fn webp_and_jpeg_screenshots_are_saved_under_their_own_extension() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        store.handle(shot(WEBP, "start")).unwrap();
        store.handle(shot(JPEG, "after click")).unwrap();
        store.handle(shot(WEBP, "end")).unwrap();
        let dir = store.handle(end("s1")).unwrap().unwrap();
        let files = ["shots/0001.webp", "shots/0002.jpg", "shots/0003.webp"];
        assert_eq!(shot_records(&dir), files.map(|file| (file.to_string(), false)));
        for file in files {
            let bytes = fs::read(dir.join(file)).unwrap();
            let format = ImageFormat::sniff(&bytes).unwrap();
            assert!(
                file.ends_with(format.extension()),
                "{file} holds a {}",
                format.name()
            );
        }
        let meta: SessionMeta = serde_json::from_slice(&fs::read(dir.join("meta.json")).unwrap()).unwrap();
        assert_eq!(meta.screenshots, 3);
    }

    #[test]
    fn an_unchanged_screenshot_names_the_last_one_saved() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        store.handle(shot(WEBP, "start")).unwrap();
        store.handle(unchanged_shot("after click")).unwrap();
        store
            .handle(unchanged_shot("after click https://app.test/?token=label-secret"))
            .unwrap();
        store.handle(shot(JPEG, "after input")).unwrap();
        store.handle(unchanged_shot("after submit")).unwrap();
        let dir = store.handle(end("s1")).unwrap().unwrap();
        assert_eq!(
            shot_records(&dir),
            [
                ("shots/0001.webp", false),
                ("shots/0001.webp", true),
                ("shots/0001.webp", true),
                ("shots/0002.jpg", false),
                ("shots/0002.jpg", true),
            ]
            .map(|(file, unchanged)| (file.to_string(), unchanged))
        );
        assert!(
            !fs::read_to_string(dir.join(EVENTS_FILE))
                .unwrap()
                .contains("label-secret")
        );
        assert_eq!(fs::read_dir(dir.join("shots")).unwrap().count(), 2);
        let meta: SessionMeta = serde_json::from_slice(&fs::read(dir.join("meta.json")).unwrap()).unwrap();
        // The start's address has a token too.
        assert_eq!((meta.screenshots, meta.redactions, meta.dropped), (2, 2, 0));
    }

    #[test]
    fn a_step_screenshot_keeps_how_it_waited_whole_or_unchanged() {
        use crate::protocol::{Busy, WaitOutcome};
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        let settled = ShotWait {
            step: 0.5,
            ms: 480,
            outcome: WaitOutcome::Settled,
            busy: vec![],
        };
        let busy = ShotWait {
            step: 0.8,
            ms: 3000,
            outcome: WaitOutcome::Timeout,
            busy: vec![Busy::Network],
        };
        let with_wait = |mut message: FromExtension, with: &ShotWait| {
            if let FromExtension::Shot { wait, .. } = &mut message {
                *wait = Some(with.clone());
            }
            message
        };
        store.handle(start("s1")).unwrap();
        store.handle(shot(WEBP, "start")).unwrap();
        store
            .handle(with_wait(shot(JPEG, "after click"), &settled))
            .unwrap();
        store
            .handle(with_wait(unchanged_shot("after input"), &busy))
            .unwrap();
        let dir = store.handle(end("s1")).unwrap().unwrap();
        let waits: Vec<Option<ShotWait>> = read_records(&dir)
            .unwrap()
            .into_iter()
            .filter_map(|r| match r {
                Record::Shot { wait, .. } => Some(wait),
                _ => None,
            })
            .collect();
        assert_eq!(waits, [None, Some(settled), Some(busy)]);
    }

    #[test]
    fn an_unchanged_screenshot_needs_a_saved_one_before_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        assert!(
            store.handle(unchanged_shot("after click")).is_err(),
            "none before it"
        );
        store.handle(shot(WEBP, "start")).unwrap();
        assert!(store.handle(shot("PGh0bWw+", "after click")).is_err());
        assert!(
            store.handle(unchanged_shot("after input")).is_err(),
            "the one before it was refused, so it is not the one this repeats"
        );
        let dir = store.handle(end("s1")).unwrap().unwrap();
        assert_eq!(shot_records(&dir), [("shots/0001.webp".to_string(), false)]);
    }

    #[test]
    fn an_unchanged_screenshot_is_dropped_with_the_one_it_repeats() {
        let tmp = tempfile::tempdir().unwrap();
        // Room for every record and the small pictures, not for the big one.
        let mut store = SessionStore::new(tmp.path()).with_size_limit(1000);
        let big = [&b"RIFF\0\0\0\0WEBP"[..], &[0; 2000]].concat();
        let big = base64::engine::general_purpose::STANDARD.encode(big);
        store.handle(start("s1")).unwrap();
        store.handle(shot(WEBP, "a")).unwrap();
        store.handle(shot(&big, "b")).unwrap();
        // Repeats b, which was not saved: it must not name a's picture.
        store.handle(unchanged_shot("c")).unwrap();
        store.handle(shot(WEBP, "d")).unwrap();
        store.handle(unchanged_shot("e")).unwrap();
        let dir = store.handle(end("s1")).unwrap().unwrap();
        assert_eq!(
            shot_records(&dir),
            [
                ("shots/0001.webp", false),
                ("shots/0002.webp", false),
                ("shots/0002.webp", true),
            ]
            .map(|(file, unchanged)| (file.to_string(), unchanged))
        );
        let meta: SessionMeta = serde_json::from_slice(&fs::read(dir.join("meta.json")).unwrap()).unwrap();
        assert_eq!((meta.screenshots, meta.dropped), (2, 2), "b, and c with it");
    }

    #[test]
    fn events_past_the_size_limit_are_dropped_and_counted() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path()).with_size_limit(300);
        store.handle(start("s1")).unwrap();
        for i in 0..20 {
            store
                .handle(FromExtension::Mark {
                    session: "s1".into(),
                    t: f64::from(i),
                    text: format!("note number {i}"),
                })
                .unwrap();
        }
        let dir = store.handle(end("s1")).unwrap().unwrap();

        let records = read_records(&dir).unwrap();
        assert!(matches!(records.last(), Some(Record::SessionEnd { .. })));
        let marks = records
            .iter()
            .filter(|r| matches!(r, Record::Mark { .. }))
            .count();
        assert!(marks > 0 && marks < 20, "{marks} marks kept");
        let meta: SessionMeta = serde_json::from_slice(&fs::read(dir.join("meta.json")).unwrap()).unwrap();
        assert_eq!(meta.dropped, 20 - marks);
    }

    #[test]
    fn events_of_frames_and_workers_past_their_share_are_dropped_and_counted() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path()).with_child_event_limit(1000);
        store.handle(start("s1")).unwrap();
        let event = |i: u32, child: bool| {
            let mut params =
                json!({"type": "log", "args": [{"type": "string", "value": format!("message {i}")}]});
            if child {
                params["stepcastTarget"] = json!({"type": "iframe", "origin": "https://ads.test"});
            }
            FromExtension::Cdp {
                session: "s1".into(),
                t: f64::from(i),
                method: "Runtime.consoleAPICalled".into(),
                params,
            }
        };
        for i in 0..40 {
            store.handle(event(i, true)).unwrap();
        }
        for i in 0..40 {
            store.handle(event(i, false)).unwrap();
        }
        let dir = store.handle(end("s1")).unwrap().unwrap();
        let records = read_records(&dir).unwrap();
        let (children, page): (Vec<_>, Vec<_>) = records
            .iter()
            .filter_map(|r| match r {
                Record::Cdp { params, .. } => Some(params.get("stepcastTarget").is_some()),
                _ => None,
            })
            .partition(|child| *child);
        assert!(
            !children.is_empty() && children.len() < 40,
            "{} kept",
            children.len()
        );
        assert_eq!(page.len(), 40, "the page's own events are not limited by it");
        let meta: SessionMeta = serde_json::from_slice(&fs::read(dir.join("meta.json")).unwrap()).unwrap();
        assert_eq!(
            (meta.child_events_dropped, meta.dropped),
            (40 - children.len(), 0)
        );
    }

    #[test]
    fn finish_all_ends_every_open_session() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("a")).unwrap();
        store.handle(start("b")).unwrap();
        store.handle(start("0-started-last")).unwrap();
        let (ids, dirs): (Vec<String>, Vec<PathBuf>) = store
            .finish_all(3.0, "host exited")
            .into_iter()
            .map(|(id, dir)| (id, dir.unwrap()))
            .unzip();
        assert_eq!(ids, ["a", "b", "0-started-last"]);
        assert_eq!(
            dirs,
            vec![
                tmp.path().join("a"),
                tmp.path().join("b"),
                tmp.path().join("0-started-last")
            ]
        );
        assert!(!store.is_recording());
        for dir in dirs {
            assert!(dir.join("meta.json").exists());
            let records = read_records(&dir).unwrap();
            assert!(
                matches!(records.last(), Some(Record::SessionEnd { reason, .. }) if reason == "host exited")
            );
        }
    }

    #[test]
    fn redactions_in_dropped_events_are_not_counted() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path()).with_size_limit(300);
        store.handle(start("s1")).unwrap();
        for i in 0..20 {
            store
                .handle(FromExtension::Mark {
                    session: "s1".into(),
                    t: f64::from(i),
                    text: format!("Bearer secret{i:02}abcdefghijklmnop"),
                })
                .unwrap();
        }
        let dir = store.handle(end("s1")).unwrap().unwrap();
        let raw = fs::read_to_string(dir.join(EVENTS_FILE)).unwrap();
        let meta: SessionMeta = serde_json::from_slice(&fs::read(dir.join(META_FILE)).unwrap()).unwrap();
        assert!(meta.dropped > 0);
        // The start URL's token and each saved mark's secret.
        assert_eq!(meta.redactions, raw.matches(MASK).count());
    }

    #[test]
    fn open_sessions_are_on_disk_after_a_flush() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        store
            .handle(FromExtension::Mark {
                session: "s1".into(),
                t: 1.0,
                text: "before the crash".into(),
            })
            .unwrap();
        store.flush().unwrap();
        let records = read_records(&tmp.path().join("s1")).unwrap();
        assert!(matches!(records.last(), Some(Record::Mark { text, .. }) if text == "before the crash"));
        assert!(store.is_recording());
    }

    #[test]
    fn a_busy_host_writes_its_buffers_by_size_and_age() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        store.flush().unwrap();
        let events = tmp.path().join("s1").join(EVENTS_FILE);
        let on_disk = || fs::metadata(&events).unwrap().len();
        let mark = |text: String| FromExtension::Mark {
            session: "s1".into(),
            t: 1.0,
            text,
        };
        let now = Instant::now();
        // A small line waits while it is young...
        let before = on_disk();
        store.handle(mark("a short note".into())).unwrap();
        store.flush_due(now).unwrap();
        assert_eq!(on_disk(), before, "nothing due yet");
        // ...and is written once it has waited long enough.
        store.flush_due(now + FLUSH_AGE).unwrap();
        assert!(on_disk() > before, "written by age");
        // Enough bytes are written at once, however young.
        let before = on_disk();
        let later = now + FLUSH_AGE;
        store.handle(mark("x".repeat(FLUSH_BYTES))).unwrap();
        store.flush_due(later).unwrap();
        assert!(on_disk() >= before + FLUSH_BYTES as u64, "written by size");
        let before = on_disk();
        store.handle(mark("y".repeat(100))).unwrap();
        store.flush_due(later).unwrap();
        assert_eq!(on_disk(), before, "the timer restarted at the last write");
    }

    #[test]
    fn element_tag_and_role_are_redacted() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        let secret = "Bearer abc123def456ghi789";
        store
            .handle(FromExtension::Step {
                session: "s1".into(),
                t: 1.0,
                kind: StepKind::Click,
                element: Element {
                    tag: format!("x-{secret}"),
                    role: secret.into(),
                    ..Element::default()
                },
                url: "https://app.test/".into(),
                value: None,
                navigation: None,
                source: None,
            })
            .unwrap();
        let dir = store.handle(end("s1")).unwrap().unwrap();
        let raw = fs::read_to_string(dir.join(EVENTS_FILE)).unwrap();
        assert!(!raw.contains("abc123def456ghi789"), "{raw}");
    }

    #[test]
    fn old_meta_without_dropped_still_reads() {
        let meta: SessionMeta = serde_json::from_str(r#"{"redactions": 2, "screenshots": 1}"#).unwrap();
        assert_eq!(meta.dropped, 0);
    }

    #[test]
    fn a_cut_off_session_still_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        let dir = store.handle(end("s1")).unwrap().unwrap();
        let mut bytes = fs::read(dir.join("events.jsonl")).unwrap();
        bytes.extend_from_slice(b"\n{\"type\":\"future-record\"}\n");
        // A last line cut inside "é", as a killed host leaves it.
        bytes.extend_from_slice(&"{\"type\":\"mark\",\"t\":3,\"text\":\"caf\u{e9}".as_bytes()[..30]);
        fs::write(dir.join("events.jsonl"), bytes).unwrap();

        let records = read_records(&dir).unwrap();
        assert_eq!(records.len(), 2);
        assert!(matches!(records.last(), Some(Record::SessionEnd { .. })));
    }

    #[test]
    fn a_missing_events_file_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let err = read_records(tmp.path()).unwrap_err();
        assert!(format!("{err:#}").contains("events.jsonl"), "{err:#}");
    }

    #[test]
    fn the_end_of_an_unknown_session_is_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        assert!(store.handle(end("never-started")).unwrap().is_none());
    }

    #[test]
    fn a_screenshot_and_its_record_are_kept_together_or_not_at_all() {
        let tmp = tempfile::tempdir().unwrap();
        // Room for the start record and the picture, not for the picture's record too.
        let mut store = SessionStore::new(tmp.path()).with_size_limit(110);
        store.handle(start("s1")).unwrap();
        store
            .handle(FromExtension::Shot {
                session: "s1".into(),
                t: 1.0,
                label: "x".into(),
                data: JPEG.into(),
                unchanged: false,
                wait: None,
            })
            .unwrap();
        let dir = store.handle(end("s1")).unwrap().unwrap();
        assert_eq!(fs::read_dir(dir.join("shots")).unwrap().count(), 0);
        let meta: SessionMeta = serde_json::from_slice(&fs::read(dir.join("meta.json")).unwrap()).unwrap();
        assert_eq!((meta.screenshots, meta.dropped), (0, 1));
    }

    #[test]
    fn finish_all_names_a_session_it_could_not_save() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("gone")).unwrap();
        fs::remove_dir_all(tmp.path().join("gone")).unwrap();
        let saved = store.finish_all(3.0, "host exited");
        assert!(
            matches!(saved.as_slice(), [(id, Err(_))] if id == "gone"),
            "{saved:?}"
        );
    }

    fn replay(id: &str, seq: u64, events: Vec<serde_json::Value>) -> FromExtension {
        FromExtension::Replay {
            session: id.into(),
            segment: "seg-1".into(),
            seq,
            events,
        }
    }

    fn page_with_text(text: &str) -> Vec<serde_json::Value> {
        vec![
            json!({"type": 4, "timestamp": 1100, "data": {"href": "https://app.test/?token=abc", "width": 800, "height": 600}}),
            json!({"type": 2, "timestamp": 1100, "data": {"node": {"type": 0, "id": 1, "childNodes": [
                {"type": 3, "id": 2, "textContent": text}
            ]}, "initialOffset": {"top": 0, "left": 0}}}),
        ]
    }

    #[test]
    fn replay_batches_are_redacted_into_their_own_file() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        store
            .handle(replay("s1", 0, page_with_text("key Bearer abc123def456ghi789")))
            .unwrap();
        let dir = store.handle(end("s1")).unwrap().unwrap();
        let replay = fs::read_to_string(dir.join(super::super::replay::REPLAY_FILE)).unwrap();
        assert_eq!(replay.lines().count(), 2);
        assert!(!replay.contains("abc123def456ghi789"), "{replay}");
        let meta: SessionMeta = serde_json::from_slice(&fs::read(dir.join(META_FILE)).unwrap()).unwrap();
        let replay_meta = meta.replay.expect("a replay was recorded");
        assert_eq!(replay_meta.events, 2);
        assert_eq!(replay_meta.bytes, replay.len() as u64);
        // The start URL's token, the replay's href and its bearer token.
        assert_eq!(meta.redactions, 3);
    }

    #[test]
    fn a_session_without_a_replay_says_nothing_of_one() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        let dir = store.handle(end("s1")).unwrap().unwrap();
        let raw = fs::read_to_string(dir.join(META_FILE)).unwrap();
        assert!(!raw.contains("replay"), "{raw}");
        assert!(!dir.join(super::super::replay::REPLAY_FILE).exists());
    }

    #[test]
    fn the_replay_stops_at_its_own_limit_and_counts_toward_the_session() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path()).with_replay_limit(200);
        store.handle(start("s1")).unwrap();
        let text = "x".repeat(300);
        store.handle(replay("s1", 0, page_with_text(&text))).unwrap();
        store
            .handle(FromExtension::Mark {
                session: "s1".into(),
                t: 1200.0,
                text: "still recorded".into(),
            })
            .unwrap();
        let dir = store.handle(end("s1")).unwrap().unwrap();
        let meta: SessionMeta = serde_json::from_slice(&fs::read(dir.join(META_FILE)).unwrap()).unwrap();
        let replay_meta = meta.replay.unwrap();
        assert_eq!(replay_meta.events, 1, "the snapshot did not fit");
        assert_eq!(replay_meta.stopped_at, Some(1100.0));
        assert_eq!(meta.dropped, 0, "the events file is not cut short");
        assert!(matches!(&read_records(&dir).unwrap()[1], Record::Mark { .. }));

        // A session whose limit the replay reaches stops the replay, not the events.
        let mut store = SessionStore::new(tmp.path()).with_size_limit(400);
        store.handle(start("s2")).unwrap();
        store.handle(replay("s2", 0, page_with_text(&text))).unwrap();
        let dir = store.handle(end("s2")).unwrap().unwrap();
        let meta: SessionMeta = serde_json::from_slice(&fs::read(dir.join(META_FILE)).unwrap()).unwrap();
        assert!(meta.replay.unwrap().stopped_at.is_some());
        assert!(fs::metadata(dir.join(EVENTS_FILE)).unwrap().len() < 400);
    }

    fn video_start(id: &str) -> FromExtension {
        FromExtension::VideoStart {
            session: id.into(),
            t: 1.5,
            source: VideoSource::Tab,
            mime: "video/webm;codecs=vp9<b>".into(),
        }
    }

    #[test]
    fn a_session_has_one_video_and_odd_mime_types_are_not_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        store.handle(video_start("s1")).unwrap();
        assert!(store.handle(video_start("s1")).is_err());
        let dir = store.handle(end("s1")).unwrap().unwrap();
        let videos: Vec<_> = read_records(&dir)
            .unwrap()
            .into_iter()
            .filter_map(|r| match r {
                Record::Video { mime, .. } => Some(mime),
                _ => None,
            })
            .collect();
        assert_eq!(videos, ["video/webm"]);
    }

    #[test]
    fn a_video_file_that_cannot_be_created_ends_the_video_with_why() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        // Something is in the way of the file.
        fs::create_dir(tmp.path().join("s1").join(VIDEO_FILE)).unwrap();
        let stopped = store
            .start_video("s1", 1.5, VideoSource::Tab, "video/webm")
            .unwrap()
            .expect("the video stops");
        assert!(stopped.contains(VIDEO_FILE), "{stopped}");
        // Its pieces and its end from the extension are ignored.
        let piece = base64::engine::general_purpose::STANDARD.encode([0x1a, 0x45, 0xdf, 0xa3]);
        assert_eq!(store.add_video("s1", 2.0, 0, &piece).unwrap(), None);
        store
            .handle(FromExtension::VideoEnd {
                session: "s1".into(),
                t: 3.0,
                reason: "stopped".into(),
            })
            .unwrap();
        let dir = store.handle(end("s1")).unwrap().unwrap();
        let ends: Vec<_> = read_records(&dir)
            .unwrap()
            .into_iter()
            .filter_map(|r| match r {
                Record::VideoEnd { reason, .. } => Some(reason),
                _ => None,
            })
            .collect();
        assert_eq!(ends, [stopped]);
    }

    #[test]
    fn a_video_that_never_started_says_why() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        let failed = FromExtension::VideoEnd {
            session: "s1".into(),
            t: 1.2,
            reason: "could not capture https://app.test/?token=abc".into(),
        };
        store.handle(failed.clone()).unwrap();
        // Told twice, it is recorded once; and a video cannot start after it.
        store.handle(failed).unwrap();
        store.handle(video_start("s1")).unwrap_err();
        let dir = store.handle(end("s1")).unwrap().unwrap();
        assert!(!dir.join(VIDEO_FILE).exists());
        let ends: Vec<_> = read_records(&dir)
            .unwrap()
            .into_iter()
            .filter_map(|r| match r {
                Record::VideoEnd { reason, bytes, .. } => Some((reason, bytes)),
                _ => None,
            })
            .collect();
        assert_eq!(
            ends,
            [(format!("could not capture https://app.test/?token={MASK}"), 0)]
        );
    }

    #[test]
    fn a_session_that_panics_while_starting_leaves_no_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.panic_in = Some("session-start");
        let started = panic::catch_unwind(AssertUnwindSafe(|| store.handle(start("s1"))));
        assert!(started.is_err());
        assert!(!store.is_recording());
        assert!(!tmp.path().join("s1").exists());
        // The name is free again, and an earlier session's folder is never removed.
        store.panic_in = None;
        store.handle(start("s1")).unwrap();
        store.handle(end("s1")).unwrap();
        assert!(store.handle(start("s1")).is_err());
        assert!(tmp.path().join("s1").join(META_FILE).exists());
    }

    #[test]
    fn a_screenshot_that_cannot_be_synced_is_left_out_of_a_complete_session() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path().to_path_buf());
        store.handle(start("s1")).unwrap();
        let shots = tmp.path().join("s1").join(SHOTS_DIR);
        fs::write(shots.join("0001.webp"), b"lost").unwrap();
        fs::write(shots.join("0002.webp"), b"kept").unwrap();
        FAILING_SYNC.set(Some("0001.webp".into()));
        let ended = store.handle(end("s1"));
        FAILING_SYNC.set(None);
        ended.unwrap();
        // The session is saved without it, and says so; the others stay.
        assert!(!shots.join("0001.webp").exists());
        assert!(shots.join("0002.webp").exists());
        let meta: SessionMeta =
            serde_json::from_slice(&fs::read(tmp.path().join("s1").join(META_FILE)).unwrap()).unwrap();
        assert_eq!(meta.shots_lost, 1);
    }

    #[test]
    fn a_screenshot_that_cannot_be_opened_is_kept_and_fails_the_session() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path().to_path_buf());
        store.handle(start("s1")).unwrap();
        // A picture that cannot be opened, even by root: a link to itself.
        let odd = tmp.path().join("s1").join(SHOTS_DIR).join("0001.webp");
        std::os::unix::fs::symlink(&odd, &odd).unwrap();
        let err = format!("{:#}", store.handle(end("s1")).unwrap_err());
        assert!(err.contains("writing the screenshots"), "{err}");
        assert!(odd.symlink_metadata().is_ok());
        assert!(!tmp.path().join("s1").join(META_FILE).exists());
    }

    #[test]
    fn a_session_whose_screenshots_folder_cannot_be_read_is_not_complete() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path().to_path_buf());
        store.handle(start("s1")).unwrap();
        let shots = tmp.path().join("s1").join(SHOTS_DIR);
        fs::remove_dir_all(&shots).unwrap();
        fs::write(&shots, "not a folder").unwrap();
        let err = format!("{:#}", store.handle(end("s1")).unwrap_err());
        assert!(err.contains("writing the screenshots"), "{err}");
        // meta.json is what says a session is complete.
        assert!(!tmp.path().join("s1").join(META_FILE).exists());
    }

    #[test]
    fn a_session_folder_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        // The sessions folder is one others may read.
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let mut store = SessionStore::new(tmp.path().to_path_buf());
        store.handle(start("s1")).unwrap();
        let mode = fs::metadata(tmp.path().join("s1")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}
