//! The native messaging host. The browser starts this process when the
//! extension connects; it records sessions to disk and serves the control
//! socket the CLI uses.
//!
//! Threads and locks: the main thread reads the extension's messages from
//! stdin, and the control socket serves each CLI connection on its own thread.
//! They share one [`Host`] behind a mutex. The lock order is host, then
//! outbox: code that holds the outbox lock never takes the host lock, and
//! control requests release the host lock before they write to the extension
//! or wait for its answer.
//!
//! Exiting: when the browser closes the connection the host gives up the
//! control socket (so the CLI reaches another Chrome profile's host), saves
//! every open session, answers the CLI requests still waiting, and gives
//! their replies a moment to be written. Chrome terminates a host about two
//! seconds after closing its connection, so all of this must be quick.

pub mod control;
pub mod framing;
mod log;
pub mod store;

use crate::paths::Paths;
use crate::protocol::{ControlResponse, FromExtension, Millis, ToExtension};
use crate::redact::Redactor;
use anyhow::{Context, Result};
use framing::Frame;
use std::fs::{self, DirBuilder, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use store::SessionStore;

/// Where messages to the extension go: stdout when running under the browser.
pub type Outbox = Arc<Mutex<dyn Write + Send>>;

/// How often a host whose control socket is taken by another host tries again.
const CONTROL_RETRY: Duration = Duration::from_secs(2);
/// How long an exiting host waits for control requests to write their replies.
const REPLY_GRACE: Duration = Duration::from_secs(1);

/// CLI requests waiting for the extension to act on a command.
#[derive(Default)]
struct Waiting {
    /// Answered when the next session starts, or when the extension reports an error.
    start: Vec<Sender<ControlResponse>>,
    /// Answered once no session is being recorded any more.
    report: Vec<Sender<ControlResponse>>,
    /// Reports saved while a `stop` waits, in order; its reply lists them all.
    saved: Vec<String>,
}

impl Waiting {
    fn report_saved(&mut self, path: String) {
        if !self.report.is_empty() {
            self.saved.push(path);
        }
    }

    /// The reply for the waiting `stop` requests, or `None` if no report was saved for them.
    fn take_stop_reply(&mut self) -> Option<ControlResponse> {
        let mut others = std::mem::take(&mut self.saved);
        let path = others.pop()?;
        Some(ControlResponse::Report { path, others })
    }

    /// Answers the waiting `stop` requests with an error.
    fn fail_stop(&mut self, response: &ControlResponse) {
        self.saved.clear();
        answer(&mut self.report, response);
    }
}

/// Sends `response` to every request in `waiting`. A request whose CLI has
/// given up is skipped.
fn answer(waiting: &mut Vec<Sender<ControlResponse>>, response: &ControlResponse) {
    for reply in waiting.drain(..) {
        let _ = reply.send(response.clone());
    }
}

/// Shared state of a running host.
pub struct Host {
    paths: Paths,
    store: SessionStore,
    waiting: Waiting,
    /// Set by [`Host::shutdown`]: the answer to any request made after it.
    gone: Option<ControlResponse>,
    /// Redacts the extension's error messages before they go to the host log.
    log_redactor: Redactor,
}

impl Host {
    pub fn new(paths: Paths) -> Self {
        Self {
            store: SessionStore::new(paths.sessions()),
            paths,
            waiting: Waiting::default(),
            gone: None,
            log_redactor: Redactor::new(),
        }
    }

    pub fn is_recording(&self) -> bool {
        self.store.is_recording()
    }

    /// Registers a CLI request to be answered when the next session starts,
    /// or with the error the extension reports instead.
    pub fn wait_for_start(&mut self, reply: Sender<ControlResponse>) {
        match &self.gone {
            Some(gone) => drop(reply.send(gone.clone())),
            None => self.waiting.start.push(reply),
        }
    }

    /// Registers a CLI request to be answered when no session is being
    /// recorded any more, with the reports of the sessions that ended meanwhile.
    pub fn wait_for_report(&mut self, reply: Sender<ControlResponse>) {
        match &self.gone {
            Some(gone) => drop(reply.send(gone.clone())),
            None => self.waiting.report.push(reply),
        }
    }

    /// Handles one message from the extension.
    pub fn on_extension_message(&mut self, msg: FromExtension, outbox: &Outbox) -> Result<()> {
        match msg {
            FromExtension::Hello { version } => {
                log::info(&format!("extension {} connected", log::quote(&version)));
                Ok(())
            }
            FromExtension::Error { error } => {
                let error = self.log_redactor.redact_text(&error);
                log::info(&format!("extension error: {error}"));
                // Errors carry no request ID, so one that comes while a `start`
                // waits is taken as its answer; with none waiting, it is only logged.
                answer(
                    &mut self.waiting.start,
                    &ControlResponse::Error { message: error },
                );
                Ok(())
            }
            FromExtension::SessionStart { .. } => {
                let started = self.store.handle(msg).map(drop);
                let response = match &started {
                    Ok(()) => ControlResponse::Ok,
                    Err(err) => error_response(err),
                };
                answer(&mut self.waiting.start, &response);
                started
            }
            FromExtension::SessionEnd { .. } => match self.store.handle(msg) {
                Ok(Some(dir)) => self.session_ended(&dir, outbox),
                Ok(None) => Ok(()),
                Err(err) => {
                    self.waiting.fail_stop(&error_response(&err));
                    Err(err)
                }
            },
            _ => self.store.handle(msg).map(drop),
        }
    }

    /// Saves every session still open when the extension goes away, and
    /// answers the CLI requests still waiting, and any made later. Nothing is
    /// sent to the extension: it is gone.
    pub fn shutdown(&mut self, reason: &str) {
        let gone = ControlResponse::Error {
            message: format!("the extension disconnected: {reason}"),
        };
        self.gone = Some(gone.clone());
        answer(&mut self.waiting.start, &gone);
        for saved in self.store.finish_all(now_millis(), reason) {
            match saved.and_then(|dir| self.complete(&dir)) {
                Ok(report) => {
                    log::info(&format!("session saved on exit: {}", report.display()));
                    self.waiting.report_saved(report.display().to_string());
                }
                Err(err) => log::info(&format!("error saving a session on exit: {err:#}")),
            }
        }
        let reply = self.waiting.take_stop_reply().unwrap_or(gone);
        answer(&mut self.waiting.report, &reply);
    }

    /// Builds the report of a session that just ended and tells whoever is waiting.
    fn session_ended(&mut self, dir: &Path, outbox: &Outbox) -> Result<()> {
        let report = match self.complete(dir) {
            Ok(report) => report,
            Err(err) => {
                self.waiting.fail_stop(&error_response(&err));
                return Err(err);
            }
        };
        let path = report.display().to_string();
        log::info(&format!("session saved: {path}"));
        self.waiting.report_saved(path.clone());
        // `stop` ends every recorded tab; answer once the last one is saved.
        if !self.store.is_recording() {
            if let Some(reply) = self.waiting.take_stop_reply() {
                answer(&mut self.waiting.report, &reply);
            }
        }
        let session = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        send(outbox, &ToExtension::Report { session, path })
    }

    /// Turns a finished session folder into the file people open.
    fn complete(&self, dir: &Path) -> Result<PathBuf> {
        let output = dir.to_path_buf();
        fs::write(self.paths.latest(), output.display().to_string()).context("writing latest")?;
        Ok(output)
    }
}

fn error_response(err: &anyhow::Error) -> ControlResponse {
    ControlResponse::Error {
        message: format!("{err:#}"),
    }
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

    let outbox: Outbox = Arc::new(Mutex::new(io::stdout()));
    let host = Arc::new(Mutex::new(Host::new(paths.clone())));
    // Recording works without the socket; only the CLI cannot reach this host
    // until the socket is free.
    let control = control::serve_when_free(
        paths.control_socket(),
        host.clone(),
        outbox.clone(),
        CONTROL_RETRY,
    );

    let result = serve_extension(&mut io::stdin().lock(), &host, &outbox);
    let reason = match &result {
        Ok(()) => "the browser closed the connection".to_string(),
        Err(err) => format!("{err:#}"),
    };
    log::info(&format!("host exiting: {reason}"));
    control.release();
    // Save the sessions even if a thread panicked while holding the lock.
    host.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .shutdown(&reason);
    // Threads are killed when `run` returns: let the answered requests reply first.
    if !control.wait_for_replies(REPLY_GRACE) {
        log::info("exiting before every control request was answered");
    }
    result
}

/// Handles the extension's messages until the browser closes the connection.
/// A message that is too large or does not parse is logged and skipped; only
/// a broken stream ends the loop with an error.
fn serve_extension(input: &mut impl Read, host: &Mutex<Host>, outbox: &Outbox) -> Result<()> {
    while let Some(frame) = framing::read_frame(input)? {
        let body = match frame {
            Frame::Body(body) => body,
            Frame::TooLarge(len) => {
                log::info(&format!(
                    "ignored a message of {len} bytes, more than the {} the host reads",
                    framing::MAX_INCOMING
                ));
                continue;
            }
        };
        let msg = match serde_json::from_slice::<FromExtension>(&body) {
            Ok(msg) => msg,
            Err(err) => {
                log::info(&describe_unreadable(&body, &err));
                continue;
            }
        };
        if let Err(err) = lock(host, "host")?.on_extension_message(msg, outbox) {
            log::info(&format!("error: {err:#}"));
        }
    }
    Ok(())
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

        serve_extension(&mut Cursor::new(input), &host, &outbox).unwrap();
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

        serve_extension(&mut Cursor::new(input), &host, &outbox).unwrap();
        assert!(!host.lock().unwrap().is_recording());
        assert!(paths.session("s1").join("meta.json").exists());
    }

    #[test]
    fn a_broken_stream_is_an_error() {
        let (_tmp, _paths, host, outbox) = setup();
        let mut input = frames(&[json!({"type": "hello", "version": "1"})]);
        input.extend_from_slice(&100u32.to_le_bytes());
        input.extend_from_slice(b"{\"type\"");
        assert!(serve_extension(&mut Cursor::new(input), &Mutex::new(host), &outbox).is_err());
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
        let Ok(ControlResponse::Report { path, others }) = report.try_recv() else {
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
            matches!(report.try_recv(), Ok(ControlResponse::Report { path, others }) if path.ends_with("late") && others.is_empty())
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
    fn data_folder_is_private() {
        let (_tmp, paths, _host, _outbox) = setup();
        let mode = fs::metadata(paths.root()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}
