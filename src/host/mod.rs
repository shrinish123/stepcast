//! The native messaging host. The browser starts this process when the
//! extension connects; it records sessions to disk and serves the control
//! socket the CLI uses.
//!
//! Threads and locks: the main thread reads the extension's messages from
//! stdin, and the control socket serves each CLI connection on its own thread.
//! They share one [`Host`] behind a mutex. The lock order is host, then
//! outbox: code that holds the outbox lock never takes the host lock, and
//! control requests release the host lock before they write to the extension
//! or wait for its answer. A session's report, which can take a while for a
//! large session, is built without the host lock (see [`Ended`]).
//!
//! Losing little: events are written to disk each time the host has handled
//! all the input it has read, so a host that is killed loses at most the
//! messages still on their way. A panic while handling one message is
//! logged and that message skipped.
//!
//! Exiting: when the browser closes the connection, or the host receives
//! SIGTERM or SIGINT, the host gives up the control socket (so the CLI
//! reaches another Chrome profile's host), saves every open session, answers
//! the CLI requests still waiting, and gives their replies a moment to be
//! written. Chrome terminates a host about two seconds after closing its
//! connection, so all of this must be quick: sessions saved on the way out
//! get no report, which is built later, when someone asks for it.

pub mod control;
pub mod framing;
mod log;
mod signals;
pub mod store;

use crate::paths::Paths;
use crate::protocol::{ControlResponse, FromExtension, Millis, ToExtension};
use crate::redact::Redactor;
use anyhow::{Context, Result, anyhow, bail};
use framing::Frame;
use std::fs::{self, DirBuilder, Permissions};
use std::io::{self, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use store::SessionStore;

/// Where messages to the extension go: stdout when running under the browser.
pub type Outbox = Arc<Mutex<dyn Write + Send>>;

/// How often a host whose control socket is taken by another host tries again.
const CONTROL_RETRY: Duration = Duration::from_secs(2);
/// How long an exiting host waits for control requests to write their replies.
const REPLY_GRACE: Duration = Duration::from_secs(1);
/// How much of the extension's input the host reads at once.
const INPUT_BUFFER: usize = 64 * 1024;
/// The most of an extension error that is passed on to a waiting `start`.
const MAX_FORWARDED_ERROR: usize = 2048;

/// The answer to a request that needs a recording when there is none.
pub(crate) const NOTHING_RECORDED: &str = "nothing is being recorded";

/// Identifies a CLI request waiting for the extension, so that one which
/// gives up can be forgotten.
pub type WaitId = u64;

struct Waiter {
    id: WaitId,
    reply: Sender<ControlResponse>,
}

/// CLI requests waiting for the extension to act on a command.
#[derive(Default)]
struct Waiting {
    last_id: WaitId,
    /// Answered when the next session starts, or when the extension reports an error.
    start: Vec<Waiter>,
    /// Answered once no session is being recorded and no report is being built.
    report: Vec<Waiter>,
    /// Reports saved while a `stop` waits, in order; its reply lists them all.
    saved: Vec<String>,
    /// Sessions that could not be saved while a `stop` waits, one line each.
    failed: Vec<String>,
}

impl Waiting {
    fn next_id(&mut self) -> WaitId {
        self.last_id += 1;
        self.last_id
    }

    fn report_saved(&mut self, path: String) {
        if !self.report.is_empty() {
            self.saved.push(path);
        }
    }

    fn report_failed(&mut self, failure: String) {
        if !self.report.is_empty() {
            self.failed.push(failure);
        }
    }

    /// The reply for the waiting `stop` requests: the reports saved, with
    /// the failures beside them; an error when every session failed; `None`
    /// when no session ended while they waited.
    fn take_stop_reply(&mut self) -> Option<ControlResponse> {
        let mut others = std::mem::take(&mut self.saved);
        let failed = std::mem::take(&mut self.failed);
        match others.pop() {
            Some(path) => Some(ControlResponse::Report { path, others, failed }),
            None if failed.is_empty() => None,
            None => Some(ControlResponse::Error {
                message: failed.join("; "),
            }),
        }
    }

    /// Forgets a request that stopped waiting.
    fn forget(&mut self, id: WaitId) {
        self.start.retain(|w| w.id != id);
        self.report.retain(|w| w.id != id);
        if self.report.is_empty() {
            // Nobody is left to tell about them; a later `stop` lists only its own.
            self.saved.clear();
            self.failed.clear();
        }
    }
}

/// Sends `response` to every request in `waiting`. A request whose CLI has
/// given up is skipped.
fn answer(waiting: &mut Vec<Waiter>, response: &ControlResponse) {
    for waiter in waiting.drain(..) {
        let _ = waiter.reply.send(response.clone());
    }
}

/// A session the extension ended, saved to its folder, whose report is still
/// to be built. Building can be slow for a large session, so
/// [`Host::receive`] hands it back to be built with [`Ended::complete`]
/// without holding the host lock, and then given to [`Host::report_built`].
#[derive(Debug)]
pub struct Ended {
    dir: PathBuf,
}

impl Ended {
    /// The session's folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The session's name, its folder's name.
    pub fn session(&self) -> String {
        self.dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Turns the session folder into the file people open, and returns its
    /// path. This is the slow part of saving a session: it runs without the
    /// host lock, and never on the way out (see [`Host::shutdown`]).
    pub fn complete(&self) -> Result<PathBuf> {
        Ok(self.dir.clone())
    }
}

/// Shared state of a running host.
pub struct Host {
    paths: Paths,
    store: SessionStore,
    waiting: Waiting,
    /// Sessions that ended whose reports are being built.
    building: Vec<PathBuf>,
    /// Set by [`Host::shutdown`]: why requests made after it fail.
    gone: Option<String>,
    /// Redacts the extension's error messages before they go to the host log.
    log_redactor: Redactor,
}

impl Host {
    pub fn new(paths: Paths) -> Self {
        Self {
            store: SessionStore::new(paths.sessions()),
            paths,
            waiting: Waiting::default(),
            building: Vec::new(),
            gone: None,
            log_redactor: Redactor::new(),
        }
    }

    pub fn is_recording(&self) -> bool {
        self.store.is_recording()
    }

    /// Whether every session has ended but some of their reports are still being built.
    pub fn is_building_reports(&self) -> bool {
        !self.is_recording() && !self.building.is_empty()
    }

    /// Fails once the extension has gone away.
    pub fn check_connected(&self) -> Result<()> {
        match &self.gone {
            Some(gone) => bail!("{gone}"),
            None => Ok(()),
        }
    }

    /// Fails when nothing is being recorded, or the extension has gone away.
    pub fn require_recording(&self) -> Result<()> {
        self.check_connected()?;
        if !self.is_recording() {
            bail!("{NOTHING_RECORDED}");
        }
        Ok(())
    }

    /// Registers a CLI request to be answered when the next session starts,
    /// or with the error the extension reports instead.
    pub fn wait_for_start(&mut self, reply: Sender<ControlResponse>) -> WaitId {
        let id = self.waiting.next_id();
        match &self.gone {
            Some(gone) => drop(reply.send(gone_response(gone))),
            None => self.waiting.start.push(Waiter { id, reply }),
        }
        id
    }

    /// Registers a CLI request to be answered once no session is being
    /// recorded and every report is built, with the reports of the sessions
    /// that ended meanwhile. Registered while nothing is recorded, it is
    /// answered when a session the host did not record ends (the extension
    /// may still record a tab whose start the host refused), or when a
    /// session that starts meanwhile is saved.
    pub fn wait_for_report(&mut self, reply: Sender<ControlResponse>) -> WaitId {
        let id = self.waiting.next_id();
        match &self.gone {
            Some(gone) => drop(reply.send(gone_response(gone))),
            None => self.waiting.report.push(Waiter { id, reply }),
        }
        id
    }

    /// Forgets a request that stopped waiting, so it does not count later.
    pub fn forget(&mut self, id: WaitId) {
        self.waiting.forget(id);
    }

    /// Writes the events of the open sessions to disk.
    pub fn flush(&mut self) {
        if let Err(err) = self.store.flush() {
            log::info(&format!("error: {err:#}"));
        }
    }

    /// Handles one message from the extension, building the report of a
    /// session that ends in place, while the caller holds the host lock.
    /// The host itself uses [`Host::receive`], which builds reports without it.
    pub fn on_extension_message(&mut self, msg: FromExtension, outbox: &Outbox) -> Result<()> {
        if let Some(ended) = self.receive(msg)? {
            let built = ended.complete();
            self.report_built(ended, built, outbox)?;
        }
        Ok(())
    }

    /// Handles one message from the extension. The end of a session comes
    /// back as an [`Ended`], saved and recorded as the latest session, whose
    /// report the caller builds and hands to [`Host::report_built`].
    /// Messages that come after [`Host::shutdown`] are ignored.
    pub fn receive(&mut self, msg: FromExtension) -> Result<Option<Ended>> {
        if self.gone.is_some() {
            return Ok(None);
        }
        match msg {
            FromExtension::Hello { version } => {
                log::info(&format!("extension {} connected", log::quote(&version)));
                Ok(None)
            }
            FromExtension::Error { error } => {
                self.extension_error(&error);
                Ok(None)
            }
            FromExtension::SessionStart { .. } => {
                let started = self.store.handle(msg).map(drop);
                let response = match &started {
                    Ok(()) => ControlResponse::Ok,
                    Err(err) => error_response(err),
                };
                answer(&mut self.waiting.start, &response);
                started.map(|()| None)
            }
            FromExtension::SessionEnd { .. } => match self.store.handle(msg) {
                Ok(Some(dir)) => {
                    self.set_latest(&dir);
                    self.building.push(dir.clone());
                    Ok(Some(Ended { dir }))
                }
                Ok(None) => {
                    self.answer_stop_if_idle();
                    Ok(None)
                }
                Err(err) => {
                    self.waiting.report_failed(format!("{err:#}"));
                    self.answer_stop_if_idle();
                    Err(err)
                }
            },
            _ => self.store.handle(msg).map(|_| None),
        }
    }

    /// Takes the report built for `ended`, or why it could not be built, and
    /// tells the CLI requests waiting for it and the extension.
    pub fn report_built(&mut self, ended: Ended, built: Result<PathBuf>, outbox: &Outbox) -> Result<()> {
        self.building.retain(|dir| *dir != ended.dir);
        if self.gone.is_some() {
            // `shutdown` already answered for this session, with its folder.
            return built.map(drop);
        }
        let report = match built {
            Ok(report) => report,
            Err(err) => {
                let failure = format!("session {}: {err:#}", ended.session());
                self.waiting.report_failed(failure);
                self.answer_stop_if_idle();
                return Err(err);
            }
        };
        let path = report.display().to_string();
        log::info(&format!("session saved: {path}"));
        self.waiting.report_saved(path.clone());
        self.answer_stop_if_idle();
        let session = ended.session();
        send(outbox, &ToExtension::Report { session, path })
    }

    /// Answers the waiting `stop` requests once nothing is recorded or being
    /// built any more: `stop` ends every recorded tab, and is answered once
    /// the last one is saved.
    fn answer_stop_if_idle(&mut self) {
        if self.waiting.report.is_empty() || self.store.is_recording() || !self.building.is_empty() {
            return;
        }
        let reply = self
            .waiting
            .take_stop_reply()
            .unwrap_or_else(|| ControlResponse::Error {
                message: NOTHING_RECORDED.into(),
            });
        answer(&mut self.waiting.report, &reply);
    }

    /// Logs an error the extension reports and passes it on to a waiting
    /// `start`. Errors carry no request ID, so one that comes while a `start`
    /// waits is taken as its answer; with none waiting, it is only logged.
    fn extension_error(&mut self, error: &str) {
        let (error, cut) = shorten(error, MAX_FORWARDED_ERROR);
        let mut message = self.log_redactor.redact_text(error);
        log::info(&format!("extension error: {}", log::quote(&message)));
        if cut {
            message.push_str("...");
        }
        answer(&mut self.waiting.start, &ControlResponse::Error { message });
    }

    /// Saves every session still open when the extension goes away, and
    /// answers the CLI requests still waiting, and any made later. Nothing is
    /// sent to the extension: it is gone. Running it again does nothing.
    ///
    /// It has to be quick (Chrome kills the host about two seconds after
    /// closing the connection), so it only ends each session's events,
    /// writes its `meta.json` and records it as the latest. It builds no
    /// report: [`Ended::complete`] is left for when someone asks for one.
    pub fn shutdown(&mut self, reason: &str) {
        if self.gone.is_some() {
            return;
        }
        let gone = format!("the extension disconnected: {reason}");
        let gone_reply = gone_response(&gone);
        self.gone = Some(gone);
        answer(&mut self.waiting.start, &gone_reply);
        // Sessions whose reports are still being built are saved already.
        let building: Vec<String> = self.building.iter().map(|d| d.display().to_string()).collect();
        for dir in building {
            self.waiting.report_saved(dir);
        }
        for saved in self.store.finish_all(now_millis(), reason) {
            match saved {
                Ok(dir) => {
                    self.set_latest(&dir);
                    log::info(&format!("session saved on exit: {}", dir.display()));
                    self.waiting.report_saved(dir.display().to_string());
                }
                Err(err) => {
                    log::info(&format!("error saving a session on exit: {err:#}"));
                    self.waiting.report_failed(format!("{err:#}"));
                }
            }
        }
        let reply = self.waiting.take_stop_reply().unwrap_or(gone_reply);
        answer(&mut self.waiting.report, &reply);
    }

    /// Records `dir` as the latest session, for `stepcast open`. Quick: it
    /// runs under the host lock and on the way out. A failure is only logged,
    /// since the session itself is saved.
    fn set_latest(&self, dir: &Path) {
        let latest = self.paths.latest();
        if let Err(err) = write_atomic(&latest, dir.display().to_string().as_bytes()) {
            log::info(&format!("error writing {}: {err}", latest.display()));
        }
    }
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
/// whether it was cut. Between words, because half a token may no longer
/// look like one to the redactor.
fn shorten(text: &str, max: usize) -> (&str, bool) {
    if text.len() <= max {
        return (text, false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let end = text[..end].rfind(char::is_whitespace).unwrap_or(0);
    (text[..end].trim_end(), true)
}

/// Writes `contents` to `path` through a temporary file in the same folder,
/// so a reader never finds the file half written.
pub(crate) fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let written = fs::write(&tmp, contents).and_then(|()| fs::rename(&tmp, path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// Locks `mutex`, turning a poisoned lock (a thread panicked while holding it) into an error.
pub(crate) fn lock<'a, T: ?Sized>(mutex: &'a Mutex<T>, what: &str) -> Result<MutexGuard<'a, T>> {
    mutex.lock().map_err(|_| anyhow::anyhow!("{what} lock poisoned"))
}

/// Sends one message to the extension.
pub fn send(outbox: &Outbox, msg: &ToExtension) -> Result<()> {
    let mut out = lock(outbox, "outbox")?;
    framing::write(&mut *out, msg)
}

/// Runs the host until the browser closes the connection.
pub fn run(paths: Paths) -> Result<()> {
    prepare_root(&paths)?;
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
    exit_on_signal(&host, &control);

    let mut input = BufReader::with_capacity(INPUT_BUFFER, io::stdin().lock());
    let result = serve_extension(&mut input, &host, &outbox);
    let reason = match &result {
        Ok(()) => "the browser closed the connection".to_string(),
        Err(err) => format!("{err:#}"),
    };
    leave(&control, &host, &reason);
    result
}

/// Frees the control socket, saves the open sessions and lets the answered
/// control requests write their replies, before the process ends.
fn leave(control: &control::ControlSlot, host: &Mutex<Host>, reason: &str) {
    log::info(&format!("host exiting: {reason}"));
    control.release();
    // Save the sessions even if a thread panicked while holding the lock.
    host.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .shutdown(reason);
    // Threads are killed when the process ends: let the answered requests reply first.
    if !control.wait_for_replies(REPLY_GRACE) {
        log::info("exiting before every control request was answered");
    }
}

/// On SIGTERM or SIGINT, leaves as when the browser closes the connection,
/// then ends the process with the usual 128 + signal status.
fn exit_on_signal(host: &Arc<Mutex<Host>>, control: &Arc<control::ControlSlot>) {
    let signals = match signals::watch() {
        Ok(signals) => signals,
        Err(err) => {
            log::info(&format!(
                "cannot catch SIGTERM, a stop signal will lose open sessions: {err}"
            ));
            return;
        }
    };
    let (host, control) = (host.clone(), control.clone());
    thread::spawn(move || {
        let Some(signal) = signals.wait() else { return };
        leave(&control, &host, &format!("the host received {signal}"));
        let status = if signal == "SIGINT" {
            libc::SIGINT
        } else {
            libc::SIGTERM
        };
        std::process::exit(128 + status);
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
/// still written in large pieces.
fn serve_extension<R: Read>(input: &mut BufReader<R>, host: &Mutex<Host>, outbox: &Outbox) -> Result<()> {
    while let Some(frame) = framing::read_frame(input)? {
        let msg = parse(frame);
        let caught_up = input.buffer().is_empty();
        if msg.is_none() && !caught_up {
            continue;
        }
        let ended = {
            let mut host = lock(host, "host")?;
            let ended = msg.and_then(|msg| {
                let kind = kind(&msg);
                let received = catch(|| format!("handling a {kind} message"), || host.receive(msg));
                received.unwrap_or_else(|err| {
                    log::info(&format!("error: {err:#}"));
                    None
                })
            });
            if caught_up {
                host.flush();
            }
            ended
        };
        // Built without the host lock, so the CLI is answered meanwhile.
        if let Some(ended) = ended {
            let built = catch(|| "building a report".into(), || ended.complete());
            let mut host = lock(host, "host")?;
            if let Err(err) = catch(
                || "saving a report".into(),
                || host.report_built(ended, built, outbox),
            ) {
                log::info(&format!("error: {err:#}"));
            }
        }
    }
    Ok(())
}

/// The message in `frame`, or `None`, logged, when it cannot be read.
fn parse(frame: Frame) -> Option<FromExtension> {
    let body = match frame {
        Frame::Body(body) => body,
        Frame::TooLarge(len) => {
            log::info(&format!(
                "ignored a message of {len} bytes, more than the {} the host reads",
                framing::MAX_INCOMING
            ));
            return None;
        }
    };
    serde_json::from_slice::<FromExtension>(&body)
        .map_err(|err| log::info(&describe_unreadable(&body, &err)))
        .ok()
}

/// The `type` of a message, for the log.
fn kind(msg: &FromExtension) -> &'static str {
    match msg {
        FromExtension::Hello { .. } => "hello",
        FromExtension::Error { .. } => "error",
        FromExtension::SessionStart { .. } => "session-start",
        FromExtension::Cdp { .. } => "cdp",
        FromExtension::Step { .. } => "step",
        FromExtension::Mark { .. } => "mark",
        FromExtension::Shot { .. } => "shot",
        FromExtension::SessionEnd { .. } => "session-end",
    }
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

/// Creates the data folder, readable only by the user: sessions hold page
/// data, and the control socket lives there.
fn prepare_root(paths: &Paths) -> Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(paths.sessions())
        .with_context(|| format!("creating {}", paths.sessions().display()))?;
    fs::set_permissions(paths.root(), Permissions::from_mode(0o700))
        .with_context(|| format!("making {} private", paths.root().display()))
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
    use std::io::Cursor;
    use std::sync::mpsc;

    fn setup() -> (tempfile::TempDir, Paths, Host, Outbox) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        prepare_root(&paths).unwrap();
        let host = Host::new(paths.clone());
        let outbox: Outbox = Arc::new(Mutex::new(Vec::<u8>::new()));
        (tmp, paths, host, outbox)
    }

    fn start(id: &str) -> FromExtension {
        FromExtension::SessionStart {
            session: id.into(),
            t: 1.0,
            url: "https://app.test".into(),
            title: String::new(),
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
        host.wait_for_report(reply);
        // A second start for the same session fails, but stop still waits for the end.
        assert!(host.on_extension_message(start("s1"), &outbox).is_err());
        assert!(report.try_recv().is_err());
        host.on_extension_message(end("s1"), &outbox).unwrap();
        assert!(matches!(report.try_recv(), Ok(ControlResponse::Report { .. })));
    }

    #[test]
    fn stop_is_answered_once_every_session_has_ended() {
        let (_tmp, _paths, mut host, outbox) = setup();
        host.on_extension_message(start("a"), &outbox).unwrap();
        host.on_extension_message(start("b"), &outbox).unwrap();
        let (reply, report) = mpsc::channel();
        host.wait_for_report(reply);
        host.on_extension_message(end("a"), &outbox).unwrap();
        assert!(report.try_recv().is_err());
        host.on_extension_message(end("b"), &outbox).unwrap();
        let Ok(ControlResponse::Report { path, others, .. }) = report.try_recv() else {
            panic!("stop was not answered with the reports")
        };
        assert!(path.ends_with("b"), "{path}");
        assert_eq!(others.len(), 1);
        assert!(others[0].ends_with("a"), "{others:?}");
    }

    #[test]
    fn stop_lists_only_the_sessions_that_ended_while_it_waited() {
        let (_tmp, _paths, mut host, outbox) = setup();
        host.on_extension_message(start("early"), &outbox).unwrap();
        host.on_extension_message(start("late"), &outbox).unwrap();
        host.on_extension_message(end("early"), &outbox).unwrap();
        let (reply, report) = mpsc::channel();
        host.wait_for_report(reply);
        host.on_extension_message(end("late"), &outbox).unwrap();
        assert!(
            matches!(report.try_recv(), Ok(ControlResponse::Report { path, others, .. }) if path.ends_with("late") && others.is_empty())
        );
    }

    #[test]
    fn the_end_of_a_session_that_is_not_recorded_does_not_answer_stop() {
        let (_tmp, _paths, mut host, outbox) = setup();
        host.on_extension_message(start("s1"), &outbox).unwrap();
        let (reply, report) = mpsc::channel();
        host.wait_for_report(reply);
        // A tab whose start the host refused still sends its end.
        host.on_extension_message(end("refused"), &outbox).unwrap();
        assert!(report.try_recv().is_err());
        host.on_extension_message(end("s1"), &outbox).unwrap();
        assert!(
            matches!(report.try_recv(), Ok(ControlResponse::Report { path, .. }) if path.ends_with("s1"))
        );
    }

    #[test]
    fn requests_after_shutdown_are_answered_at_once() {
        let (_tmp, _paths, mut host, _outbox) = setup();
        host.shutdown("the browser closed the connection");
        let (reply, started) = mpsc::channel();
        host.wait_for_start(reply);
        let (reply, report) = mpsc::channel();
        host.wait_for_report(reply);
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
        host.wait_for_start(reply);
        host.on_extension_message(start("s1"), &outbox).unwrap();
        assert_eq!(started.try_recv().unwrap(), ControlResponse::Ok);

        let (reply, started) = mpsc::channel();
        host.wait_for_start(reply);
        let error = FromExtension::Error {
            error: "no tab to record".into(),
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
        host.wait_for_report(reply);
        let (reply, started) = mpsc::channel();
        host.wait_for_start(reply);

        host.shutdown("the browser closed the connection");
        assert!(!host.is_recording());
        let dir = paths.session("s1");
        assert!(dir.join("meta.json").exists());
        assert!(matches!(
            read_records(&dir).unwrap().last(),
            Some(Record::SessionEnd { reason, .. }) if reason == "the browser closed the connection"
        ));
        assert!(
            matches!(report.try_recv(), Ok(ControlResponse::Report { path, .. }) if path.ends_with("s1"))
        );
        assert!(matches!(started.try_recv(), Ok(ControlResponse::Error { .. })));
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
        host.wait_for_start(reply);
        let error = format!("line one\n1766000000 [999] forged {}", "word ".repeat(100_000));
        host.on_extension_message(FromExtension::Error { error }, &outbox)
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
        assert_eq!(shorten("onelongtoken", 5), ("", true));
    }

    #[test]
    fn stop_lists_the_sessions_that_failed_beside_the_saved_ones() {
        let (_tmp, paths, mut host, outbox) = setup();
        host.on_extension_message(start("a"), &outbox).unwrap();
        host.on_extension_message(start("b"), &outbox).unwrap();
        let (reply, report) = mpsc::channel();
        host.wait_for_report(reply);
        // Session b's folder disappears, so its meta.json cannot be written.
        fs::remove_dir_all(paths.session("b")).unwrap();
        host.on_extension_message(end("a"), &outbox).unwrap();
        assert!(host.on_extension_message(end("b"), &outbox).is_err());
        let Ok(ControlResponse::Report { path, others, failed }) = report.try_recv() else {
            panic!("stop was not answered with a report")
        };
        assert!(path.ends_with("a") && others.is_empty(), "{path} {others:?}");
        assert_eq!(failed.len(), 1);
        assert!(failed[0].starts_with("saving session b"), "{failed:?}");
    }

    #[test]
    fn stop_is_an_error_when_every_session_failed() {
        let (_tmp, paths, mut host, outbox) = setup();
        host.on_extension_message(start("a"), &outbox).unwrap();
        let (reply, report) = mpsc::channel();
        host.wait_for_report(reply);
        fs::remove_dir_all(paths.session("a")).unwrap();
        assert!(host.on_extension_message(end("a"), &outbox).is_err());
        assert!(
            matches!(report.try_recv(), Ok(ControlResponse::Error { message }) if message.starts_with("saving session a"))
        );
    }

    #[test]
    fn a_stop_that_gave_up_does_not_add_to_the_next_one() {
        let (_tmp, _paths, mut host, outbox) = setup();
        host.on_extension_message(start("a"), &outbox).unwrap();
        host.on_extension_message(start("b"), &outbox).unwrap();
        let (reply, first) = mpsc::channel();
        let id = host.wait_for_report(reply);
        host.on_extension_message(end("a"), &outbox).unwrap();
        host.forget(id);
        let (reply, second) = mpsc::channel();
        host.wait_for_report(reply);
        host.on_extension_message(end("b"), &outbox).unwrap();
        assert!(first.try_recv().is_err());
        assert!(
            matches!(second.try_recv(), Ok(ControlResponse::Report { path, others, .. }) if path.ends_with("b") && others.is_empty())
        );
    }

    #[test]
    fn stop_with_nothing_recorded_is_answered_when_a_refused_tab_ends() {
        let (_tmp, _paths, mut host, outbox) = setup();
        assert!(host.on_extension_message(start("../refused"), &outbox).is_err());
        let (reply, report) = mpsc::channel();
        host.wait_for_report(reply);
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
        host.wait_for_report(reply);
        let ended = host.receive(end("s1")).unwrap().expect("the session ended");
        assert!(host.is_building_reports());
        assert!(report.try_recv().is_err());
        // The latest session is known before its report is built.
        assert_eq!(
            fs::read_to_string(paths.latest()).unwrap(),
            ended.dir().display().to_string()
        );
        let built = ended.complete();
        host.report_built(ended, built, &outbox).unwrap();
        assert!(!host.is_building_reports());
        assert!(
            matches!(report.try_recv(), Ok(ControlResponse::Report { path, .. }) if path.ends_with("s1"))
        );
    }

    #[test]
    fn shutdown_lists_sessions_whose_reports_are_being_built() {
        let (_tmp, _paths, mut host, outbox) = setup();
        host.on_extension_message(start("built"), &outbox).unwrap();
        host.on_extension_message(start("open"), &outbox).unwrap();
        let (reply, report) = mpsc::channel();
        host.wait_for_report(reply);
        let ended = host.receive(end("built")).unwrap().unwrap();
        host.shutdown("the browser closed the connection");
        let Ok(ControlResponse::Report { path, others, .. }) = report.try_recv() else {
            panic!("stop was not answered with the reports")
        };
        assert!(path.ends_with("open") && others.len() == 1 && others[0].ends_with("built"));
        // The report finished after shutdown goes nowhere, and does not fail.
        let built = ended.complete();
        host.report_built(ended, built, &outbox).unwrap();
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

    #[test]
    fn atomic_writes_leave_no_temporary_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("latest");
        write_atomic(&path, b"one").unwrap();
        write_atomic(&path, b"two").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "two");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn data_folder_is_private() {
        let (_tmp, paths, _host, _outbox) = setup();
        let mode = fs::metadata(paths.root()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}
