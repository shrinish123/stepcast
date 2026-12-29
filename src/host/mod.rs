//! The native messaging host. The browser starts this process when the
//! extension connects; it records sessions to disk and serves the control
//! socket the CLI uses.
//!
//! Threads and locks: the main thread reads the extension's messages from
//! stdin, and the control socket serves each CLI connection on its own thread.
//! They share one [`Host`] behind a mutex. The lock order is host, then
//! outbox, and nothing writes to the extension while it holds the host lock:
//! a browser that stops reading would otherwise stall every request, and the
//! host's exit with them. Messages the host itself sends (a report was built,
//! or could not be) are queued in the [`Host`] and sent once the lock is
//! released; control requests release it before they write to the extension
//! or wait for its answer. A session's report, which can take a while for a
//! large session, is built without the host lock too (see [`Ended`]).
//! Saving a session still touches the disk under the lock, and a file call
//! can block for minutes (macOS holds it while it asks the person whether
//! stepcast may use a protected folder, such as one on the Desktop): `stop`
//! waits for the lock only until its own deadline, and then answers from
//! what is on disk (see `control::stuck_reply`).
//!
//! Losing little: events are written to disk each time the host has handled
//! all the input it has read, and while it is kept busy, whenever 8 KiB wait
//! in a file's buffer or a quarter of a second has passed since it was last
//! written ([`store::FLUSH_BYTES`], [`store::FLUSH_AGE`]), so a host that is
//! killed loses at most that, and the messages still on their way. A panic
//! while handling one message is logged and that message skipped; the CLI
//! requests waiting on it are answered.
//!
//! Exiting: when the browser closes the connection, or the host receives
//! SIGTERM or SIGINT, the host gives up the control socket (so the CLI
//! reaches another Chrome profile's host), saves every open session, answers
//! the CLI requests still waiting, and gives their replies a moment to be
//! written. Chrome terminates a host about two seconds after closing its
//! connection, so all of this must be quick: sessions saved on the way out
//! get no report; `stepcast report` builds it later. A second SIGTERM or
//! SIGINT ends the host at once.

pub mod control;
pub(crate) mod files;
pub mod framing;
mod log;
mod noise;
pub mod replay;
mod signals;
pub mod store;
pub mod video;
mod waiting;

use crate::paths::Paths;
use crate::protocol::{
    ControlResponse, FailedSession, FromExtension, Millis, PROTOCOL, STILL_RECORDING, ToExtension,
};
use crate::redact::Redactor;
use anyhow::{Result, anyhow, bail};
use framing::Framed;
use std::cmp::Ordering as Order;
use std::collections::HashMap;
use std::io::{self, BufReader, Read, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use store::SessionStore;
use waiting::Waiting;

pub(crate) use files::write_atomic;
pub(crate) use waiting::WaitId;

/// Where messages to the extension go: stdout when running under the browser.
pub(crate) type Outbox = Arc<Mutex<dyn Write + Send>>;

/// How often a host whose control socket is taken by another host tries again.
const CONTROL_RETRY: Duration = Duration::from_secs(2);
/// How long an exiting host waits for control requests to write their replies.
const REPLY_GRACE: Duration = Duration::from_secs(1);
/// How long an exiting host waits for the host lock before it leaves
/// without saving the open sessions (their events are on disk already).
const LEAVE_LOCK_WAIT: Duration = Duration::from_secs(1);
/// How much of the extension's input the host reads at once.
const INPUT_BUFFER: usize = 64 * 1024;
/// The most of an extension error that is passed on to a waiting `start`.
const MAX_FORWARDED_ERROR: usize = 2048;
/// The most sessions whose failures [`Failures`] counts one by one.
const MAX_COUNTED_SESSIONS: usize = 256;

/// The answer to a request that needs a recording when there is none.
pub(crate) const NOTHING_RECORDED: &str = "nothing is being recorded";

/// The reason of a session the extension ended because it was asked to.
const STOPPED: &str = "stopped";

/// Set by the first thread to [`leave`]: only that one ends the process.
static LEAVING: AtomicBool = AtomicBool::new(false);

/// A session the extension ended, saved to its folder, whose report is still
/// to be built. Building can be slow for a large session, so
/// [`Host::receive`] hands it back to be built with [`Ended::complete`]
/// without holding the host lock, and then given to [`Host::report_built`].
#[derive(Debug)]
pub(crate) struct Ended {
    dir: PathBuf,
}

impl Ended {
    /// The session's folder.
    #[cfg(test)]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The session's name, its folder's name.
    pub fn session(&self) -> String {
        session_name(&self.dir)
    }

    /// Turns the session folder into the file people open, and returns its
    /// path. This is the slow part of saving a session: it runs without the
    /// host lock, and never on the way out (see [`Host::shutdown`]).
    pub fn complete(&self) -> Result<PathBuf> {
        crate::report::build(&self.dir)
    }
}

fn session_name(dir: &Path) -> String {
    dir.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Where a `stop` is, for a request that has waited long enough.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopStatus {
    /// A session it waits for is still being recorded.
    Recording,
    /// Its sessions have ended; reports are still being built.
    Building,
    /// Nothing left to wait for.
    Idle,
}

/// What the host needs to know about a message after handing it on.
struct About {
    kind: &'static str,
    session: Option<String>,
    request: Option<WaitId>,
}

impl About {
    fn of(msg: &FromExtension) -> Self {
        let (kind, session, request) = match msg {
            FromExtension::Hello { .. } => ("hello", None, None),
            FromExtension::Error { request, .. } => ("error", None, *request),
            FromExtension::SessionStart { session, request, .. } => {
                ("session-start", Some(session), *request)
            }
            FromExtension::Cdp { session, .. } => ("cdp", Some(session), None),
            FromExtension::Step { session, .. } => ("step", Some(session), None),
            FromExtension::Mark { session, .. } => ("mark", Some(session), None),
            FromExtension::Classify { session, .. } => ("classify", Some(session), None),
            FromExtension::Details { session, .. } => ("details", Some(session), None),
            FromExtension::Shot { session, .. } => ("shot", Some(session), None),
            FromExtension::Replay { session, .. } => ("replay", Some(session), None),
            FromExtension::SessionEnd { session, .. } => ("session-end", Some(session), None),
            FromExtension::VideoStart { session, .. } => ("video-start", Some(session), None),
            FromExtension::VideoChunk { session, .. } => ("video-chunk", Some(session), None),
            FromExtension::VideoEnd { session, .. } => ("video-end", Some(session), None),
            FromExtension::CaptureMode { session, .. } => ("capture-mode", Some(session), None),
            FromExtension::ShotSkipped { session, .. } => ("shot-skipped", Some(session), None),
            FromExtension::Environment { session, .. } => ("environment", Some(session), None),
        };
        Self {
            kind,
            session: session.cloned(),
            request,
        }
    }
}

/// Counts the messages the host could not handle, by session and kind, so
/// that a session whose every message fails (a full disk, say) logs the
/// first failure of each kind and then a count, not one line per message.
#[derive(Default)]
struct Failures(HashMap<(String, &'static str), usize>);

impl Failures {
    /// Counts one failure; whether it is the first of its session and kind,
    /// and so should be logged.
    fn count(&mut self, session: &str, kind: &'static str) -> bool {
        let known = self.0.keys().any(|(s, _)| s == session);
        // Past the limit, sessions share one count rather than grow the map.
        let session = if known || self.0.len() < MAX_COUNTED_SESSIONS {
            session
        } else {
            ""
        };
        let count = self.0.entry((session.to_string(), kind)).or_insert(0);
        *count += 1;
        *count == 1
    }

    /// Takes the counts of `session`, or of every session when `None`, as
    /// log lines for the failures that were not logged.
    fn summary(&mut self, session: Option<&str>) -> Vec<String> {
        let mut lines = Vec::new();
        self.0.retain(|(s, kind), count| {
            if session.is_some_and(|session| session != s) {
                return true;
            }
            if *count > 1 {
                let whose = if s.is_empty() {
                    String::new()
                } else {
                    format!("session {}: ", log::quote(s))
                };
                lines.push(format!(
                    "{whose}{} more {kind} messages failed after the first one logged",
                    *count - 1
                ));
            }
            false
        });
        lines.sort();
        lines
    }
}

/// What the extension said about itself in its `hello`.
#[derive(Debug, Clone, PartialEq)]
enum Extension {
    /// It has not said hello yet.
    Unknown,
    /// Its [`FromExtension::Hello`]: `version` is its manifest version, and
    /// `protocol` is `None` for an extension from before the field.
    ///
    /// `answered` turns true once the host's answer to the hello has been
    /// written (at once for an extension without a protocol, which gets
    /// none). Until then a `start` waits: the answer is queued under the
    /// host lock and written after it is released, so a `start` let through
    /// as soon as the hello was read could reach the extension first. An
    /// extension whose wait for the answer is over (a host that read its
    /// hello late) would then take this host for one from before the field.
    /// Waiting here keeps the order without writing to the extension under
    /// the host lock.
    Introduced {
        version: String,
        protocol: Option<u32>,
        answered: bool,
    },
}

/// An extension as people can tell it apart from another: its manifest
/// version and its protocol.
fn describe_extension(version: &str, protocol: u32) -> String {
    if version.is_empty() {
        format!("extension without a version, protocol {protocol}")
    } else {
        format!("extension {}, protocol {protocol}", log::quote(version))
    }
}

/// Several Chrome profiles share one control socket: the first host to
/// start serves it.
const ANOTHER_PROFILE: &str = "With several Chrome profiles, the extension connected may be another \
     profile's: click Reload on stepcast in every profile that has it, or close the other profiles.";

/// What is wrong with the extension of manifest `version` and `protocol`,
/// for people: `None` when it is this host's [`PROTOCOL`]. An extension
/// without one is protocol 1.
///
/// An older one is a worker Chrome kept running from before the extension's
/// folder was updated, which a Reload fixes, or a folder that is itself
/// older than this app (the app was installed from another checkout than
/// the one Chrome loads), which a Reload does not: the host cannot tell
/// which, so it names both.
pub(crate) fn protocol_mismatch(version: &str, protocol: Option<u32>) -> Option<String> {
    let theirs = protocol.unwrap_or(1);
    let extension = describe_extension(version, theirs);
    match theirs.cmp(&PROTOCOL) {
        Order::Equal => None,
        Order::Less => Some(format!(
            "the stepcast extension in the browser is out of date ({extension}; this stepcast app \
             needs protocol {PROTOCOL}): open chrome://extensions and click Reload on stepcast, as \
             Chrome keeps running an unpacked extension's old background code until then. If that \
             does not help, the folder Chrome loads stepcast from is older than this app: update \
             it to the checkout this app was installed from, then click Reload. {ANOTHER_PROFILE}"
        )),
        Order::Greater => Some(format!(
            "this stepcast app is older than the extension in the browser ({extension}; this app \
             speaks protocol {PROTOCOL}): update the app (`cargo install --path .` in the checkout \
             Chrome loads stepcast from), then reload the extension on chrome://extensions or \
             restart the browser. {ANOTHER_PROFILE}"
        )),
    }
}

/// The note at the start of a session an out-of-date extension recorded
/// (see [`Host::note_mismatch`]). Short, for the report's step list, which
/// cuts long notes; [`protocol_mismatch`] has the longer story.
const OLDER_EXTENSION_NOTE: &str = "Recorded by an out-of-date stepcast extension, so parts may be \
     missing. Click Reload on stepcast in chrome://extensions; if that does not help, update its \
     folder to this app's version.";
/// The same for an extension newer than the app.
const NEWER_EXTENSION_NOTE: &str = "Recorded by a stepcast extension newer than the stepcast app, \
     so parts may be missing: update the app from the checkout Chrome loads stepcast from.";

/// The notes in a session whose `start` gave up before it began (see
/// [`Host::late_start`]): when it was stopped, and when it was left recording.
const LATE_START_STOPPED_NOTE: &str = "This recording began after `stepcast start` had given up on it and \
     reported a failure, so stepcast stopped it.";
const LATE_START_NOTE: &str = "This recording began after `stepcast start` had given up on it and \
     reported a failure; `stepcast stop` ends it.";

/// Whether `messages` include the host's answer to a hello.
fn answers_hello(messages: &[ToExtension]) -> bool {
    messages
        .iter()
        .any(|msg| matches!(msg, ToExtension::Hello { .. }))
}

/// Shared state of a running host.
pub(crate) struct Host {
    paths: Paths,
    store: SessionStore,
    waiting: Waiting,
    /// Sessions that ended whose reports are being built.
    building: Vec<PathBuf>,
    /// Messages for the extension, sent once the host lock is released.
    outgoing: Vec<ToExtension>,
    /// Set by [`Host::shutdown`]: why requests made after it fail.
    gone: Option<String>,
    /// Redacts the extension's error messages before they go to the host log.
    log_redactor: Redactor,
    failures: Failures,
    extension: Extension,
    /// The `start` requests that asked for a recording with redaction on
    /// (all but `--no-redact`), until their session-start: one that says
    /// redaction is off anyway is recorded with it on.
    redacted_starts: std::collections::HashSet<WaitId>,
    /// Why the last recording ended, when the extension ended it by itself
    /// (an out-of-date worker, a closed tab), or the last error it sent with
    /// no request to answer: until a session starts, a request that finds
    /// nothing recorded is told (see [`Host::nothing_recorded`]).
    last_end: Option<String>,
}

/// The most of [`Host::last_end`] kept.
const MAX_LAST_END: usize = 512;

/// `start` requests noted in [`Host::redacted_starts`] at most; past it the
/// oldest unanswered ones (abandoned) are forgotten, all at once.
const MAX_REDACTED_STARTS: usize = 256;

impl Host {
    pub fn new(paths: Paths) -> Self {
        Self {
            store: SessionStore::new(paths.sessions()),
            paths,
            waiting: Waiting::default(),
            building: Vec::new(),
            outgoing: Vec::new(),
            gone: None,
            log_redactor: Redactor::new(),
            failures: Failures::default(),
            extension: Extension::Unknown,
            redacted_starts: std::collections::HashSet::new(),
            last_end: None,
        }
    }

    /// What a request that needs a recording is told when there is none:
    /// [`NOTHING_RECORDED`], with why the last one ended when the extension
    /// ended it by itself, as nothing else would say so.
    pub fn nothing_recorded(&self) -> String {
        match &self.last_end {
            Some(why) => format!("{NOTHING_RECORDED} ({why})"),
            None => NOTHING_RECORDED.to_string(),
        }
    }

    /// Text from the extension for [`Host::last_end`]: redacted and cut short.
    fn plain_from_extension(&mut self, text: &str) -> String {
        let (short, cut) = shorten(text, MAX_LAST_END);
        let mut text = self.log_redactor.redact_text(short);
        if cut {
            text.push_str("...");
        }
        text
    }

    /// Notes how the session that `reason` ended went, for
    /// [`Host::nothing_recorded`]: nothing for one stopped as asked;
    /// Chrome's codes (`target_closed`) said as the report says them.
    fn note_session_end(&mut self, reason: &str, saved: bool) {
        if reason == STOPPED {
            self.last_end = None;
            return;
        }
        let why = crate::report::view::end_reason(&self.plain_from_extension(reason));
        // "recording was canceled from ...": the recording is named already.
        let why = match why.strip_prefix("recording ") {
            Some(rest) => format!("it {rest}"),
            None => why,
        };
        self.last_end = Some(if saved {
            format!("the last recording was saved; it ended because {why}")
        } else {
            format!("the last recording could not be saved; it ended because {why}")
        });
    }

    /// Notes that the `start` `id` asked for redaction on (`redact`), so its
    /// session is redacted whatever its session-start says.
    pub fn note_start_redaction(&mut self, id: WaitId, redact: bool) {
        if !redact {
            return;
        }
        if self.redacted_starts.len() >= MAX_REDACTED_STARTS {
            self.redacted_starts.clear();
        }
        self.redacted_starts.insert(id);
    }

    /// A host whose extension has said hello, of this host's protocol.
    #[cfg(test)]
    pub fn introduced(paths: Paths) -> Self {
        let mut host = Self::new(paths);
        host.extension = Extension::Introduced {
            version: "test".into(),
            protocol: Some(PROTOCOL),
            answered: true,
        };
        host
    }

    /// The sessions being recorded, each with its folder.
    pub fn open_sessions(&self) -> Vec<(String, PathBuf)> {
        let ids = self.store.open_ids();
        ids.into_iter()
            .map(|id| {
                let dir = self.paths.session(&id);
                (id, dir)
            })
            .collect()
    }

    pub fn is_recording(&self) -> bool {
        self.store.is_recording()
    }

    /// Fails once the extension has gone away.
    pub fn check_connected(&self) -> Result<()> {
        match &self.gone {
            Some(gone) => bail!("{gone}"),
            None => Ok(()),
        }
    }

    /// Whether the extension can record for this host: `None` until it has
    /// said hello and the host's answer has been written (see
    /// [`Extension::Introduced`]), then an error saying what to do when it
    /// speaks another [`PROTOCOL`] (an out-of-date extension would record
    /// only part of a session, without a word).
    pub fn check_extension(&self) -> Option<Result<()>> {
        match &self.extension {
            Extension::Unknown | Extension::Introduced { answered: false, .. } => None,
            Extension::Introduced {
                version, protocol, ..
            } => Some(match protocol_mismatch(version, *protocol) {
                Some(mismatch) => Err(anyhow!("{mismatch}")),
                None => Ok(()),
            }),
        }
    }

    /// The host's answer to the extension's hello has been written: a
    /// `start` may follow it now.
    pub fn hello_answered(&mut self) {
        if let Extension::Introduced { answered, .. } = &mut self.extension {
            *answered = true;
        }
    }

    /// Fails when nothing is being recorded, or the extension has gone away.
    pub fn require_recording(&self) -> Result<()> {
        self.check_connected()?;
        if !self.is_recording() {
            bail!("{}", self.nothing_recorded());
        }
        Ok(())
    }

    /// Registers a CLI request to be answered when the session it asks for
    /// starts, or with the error the extension reports instead. Its ID goes
    /// to the extension as the `start`'s `request`. `gave_up`, when given,
    /// says whether the request gave up waiting (see [`waiting::GaveUp`]).
    pub fn wait_for_start(
        &mut self,
        reply: Sender<ControlResponse>,
        gave_up: Option<waiting::GaveUp>,
    ) -> WaitId {
        let id = self.waiting.next_id();
        match &self.gone {
            Some(gone) => drop(reply.send(gone_response(gone))),
            None => self.waiting.wait_for_start(id, reply, gave_up),
        }
        id
    }

    /// Registers a `stop`, to be answered once the sessions being recorded
    /// now have ended and their reports are built, with the reports of the
    /// sessions that ended meanwhile and have their reports by then (see
    /// [`Host::give_up_stop`] for those that do not). Sessions that start later (from the
    /// popup, say) do not keep it waiting.
    ///
    /// Registered while nothing is recorded, it waits for the sessions that
    /// start during its grace instead (the extension may be starting a tab
    /// as it gets `stop`, and then ends it too), until [`Host::end_grace`].
    /// It is then answered when such a session is saved, or when a session
    /// the host did not record ends (the extension may record a tab whose
    /// start the host refused).
    pub fn wait_for_stop(&mut self, reply: Sender<ControlResponse>) -> WaitId {
        let id = self.waiting.next_id();
        match &self.gone {
            Some(gone) => drop(reply.send(gone_response(gone))),
            None => {
                let earlier = self.building.iter().map(|dir| session_name(dir)).collect();
                self.waiting
                    .wait_for_stop(id, reply, self.store.open_ids(), earlier);
            }
        }
        id
    }

    /// Ends the grace of the `stop` request `id`: a session that starts
    /// after it does not keep the request waiting.
    pub fn end_grace(&mut self, id: WaitId) {
        self.waiting.end_adoption(id);
    }

    /// Where the `stop` request `id` is.
    pub fn stop_status(&self, id: WaitId) -> StopStatus {
        let sessions = self.waiting.stop_sessions(id).unwrap_or_default();
        if sessions.iter().any(|s| self.store.is_open(s)) {
            StopStatus::Recording
        } else if sessions.iter().any(|s| self.is_building(s)) {
            StopStatus::Building
        } else {
            StopStatus::Idle
        }
    }

    fn is_building(&self, session: &str) -> bool {
        self.building.iter().any(|dir| session_name(dir) == session)
    }

    /// Gives up on the `stop` request `id`, which has waited long enough:
    /// the reports and failures of the sessions that ended, with the ones it
    /// still waits for, and any that ended meanwhile whose report is not
    /// built yet, listed as failed too. `None` when no session ended, or it
    /// was answered meanwhile.
    pub fn give_up_stop(&mut self, id: WaitId) -> Option<ControlResponse> {
        let (store, paths, building) = (&self.store, &self.paths, &self.building);
        let unbuilt: Vec<_> = building.iter().map(|dir| session_name(dir)).collect();
        self.waiting.take_partial(id, &unbuilt, |session| {
            let dir = paths.session(session);
            let reason = if store.is_open(session) {
                format!(
                    "session {session} {STILL_RECORDING}: the extension did not end it in time; \
                     run `stepcast stop` again, or close the tab"
                )
            } else if unbuilt.iter().any(|s| s == session) {
                format!(
                    "session {session} was saved in {}, but its report was not ready in time; \
                     if none appears there, build it with `stepcast report {session}`",
                    dir.display()
                )
            } else {
                return None;
            };
            Some(FailedSession {
                session: session.to_string(),
                dir: dir.display().to_string(),
                reason,
            })
        })
    }

    /// Stops waiting for the `start` request `id`, remembering it in case
    /// the extension answers it after all.
    pub fn abandon_start(&mut self, id: WaitId) {
        self.waiting.abandon_start(id);
    }

    /// The `start` that asked for `session` gave up before this answer, so
    /// the CLI was told it failed: the tab must not record unnoticed. The
    /// extension can only stop everything, so it is told to when nothing
    /// else is recording or starting; otherwise the next `stop` ends it.
    /// Either way the session says in its report what happened.
    fn late_start(&mut self, session: &str, t: Millis) {
        let alone = !self.waiting.has_starts() && self.store.open_ids() == [session];
        log::info(&format!(
            "session {}: started after its `start` had given up; {}",
            log::quote(session),
            if alone {
                "stopping it"
            } else {
                "left recording, as others are"
            }
        ));
        if alone {
            self.note(session, t, LATE_START_STOPPED_NOTE);
            self.outgoing.push(ToExtension::stop());
        } else {
            self.note(session, t, LATE_START_NOTE);
        }
    }

    /// Adds a note of the host's own to `session`.
    fn note(&mut self, session: &str, t: Millis, text: &str) {
        let note = FromExtension::Mark {
            session: session.to_string(),
            t,
            text: text.to_string(),
        };
        if let Err(err) = self.store.handle(note) {
            log::info(&format!("error: adding a note: {err:#}"));
        }
    }

    /// Forgets a request that stopped waiting, so it does not count later.
    pub fn forget(&mut self, id: WaitId) {
        self.waiting.forget(id);
    }

    /// Takes the messages for the extension, to be sent without the host lock.
    pub fn take_outgoing(&mut self) -> Vec<ToExtension> {
        std::mem::take(&mut self.outgoing)
    }

    /// Writes the events of the open sessions to disk.
    pub fn flush(&mut self) {
        let flushed = self.store.flush();
        self.flushed(flushed);
    }

    /// Writes the events of the open sessions whose buffers are due (see
    /// [`store::FLUSH_BYTES`]), while more input waits.
    pub fn flush_due(&mut self) {
        let flushed = self.store.flush_due(Instant::now());
        self.flushed(flushed);
    }

    fn flushed(&mut self, result: Result<()>) {
        if let Err(err) = result
            && self.failures.count("", "flush")
        {
            log::info(&format!("error: {err:#}"));
        }
    }

    /// Handles one message from the extension, building the report of a
    /// session that ends in place, while the caller holds the host lock,
    /// and sends what the host has for the extension. The host itself uses
    /// [`Host::handle_message`], and builds reports without the lock.
    #[cfg(test)]
    pub fn on_extension_message(&mut self, msg: FromExtension, outbox: &Outbox) -> Result<()> {
        let result = self.receive(msg).and_then(|ended| match ended {
            Some(ended) => {
                let built = ended.complete();
                self.report_built(ended, built)
            }
            None => Ok(()),
        });
        let outgoing = self.take_outgoing();
        let answered = answers_hello(&outgoing);
        for msg in outgoing {
            send(outbox, &msg)?;
        }
        if answered {
            self.hello_answered();
        }
        result
    }

    /// [`Host::receive`], for the main loop: an error is logged (the first of
    /// its session and kind), and a panic is caught and logged, and the CLI
    /// requests waiting on the message are answered.
    pub fn handle_message(&mut self, msg: FromExtension) -> Option<Ended> {
        let about = About::of(&msg);
        let ended = match panic::catch_unwind(AssertUnwindSafe(|| self.receive(msg))) {
            Ok(Ok(ended)) => ended,
            Ok(Err(err)) => {
                if self
                    .failures
                    .count(about.session.as_deref().unwrap_or_default(), about.kind)
                {
                    log::info(&format!("error: {err:#}"));
                }
                None
            }
            Err(_) => {
                log::info(&format!("the host panicked handling a {} message", about.kind));
                self.recover(&about);
                None
            }
        };
        if let ("session-end", Some(session)) = (about.kind, &about.session) {
            for line in self.failures.summary(Some(session)) {
                log::info(&line);
            }
        }
        ended
    }

    /// Answers the requests a message that made the host panic leaves waiting.
    fn recover(&mut self, about: &About) {
        match (about.kind, &about.session) {
            // The store removes the folder of a session that panicked while starting.
            ("session-start", _) => {
                let error = ControlResponse::Error {
                    message: "the host hit an internal error while starting the recording; see host.log"
                        .into(),
                };
                self.waiting.answer_start(about.request, &error);
            }
            // An error that answers a start still answers it.
            ("error", _) => {
                let error = ControlResponse::Error {
                    message: "the extension reported an error the host could not read; see host.log".into(),
                };
                self.waiting.answer_start(about.request, &error);
            }
            ("session-end", Some(session)) => {
                // Its state is unknown: stop recording it, keeping what is on disk.
                let was_open = self.store.abandon(session);
                let dir = self.paths.session(session);
                let is_folder_name = session_name(&dir) == *session;
                if was_open || (is_folder_name && dir.join(store::EVENTS_FILE).is_file()) {
                    let name = session_name(&dir);
                    let failure = format!(
                        "session {name}: the host hit an internal error while saving it; \
                         what was recorded is in {}",
                        dir.display()
                    );
                    self.no_report(name, &dir, failure);
                }
                self.answer_stop_if_idle(session);
            }
            _ => {}
        }
    }

    /// Handles one message from the extension. The end of a session comes
    /// back as an [`Ended`], saved and recorded as the latest session, whose
    /// report the caller builds and hands to [`Host::report_built`].
    /// Messages that come after [`Host::shutdown`] are ignored.
    pub fn receive(&mut self, mut msg: FromExtension) -> Result<Option<Ended>> {
        if self.gone.is_some() {
            return Ok(None);
        }
        // Fail closed: a start that asked for redaction gets it.
        let mut overridden = false;
        if let FromExtension::SessionStart {
            request: Some(id),
            redact,
            session,
            ..
        } = &mut msg
            && self.redacted_starts.remove(id)
            && !*redact
        {
            log::info(&format!(
                "session {}: the extension said redaction is off, but its start asked for it on; redacting it",
                log::quote(session)
            ));
            *redact = true;
            overridden = true;
        }
        match msg {
            FromExtension::Hello {
                version,
                protocol,
                requests,
            } => {
                let speaks = protocol.map_or_else(|| "no protocol".to_string(), |p| format!("protocol {p}"));
                log::info(&format!(
                    "extension {} ({speaks}) connected",
                    log::quote(&version)
                ));
                if let Some(mismatch) = protocol_mismatch(&version, protocol) {
                    log::info(&format!("error: {mismatch}"));
                }
                if requests {
                    self.waiting.expect_echoes();
                }
                // An extension without the field would not know the answer.
                if protocol.is_some() {
                    self.outgoing.push(ToExtension::Hello {
                        protocol: PROTOCOL,
                        version: env!("CARGO_PKG_VERSION").into(),
                    });
                }
                self.extension = Extension::Introduced {
                    version,
                    protocol,
                    answered: protocol.is_none(),
                };
                Ok(None)
            }
            FromExtension::Error { error, request } => {
                self.extension_error(&error, request);
                Ok(None)
            }
            FromExtension::SessionStart {
                ref session,
                request,
                t,
                ref limits,
                redact,
                ..
            } => {
                let session = session.clone();
                let limits = said_limits(limits);
                let started = self.store.handle(msg).map(drop);
                if overridden {
                    self.store.note_shots_uncovered(&session);
                }
                let response = match &started {
                    Ok(()) => {
                        self.last_end = None;
                        self.note_mismatch(&session, t);
                        self.waiting.session_started(&session);
                        ControlResponse::Ok {
                            limits,
                            redacted: redact,
                        }
                    }
                    Err(err) => error_response(err),
                };
                let gave_up = self.waiting.answer_start(request, &response);
                if started.is_ok() && (gave_up || request.is_some_and(|id| self.waiting.take_abandoned(id))) {
                    self.late_start(&session, t);
                }
                started.map(|()| None)
            }
            FromExtension::SessionEnd {
                ref session,
                ref reason,
                ..
            } => {
                let (session, reason) = (session.clone(), reason.clone());
                let open = self.store.is_open(&session);
                let ended = self.session_end(session, msg);
                if open {
                    self.note_session_end(&reason, matches!(ended, Ok(Some(_))));
                }
                ended
            }
            FromExtension::VideoStart {
                session,
                t,
                source,
                mime,
            } => {
                if let Some(reason) = self.store.start_video(&session, t, source, &mime)? {
                    self.outgoing.push(ToExtension::VideoStop { session, reason });
                }
                Ok(None)
            }
            FromExtension::VideoChunk {
                session,
                t,
                seq,
                data,
            } => {
                // The host saves no more of this video: the extension can
                // stop encoding it.
                if let Some(reason) = self.store.add_video(&session, t, seq, &data)? {
                    self.outgoing.push(ToExtension::VideoStop {
                        session,
                        reason: reason.to_string(),
                    });
                }
                Ok(None)
            }
            FromExtension::Replay {
                session,
                segment,
                seq,
                events,
            } => {
                // The host saves no more of this replay: the page can stop
                // recording it.
                if self.store.add_replay(&session, &segment, seq, events)? {
                    self.outgoing.push(ToExtension::ReplayStop { session });
                }
                Ok(None)
            }
            FromExtension::Classify {
                session,
                request,
                values,
            } => {
                let masked = self.store.classify(&session, &values);
                self.outgoing.push(ToExtension::Classified { request, masked });
                Ok(None)
            }
            _ => self.store.handle(msg).map(|_| None),
        }
    }

    /// Says, at the start of `session`, that the extension recording it
    /// speaks another [`PROTOCOL`], as one that is out of date records only
    /// part of a session (its screenshots, say) and says nothing about it.
    /// `stepcast start` refuses such an extension; the popup's start does
    /// not reach the host first, so the session is kept, with a note at its
    /// start that its report shows.
    fn note_mismatch(&mut self, session: &str, t: Millis) {
        let Extension::Introduced { protocol, .. } = self.extension else {
            return;
        };
        let text = match protocol.unwrap_or(1).cmp(&PROTOCOL) {
            Order::Equal => return,
            Order::Less => OLDER_EXTENSION_NOTE,
            Order::Greater => NEWER_EXTENSION_NOTE,
        };
        log::info(&format!(
            "session {}: recorded by an extension of another protocol",
            log::quote(session)
        ));
        self.note(session, t, text);
    }

    /// Saves the session that `msg`, a `session-end`, ends.
    fn session_end(&mut self, session: String, msg: FromExtension) -> Result<Option<Ended>> {
        match self.store.handle(msg) {
            Ok(Some(dir)) => {
                self.set_latest(&dir);
                self.building.push(dir.clone());
                Ok(Some(Ended { dir }))
            }
            Ok(None) => {
                self.answer_stop_if_idle(&session);
                Ok(None)
            }
            Err(err) => {
                // Only an open session fails to save, so its name is a folder's.
                let dir = self.paths.session(&session);
                self.no_report(session.clone(), &dir, format!("{err:#}"));
                self.answer_stop_if_idle(&session);
                Err(err)
            }
        }
    }

    /// Tells the waiting `stop` requests, and the extension (by a message
    /// queued for [`Host::take_outgoing`]), that `session`, whose folder is
    /// `dir`, has no report, and why.
    fn no_report(&mut self, session: String, dir: &Path, reason: String) {
        let failure = FailedSession {
            session,
            dir: dir.display().to_string(),
            reason,
        };
        self.waiting.stop_failed(&failure);
        self.outgoing.push(ToExtension::ReportFailed {
            session: failure.session,
            reason: failure.reason,
        });
    }

    /// Takes the report built for `ended`, or why it could not be built, and
    /// tells the CLI requests waiting for it. The extension is told too, by
    /// a message queued for [`Host::take_outgoing`]: `report`, or
    /// `report-failed`.
    pub fn report_built(&mut self, ended: Ended, built: Result<PathBuf>) -> Result<()> {
        #[cfg(test)]
        if self.store.panic_in == Some("report-built") {
            panic!("a bug while saving a report");
        }
        self.building.retain(|dir| *dir != ended.dir);
        if self.gone.is_some() {
            // `shutdown` already answered for this session, as saved without a report.
            return built.map(drop);
        }
        let session = ended.session();
        let report = match built {
            Ok(report) => report,
            Err(err) => {
                // The recording is safe on disk; say why there is no report.
                let failure = format!(
                    "session {session} was saved in {}, but its report could not be built: {err:#}; \
                     rebuild it with `stepcast report {session}`",
                    ended.dir.display()
                );
                self.no_report(session.clone(), &ended.dir, failure);
                self.answer_stop_if_idle(&session);
                return Err(err);
            }
        };
        let path = report.display().to_string();
        log::info(&format!("session saved: {path}"));
        self.waiting.stop_saved(&session, &path);
        self.answer_stop_if_idle(&session);
        self.outgoing.push(ToExtension::Report { session, path });
        Ok(())
    }

    /// [`Host::report_built`], for the main loop: an error is logged, and a
    /// panic is caught and logged, and the session counted as failed.
    pub fn finish_report(&mut self, ended: Ended, built: Result<PathBuf>) {
        let (dir, session) = (ended.dir.clone(), ended.session());
        match panic::catch_unwind(AssertUnwindSafe(|| self.report_built(ended, built))) {
            Ok(Ok(())) => {}
            Ok(Err(err)) => log::info(&format!("error: session {session}: {err:#}")),
            Err(_) => {
                log::info(&format!(
                    "the host panicked saving the report of session {session}"
                ));
                self.building.retain(|d| *d != dir);
                if self.gone.is_none() {
                    let failure = format!(
                        "session {session} was saved in {}, but the host hit an internal error while \
                         saving its report; rebuild it with `stepcast report {session}`",
                        dir.display()
                    );
                    self.no_report(session.clone(), &dir, failure);
                    self.answer_stop_if_idle(&session);
                }
            }
        }
    }

    /// After `ended` ended, answers the waiting `stop` requests whose
    /// sessions have all ended and have their reports built: `stop` ends
    /// every recorded tab, and is answered once the last one is saved.
    fn answer_stop_if_idle(&mut self, ended: &str) {
        let nothing = self.nothing_recorded();
        let (store, building) = (&self.store, &self.building);
        self.waiting.answer_stops(ended, &nothing, |sessions| {
            !sessions
                .iter()
                .any(|s| store.is_open(s) || building.iter().any(|d| session_name(d) == *s))
        });
    }

    /// Logs an error the extension reports and passes it on to the `start`
    /// it answers: the one whose ID it echoes, or with an extension that
    /// echoes none, every `start` waiting.
    fn extension_error(&mut self, error: &str, request: Option<WaitId>) {
        let (short, cut) = shorten(error, MAX_FORWARDED_ERROR);
        // Cut inside a word, what is left of a token may no longer look like
        // one to the redactor: the whole error is redacted first, then cut.
        let within_word = cut && !error[short.len()..].starts_with(char::is_whitespace);
        let mut message = if within_word {
            let whole = self.log_redactor.redact_text(error);
            shorten(&whole, MAX_FORWARDED_ERROR).0.to_string()
        } else {
            self.log_redactor.redact_text(short)
        };
        log::info(&format!("extension error: {}", log::quote(&message)));
        if cut {
            message.push_str("...");
        }
        if request.is_none() {
            self.last_end = Some(format!(
                "the extension said: {}",
                self.plain_from_extension(&message)
            ));
        }
        self.waiting
            .answer_start(request, &ControlResponse::Error { message });
    }

    /// Saves every session still open when the extension goes away, and
    /// answers the CLI requests still waiting, and any made later. Running
    /// it again does nothing.
    ///
    /// It has to be quick (Chrome kills the host about two seconds after
    /// closing the connection), so it only ends each session's events,
    /// writes its `meta.json`, and records the last one started as the
    /// latest. It builds no report: [`Ended::complete`] is left for
    /// `stepcast report`. Each such session goes in the `failed` list of a
    /// waiting `stop`, never with the reports, as does one that could not
    /// be saved, and a `report-failed` for it is queued, for an extension
    /// still listening (the host was stopped by a signal).
    pub fn shutdown(&mut self, reason: &str) {
        if self.gone.is_some() {
            return;
        }
        let gone = format!("the extension disconnected: {reason}");
        let gone_reply = gone_response(&gone);
        self.gone = Some(gone);
        self.waiting.answer_every_start(&gone_reply);
        let not_built = |dir: &Path| {
            let session = session_name(dir);
            let failure = format!(
                "session {session} was saved in {}, but the host exited before building its report \
                 ({reason}); build it with `stepcast report {session}`",
                dir.display()
            );
            (session, dir.to_path_buf(), failure)
        };
        // Sessions whose reports are still being built are saved already.
        let mut unbuilt: Vec<_> = self.building.iter().map(|dir| not_built(dir)).collect();
        let mut last_saved = None;
        for (session, saved) in self.store.finish_all(now_millis(), reason) {
            match saved {
                Ok(dir) => {
                    log::info(&format!("session saved on exit: {}", dir.display()));
                    unbuilt.push(not_built(&dir));
                    last_saved = Some(dir);
                }
                Err(err) => {
                    log::info(&format!("error saving a session on exit: {err:#}"));
                    let dir = self.paths.session(&session);
                    unbuilt.push((session, dir, format!("{err:#}")));
                }
            }
        }
        // Once, for the last session to start: each write is synced to disk.
        if let Some(dir) = last_saved {
            self.set_latest(&dir);
        }
        for (session, dir, failure) in unbuilt {
            self.no_report(session, &dir, failure);
        }
        self.waiting.answer_every_stop(&gone_reply);
        for line in self.failures.summary(None) {
            log::info(&line);
        }
    }

    /// Records `dir` as the latest session, for `stepcast open`: `latest`
    /// always names the session folder, whose report is `report.html` in it
    /// once built. Quick: it runs under the host lock and on the way out. A
    /// failure is only logged, since the session itself is saved.
    fn set_latest(&self, dir: &Path) {
        let latest = self.paths.latest();
        if let Err(err) = write_atomic(&latest, dir.display().to_string().as_bytes()) {
            log::info(&format!("error writing {}: {err}", latest.display()));
        }
    }
}

/// Limits a start answer passes on at most, and the characters of each: the
/// extension's are a sentence or three, but they reach a terminal and an
/// agent as they are.
const MAX_LIMITS: usize = 4;
const MAX_LIMIT_CHARS: usize = 600;

/// The limits of a session-start to pass on: blank ones dropped, at most
/// [`MAX_LIMITS`], each cut to [`MAX_LIMIT_CHARS`], to one line and to
/// printable characters (no terminal escapes).
fn said_limits(limits: &[String]) -> Vec<String> {
    limits
        .iter()
        .map(|limit| {
            let line: String = limit.split_whitespace().collect::<Vec<_>>().join(" ");
            line.chars()
                .filter(|c| !c.is_control())
                .take(MAX_LIMIT_CHARS)
                .collect::<String>()
        })
        .filter(|limit| !limit.is_empty())
        .take(MAX_LIMITS)
        .collect()
}

fn gone_response(gone: &str) -> ControlResponse {
    ControlResponse::Error {
        message: gone.to_string(),
    }
}

fn error_response(err: &anyhow::Error) -> ControlResponse {
    ControlResponse::Error {
        message: format!("{err:#}"),
    }
}

/// The start of `text`, at most `max` bytes and cut between words, and
/// whether it was cut. Text whose first `max` bytes hold no place to cut is
/// cut between characters: the caller must then redact before cutting, as
/// half a token may no longer look like one to the redactor.
fn shorten(text: &str, max: usize) -> (&str, bool) {
    if text.len() <= max {
        return (text, false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let words = text[..end]
        .rfind(char::is_whitespace)
        .map_or("", |space| text[..space].trim_end());
    if words.is_empty() {
        (&text[..end], true)
    } else {
        (words, true)
    }
}

/// Locks `mutex`, taking a poisoned lock as it is: a thread that panicked
/// while holding it (a bug in one control request, say) must not leave the
/// host unable to record or exit. The host's state stays usable: each change
/// to it is a whole push or removal, and a panic handling an extension
/// message is caught and recovered from while the lock is held.
pub(crate) fn lock<'a, T: ?Sized>(mutex: &'a Mutex<T>, what: &str) -> MutexGuard<'a, T> {
    mutex.lock().unwrap_or_else(|poisoned: PoisonError<_>| {
        log::info(&format!("taking the {what} lock a panicking thread held"));
        mutex.clear_poison();
        poisoned.into_inner()
    })
}

/// Locks `mutex` if it comes free within `wait`; a poisoned lock is taken as it is.
pub(crate) fn lock_within<T: ?Sized>(mutex: &Mutex<T>, wait: Duration) -> Option<MutexGuard<'_, T>> {
    let deadline = Instant::now() + wait;
    loop {
        match mutex.try_lock() {
            Ok(guard) => return Some(guard),
            Err(TryLockError::Poisoned(poisoned)) => return Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(TryLockError::WouldBlock) => return None,
        }
    }
}

/// Sends one message to the extension. A panic while writing (a bug) is
/// caught; it leaves the outbox poisoned, since a frame may be cut short,
/// and every later message fails as if the extension had gone.
pub(crate) fn send(outbox: &Outbox, msg: &ToExtension) -> Result<()> {
    send_unless(outbox, msg, || false).map(drop)
}

/// [`send`], unless `cancelled` says otherwise once the outbox is free:
/// a request that gave up waiting for the outbox must not have its command
/// delivered later. Whether it was sent.
pub(crate) fn send_unless(
    outbox: &Outbox,
    msg: &ToExtension,
    cancelled: impl FnOnce() -> bool,
) -> Result<bool> {
    // The guard is taken inside the closure, so that a panic poisons the lock.
    panic::catch_unwind(AssertUnwindSafe(|| {
        let mut out = outbox
            .lock()
            .map_err(|_| anyhow!("an earlier message to the extension was cut short"))?;
        if cancelled() {
            return Ok(false);
        }
        framing::write(&mut *out, msg).map(|()| true)
    }))
    .unwrap_or_else(|_| Err(anyhow!("the host panicked writing to the extension")))
}

/// Sends messages to the extension, logging the ones that cannot be sent.
fn tell(outbox: &Outbox, messages: Vec<ToExtension>) {
    for msg in messages {
        if let Err(err) = send(outbox, &msg) {
            log::info(&format!("sending to the extension: {err:#}"));
        }
    }
}

/// Runs the host until the browser closes the connection.
pub fn run(paths: Paths) -> Result<()> {
    files::prepare_root(&paths)?;
    log::init(paths.host_log());
    log::info("host started");
    log_panics();

    let outbox: Outbox = Arc::new(Mutex::new(io::stdout()));
    let host = Arc::new(Mutex::new(Host::new(paths.clone())));
    // Recording works without the socket; only the CLI cannot reach this host
    // until the socket is free.
    let control = Arc::new(control::serve_when_free(
        paths.control_socket(),
        host.clone(),
        outbox.clone(),
        CONTROL_RETRY,
    ));
    exit_on_signal(&host, &control, &outbox);

    let mut input = BufReader::with_capacity(INPUT_BUFFER, io::stdin().lock());
    let result = serve_extension(&mut input, &host, &outbox);
    let reason = match &result {
        Ok(()) => "the browser closed the connection".to_string(),
        Err(err) => format!("{err:#}"),
    };
    leave(&control, &host, &outbox, &reason);
    result
}

/// Frees the control socket, saves the open sessions and lets the answered
/// control requests write their replies, before the process ends.
///
/// The browser closing the connection and a stop signal can both get here.
/// Only the first caller goes on to end the process; a second one waits
/// here for good, so the process never exits from two threads at once.
fn leave(control: &control::ControlSlot, host: &Mutex<Host>, outbox: &Outbox, reason: &str) {
    if LEAVING.swap(true, Ordering::AcqRel) {
        loop {
            thread::park();
        }
    }
    log::info(&format!("host exiting: {reason}"));
    let deadline = Instant::now() + REPLY_GRACE;
    control.release();
    // The lock is free unless a message is being handled; a host stuck in
    // one (a bug, a hung disk) still exits, its events on disk up to the last flush.
    let outgoing = match lock_within(host, LEAVE_LOCK_WAIT) {
        Some(mut host) => {
            host.shutdown(reason);
            host.take_outgoing()
        }
        None => {
            log::info("the host was busy for too long: open sessions are left without meta.json");
            Vec::new()
        }
    };
    // Told from another thread: an extension that stops reading must not keep the host from exiting.
    let (told, sent) = mpsc::channel();
    if !outgoing.is_empty() {
        let outbox = outbox.clone();
        thread::spawn(move || {
            tell(&outbox, outgoing);
            let _ = told.send(());
        });
    }
    // Threads are killed when the process ends: let the answered requests reply first.
    if !control.wait_for_replies(REPLY_GRACE) {
        log::info("exiting before every control request was answered");
    }
    let _ = sent.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    // Lines logged from threads of their own (see `log::info_detached`).
    log::wait_for_detached(exit_log_wait(deadline));
}

/// The least time a host on its way out gives the lines logged from threads
/// of their own, even past its other waits.
const EXIT_LOG_WAIT: Duration = Duration::from_millis(100);

/// How long a host on its way out waits for those lines: what is left until
/// `deadline`, and at least [`EXIT_LOG_WAIT`].
fn exit_log_wait(deadline: Instant) -> Duration {
    deadline
        .saturating_duration_since(Instant::now())
        .max(EXIT_LOG_WAIT)
}

/// On SIGTERM or SIGINT, leaves as when the browser closes the connection,
/// then ends the process with the usual 128 + signal status. A second
/// signal ends it at once.
fn exit_on_signal(host: &Arc<Mutex<Host>>, control: &Arc<control::ControlSlot>, outbox: &Outbox) {
    let signals = match signals::watch() {
        Ok(signals) => signals,
        Err(err) => {
            signals::restore_defaults();
            log::info(&format!(
                "cannot catch SIGTERM, a stop signal will lose open sessions: {err}"
            ));
            return;
        }
    };
    let (host, control, outbox) = (host.clone(), control.clone(), outbox.clone());
    thread::spawn(move || {
        let Some(signal) = signals.wait() else {
            signals::restore_defaults();
            log::info(
                "cannot read stop signals any more: SIGTERM now ends the host without saving its sessions",
            );
            return;
        };
        signals::restore_defaults();
        let name = signals::name(signal);
        leave(&control, &host, &outbox, &format!("the host received {name}"));
        std::process::exit(128 + signal);
    });
}

/// Sends panics to the host log, by place only: a panic's message can quote
/// page data (slicing a string out of bounds shows the string).
fn log_panics() {
    panic::set_hook(Box::new(|info| {
        let place = info
            .location()
            .map_or_else(|| "an unknown place".to_string(), ToString::to_string);
        log::info(&format!("panic at {place}"));
    }));
}

/// Runs `f`, turning a panic into an error, so that one message the host
/// cannot handle does not end it.
fn catch<T>(what: impl FnOnce() -> String, f: impl FnOnce() -> Result<T>) -> Result<T> {
    panic::catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| Err(anyhow!("the host panicked {}", what())))
}

/// Handles the extension's messages until the browser closes the connection.
/// A message that is too large, does not parse, or makes the host panic is
/// logged and skipped; only a broken stream ends the loop with an error.
///
/// Events reach the disk each time the host has handled all the input it
/// has read, so a host that is killed loses little, and a busy stream is
/// still written in large pieces. What the host has for the extension is
/// sent after the host lock is released.
fn serve_extension<R: Read>(input: &mut BufReader<R>, host: &Mutex<Host>, outbox: &Outbox) -> Result<()> {
    // One buffer for every message (see [`framing::read_frame_into`]).
    let mut body = Vec::new();
    while let Some(framed) = framing::read_frame_into(input, &mut body)? {
        let msg = parse(framed, &body);
        let caught_up = input.buffer().is_empty();
        if msg.is_none() && !caught_up {
            continue;
        }
        let (ended, outgoing) = {
            let mut host = lock(host, "host");
            let ended = msg.and_then(|msg| host.handle_message(msg));
            if caught_up {
                host.flush();
            } else {
                host.flush_due();
            }
            (ended, host.take_outgoing())
        };
        let answered = answers_hello(&outgoing);
        tell(outbox, outgoing);
        if answered {
            // Only now may a `start` follow it (see [`Extension::Introduced`]).
            lock(host, "host").hello_answered();
        }
        // Built without the host lock, so the CLI is answered meanwhile.
        if let Some(ended) = ended {
            let built = catch(|| "building a report".into(), || ended.complete());
            let outgoing = {
                let mut host = lock(host, "host");
                host.finish_report(ended, built);
                host.take_outgoing()
            };
            tell(outbox, outgoing);
        }
    }
    Ok(())
}

/// The message read into `body`, or `None`, logged, when it cannot be read.
fn parse(framed: Framed, body: &[u8]) -> Option<FromExtension> {
    match framed {
        Framed::Body => {}
        Framed::TooLarge(len) => {
            log::info(&format!(
                "ignored a message of {len} bytes, more than the {} the host reads",
                framing::MAX_INCOMING
            ));
            return None;
        }
    };
    // A replay batch carries the page's DOM, which nests deeper than plain JSON.
    FromExtension::from_json(body)
        .map_err(|err| log::info(&describe_unreadable(body, &err)))
        .ok()
}

/// Says which message could not be read without logging its content, which
/// is unredacted page data (serde's messages quote the values they reject).
fn describe_unreadable(body: &[u8], err: &serde_json::Error) -> String {
    let kind = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("type")?.as_str().map(str::to_owned))
        .filter(|t| t.len() <= 32 && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        .unwrap_or_else(|| "unknown".to_string());
    format!(
        "ignored a {kind} message the host could not read ({:?} error at line {} column {})",
        err.classify(),
        err.line(),
        err.column()
    )
}

fn now_millis() -> Millis {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::store::read_records;
    use crate::protocol::Record;
    use serde_json::json;
    use std::fs;
    use std::io::Cursor;
    use std::sync::mpsc;

    fn setup() -> (tempfile::TempDir, Paths, Host, Outbox) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        files::prepare_root(&paths).unwrap();
        let host = Host::new(paths.clone());
        let outbox: Outbox = Arc::new(Mutex::new(Vec::<u8>::new()));
        (tmp, paths, host, outbox)
    }

    fn start(id: &str) -> FromExtension {
        FromExtension::SessionStart {
            limits: Vec::new(),
            session: id.into(),
            t: 1.0,
            url: "https://app.test".into(),
            title: String::new(),
            request: None,
            redact: true,
        }
    }

    fn end(id: &str) -> FromExtension {
        FromExtension::SessionEnd {
            session: id.into(),
            t: 2.0,
            reason: "stopped".into(),
        }
    }

    fn frames(messages: &[serde_json::Value]) -> Vec<u8> {
        let mut buf = Vec::new();
        for msg in messages {
            framing::write(&mut buf, msg).unwrap();
        }
        buf
    }

    fn serve(input: Vec<u8>, host: &Mutex<Host>, outbox: &Outbox) -> Result<()> {
        serve_extension(&mut BufReader::new(Cursor::new(input)), host, outbox)
    }

    /// The reports and the failed sessions of a `stop` reply.
    fn stopped(reply: Result<ControlResponse, mpsc::TryRecvError>) -> (Vec<String>, Vec<FailedSession>) {
        match reply {
            Ok(ControlResponse::Stopped { reports, failed, .. }) => (reports, failed),
            other => panic!("stop was not answered with what it saved: {other:?}"),
        }
    }

    #[test]
    fn a_start_that_asked_for_redaction_gets_it_whatever_the_extension_says() {
        let (_tmp, paths, mut host, _outbox) = setup();
        let started = |id: &str, request, redact| FromExtension::SessionStart {
            limits: Vec::new(),
            session: id.into(),
            t: 1.0,
            url: "https://app.test/?token=abc123secret".into(),
            title: String::new(),
            request: Some(request),
            redact,
        };
        host.note_start_redaction(5, true);
        host.receive(started("s1", 5, false)).unwrap();
        // A start that asked for redaction off gets what the extension says.
        host.note_start_redaction(6, false);
        host.receive(started("s2", 6, false)).unwrap();
        host.flush();
        let first = read_records(&paths.sessions().join("s1")).unwrap();
        assert!(
            matches!(&first[0], Record::SessionStart { redacted: true, url, .. } if !url.contains("abc123secret"))
        );
        let second = read_records(&paths.sessions().join("s2")).unwrap();
        assert!(matches!(&second[0], Record::SessionStart { redacted: false, .. }));
        host.receive(FromExtension::SessionEnd {
            session: "s1".into(),
            t: 2.0,
            reason: "stopped".into(),
        })
        .unwrap();
        let meta = fs::read_to_string(paths.sessions().join("s1").join("meta.json")).unwrap();
        assert!(meta.contains("\"shots_uncovered\": true"), "{meta}");
    }

    #[test]
    fn unreadable_messages_are_skipped() {
        let (_tmp, paths, host, outbox) = setup();
        let host = Mutex::new(host);
        let mut input = 3u32.to_le_bytes().to_vec();
        input.extend_from_slice(b"{x}");
        input.extend(frames(&[
            json!({"type": "session-start", "session": "s1", "t": 1.0, "url": "https://app.test"}),
            json!({"type": "from-a-newer-extension"}),
            json!({"type": "mark", "session": "s1", "t": "not a number", "text": "x"}),
            json!({"type": "mark", "session": "s1", "t": 1.5, "text": "kept"}),
            json!({"type": "session-end", "session": "s1", "t": 2.0}),
        ]));

        serve(input, &host, &outbox).unwrap();
        assert!(!host.lock().unwrap().is_recording());
        let records = read_records(&paths.session("s1")).unwrap();
        assert!(
            records
                .iter()
                .any(|r| matches!(r, Record::Mark { text, .. } if text == "kept"))
        );
    }

    /// A replay batch whose page nests elements `levels` deep, with a secret at the bottom.
    fn deep_replay(levels: usize) -> Vec<u8> {
        let mut node = r#"{"type":3,"id":9999,"textContent":"Bearer abc123def456ghi789"}"#.to_string();
        for id in (2..levels + 2).rev() {
            node =
                format!(r#"{{"type":2,"id":{id},"tagName":"div","attributes":{{}},"childNodes":[{node}]}}"#);
        }
        let message = format!(
            r#"{{"type":"replay","session":"s1","segment":"seg","seq":0,"events":[{{"type":2,"timestamp":1,"data":{{"node":{{"type":0,"id":1,"childNodes":[{node}]}},"initialOffset":{{"top":0,"left":0}}}}}}]}}"#
        );
        let mut frame = (message.len() as u32).to_le_bytes().to_vec();
        frame.extend_from_slice(message.as_bytes());
        frame
    }

    #[test]
    fn a_replay_of_a_deeply_nested_page_is_read_on_the_host_s_stack() {
        // About as deep as `json::MAX_DEPTH` allows, on a stack the size of
        // the main thread's, in a debug build.
        let levels = (crate::json::MAX_DEPTH - 12) / 2;
        let (_tmp, paths, host, outbox) = setup();
        let host = Mutex::new(host);
        let mut input = frames(&[json!({"type": "session-start", "session": "s1", "t": 1.0, "url": "u"})]);
        input.extend(deep_replay(levels));
        input.extend(deep_replay(crate::json::MAX_DEPTH));
        input.extend(frames(&[
            json!({"type": "session-end", "session": "s1", "t": 2.0}),
        ]));
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(8 << 20)
                .spawn_scoped(scope, || serve(input, &host, &outbox).unwrap())
                .unwrap()
                .join()
                .unwrap();
        });
        let replay = fs::read_to_string(paths.session("s1").join(replay::REPLAY_FILE)).unwrap();
        assert_eq!(replay.lines().count(), 1, "the deeper one is left out");
        assert!(!replay.contains("abc123def456ghi789"));
        assert_eq!(replay.matches(r#""tagName":"div""#).count(), levels);
    }

    #[test]
    fn a_message_too_large_to_read_is_skipped() {
        let (_tmp, paths, host, outbox) = setup();
        let host = Mutex::new(host);
        let mut input = frames(&[json!({"type": "session-start", "session": "s1", "t": 1.0, "url": "u"})]);
        let len = framing::MAX_INCOMING + 1;
        input.extend_from_slice(&(len as u32).to_le_bytes());
        input.resize(input.len() + len, b' ');
        input.extend(frames(&[
            json!({"type": "session-end", "session": "s1", "t": 2.0}),
        ]));

        serve(input, &host, &outbox).unwrap();
        assert!(!host.lock().unwrap().is_recording());
        assert!(paths.session("s1").join("meta.json").exists());
    }

    #[test]
    fn a_broken_stream_is_an_error() {
        let (_tmp, _paths, host, outbox) = setup();
        let mut input = frames(&[json!({"type": "hello", "version": "1"})]);
        input.extend_from_slice(&100u32.to_le_bytes());
        input.extend_from_slice(b"{\"type\"");
        assert!(serve(input, &Mutex::new(host), &outbox).is_err());
    }

    #[test]
    fn unrelated_errors_do_not_answer_stop() {
        let (_tmp, _paths, mut host, outbox) = setup();
        host.on_extension_message(start("s1"), &outbox).unwrap();
        let (reply, report) = mpsc::channel();
        host.wait_for_stop(reply);
        // A second start for the same session fails, but stop still waits for the end.
        assert!(host.on_extension_message(start("s1"), &outbox).is_err());
        assert!(report.try_recv().is_err());
        host.on_extension_message(end("s1"), &outbox).unwrap();
        assert_eq!(stopped(report.try_recv()).0.len(), 1);
    }

    #[test]
    fn stop_is_answered_once_every_session_has_ended() {
        let (_tmp, _paths, mut host, outbox) = setup();
        host.on_extension_message(start("a"), &outbox).unwrap();
        host.on_extension_message(start("b"), &outbox).unwrap();
        let (reply, report) = mpsc::channel();
        host.wait_for_stop(reply);
        host.on_extension_message(end("a"), &outbox).unwrap();
        assert!(report.try_recv().is_err());
        host.on_extension_message(end("b"), &outbox).unwrap();
        let (reports, failed) = stopped(report.try_recv());
        // In the order they ended: the newest last.
        assert_eq!(reports.len(), 2, "{reports:?}");
        assert!(reports[0].ends_with("a/report.html"), "{reports:?}");
        assert!(reports[1].ends_with("b/report.html"), "{reports:?}");
        assert!(failed.is_empty());
    }

    #[test]
    fn stop_lists_only_the_sessions_that_ended_while_it_waited() {
        let (_tmp, _paths, mut host, outbox) = setup();
        host.on_extension_message(start("early"), &outbox).unwrap();
        host.on_extension_message(start("late"), &outbox).unwrap();
        host.on_extension_message(end("early"), &outbox).unwrap();
        let (reply, report) = mpsc::channel();
        host.wait_for_stop(reply);
        host.on_extension_message(end("late"), &outbox).unwrap();
        let (reports, _) = stopped(report.try_recv());
        assert!(
            matches!(reports.as_slice(), [path] if path.ends_with("late/report.html")),
            "{reports:?}"
        );
    }

    #[test]
    fn the_end_of_a_session_that_is_not_recorded_does_not_answer_stop() {
        let (_tmp, _paths, mut host, outbox) = setup();
        host.on_extension_message(start("s1"), &outbox).unwrap();
        let (reply, report) = mpsc::channel();
        host.wait_for_stop(reply);
        // A tab whose start the host refused still sends its end.
        host.on_extension_message(end("refused"), &outbox).unwrap();
        assert!(report.try_recv().is_err());
        host.on_extension_message(end("s1"), &outbox).unwrap();
        let (reports, _) = stopped(report.try_recv());
        assert!(
            matches!(reports.as_slice(), [path] if path.ends_with("s1/report.html")),
            "{reports:?}"
        );
    }

    #[test]
    fn requests_after_shutdown_are_answered_at_once() {
        let (_tmp, _paths, mut host, _outbox) = setup();
        host.shutdown("the browser closed the connection");
        let (reply, started) = mpsc::channel();
        host.wait_for_start(reply, None);
        let (reply, report) = mpsc::channel();
        host.wait_for_stop(reply);
        for answer in [started.try_recv(), report.try_recv()] {
            assert!(
                matches!(&answer, Ok(ControlResponse::Error { message }) if message.contains("disconnected")),
                "{answer:?}"
            );
        }
    }

    #[test]
    fn start_is_answered_by_session_start_or_extension_error() {
        let (_tmp, _paths, mut host, outbox) = setup();
        let (reply, started) = mpsc::channel();
        host.wait_for_start(reply, None);
        host.on_extension_message(start("s1"), &outbox).unwrap();
        assert_eq!(started.try_recv().unwrap(), ControlResponse::ok());

        let (reply, started) = mpsc::channel();
        host.wait_for_start(reply, None);
        let error = FromExtension::Error {
            error: "no tab to record".into(),
            request: None,
        };
        host.on_extension_message(error, &outbox).unwrap();
        assert!(
            matches!(started.try_recv(), Ok(ControlResponse::Error { message }) if message == "no tab to record")
        );
    }

    #[test]
    fn shutdown_saves_open_sessions_and_answers_waiters() {
        let (_tmp, paths, mut host, outbox) = setup();
        host.on_extension_message(start("s1"), &outbox).unwrap();
        let (reply, report) = mpsc::channel();
        host.wait_for_stop(reply);
        let (reply, started) = mpsc::channel();
        host.wait_for_start(reply, None);

        host.shutdown("the browser closed the connection");
        assert!(!host.is_recording());
        let dir = paths.session("s1");
        assert!(dir.join("meta.json").exists());
        assert!(matches!(
            read_records(&dir).unwrap().last(),
            Some(Record::SessionEnd { reason, .. }) if reason == "the browser closed the connection"
        ));
        // Saved without a report: never listed as one.
        let (reports, failed) = stopped(report.try_recv());
        assert!(reports.is_empty(), "{reports:?}");
        assert!(
            matches!(failed.as_slice(), [f] if f.session == "s1" && f.dir == dir.display().to_string()
                && f.reason.contains(&format!("saved in {}", dir.display()))
                && f.reason.ends_with("build it with `stepcast report s1`")),
            "{failed:?}"
        );
        assert!(matches!(started.try_recv(), Ok(ControlResponse::Error { .. })));
        assert!(matches!(
            host.take_outgoing().as_slice(),
            [ToExtension::ReportFailed { session, reason }] if session == "s1" && reason.contains("stepcast report s1")
        ));
        assert_eq!(
            fs::read_to_string(paths.latest()).unwrap(),
            dir.display().to_string()
        );
    }

    #[test]
    fn unreadable_message_log_line_does_not_quote_values() {
        let body = br#"{"type": "mark", "session": "s1", "t": "secret-value", "text": "x"}"#;
        let err = serde_json::from_slice::<FromExtension>(body).unwrap_err();
        assert!(
            err.to_string().contains("secret-value"),
            "serde quotes values: {err}"
        );
        let line = describe_unreadable(body, &err);
        assert!(line.contains("mark"));
        assert!(!line.contains("secret-value"), "{line}");
    }

    #[test]
    fn events_are_on_disk_once_the_host_has_read_all_its_input() {
        let (_tmp, paths, host, outbox) = setup();
        let host = Mutex::new(host);
        let mut messages = vec![json!({"type": "session-start", "session": "s1", "t": 1.0, "url": "u"})];
        for i in 0..50 {
            messages.push(json!({"type": "mark", "session": "s1", "t": 2.0, "text": format!("note {i}")}));
        }
        serve(frames(&messages), &host, &outbox).unwrap();
        // Still recording: nothing ended the session, yet its events are written.
        assert!(host.lock().unwrap().is_recording());
        let records = read_records(&paths.session("s1")).unwrap();
        assert_eq!(records.len(), 51);
    }

    /// Writes nothing: panics, as a bug in the host could.
    struct Panics;

    impl Write for Panics {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            panic!("a bug")
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_panic_while_handling_a_message_skips_only_that_message() {
        let (_tmp, paths, host, _outbox) = setup();
        let host = Mutex::new(host);
        let outbox: Outbox = Arc::new(Mutex::new(Panics));
        // Telling the extension about each report panics.
        let input = frames(&[
            json!({"type": "session-start", "session": "a", "t": 1.0, "url": "u"}),
            json!({"type": "session-end", "session": "a", "t": 2.0}),
            json!({"type": "session-start", "session": "b", "t": 3.0, "url": "u"}),
            json!({"type": "session-end", "session": "b", "t": 4.0}),
        ]);
        serve(input, &host, &outbox).unwrap();
        let host = host.lock().unwrap();
        assert!(!host.is_recording());
        assert!(paths.session("b").join("meta.json").exists());
    }

    #[test]
    fn extension_errors_passed_to_start_are_cut_short() {
        let (_tmp, _paths, mut host, outbox) = setup();
        let (reply, started) = mpsc::channel();
        host.wait_for_start(reply, None);
        let error = format!("line one\n1766000000 [999] forged {}", "word ".repeat(100_000));
        host.on_extension_message(FromExtension::Error { error, request: None }, &outbox)
            .unwrap();
        let Ok(ControlResponse::Error { message }) = started.try_recv() else {
            panic!("start was not answered")
        };
        assert!(message.len() <= MAX_FORWARDED_ERROR + 3, "{}", message.len());
        assert!(message.starts_with("line one\n") && message.ends_with("word..."));
    }

    #[test]
    fn shorten_cuts_between_words_and_characters() {
        assert_eq!(shorten("short", 10), ("short", false));
        assert_eq!(shorten("one two three", 9), ("one two", true));
        assert_eq!(shorten("ééé ééé", 9), ("ééé", true));
        assert_eq!(shorten("onelongtoken", 5), ("onelo", true));
        assert_eq!(shorten("éééé", 5), ("éé", true));
        assert_eq!(shorten(" onelongtoken", 5), (" onel", true));
    }

    #[test]
    fn stop_lists_the_sessions_that_failed_beside_the_saved_ones() {
        let (_tmp, paths, mut host, outbox) = setup();
        host.on_extension_message(start("a"), &outbox).unwrap();
        host.on_extension_message(start("b"), &outbox).unwrap();
        let (reply, report) = mpsc::channel();
        host.wait_for_stop(reply);
        // Session b's folder disappears, so its meta.json cannot be written.
        fs::remove_dir_all(paths.session("b")).unwrap();
        host.on_extension_message(end("a"), &outbox).unwrap();
        assert!(host.on_extension_message(end("b"), &outbox).is_err());
        let (reports, failed) = stopped(report.try_recv());
        assert!(
            matches!(reports.as_slice(), [path] if path.ends_with("a/report.html")),
            "{reports:?}"
        );
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].session, "b");
        assert_eq!(failed[0].dir, paths.session("b").display().to_string());
        assert!(failed[0].reason.starts_with("saving session b"), "{failed:?}");
    }

    #[test]
    fn stop_lists_the_sessions_when_every_one_failed() {
        let (_tmp, paths, mut host, outbox) = setup();
        host.on_extension_message(start("a"), &outbox).unwrap();
        let (reply, report) = mpsc::channel();
        host.wait_for_stop(reply);
        fs::remove_dir_all(paths.session("a")).unwrap();
        assert!(host.on_extension_message(end("a"), &outbox).is_err());
        let (reports, failed) = stopped(report.try_recv());
        assert!(reports.is_empty());
        assert!(
            matches!(failed.as_slice(), [f] if f.session == "a" && f.reason.starts_with("saving session a")),
            "{failed:?}"
        );
    }

    #[test]
    fn a_session_that_cannot_be_saved_is_told_to_the_extension() {
        let (_tmp, paths, mut host, outbox) = setup();
        host.on_extension_message(start("a"), &outbox).unwrap();
        fs::remove_dir_all(paths.session("a")).unwrap();
        assert!(host.receive(end("a")).is_err());
        assert!(
            matches!(host.take_outgoing().as_slice(), [ToExtension::ReportFailed { session, reason }] if session == "a" && reason.starts_with("saving session a")),
        );
    }

    #[test]
    fn a_session_that_cannot_be_saved_on_exit_is_told_to_stop_and_the_extension() {
        let (_tmp, paths, mut host, outbox) = setup();
        host.on_extension_message(start("kept"), &outbox).unwrap();
        host.on_extension_message(start("lost"), &outbox).unwrap();
        let (reply, report) = mpsc::channel();
        host.wait_for_stop(reply);
        fs::remove_dir_all(paths.session("lost")).unwrap();
        host.shutdown("the browser closed the connection");
        let (reports, failed) = stopped(report.try_recv());
        assert!(reports.is_empty());
        let sessions: Vec<_> = failed.iter().map(|f| f.session.as_str()).collect();
        assert_eq!(sessions, ["kept", "lost"]);
        assert!(failed[1].reason.starts_with("saving session lost"), "{failed:?}");
        let told: Vec<_> = host
            .take_outgoing()
            .into_iter()
            .map(|msg| match msg {
                ToExtension::ReportFailed { session, .. } => session,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(told, ["kept", "lost"]);
        // `latest` names the last session saved.
        assert_eq!(
            fs::read_to_string(paths.latest()).unwrap(),
            paths.session("kept").display().to_string()
        );
    }

    #[test]
    fn a_stop_that_gave_up_does_not_add_to_the_next_one() {
        let (_tmp, _paths, mut host, outbox) = setup();
        host.on_extension_message(start("a"), &outbox).unwrap();
        host.on_extension_message(start("b"), &outbox).unwrap();
        let (reply, first) = mpsc::channel();
        let id = host.wait_for_stop(reply);
        host.on_extension_message(end("a"), &outbox).unwrap();
        host.forget(id);
        let (reply, second) = mpsc::channel();
        host.wait_for_stop(reply);
        host.on_extension_message(end("b"), &outbox).unwrap();
        assert!(first.try_recv().is_err());
        let (reports, _) = stopped(second.try_recv());
        assert!(
            matches!(reports.as_slice(), [path] if path.ends_with("b/report.html")),
            "{reports:?}"
        );
    }

    #[test]
    fn a_host_on_its_way_out_always_waits_a_moment_for_its_log() {
        assert_eq!(exit_log_wait(Instant::now()), EXIT_LOG_WAIT);
        assert!(exit_log_wait(Instant::now() + Duration::from_secs(1)) > Duration::from_millis(900));
    }

    #[test]
    fn nothing_recorded_says_why_the_extension_ended_the_last_recording() {
        let (_tmp, paths, mut host, outbox) = setup();
        host.on_extension_message(start("s1"), &outbox).unwrap();
        let ending = |session: &str, reason: &str| FromExtension::SessionEnd {
            session: session.into(),
            t: 2.0,
            reason: reason.into(),
        };
        let reason = "the stepcast app speaks another protocol; click Reload on stepcast";
        host.on_extension_message(ending("s1", reason), &outbox).unwrap();
        let err = format!("{:#}", host.require_recording().unwrap_err());
        assert_eq!(
            err,
            format!("{NOTHING_RECORDED} (the last recording was saved; it ended because {reason})")
        );
        // Chrome's codes are said plainly.
        host.on_extension_message(start("s2"), &outbox).unwrap();
        host.on_extension_message(ending("s2", "target_closed"), &outbox)
            .unwrap();
        assert_eq!(
            host.nothing_recorded(),
            format!("{NOTHING_RECORDED} (the last recording was saved; it ended because the tab was closed)")
        );
        host.on_extension_message(start("s3"), &outbox).unwrap();
        host.on_extension_message(ending("s3", "canceled_by_user"), &outbox)
            .unwrap();
        assert!(
            host.nothing_recorded()
                .ends_with("it ended because it was canceled from Chrome's debugging banner)"),
            "{}",
            host.nothing_recorded()
        );
        // One that could not be saved says so.
        host.on_extension_message(start("s5"), &outbox).unwrap();
        fs::remove_dir_all(paths.session("s5")).unwrap();
        assert!(
            host.on_extension_message(ending("s5", "target_closed"), &outbox)
                .is_err()
        );
        assert_eq!(
            host.nothing_recorded(),
            format!(
                "{NOTHING_RECORDED} (the last recording could not be saved; it ended because the tab was closed)"
            )
        );
        // A recording that was stopped as asked needs no word.
        host.on_extension_message(start("s4"), &outbox).unwrap();
        host.on_extension_message(end("s4"), &outbox).unwrap();
        assert_eq!(host.nothing_recorded(), NOTHING_RECORDED);
        // Nor does an error that answers a request; one that answers none does.
        let error = |request| FromExtension::Error {
            error: "no tab matches".into(),
            request,
        };
        host.on_extension_message(error(Some(7)), &outbox).unwrap();
        assert_eq!(host.nothing_recorded(), NOTHING_RECORDED);
        host.on_extension_message(error(None), &outbox).unwrap();
        assert!(
            host.nothing_recorded()
                .ends_with("(the extension said: no tab matches)")
        );
    }

    #[test]
    fn stop_with_nothing_recorded_is_answered_when_a_refused_tab_ends() {
        let (_tmp, _paths, mut host, outbox) = setup();
        assert!(host.on_extension_message(start("../refused"), &outbox).is_err());
        let (reply, report) = mpsc::channel();
        host.wait_for_stop(reply);
        host.on_extension_message(end("../refused"), &outbox).unwrap();
        assert!(
            matches!(report.try_recv(), Ok(ControlResponse::Error { message }) if message == NOTHING_RECORDED)
        );
    }

    #[test]
    fn stop_waits_for_reports_built_without_the_lock() {
        let (_tmp, paths, mut host, outbox) = setup();
        host.on_extension_message(start("s1"), &outbox).unwrap();
        let (reply, report) = mpsc::channel();
        let id = host.wait_for_stop(reply);
        assert_eq!(host.stop_status(id), StopStatus::Recording);
        let ended = host.receive(end("s1")).unwrap().expect("the session ended");
        assert_eq!(host.stop_status(id), StopStatus::Building);
        assert!(report.try_recv().is_err());
        // The latest session is known before its report is built.
        let dir = ended.dir().display().to_string();
        assert_eq!(fs::read_to_string(paths.latest()).unwrap(), dir);
        let built = ended.complete();
        host.report_built(ended, built).unwrap();
        assert_eq!(host.stop_status(id), StopStatus::Idle);
        // `latest` always names the folder; readers add report.html.
        assert_eq!(fs::read_to_string(paths.latest()).unwrap(), dir);
        let (reports, _) = stopped(report.try_recv());
        assert!(
            matches!(reports.as_slice(), [path] if path.ends_with("s1/report.html")),
            "{reports:?}"
        );
    }

    #[test]
    fn a_video_the_host_stops_saving_is_stopped_in_the_extension() {
        let (_tmp, paths, mut host, outbox) = setup();
        host.on_extension_message(start("s1"), &outbox).unwrap();
        let video_start = FromExtension::VideoStart {
            session: "s1".into(),
            t: 1.0,
            source: crate::protocol::VideoSource::Tab,
            mime: "video/webm".into(),
        };
        let chunk = |seq, data: &str| FromExtension::VideoChunk {
            session: "s1".into(),
            t: 1.5,
            seq,
            data: data.into(),
        };
        host.receive(video_start).unwrap();
        // The EBML header's ID, base64.
        host.receive(chunk(0, "GkXfow==")).unwrap();
        assert!(host.take_outgoing().is_empty());
        // Piece 1 never came: the rest of the file would be broken.
        host.receive(chunk(2, "AAAA")).unwrap();
        assert_eq!(
            host.take_outgoing(),
            [ToExtension::VideoStop {
                session: "s1".into(),
                reason: video::PIECE_LOST.into(),
            }]
        );
        // Later pieces are ignored, and the extension is told only once.
        host.receive(chunk(3, "AAAA")).unwrap();
        assert!(host.take_outgoing().is_empty());
        assert_eq!(
            fs::read(paths.session("s1").join(video::VIDEO_FILE))
                .unwrap()
                .len(),
            4
        );
    }

    #[test]
    fn a_replay_the_host_stops_saving_is_stopped_in_the_extension() {
        let (_tmp, paths, mut host, outbox) = setup();
        host.store = SessionStore::new(paths.sessions()).with_replay_limit(400);
        host.on_extension_message(start("s1"), &outbox).unwrap();
        let batch = |seq, events| FromExtension::Replay {
            session: "s1".into(),
            segment: "seg".into(),
            seq,
            events,
        };
        let snapshot = vec![serde_json::json!({"type": 2, "timestamp": 1, "data": {
            "node": {"type": 0, "id": 1, "childNodes": []}, "initialOffset": {"top": 0, "left": 0}}})];
        let scroll = |t: u64| serde_json::json!({"type": 3, "timestamp": t, "data": {"source": 3, "id": 1, "x": 0, "y": t}});
        host.receive(batch(0, snapshot)).unwrap();
        assert!(host.take_outgoing().is_empty());
        // The scrolls fill the replay; the first that does not fit stops it.
        host.receive(batch(1, (2..20).map(scroll).collect())).unwrap();
        assert_eq!(
            host.take_outgoing(),
            [ToExtension::ReplayStop { session: "s1".into() }]
        );
        // A batch sent before the extension heard is ignored, and the
        // extension is told only once.
        host.receive(batch(2, vec![scroll(30)])).unwrap();
        assert!(host.take_outgoing().is_empty());
        // Another session's replay is its own.
        host.on_extension_message(start("s2"), &outbox).unwrap();
        host.receive(FromExtension::Replay {
            session: "s2".into(),
            segment: "seg".into(),
            seq: 0,
            events: vec![scroll(1)],
        })
        .unwrap();
        assert!(host.take_outgoing().is_empty());
    }

    #[test]
    fn a_built_report_is_queued_for_the_extension_not_written() {
        let (_tmp, _paths, mut host, outbox) = setup();
        host.on_extension_message(start("s1"), &outbox).unwrap();
        let ended = host.receive(end("s1")).unwrap().unwrap();
        let built = ended.complete();
        // Nothing is written under the host lock: the message waits in the queue.
        host.report_built(ended, built).unwrap();
        assert!(matches!(
            host.take_outgoing().as_slice(),
            [ToExtension::Report { session, path }] if session == "s1" && path.ends_with("s1/report.html")
        ));
        assert!(host.take_outgoing().is_empty());
    }

    #[test]
    fn a_failed_report_build_tells_stop_and_the_extension() {
        let (_tmp, paths, mut host, outbox) = setup();
        host.on_extension_message(start("s1"), &outbox).unwrap();
        let (reply, report) = mpsc::channel();
        host.wait_for_stop(reply);
        let ended = host.receive(end("s1")).unwrap().unwrap();
        assert!(host.report_built(ended, Err(anyhow!("disk full"))).is_err());
        let expected = format!(
            "session s1 was saved in {}, but its report could not be built: disk full; \
             rebuild it with `stepcast report s1`",
            paths.session("s1").display()
        );
        assert_eq!(
            report.try_recv().unwrap(),
            ControlResponse::Stopped {
                details: false,
                reports: Vec::new(),
                failed: vec![FailedSession {
                    session: "s1".into(),
                    dir: paths.session("s1").display().to_string(),
                    reason: expected.clone(),
                }],
            }
        );
        assert_eq!(
            host.take_outgoing(),
            vec![ToExtension::ReportFailed {
                session: "s1".into(),
                reason: expected
            }]
        );
    }

    #[test]
    fn shutdown_never_lists_a_folder_as_a_report() {
        let (_tmp, _paths, mut host, outbox) = setup();
        host.on_extension_message(start("done"), &outbox).unwrap();
        host.on_extension_message(start("built"), &outbox).unwrap();
        host.on_extension_message(start("open"), &outbox).unwrap();
        let (reply, report) = mpsc::channel();
        host.wait_for_stop(reply);
        host.on_extension_message(end("done"), &outbox).unwrap();
        let ended = host.receive(end("built")).unwrap().unwrap();
        host.shutdown("the browser closed the connection");
        let (reports, failed) = stopped(report.try_recv());
        assert!(
            matches!(reports.as_slice(), [path] if path.ends_with("done/report.html")),
            "{reports:?}"
        );
        assert_eq!(failed.len(), 2, "{failed:?}");
        assert!(
            failed[0].reason.starts_with("session built was saved in"),
            "{failed:?}"
        );
        assert!(
            failed[1].reason.starts_with("session open was saved in"),
            "{failed:?}"
        );
        assert!(
            failed
                .iter()
                .all(|f| f.reason.contains("(the browser closed the connection)"))
        );
        // The report finished after shutdown goes nowhere, and does not fail.
        let built = ended.complete();
        host.report_built(ended, built).unwrap();
        let sessions: Vec<_> = host
            .take_outgoing()
            .into_iter()
            .map(|msg| match msg {
                ToExtension::ReportFailed { session, .. } => session,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(sessions, ["built", "open"]);
    }

    #[test]
    fn shutdown_twice_and_messages_after_it_do_nothing() {
        let (_tmp, paths, mut host, outbox) = setup();
        host.shutdown("first");
        host.shutdown("second");
        host.on_extension_message(start("late"), &outbox).unwrap();
        assert!(!host.is_recording());
        assert!(!paths.session("late").exists());
        let err = host.require_recording().unwrap_err().to_string();
        assert!(err.contains("disconnected: first"), "{err}");
    }

    fn panicking_in(host: &mut Host, place: &'static str) {
        host.store.panic_in = Some(place);
    }

    #[test]
    fn a_panic_starting_a_session_answers_the_start() {
        let (_tmp, _paths, mut host, _outbox) = setup();
        let (reply, started) = mpsc::channel();
        host.wait_for_start(reply, None);
        panicking_in(&mut host, "session-start");
        let host = Mutex::new(host);
        let outbox: Outbox = Arc::new(Mutex::new(Vec::<u8>::new()));
        serve(
            frames(&[json!({"type": "session-start", "session": "s1", "t": 1.0, "url": "u"})]),
            &host,
            &outbox,
        )
        .unwrap();
        assert!(
            matches!(started.try_recv(), Ok(ControlResponse::Error { message }) if message.contains("internal error"))
        );
        assert!(!host.lock().unwrap().is_recording());
    }

    #[test]
    fn a_panic_saving_a_session_answers_stop_and_the_extension() {
        let (_tmp, paths, mut host, _outbox) = setup();
        let sent = Arc::new(Mutex::new(Vec::<u8>::new()));
        let outbox: Outbox = sent.clone();
        host.on_extension_message(start("a"), &outbox).unwrap();
        host.on_extension_message(start("b"), &outbox).unwrap();
        let (reply, report) = mpsc::channel();
        host.wait_for_stop(reply);
        let host = Mutex::new(host);
        serve(
            frames(&[json!({"type": "session-end", "session": "a", "t": 2.0})]),
            &host,
            &outbox,
        )
        .unwrap();
        panicking_in(&mut host.lock().unwrap(), "session-end");
        serve(
            frames(&[json!({"type": "session-end", "session": "b", "t": 2.0})]),
            &host,
            &outbox,
        )
        .unwrap();
        let (reports, failed) = stopped(report.try_recv());
        assert!(
            matches!(reports.as_slice(), [path] if path.ends_with("a/report.html")),
            "{reports:?}"
        );
        assert_eq!(
            failed,
            [FailedSession {
                session: "b".into(),
                dir: paths.session("b").display().to_string(),
                reason: format!(
                    "session b: the host hit an internal error while saving it; what was recorded is in {}",
                    paths.session("b").display()
                ),
            }]
        );
        assert!(!host.lock().unwrap().is_recording());
        let bytes = sent.lock().unwrap().clone();
        let mut input = Cursor::new(bytes);
        let told: Vec<ToExtension> = std::iter::from_fn(|| framing::read(&mut input).unwrap()).collect();
        assert!(
            matches!(told.as_slice(), [ToExtension::Report { session: a, .. }, ToExtension::ReportFailed { session: b, .. }] if a == "a" && b == "b"),
            "{told:?}"
        );
    }

    #[test]
    fn a_session_started_while_stop_waits_does_not_keep_it_waiting() {
        let (_tmp, _paths, mut host, outbox) = setup();
        host.on_extension_message(start("cli"), &outbox).unwrap();
        let (reply, report) = mpsc::channel();
        host.wait_for_stop(reply);
        // Started from the popup after the extension stopped the first tab.
        host.on_extension_message(start("popup"), &outbox).unwrap();
        host.on_extension_message(end("cli"), &outbox).unwrap();
        let (reports, _) = stopped(report.try_recv());
        assert!(
            matches!(reports.as_slice(), [path] if path.ends_with("cli/report.html")),
            "{reports:?}"
        );
        assert!(host.is_recording());
    }

    #[test]
    fn a_stop_asked_while_nothing_is_recorded_waits_for_a_session_starting_meanwhile() {
        let (_tmp, _paths, mut host, outbox) = setup();
        let (reply, report) = mpsc::channel();
        let id = host.wait_for_stop(reply);
        host.on_extension_message(start("racing"), &outbox).unwrap();
        assert_eq!(host.stop_status(id), StopStatus::Recording);
        // The end of a tab the host did not record no longer answers it.
        host.on_extension_message(end("refused"), &outbox).unwrap();
        assert!(report.try_recv().is_err());
        host.on_extension_message(end("racing"), &outbox).unwrap();
        let (reports, _) = stopped(report.try_recv());
        assert!(
            matches!(reports.as_slice(), [path] if path.ends_with("racing/report.html")),
            "{reports:?}"
        );
    }

    #[test]
    fn the_extension_answers_the_start_whose_request_it_echoes() {
        let (_tmp, _paths, mut host, outbox) = setup();
        let (reply, first) = mpsc::channel();
        let one = host.wait_for_start(reply, None);
        let (reply, second) = mpsc::channel();
        let two = host.wait_for_start(reply, None);
        let started = FromExtension::SessionStart {
            limits: Vec::new(),
            session: "s2".into(),
            t: 1.0,
            url: "u".into(),
            title: String::new(),
            request: Some(two),
            redact: true,
        };
        host.on_extension_message(started, &outbox).unwrap();
        assert_eq!(second.try_recv().unwrap(), ControlResponse::ok());
        assert!(first.try_recv().is_err());
        // A recording started from the popup answers no start.
        host.on_extension_message(start("popup"), &outbox).unwrap();
        assert!(first.try_recv().is_err());
        let error = FromExtension::Error {
            error: "no tab matches".into(),
            request: Some(one),
        };
        host.on_extension_message(error, &outbox).unwrap();
        assert!(
            matches!(first.try_recv(), Ok(ControlResponse::Error { message }) if message == "no tab matches")
        );
    }

    #[test]
    fn repeated_failures_are_counted_not_logged() {
        let mut failures = Failures::default();
        assert!(failures.count("s1", "shot"));
        assert!(!failures.count("s1", "shot"));
        assert!(!failures.count("s1", "shot"));
        assert!(failures.count("s1", "mark"));
        assert!(failures.count("s2", "shot"));
        assert_eq!(
            failures.summary(Some("s1")),
            ["session \"s1\": 2 more shot messages failed after the first one logged"]
        );
        assert!(failures.count("s1", "shot"), "counted afresh once summed up");
        for i in 0..MAX_COUNTED_SESSIONS * 2 {
            failures.count(&format!("bad{i}"), "session-start");
        }
        assert!(failures.0.len() <= MAX_COUNTED_SESSIONS + 1);
    }

    #[test]
    fn leaving_waits_only_so_long_for_a_busy_host() {
        let mutex = Mutex::new(0);
        let held = mutex.lock().unwrap();
        let begun = Instant::now();
        assert!(lock_within(&mutex, Duration::from_millis(50)).is_none());
        assert!(begun.elapsed() >= Duration::from_millis(50));
        drop(held);
        assert!(lock_within(&mutex, Duration::from_millis(50)).is_some());
    }

    #[test]
    fn a_panic_saving_a_report_answers_stop_and_the_extension() {
        let (_tmp, paths, mut host, outbox) = setup();
        host.on_extension_message(start("s1"), &outbox).unwrap();
        let (reply, report) = mpsc::channel();
        let id = host.wait_for_stop(reply);
        let ended = host.receive(end("s1")).unwrap().unwrap();
        panicking_in(&mut host, "report-built");
        let built = ended.complete();
        host.finish_report(ended, built);
        assert_eq!(host.stop_status(id), StopStatus::Idle);
        let (reports, failed) = stopped(report.try_recv());
        assert!(reports.is_empty());
        let expected = format!(
            "session s1 was saved in {}, but the host hit an internal error while saving its report; \
             rebuild it with `stepcast report s1`",
            paths.session("s1").display()
        );
        assert!(
            matches!(failed.as_slice(), [f] if f.session == "s1" && f.reason == expected),
            "{failed:?}"
        );
        assert_eq!(
            host.take_outgoing(),
            [ToExtension::ReportFailed {
                session: "s1".into(),
                reason: expected
            }]
        );
    }

    #[test]
    fn a_panic_handling_an_extension_error_answers_the_start_it_answers() {
        let (_tmp, _paths, mut host, _outbox) = setup();
        let (reply, started) = mpsc::channel();
        let id = host.wait_for_start(reply, None);
        let (reply, other) = mpsc::channel();
        host.wait_for_start(reply, None);
        host.receive(FromExtension::Hello {
            version: "1".into(),
            protocol: Some(PROTOCOL),
            requests: true,
        })
        .unwrap();
        host.recover(&About {
            kind: "error",
            session: None,
            request: Some(id),
        });
        assert!(
            matches!(started.try_recv(), Ok(ControlResponse::Error { message }) if message.contains("see host.log"))
        );
        assert!(other.try_recv().is_err());
    }

    #[test]
    fn a_panic_starting_a_session_leaves_no_live_folder() {
        let (_tmp, paths, mut host, outbox) = setup();
        panicking_in(&mut host, "session-start");
        let host = Mutex::new(host);
        serve(
            frames(&[json!({"type": "session-start", "session": "s1", "t": 1.0, "url": "u"})]),
            &host,
            &outbox,
        )
        .unwrap();
        assert!(!paths.session("s1").exists());
    }

    #[test]
    fn an_extension_that_says_it_echoes_protects_the_first_start() {
        let (_tmp, _paths, mut host, outbox) = setup();
        host.on_extension_message(
            FromExtension::Hello {
                version: "1".into(),
                protocol: Some(PROTOCOL),
                requests: true,
            },
            &outbox,
        )
        .unwrap();
        let (reply, started) = mpsc::channel();
        host.wait_for_start(reply, None);
        // Started from the popup while the CLI's start is on its way.
        host.on_extension_message(start("popup"), &outbox).unwrap();
        assert!(started.try_recv().is_err());
    }

    fn hello(protocol: Option<u32>) -> FromExtension {
        FromExtension::Hello {
            version: "0.1.0".into(),
            protocol,
            requests: true,
        }
    }

    /// The notes in a saved session's events.
    fn notes(dir: &Path) -> Vec<String> {
        store::read_records(dir)
            .unwrap()
            .into_iter()
            .filter_map(|record| match record {
                crate::protocol::Record::Mark { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_extension_is_checked_once_its_hello_is_answered() {
        let (_tmp, _paths, mut host, _outbox) = setup();
        assert!(host.check_extension().is_none());
        host.receive(hello(Some(PROTOCOL))).unwrap();
        // The answer is queued, not written: a start must not overtake it.
        assert!(host.check_extension().is_none());
        host.hello_answered();
        assert!(matches!(host.check_extension(), Some(Ok(()))));
    }

    /// Plays the extension: says hello and has the host's answer written.
    fn introduce(host: &mut Host, hello: FromExtension) {
        host.receive(hello).unwrap();
        host.take_outgoing();
        host.hello_answered();
    }

    #[test]
    fn an_extension_without_a_protocol_is_out_of_date() {
        let (_tmp, _paths, mut host, _outbox) = setup();
        // The hello of every extension before the field, and of one too old to say much.
        let bare: FromExtension = serde_json::from_value(json!({"type": "hello"})).unwrap();
        for (old, named) in [
            (hello(None), "(extension \"0.1.0\", protocol 1;"),
            (bare, "(extension without a version, protocol 1;"),
        ] {
            // Checked at once: there is no answer to wait for.
            host.receive(old).unwrap();
            let Some(Err(err)) = host.check_extension() else {
                panic!("an extension without a protocol was accepted")
            };
            let message = format!("{err:#}");
            assert!(
                message.starts_with("the stepcast extension in the browser is out of date ("),
                "{message}"
            );
            assert!(message.contains(named), "{message}");
            assert!(
                message.contains("open chrome://extensions and click Reload on stepcast"),
                "{message}"
            );
        }
        // Nothing is sent to an extension that would not know it.
        assert!(host.take_outgoing().is_empty());
    }

    #[test]
    fn an_older_extension_is_told_of_a_stale_worker_and_of_an_old_folder() {
        let message = protocol_mismatch("0.1.0", Some(PROTOCOL - 1)).unwrap();
        // Reload first, which fixes a worker Chrome kept running; then the
        // folder itself, which a Reload loads again as it is.
        let reload = message.find("click Reload on stepcast").unwrap();
        let folder = message
            .find("the folder Chrome loads stepcast from is older than this app")
            .unwrap();
        assert!(reload < folder, "{message}");
        assert!(
            message.contains("update it to the checkout this app was installed from, then click Reload"),
            "{message}"
        );
        assert!(
            message.contains(
                "click Reload on stepcast in every profile that has it, or close the other profiles."
            ),
            "{message}"
        );
        assert_eq!(protocol_mismatch("0.1.1", Some(PROTOCOL)), None);
    }

    #[test]
    fn an_extension_older_or_newer_than_the_host_is_refused() {
        let (_tmp, _paths, mut host, _outbox) = setup();
        introduce(&mut host, hello(Some(PROTOCOL - 1)));
        let older = format!("{:#}", host.check_extension().unwrap().unwrap_err());
        assert!(older.contains("is out of date"), "{older}");
        assert!(
            older.contains(&format!("(extension \"0.1.0\", protocol {};", PROTOCOL - 1)),
            "{older}"
        );
        introduce(&mut host, hello(Some(PROTOCOL + 1)));
        let newer = format!("{:#}", host.check_extension().unwrap().unwrap_err());
        assert!(
            newer.starts_with(&format!(
                "this stepcast app is older than the extension in the browser \
                 (extension \"0.1.0\", protocol {};",
                PROTOCOL + 1
            )),
            "{newer}"
        );
        assert!(newer.contains("cargo install"), "{newer}");
    }

    #[test]
    fn a_hello_with_a_protocol_is_answered_with_the_hosts() {
        let (_tmp, _paths, mut host, _outbox) = setup();
        // Answered even when they differ, so the extension can say which side is out of date.
        for protocol in [PROTOCOL, PROTOCOL + 1] {
            host.receive(hello(Some(protocol))).unwrap();
            assert_eq!(
                host.take_outgoing(),
                [ToExtension::Hello {
                    protocol: PROTOCOL,
                    version: env!("CARGO_PKG_VERSION").into(),
                }]
            );
        }
    }

    /// An outbox that notes, for each message written to it, whether a
    /// `start` would be let through by then.
    struct NotesStarts {
        host: Arc<Mutex<Host>>,
        written: Vec<u8>,
        checked: Arc<Mutex<Vec<(ToExtension, bool)>>>,
    }

    impl Write for NotesStarts {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.written.extend_from_slice(buf);
            let mut input = Cursor::new(&self.written);
            if let Ok(Some(msg)) = framing::read::<ToExtension>(&mut input) {
                // `try_lock`: written under the host lock, as must never
                // happen again, the test fails instead of hanging.
                let host = match self.host.try_lock() {
                    Ok(host) => host,
                    Err(std::sync::TryLockError::WouldBlock) => {
                        panic!("the answer to the hello was written under the host lock")
                    }
                    Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                };
                let open = host.check_extension().is_some();
                drop(host);
                self.checked.lock().unwrap().push((msg, open));
                self.written.clear();
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_start_is_let_through_only_once_the_answer_to_the_hello_is_written() {
        let (_tmp, paths, _host, _outbox) = setup();
        let host = Arc::new(Mutex::new(Host::new(paths)));
        let checked = Arc::default();
        let outbox: Outbox = Arc::new(Mutex::new(NotesStarts {
            host: host.clone(),
            written: Vec::new(),
            checked: Arc::clone(&checked),
        }));
        serve(
            frames(&[json!({"type": "hello", "version": "0.1.1", "protocol": PROTOCOL, "requests": true})]),
            &host,
            &outbox,
        )
        .unwrap();
        // While the answer was being written, a start still waited; after it, none does.
        assert!(matches!(
            checked.lock().unwrap().as_slice(),
            [(ToExtension::Hello { .. }, false)]
        ));
        assert!(matches!(host.lock().unwrap().check_extension(), Some(Ok(()))));
    }

    #[test]
    fn a_session_an_out_of_date_extension_records_says_so_at_its_start() {
        let (_tmp, paths, mut host, outbox) = setup();
        host.on_extension_message(hello(None), &outbox).unwrap();
        host.on_extension_message(start("s1"), &outbox).unwrap();
        host.on_extension_message(end("s1"), &outbox).unwrap();
        let notes_s1 = notes(&paths.session("s1"));
        assert!(
            matches!(notes_s1.as_slice(), [note] if note == OLDER_EXTENSION_NOTE),
            "{notes_s1:?}"
        );
        // An extension of the host's protocol gets no such note.
        host.on_extension_message(hello(Some(PROTOCOL)), &outbox).unwrap();
        host.on_extension_message(start("s2"), &outbox).unwrap();
        host.on_extension_message(end("s2"), &outbox).unwrap();
        assert!(notes(&paths.session("s2")).is_empty());
    }

    #[test]
    fn the_notes_about_a_mismatch_are_short_and_say_what_to_do() {
        for note in [OLDER_EXTENSION_NOTE, NEWER_EXTENSION_NOTE] {
            assert!(
                note.chars().count() < 200,
                "{} chars: {note}",
                note.chars().count()
            );
        }
        assert!(OLDER_EXTENSION_NOTE.contains("Click Reload on stepcast"));
        assert!(OLDER_EXTENSION_NOTE.contains("update its folder to this app's version"));
        assert!(NEWER_EXTENSION_NOTE.contains("update the app"));
    }

    #[test]
    fn a_poisoned_host_lock_is_taken_as_it_is() {
        let (_tmp, _paths, host, _outbox) = setup();
        let host = Arc::new(Mutex::new(host));
        let poisoner = host.clone();
        let _ = thread::spawn(move || {
            let _guard = poisoner.lock().unwrap();
            panic!("a bug in a control request");
        })
        .join();
        assert!(host.is_poisoned());
        assert!(!lock(&host, "host").is_recording());
        assert!(!host.is_poisoned(), "taken once, the lock is clean again");
    }

    #[test]
    fn a_stop_does_not_list_a_session_that_ended_before_it() {
        let (_tmp, _paths, mut host, _outbox) = setup();
        let start = |host: &mut Host, id: &str| {
            host.receive(FromExtension::SessionStart {
                limits: Vec::new(),
                session: id.into(),
                t: 1.0,
                url: "https://app.test".into(),
                title: String::new(),
                request: None,
                redact: true,
            })
            .unwrap();
        };
        let end = |host: &mut Host, id: &str| {
            host.receive(FromExtension::SessionEnd {
                session: id.into(),
                t: 2.0,
                reason: "stopped".into(),
            })
            .unwrap()
            .unwrap()
        };
        start(&mut host, "earlier");
        start(&mut host, "mine");
        let earlier = end(&mut host, "earlier");
        // Its report is built while the stop waits.
        let (reply, answer) = mpsc::channel();
        let id = host.wait_for_stop(reply);
        // The earlier report neither keeps it waiting nor is listed.
        assert_eq!(host.stop_status(id), StopStatus::Recording);
        let built = earlier.complete();
        host.report_built(earlier, built).unwrap();
        let mine = end(&mut host, "mine");
        let built = mine.complete();
        host.report_built(mine, built).unwrap();
        let ControlResponse::Stopped { reports, failed, .. } = answer.try_recv().unwrap() else {
            panic!("not answered")
        };
        assert_eq!(reports.len(), 1, "{reports:?}");
        assert!(reports[0].contains("mine"), "{reports:?}");
        assert!(failed.is_empty(), "{failed:?}");
    }

    #[test]
    fn a_stop_given_up_lists_the_reports_still_being_built() {
        let (_tmp, _paths, mut host, _outbox) = setup();
        let start = |host: &mut Host, id: &str| {
            host.receive(started(id, None)).unwrap();
        };
        let end = |host: &mut Host, id: &str| host.receive(ended(id)).unwrap().unwrap();
        start(&mut host, "a");
        start(&mut host, "stuck");
        let (reply, _answer) = mpsc::channel();
        let id = host.wait_for_stop(reply);
        // Neither has its report: one of the stop's own, and one that
        // started after it was asked.
        let _a = end(&mut host, "a");
        start(&mut host, "later");
        let _later = end(&mut host, "later");
        let Some(ControlResponse::Stopped { reports, failed, .. }) = host.give_up_stop(id) else {
            panic!("what ended goes unmentioned")
        };
        assert!(reports.is_empty(), "{reports:?}");
        let names: Vec<_> = failed.iter().map(|f| f.session.as_str()).collect();
        assert_eq!(failed.len(), 3, "{names:?}");
        assert!(names.contains(&"a") && names.contains(&"later"), "{names:?}");
        let stuck = failed.iter().find(|f| f.session == "stuck").unwrap();
        assert!(stuck.is_still_recording(), "{}", stuck.reason);
        assert!(stuck.reason.ends_with("or close the tab"), "{}", stuck.reason);
        assert!(
            !failed
                .iter()
                .any(|f| f.session != "stuck" && f.is_still_recording())
        );
    }

    #[test]
    fn a_late_start_is_left_recording_while_another_start_waits() {
        let (_tmp, _paths, mut host, _outbox) = setup();
        let (reply, _answer) = mpsc::channel();
        let late = host.wait_for_start(reply, None);
        host.abandon_start(late);
        let (reply, _pending) = mpsc::channel();
        host.wait_for_start(reply, None);
        host.receive(started("late", Some(late))).unwrap();
        // `stop` would end the tab the second `start` asked for.
        assert!(!host.take_outgoing().contains(&ToExtension::stop()));
    }

    fn started(id: &str, request: Option<WaitId>) -> FromExtension {
        FromExtension::SessionStart {
            limits: Vec::new(),
            session: id.into(),
            t: 1.0,
            url: "https://app.test".into(),
            title: String::new(),
            request,
            redact: true,
        }
    }

    fn ended(id: &str) -> FromExtension {
        FromExtension::SessionEnd {
            session: id.into(),
            t: 2.0,
            reason: "stopped".into(),
        }
    }

    #[test]
    fn an_error_cut_inside_a_word_is_redacted_whole() {
        let (_tmp, _paths, mut host, _outbox) = setup();
        let (reply, answer) = mpsc::channel();
        host.wait_for_start(reply, None);
        // A token across the cut, in text with nowhere to cut between words.
        let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let error = format!("{}/{secret}", "x.".repeat((MAX_FORWARDED_ERROR - 12) / 2));
        host.extension_error(&error, None);
        let ControlResponse::Error { message } = answer.try_recv().unwrap() else {
            panic!("not an error")
        };
        assert!(message.starts_with("x.x."), "{message}");
        assert!(!message.contains("ghp_abc"), "{message}");
    }
}
