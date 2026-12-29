//! The control socket: how the CLI (and agents through it) start, mark and
//! stop recordings in a running host. One JSON request line per connection,
//! one JSON response line back.
//!
//! The socket lives in the data folder, which only its owner can open, and is
//! itself readable only by its owner. Each Chrome profile with the extension
//! runs its own host; one of them owns the socket at a time, and the others
//! wait for it so the CLI can reach one of them when the first exits.
//!
//! Ownership is an exclusive lock on a file next to the socket (`host.lock`
//! for `host.sock`). The system releases the lock when its process ends, even
//! when it is killed, so the host that takes the lock knows any socket file
//! it finds was left behind and can replace it. The lock file itself is never
//! removed: removing it would let two hosts lock two different files. A host
//! waiting for the socket blocks on that lock, so it takes the socket the
//! moment the owner exits.

use super::{Host, Outbox, StopStatus, WaitId, lock_within, log, send_unless, store};
use crate::protocol::{ControlRequest, ControlResponse, FailedSession, ToExtension};
use anyhow::{Context, Result, bail};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// How long `start` waits for the extension's `hello`, which the host reads
/// as it starts: only a start in the first moments of a host waits for it.
const HELLO_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(2)
};
/// How often `start` looks for the `hello` meanwhile.
const HELLO_POLL: Duration = Duration::from_millis(20);
/// What `start` is told when the extension never said hello.
pub(crate) const NO_HELLO: &str = "the stepcast extension has not introduced itself to the stepcast app; \
     if this goes on, open chrome://extensions and click Reload on stepcast";
/// How long `start` waits for the extension to begin recording.
const START_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_secs(15)
};
/// How long `mark` waits for the host lock, and then for the extension to
/// read the note, before it gives up.
const MARK_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(500)
} else {
    Duration::from_secs(15)
};
/// The least time a command is given to reach the extension, however long
/// the host lock took: a healthy send is not called off for want of time.
const MIN_SEND_WAIT: Duration = Duration::from_secs(2);
/// What a `start` that waited that long fails with. The extension may still
/// begin, and the host cannot always stop it then (see `Host::late_start`).
const START_TOO_LATE: &str = "the extension did not start recording in time; \
     if it starts late it may keep recording: run `stepcast stop`";
/// How long `stop` waits for the extension to end the recorded sessions.
const STOP_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(3)
} else {
    Duration::from_secs(30)
};
/// How long `stop` then waits for their reports to be built.
const REPORT_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_secs(120)
};
/// How long `stop` waits, when the host records nothing, for the extension to
/// end a tab it records anyway (one whose start the host refused), or to
/// start one it then ends.
const STOP_GRACE: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(3)
};
/// How much longer than its own waits `stop` gives the host lock as it
/// gives up, so a host that is only slow still answers in its own words.
const STUCK_LOCK_GRACE: Duration = Duration::from_secs(2);
/// How long a `stop` whose host is stuck builds the saved sessions' reports
/// itself past its deadline; within the CLI's wait for the reply.
const STUCK_REPORT_GRACE: Duration = Duration::from_secs(10);
/// How long the CLI waits for any reply but `stop`'s; longer than the host's own waits.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(45);
/// How long the CLI waits for `stop`'s reply, which may wait for reports too.
const STOP_CLIENT_TIMEOUT: Duration =
    Duration::from_secs(STOP_TIMEOUT.as_secs() + REPORT_TIMEOUT.as_secs() + 15);
/// How long the host waits for a client to send its request or read the reply.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the CLI tries to connect while a host holds the ownership lock
/// but is not listening yet: one starting up, or taking the socket over.
const CONNECT_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(500)
} else {
    Duration::from_secs(2)
};
/// How often it tries meanwhile.
const CONNECT_POLL: Duration = Duration::from_millis(20);
/// The largest request the host reads, in bytes.
pub const MAX_REQUEST: usize = 64 * 1024;
/// How long the accept loop pauses after an error, such as running out of file descriptors.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);
/// What a request that could not be sent to the extension is told.
const DISCONNECTED: &str = "the extension disconnected";

/// A listening control socket. Dropping it removes the socket file, unless
/// something else has replaced it since, and then gives up ownership.
pub(crate) struct ControlServer {
    path: PathBuf,
    socket: Option<FileId>,
    /// Held for as long as this server lives; dropped after the socket file is removed.
    _ownership: File,
}

/// Device and inode, to tell our socket file from one put there later.
type FileId = (u64, u64);

fn file_id(path: &Path) -> Option<FileId> {
    fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        if self.socket.is_some() && file_id(&self.path) == self.socket {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// The file whose lock makes a host the owner of `socket`.
fn ownership_file(socket: &Path) -> PathBuf {
    socket.with_extension("lock")
}

fn open_ownership_file(socket: &Path) -> Result<File> {
    let path = ownership_file(socket);
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))
}

/// Takes ownership of `socket`, or fails when another host has it.
#[cfg(test)]
fn take_ownership(socket: &Path) -> Result<File> {
    let file = open_ownership_file(socket)?;
    match try_lock_exclusive(&file) {
        Ok(true) => Ok(file),
        Ok(false) => bail!("another stepcast host owns {}", socket.display()),
        Err(err) => Err(err).with_context(|| format!("locking {}", ownership_file(socket).display())),
    }
}

/// Takes ownership of `socket`, waiting for as long as another host has it;
/// `waiting` is called first when it has to wait.
fn wait_for_ownership(socket: &Path, waiting: impl FnOnce()) -> Result<File> {
    let file = open_ownership_file(socket)?;
    // An error here shows again below, where it is reported.
    if matches!(try_lock_exclusive(&file), Ok(true)) {
        return Ok(file);
    }
    waiting();
    loop {
        // SAFETY: flock only takes a descriptor, which `file` keeps open for the call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(file);
        }
        let err = io::Error::last_os_error();
        if err.kind() != ErrorKind::Interrupted {
            return Err(err).with_context(|| format!("locking {}", ownership_file(socket).display()));
        }
    }
}

/// The longest socket path the system takes, in bytes.
fn max_socket_path() -> usize {
    // SAFETY: sockaddr_un is plain data, for which all zeroes is a valid value.
    let addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    // One byte is kept for the terminating NUL.
    addr.sun_path.len() - 1
}

/// Fails when `socket` is too long a path for a Unix socket.
fn check_socket_path(socket: &Path) -> Result<()> {
    let (len, max) = (socket.as_os_str().as_bytes().len(), max_socket_path());
    if len > max {
        bail!(
            "the control socket path {} is {len} bytes, longer than the {max} the system allows; \
             set STEPCAST_HOME to a shorter folder",
            socket.display()
        );
    }
    Ok(())
}

/// Takes an exclusive lock on `file` without waiting; `Ok(false)` when
/// another open file holds it. The lock lasts until `file` is closed.
/// (`File::try_lock` does the same from Rust 1.89, newer than this crate's
/// `rust-version`.)
fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    // SAFETY: flock only takes a descriptor, which `file` keeps open for the call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.kind() == ErrorKind::WouldBlock {
        Ok(false)
    } else {
        Err(err)
    }
}

/// How often [`lock_past_probes`] asks for the lock, and how long it waits
/// in between.
const LOCK_TRIES: u32 = 10;
const LOCK_RETRY: Duration = Duration::from_millis(5);

/// [`try_lock_exclusive`], tried a few times with a `pause` in between: a
/// client asking whether a host is there ([`is_owned`]) holds a shared lock
/// for a moment, which is not another host.
fn lock_past_probes(file: &File, mut pause: impl FnMut()) -> io::Result<bool> {
    for _ in 1..LOCK_TRIES {
        if try_lock_exclusive(file)? {
            return Ok(true);
        }
        pause();
    }
    try_lock_exclusive(file)
}

/// Starts listening on `path` in a background thread. Fails when another
/// host owns the socket; a socket file left behind by a host that exited is replaced.
#[cfg(test)]
pub(crate) fn serve(path: &Path, host: Arc<Mutex<Host>>, outbox: Outbox) -> Result<ControlServer> {
    serve_counted(path, host, outbox, Arc::default())
}

/// [`serve`], counting each connection in `connections` until its reply is written.
#[cfg(test)]
fn serve_counted(
    path: &Path,
    host: Arc<Mutex<Host>>,
    outbox: Outbox,
    connections: Arc<Connections>,
) -> Result<ControlServer> {
    check_socket_path(path)?;
    let ownership = take_ownership(path)?;
    serve_owned(path, ownership, host, outbox, connections)
}

/// [`serve_counted`], for a host that has already taken ownership of `path`.
fn serve_owned(
    path: &Path,
    ownership: File,
    host: Arc<Mutex<Host>>,
    outbox: Outbox,
    connections: Arc<Connections>,
) -> Result<ControlServer> {
    match fs::symlink_metadata(path) {
        // The host that made it no longer owns the socket, so it has exited.
        Ok(meta) if meta.file_type().is_socket() => {
            fs::remove_file(path).with_context(|| format!("removing the stale {}", path.display()))?;
        }
        Ok(_) => bail!("{} exists and is not a socket", path.display()),
        Err(_) => {}
    }
    let listener = UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    let server = ControlServer {
        path: path.to_path_buf(),
        socket: file_id(path),
        _ownership: ownership,
    };
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    thread::spawn(move || {
        let mut told = false;
        for conn in listener.incoming() {
            let conn = match conn {
                Ok(conn) => conn,
                Err(err) => {
                    // Out of file descriptors, say: pause rather than spin.
                    if !told {
                        log::info(&format!("control socket: accepting a connection: {err}"));
                        told = true;
                    }
                    thread::sleep(ACCEPT_PAUSE);
                    continue;
                }
            };
            let open = connections.open();
            let host = host.clone();
            let outbox = outbox.clone();
            thread::spawn(move || {
                if let Err(err) = handle(conn, &host, &outbox) {
                    log::info(&format!("control connection: {err:#}"));
                }
                drop(open);
            });
        }
    });
    Ok(server)
}

/// Counts the control connections still being served, so a host that is
/// exiting can let them write their replies first.
#[derive(Default)]
struct Connections {
    open: Mutex<usize>,
    changed: Condvar,
}

/// One connection being served; counted until it is dropped.
struct OpenConnection(Arc<Connections>);

impl Connections {
    fn count(&self) -> MutexGuard<'_, usize> {
        // A plain counter is valid whatever a panicking thread was doing.
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn open(self: &Arc<Self>) -> OpenConnection {
        *self.count() += 1;
        OpenConnection(self.clone())
    }

    /// Waits up to `timeout` for every connection to close; whether they all did.
    fn wait_until_closed(&self, timeout: Duration) -> bool {
        let (_open, wait) = self
            .changed
            .wait_timeout_while(self.count(), timeout, |open| *open > 0)
            .unwrap_or_else(PoisonError::into_inner);
        !wait.timed_out()
    }
}

impl Drop for OpenConnection {
    fn drop(&mut self) {
        *self.0.count() -= 1;
        self.0.changed.notify_all();
    }
}

/// Holds the control socket for as long as it lives, taking it as soon as it is free.
pub(crate) struct ControlSlot {
    state: Arc<Mutex<SlotState>>,
    connections: Arc<Connections>,
}

#[derive(Default)]
struct SlotState {
    server: Option<ControlServer>,
    closed: bool,
}

impl ControlSlot {
    /// Whether this host holds the socket now.
    #[cfg(test)]
    pub fn is_serving(&self) -> bool {
        self.state.lock().is_ok_and(|state| state.server.is_some())
    }

    /// Gives up the socket for good, so the CLI reaches another host from now
    /// on. Requests already accepted are still served.
    pub fn release(&self) {
        // Under the lock, so the retry thread cannot take the socket after this.
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.closed = true;
        state.server = None;
    }

    /// Waits up to `timeout` for the requests already accepted to write their
    /// replies; whether they all did. Call [`Self::release`] first, or new
    /// requests can keep it waiting.
    pub fn wait_for_replies(&self, timeout: Duration) -> bool {
        self.connections.wait_until_closed(timeout)
    }
}

impl Drop for ControlSlot {
    fn drop(&mut self) {
        self.release();
    }
}

/// Serves the control socket at `path`, waiting while another host (another
/// Chrome profile, or one still exiting) owns it, and trying again every
/// `retry` when the socket cannot be made. A path too long for a socket is
/// logged once and never served.
///
/// A socket that is free is served before this returns, so a host that goes
/// on to read the extension's `hello` logs "connected" only once the CLI can
/// reach it.
pub(crate) fn serve_when_free(
    path: PathBuf,
    host: Arc<Mutex<Host>>,
    outbox: Outbox,
    retry: Duration,
) -> ControlSlot {
    serve_when_free_pausing(path, host, outbox, retry, lock_retry_pause)
}

/// What [`serve_when_free`] does between two tries for a socket being probed.
fn lock_retry_pause() {
    thread::sleep(LOCK_RETRY);
}

/// [`serve_when_free`], with what it does between two tries for a socket
/// being probed, so that a test can end the probe there.
fn serve_when_free_pausing(
    path: PathBuf,
    host: Arc<Mutex<Host>>,
    outbox: Outbox,
    retry: Duration,
    pause: impl FnMut(),
) -> ControlSlot {
    let state = Arc::new(Mutex::new(SlotState::default()));
    let connections = Arc::new(Connections::default());
    let slot = ControlSlot {
        state: state.clone(),
        connections: connections.clone(),
    };
    if let Err(err) = check_socket_path(&path) {
        log::info(&format!("the CLI cannot reach this host: {err:#}"));
        return slot;
    }
    // Serves the socket, now that it is owned, unless the slot was released.
    let serve_slot = move |path: &Path, ownership: File| -> Result<()> {
        let Ok(mut state) = state.lock() else {
            return Ok(());
        };
        if !state.closed {
            state.server = Some(serve_owned(
                path,
                ownership,
                host.clone(),
                outbox.clone(),
                connections.clone(),
            )?);
            log::info(&format!("control socket ready at {}", path.display()));
        }
        Ok(())
    };
    let mut told = false;
    let mut tell = move |err: anyhow::Error| {
        if !told {
            log::info(&format!("control socket unavailable, will retry: {err:#}"));
            told = true;
        }
    };
    // A failure to open or lock the file is left to the thread below to report.
    if let Ok(file) = open_ownership_file(&path)
        && let Ok(true) = lock_past_probes(&file, pause)
    {
        match serve_slot(&path, file) {
            Ok(()) => return slot,
            Err(err) => tell(err),
        }
    }
    thread::spawn(move || {
        loop {
            // Blocks while another host owns the socket, without the slot's lock.
            let waiting = || log::info("another host owns the socket; waiting");
            match wait_for_ownership(&path, waiting).and_then(|ownership| serve_slot(&path, ownership)) {
                Ok(()) => return,
                Err(err) => tell(err),
            }
            thread::sleep(retry);
        }
    });
    slot
}

fn handle(conn: UnixStream, host: &Mutex<Host>, outbox: &Outbox) -> Result<()> {
    conn.set_read_timeout(Some(CONNECTION_TIMEOUT))?;
    conn.set_write_timeout(Some(CONNECTION_TIMEOUT))?;
    let mut line = Vec::new();
    // One byte more than the largest request, to see the newline after one.
    BufReader::new((&conn).take(MAX_REQUEST as u64 + 1)).read_until(b'\n', &mut line)?;
    if line.is_empty() {
        // A connection opened only to see whether a host is listening.
        return Ok(());
    }
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    let bad = |message: String| ControlResponse::Error { message };
    let response = if line.len() > MAX_REQUEST {
        bad(format!("request is larger than {} KiB", MAX_REQUEST / 1024))
    } else {
        match std::str::from_utf8(&line) {
            Err(_) => bad("bad request: not UTF-8".into()),
            Ok(text) => match serde_json::from_str::<ControlRequest>(text.trim()) {
                // A bug in one request still gets its CLI a reply.
                Ok(request) => panic::catch_unwind(AssertUnwindSafe(|| respond(request, host, outbox)))
                    .unwrap_or_else(|_| bad("the host hit an internal error; see host.log".into())),
                Err(err) => bad(format!("bad request: {err}")),
            },
        }
    };
    write_reply(&mut &conn, &response)
}

/// Writes `response` as one line, in one write: serialising straight to the
/// socket would take a system call for every token.
fn write_reply(conn: &mut impl Write, response: &ControlResponse) -> Result<()> {
    let mut line = serde_json::to_vec(response)?;
    line.push(b'\n');
    conn.write_all(&line)?;
    Ok(())
}

fn respond(request: ControlRequest, host: &Mutex<Host>, outbox: &Outbox) -> ControlResponse {
    let result = match request {
        ControlRequest::Start {
            url_match,
            video,
            redact,
            follow,
        } => start(host, outbox, url_match, video, redact, follow),
        ControlRequest::Mark { text } => mark(host, outbox, text),
        ControlRequest::Stop { title, description } => {
            stop(host, outbox, ToExtension::Stop { title, description })
        }
    };
    result.unwrap_or_else(|err| ControlResponse::Error {
        message: format!("{err:#}"),
    })
}

/// Asks the extension to record a tab and waits until it starts. The
/// request's ID goes with the command, so the extension's answer reaches
/// this request and no other `start` waiting. `video` asks the extension to
/// film the tab too; `redact` false, to record it with redaction off;
/// `follow`, to follow the tabs it opens into the same recording.
///
/// An extension that speaks another protocol is refused before it is asked
/// (see [`crate::protocol::PROTOCOL`]); one that has not said hello yet, a
/// host that has only just started, is waited for a moment.
fn start(
    host: &Mutex<Host>,
    outbox: &Outbox,
    url_match: Option<String>,
    video: bool,
    redact: bool,
    follow: bool,
) -> Result<ControlResponse> {
    let (reply, answer) = mpsc::channel();
    // Set as this request gives up, however it returns: an answer that comes
    // after is too late, and the host stops the tab it started (see
    // `Host::late_start`), even when it was too stuck to be told.
    let gave_up = GiveUp::default();
    let begun = Instant::now();
    let deadline = begun + HELLO_WAIT;
    // The host lock and the outbox are waited for only so long: a host stuck
    // under its lock (a hung disk) must not keep the CLI waiting for its own
    // timeout.
    let left = || (begun + START_TIMEOUT).saturating_duration_since(Instant::now());
    let id = loop {
        {
            let Some(mut host) = lock_within(host, left()) else {
                bail!("{}", busy(START_TIMEOUT));
            };
            host.check_connected()?;
            match host.check_extension() {
                Some(compatible) => {
                    compatible?;
                    let id = host.wait_for_start(reply, Some(gave_up.0.clone()));
                    host.note_start_redaction(id, redact);
                    break id;
                }
                None if Instant::now() >= deadline => bail!("{NO_HELLO}"),
                None => {}
            }
        }
        thread::sleep(HELLO_POLL);
    };
    // The host lock is released first, so the answer can arrive.
    let msg = ToExtension::Start {
        url_match,
        request: Some(id),
        video,
        redact,
        follow,
    };
    // A `start` given up on is remembered, in case the extension answers it
    // after all (see `Host::late_start`).
    match command_within(host, outbox, id, &msg, &answer, left(), Host::abandon_start)? {
        Delivery::Answered(reply) => return Ok(reply),
        Delivery::Stuck { writing: false } => bail!("{}", busy(START_TIMEOUT)),
        Delivery::Stuck { writing: true } => {
            // The start may have been written and answered meanwhile.
            if let Ok(reply) = gave_up.now(|| answer.try_recv()) {
                return Ok(reply);
            }
            bail!(
                "{}; the start was being sent to the extension, so it may still start recording: \
                 run `stepcast stop` if it does",
                busy(START_TIMEOUT)
            )
        }
        Delivery::Unread {
            waited,
            writing: false,
        } => bail!(
            "the extension has not read what the host sent it for {} s, so it did not start \
             recording; if this goes on, restart Chrome",
            whole_secs(waited)
        ),
        Delivery::Unread {
            waited,
            writing: true,
        } => bail!(
            "the extension has not read what the host sent it for {} s, so it may still start \
             recording later: run `stepcast stop` if it does; if this goes on, restart Chrome",
            whole_secs(waited)
        ),
        Delivery::Sent => {}
    }
    match wait(&answer, START_TIMEOUT) {
        Some(reply) => Ok(reply),
        // The extension may answer yet, and record a tab the CLI was told
        // failed to: the host remembers the request (see `Host::late_start`).
        // A host still stuck past the grace cannot be told, but finds out
        // all the same: the answer then reaches a request that is gone.
        None => {
            if let Some(mut host) = lock_within(host, STUCK_LOCK_GRACE) {
                host.abandon_start(id);
            }
            // Set and taken under one lock: an answer the host sent first is
            // taken here, and one it sends after is known to be late.
            gave_up
                .now(|| answer.try_recv())
                .map_err(|_| anyhow::anyhow!("{START_TOO_LATE}"))
        }
    }
}

/// The [`super::waiting::GaveUp`] flag of a `start` request, set when it is
/// dropped if not before.
#[derive(Default)]
struct GiveUp(super::waiting::GaveUp);

impl GiveUp {
    /// Sets the flag, running `take` under its lock.
    fn now<T>(&self, take: impl FnOnce() -> T) -> T {
        let mut gave_up = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *gave_up = true;
        take()
    }
}

impl Drop for GiveUp {
    fn drop(&mut self) {
        self.now(|| ());
    }
}

/// Hands a note to the extension. A host stuck under its lock, or an
/// extension that stopped reading, gets the CLI an answer after
/// [`MARK_TIMEOUT`] each, not the CLI's own timeout.
fn mark(host: &Mutex<Host>, outbox: &Outbox, text: String) -> Result<ControlResponse> {
    let Some(locked) = lock_within(host, MARK_TIMEOUT) else {
        bail!("{}", busy(MARK_TIMEOUT));
    };
    locked.require_recording()?;
    drop(locked);
    let outcome = send_within(outbox, &ToExtension::Mark { text }, MARK_TIMEOUT);
    if !matches!(outcome, Sent::Done(_)) {
        log::info_detached("sending to the extension: it has stopped reading what the host writes");
    }
    match outcome {
        Sent::Done(Ok(())) => Ok(ControlResponse::ok()),
        Sent::Done(Err(err)) => Err(disconnected(&err)),
        Sent::CalledOff => bail!(
            "the extension has not read what the host sent it for {} s, so the note was not \
             added; if this goes on, restart Chrome",
            whole_secs(MARK_TIMEOUT)
        ),
        Sent::Writing => bail!(
            "the extension has not read what the host sent it for {} s; the note may still be \
             added once it does; if this goes on, restart Chrome",
            whole_secs(MARK_TIMEOUT)
        ),
    }
}

/// Asks the extension to stop recording and waits for the reports, in two
/// steps: for the extension to end the sessions being recorded, then for
/// their reports, which can take a while for a large session.
///
/// `stop` goes to the extension even when the host records nothing: the
/// extension may be recording a tab whose start the host refused (a full
/// disk, say), and only `stop` ends it without the popup. It then waits a
/// short grace, and longer if a session started during it.
///
/// `msg` is the `stop` to send, with the title and description the request
/// gave, which the extension saves in each session it ends.
fn stop(host: &Mutex<Host>, outbox: &Outbox, msg: ToExtension) -> Result<ControlResponse> {
    let given = matches!(&msg, ToExtension::Stop { title, description } if !title.is_empty() || !description.is_empty());
    let mut reply = stop_and_wait(host, outbox, msg)?;
    // Says the title and description were passed on, for the CLI: a host
    // from before this says nothing, and the CLI warns they were dropped.
    if let ControlResponse::Stopped { details, .. } = &mut reply {
        *details = given;
    }
    Ok(reply)
}

fn stop_and_wait(host: &Mutex<Host>, outbox: &Outbox, msg: ToExtension) -> Result<ControlResponse> {
    let deadline = Instant::now() + STOP_TIMEOUT + REPORT_TIMEOUT;
    let left = || deadline.saturating_duration_since(Instant::now());
    let (reply, answer) = mpsc::channel();
    let (id, recording, sessions) = {
        let Some(mut host) = lock_within(host, left()) else {
            bail!("{}", busy(STOP_TIMEOUT + REPORT_TIMEOUT));
        };
        host.check_connected()?;
        (
            host.wait_for_stop(reply),
            host.is_recording(),
            host.open_sessions(),
        )
    };
    // From here on the host lock is only waited for until the deadline: a
    // host stuck under it (a bug, a hung disk) still gets the CLI an answer.
    // An answer that came before the host got stuck (a session that failed
    // to save, say) is the host's own word, and goes first.
    let stuck = |sent: bool| match answer.try_recv() {
        Ok(reply) => Ok(reply),
        Err(_) => stuck_reply(&sessions, deadline, sent),
    };
    match command_within(host, outbox, id, &msg, &answer, left(), Host::forget)? {
        Delivery::Answered(reply) => return Ok(reply),
        Delivery::Stuck { writing } => return stuck(writing),
        Delivery::Unread { waited, .. } => bail!(
            "the extension has not read what the host sent it for {} s, so the recording \
             may still be on; close the tab or restart Chrome to end it",
            whole_secs(waited)
        ),
        Delivery::Sent => {}
    }
    let wait_for_extension = if recording { STOP_TIMEOUT } else { STOP_GRACE };
    if let Some(reply) = wait(&answer, wait_for_extension.min(left())) {
        return Ok(reply);
    }
    let Some((mut status, mut nothing)) = lock_within(host, left()).map(|mut host| {
        // Sessions that start from now on (from the popup) are not this stop's.
        host.end_grace(id);
        (host.stop_status(id), host.nothing_recorded())
    }) else {
        return stuck(true);
    };
    if !recording && status == StopStatus::Recording {
        // A session started during the grace: the extension ends it too.
        if let Some(reply) = wait(&answer, STOP_TIMEOUT.min(left())) {
            return Ok(reply);
        }
        let Some(now) = lock_within(host, left()).map(|host| (host.stop_status(id), host.nothing_recorded()))
        else {
            return stuck(true);
        };
        (status, nothing) = now;
    }
    let too_late = match status {
        StopStatus::Building => {
            if let Some(reply) = wait(&answer, REPORT_TIMEOUT.min(left())) {
                return Ok(reply);
            }
            let too_late = format!(
                "the recording is saved, but its report was not ready within {} s",
                REPORT_TIMEOUT.as_secs()
            );
            return give_up_stop(host, id, &answer, &too_late, &sessions, deadline);
        }
        StopStatus::Recording => "the extension did not finish the recording in time",
        StopStatus::Idle if recording => "the extension did not finish the recording in time",
        StopStatus::Idle => nothing.as_str(),
    };
    give_up_stop(host, id, &answer, too_late, &sessions, deadline)
}

/// What the CLI is told when the host lock stayed taken for `waited`.
fn busy(waited: Duration) -> String {
    format!(
        "the host has been busy for over {} s and did not take the request (a hung disk, or \
         a macOS prompt asking to let stepcast use its data folder, can do this); see host.log",
        waited.as_secs()
    )
}

/// What the CLI is told when the host lock stayed taken for `waited` after
/// the extension was asked to stop, with no session known to have been
/// recording: one may have started during the grace, unseen by this `stop`.
fn busy_after_stop(waited: Duration) -> String {
    format!(
        "the extension was asked to stop, but the host has been busy for over {} s since (a \
         hung disk, or a macOS prompt asking to let stepcast use its data folder, can do this), \
         so whether a recording ended is not known; see host.log, and run `stepcast stop` again \
         once the host is free",
        waited.as_secs()
    )
}

/// The reply of a `stop` whose host stayed busy past its deadline: the host
/// lock was never free, so the host's own word on the sessions cannot be
/// had. What is on disk answers instead. A session `sessions` names whose
/// `meta.json` is written is saved: its report is built here, as
/// `stepcast report` would, and listed (the host builds it again once it is
/// free, which is harmless: a report is moved into place whole). One not yet
/// saved is listed as failed, saying what is missing. `sent` says whether
/// the extension was sent the `stop`.
fn stuck_reply(sessions: &[(String, PathBuf)], deadline: Instant, sent: bool) -> Result<ControlResponse> {
    stuck_reply_building(sessions, deadline, sent, crate::report::build)
}

/// [`stuck_reply`], building reports with `build`.
fn stuck_reply_building(
    sessions: &[(String, PathBuf)],
    deadline: Instant,
    sent: bool,
    build: fn(&Path) -> Result<PathBuf>,
) -> Result<ControlResponse> {
    let waited = STOP_TIMEOUT + REPORT_TIMEOUT;
    // `host.log` is in the data folder too, and may hang with it.
    log::info_detached(&format!(
        "stop: the host lock stayed taken for {} s; answering from what is on disk",
        waited.as_secs()
    ));
    if sessions.is_empty() {
        if sent {
            bail!("{}", busy_after_stop(waited));
        }
        bail!("{}", busy(waited));
    }
    // Each session's files are read in a thread of its own: whatever keeps
    // the host busy may hold these reads too, and the CLI must still be told.
    let grace = deadline + STUCK_REPORT_GRACE;
    let left = || grace.saturating_duration_since(Instant::now());
    let pending: Vec<_> = sessions
        .iter()
        .map(|(session, dir)| (session, dir, finish_within(dir, build)))
        .collect();
    let mut reports = Vec::new();
    let mut failed = Vec::new();
    for (session, dir, done) in pending {
        let fail = |reason: String| FailedSession {
            session: session.clone(),
            dir: dir.display().to_string(),
            reason,
        };
        let finish = match done.recv_timeout(left()) {
            Ok(Finish::Saved) => done.recv_timeout(left()).map_err(|_| Finish::Saved),
            Ok(other) => Ok(other),
            Err(_) => Err(Finish::Unsaved),
        };
        match finish {
            Ok(Finish::Built(Ok(report))) => {
                log::info_detached(&format!("session saved: {}", report.display()));
                reports.push(report.display().to_string());
            }
            Ok(Finish::Unsaved) => failed.push(fail(format!(
                "session {session} was not saved: the host has been busy for over {} s (a hung \
                 disk, or a macOS prompt asking to let stepcast use its data folder); \
                 what was recorded so far is in {}; once the host is free, build its report \
                 with `stepcast report {session}`",
                waited.as_secs(),
                dir.display()
            ))),
            Ok(Finish::Built(Err(err))) => failed.push(fail(format!(
                "session {session} was saved in {}, but its report could not be built: {err:#}; \
                 rebuild it with `stepcast report {session}`",
                dir.display()
            ))),
            // Saved, and the report still being built when the time was up.
            Ok(Finish::Saved) | Err(Finish::Saved) => failed.push(fail(format!(
                "session {session} was saved in {}, but its report was still being built when \
                 the time was up; it appears there once built, or build it with `stepcast \
                 report {session}`",
                dir.display()
            ))),
            Err(_) => failed.push(fail(format!(
                "session {session}: the host has been busy for over {} s, and its folder {} \
                 could not be read in time either; once the host is free, build its report \
                 with `stepcast report {session}`",
                waited.as_secs(),
                dir.display()
            ))),
        }
    }
    Ok(ControlResponse::Stopped {
        reports,
        failed,
        details: false,
    })
}

/// How far [`finish_within`] got.
enum Finish {
    /// The session is not saved: its `meta.json` is missing.
    Unsaved,
    /// The session is saved; its report is being built.
    Saved,
    /// The session's report, or why it could not be built.
    Built(Result<PathBuf>),
}

/// Builds, in a thread of its own, the report of the session in `dir` if
/// it is saved (its `meta.json` is written), as `stepcast report` would.
/// It says [`Finish::Saved`] before it builds, so a slow build is told from
/// a folder that cannot be read.
fn finish_within(dir: &Path, build: fn(&Path) -> Result<PathBuf>) -> Receiver<Finish> {
    let (done, finished) = mpsc::channel();
    let dir = dir.to_path_buf();
    thread::spawn(move || {
        if !dir.join(store::META_FILE).is_file() {
            let _ = done.send(Finish::Unsaved);
            return;
        }
        let _ = done.send(Finish::Saved);
        let built = panic::catch_unwind(AssertUnwindSafe(|| build(&dir)))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the host panicked building the report")));
        let _ = done.send(Finish::Built(built));
    });
    finished
}

/// Whether a command reached the extension.
enum Delivery {
    Sent,
    /// It could not be sent, but the request was answered meanwhile.
    Answered(ControlResponse),
    /// The host lock stayed taken past the deadline; `writing` when the
    /// command was being written then, so it may still reach the extension.
    Stuck {
        writing: bool,
    },
    /// The extension did not read it within `waited`; `writing` when it
    /// was being written then, so it may still reach the extension.
    Unread {
        waited: Duration,
        writing: bool,
    },
}

/// `wait` in whole seconds, rounded up: a wait cut a moment short is not
/// one second less.
fn whole_secs(wait: Duration) -> u64 {
    wait.as_secs() + u64::from(wait.subsec_nanos() > 0)
}

/// Sends a command for the request `id` to the extension, waiting for the
/// host lock and the outbox only until `wait` is over (at least
/// [`MIN_SEND_WAIT`]): an extension that stops reading what the host
/// writes, or a host stuck under its lock, must not keep a request from
/// being answered. When it cannot be sent, the request stops waiting
/// through `give_up`, and fails unless it was answered meanwhile (the host
/// answers every request as it exits).
fn command_within(
    host: &Mutex<Host>,
    outbox: &Outbox,
    id: WaitId,
    msg: &ToExtension,
    answer: &Receiver<ControlResponse>,
    wait: Duration,
    give_up: fn(&mut Host, WaitId),
) -> Result<Delivery> {
    let wait = wait.max(MIN_SEND_WAIT);
    let deadline = Instant::now() + wait;
    let sent = send_within(outbox, msg, wait);
    if matches!(sent, Sent::Done(Ok(()))) {
        return Ok(Delivery::Sent);
    }
    let left = deadline.saturating_duration_since(Instant::now());
    let Some(mut locked) = lock_within(host, left.max(STUCK_LOCK_GRACE)) else {
        return Ok(Delivery::Stuck {
            writing: matches!(sent, Sent::Writing),
        });
    };
    give_up(&mut locked, id);
    drop(locked);
    if let Ok(reply) = answer.try_recv() {
        return Ok(Delivery::Answered(reply));
    }
    let writing = match sent {
        Sent::Done(Err(err)) => return Err(disconnected(&err)),
        Sent::Done(Ok(())) => unreachable!("handled above"),
        Sent::Writing => true,
        Sent::CalledOff => false,
    };
    log::info_detached("sending to the extension: it has stopped reading what the host writes");
    Ok(Delivery::Unread {
        waited: wait,
        writing,
    })
}

/// What became of a [`send_within`].
#[derive(Debug)]
enum Sent {
    /// Written, or failed.
    Done(Result<()>),
    /// Given up on before the outbox was free, so never written.
    CalledOff,
    /// Given up on while being written: it may yet reach the extension.
    Writing,
}

/// The states of a [`send_within`] write, which the writer and the waiter
/// each move on from `WAITING` once, so that exactly one of them decides.
const WAITING: u8 = 0;
const WRITING: u8 = 1;
const CALLED_OFF: u8 = 2;

/// [`send`], given up on after `wait`: the write goes on in a thread of its
/// own. A write still waiting for the outbox then is called off, so that an
/// extension that starts reading again does not get a command its request
/// gave up on (a late `stop` would end a newer recording). One already
/// being written is finished, and said to be ([`Sent::Writing`]): a frame
/// cut short would garble every later message.
fn send_within(outbox: &Outbox, msg: &ToExtension, wait: Duration) -> Sent {
    let (done, sent) = mpsc::channel();
    let state = Arc::new(AtomicU8::new(WAITING));
    let (outbox, msg, shared) = (outbox.clone(), msg.clone(), state.clone());
    thread::spawn(move || {
        let called_off = || {
            shared
                .compare_exchange(WAITING, WRITING, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        };
        let _ = done.send(send_unless(&outbox, &msg, called_off));
    });
    if let Ok(result) = sent.recv_timeout(wait) {
        return match result {
            Ok(_) => Sent::Done(Ok(())),
            Err(err) => Sent::Done(Err(err)),
        };
    }
    match state.compare_exchange(WAITING, CALLED_OFF, Ordering::SeqCst, Ordering::SeqCst) {
        Ok(_) => Sent::CalledOff,
        // It got the outbox first: written by now, or being written.
        Err(_) => match sent.try_recv() {
            Ok(Ok(_)) => Sent::Done(Ok(())),
            Ok(Err(err)) => Sent::Done(Err(err)),
            Err(_) => Sent::Writing,
        },
    }
}

/// A failure to write to the extension, as the CLI is told it: the system's
/// "Broken pipe" says nothing to the person running it.
fn disconnected(err: &anyhow::Error) -> anyhow::Error {
    log::info_detached(&format!("sending to the extension: {err:#}"));
    anyhow::anyhow!("{DISCONNECTED}")
}

/// The answer, if it comes within `timeout`.
fn wait(answer: &Receiver<ControlResponse>, timeout: Duration) -> Option<ControlResponse> {
    answer.recv_timeout(timeout).ok()
}

/// Stops waiting for the `stop` request `id`. What ended meanwhile is its
/// reply, with the unfinished sessions listed as failed; with nothing ended
/// it fails with `too_late`, unless its answer came at the last moment. A
/// host still busy past `deadline` is answered for from what is on disk.
fn give_up_stop(
    host: &Mutex<Host>,
    id: WaitId,
    answer: &Receiver<ControlResponse>,
    too_late: &str,
    sessions: &[(String, PathBuf)],
    deadline: Instant,
) -> Result<ControlResponse> {
    let wait = (deadline + STUCK_LOCK_GRACE).saturating_duration_since(Instant::now());
    let Some(partial) = lock_within(host, wait).map(|mut host| {
        let partial = host.give_up_stop(id);
        host.forget(id);
        partial
    }) else {
        return match answer.try_recv() {
            Ok(reply) => Ok(reply),
            Err(_) => stuck_reply(sessions, deadline, true),
        };
    };
    match partial.or_else(|| answer.try_recv().ok()) {
        Some(reply) => Ok(reply),
        None => bail!("{too_late}"),
    }
}

/// Sends one request to the running host and returns its reply.
pub fn request(socket: &Path, request: &ControlRequest) -> Result<ControlResponse> {
    check_socket_path(socket)?;
    let mut line = serde_json::to_vec(request)?;
    if line.len() > MAX_REQUEST {
        bail!("request is larger than {} KiB", MAX_REQUEST / 1024);
    }
    line.push(b'\n');
    let timeout = match request {
        ControlRequest::Stop { .. } => STOP_CLIENT_TIMEOUT,
        _ => CLIENT_TIMEOUT,
    };
    let mut conn = connect(socket)?;
    conn.set_read_timeout(Some(timeout))?;
    conn.set_write_timeout(Some(CONNECTION_TIMEOUT))?;
    conn.write_all(&line).context("sending the request to the host")?;
    let mut line = String::new();
    match BufReader::new(conn).read_line(&mut line) {
        Ok(_) => {}
        Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
            bail!("the host did not reply within {} s", timeout.as_secs())
        }
        Err(err) => return Err(err).context("waiting for the host's reply"),
    }
    if line.is_empty() {
        bail!("the host closed the connection without replying");
    }
    serde_json::from_str(line.trim()).context("reading the host's reply")
}

/// What the CLI is told when no host is running. The CLI puts "stepcast: " before it.
pub const NOT_RUNNING: &str =
    "not running: open Chrome with the stepcast extension (run `stepcast install` once first)";

/// Connects to the host's socket. No socket, or one nobody listens on, means
/// no host is running: say what to do rather than quote the system error.
/// While a host owns the socket but is not listening yet, it is waited for,
/// up to [`CONNECT_WAIT`].
fn connect(socket: &Path) -> Result<UnixStream> {
    let deadline = Instant::now() + CONNECT_WAIT;
    loop {
        let err = match UnixStream::connect(socket) {
            Ok(conn) => return Ok(conn),
            Err(err) => err,
        };
        if !matches!(err.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) {
            return Err(err).with_context(|| format!("connecting to {}", socket.display()));
        }
        if Instant::now() >= deadline || !is_owned(socket) {
            bail!("{NOT_RUNNING}");
        }
        thread::sleep(CONNECT_POLL);
    }
}

/// Whether a host owns `socket`: its lock is held. The system frees the lock
/// of a host that died, so a socket left behind does not count. A shared lock
/// is asked for, so that two clients asking at once do not take each other
/// for a host.
fn is_owned(socket: &Path) -> bool {
    let Ok(file) = File::open(ownership_file(socket)) else {
        return false;
    };
    // SAFETY: flock only takes a descriptor, which `file` keeps open for the call.
    let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
    locked != 0 && io::Error::last_os_error().kind() == ErrorKind::WouldBlock
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{NOTHING_RECORDED, framing, send};
    use crate::paths::Paths;
    use crate::protocol::{FailedSession, FromExtension, RequestId};
    use std::io::Cursor;
    use std::time::Instant;

    /// Collects what the host sends to the extension.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Captured {
        fn messages(&self) -> Vec<ToExtension> {
            let bytes = self.0.lock().unwrap().clone();
            let mut input = Cursor::new(bytes);
            std::iter::from_fn(|| framing::read(&mut input).unwrap()).collect()
        }

        /// Waits until the host has sent `msg` to the extension.
        fn wait_for(&self, msg: &ToExtension) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !self.messages().contains(msg) {
                assert!(Instant::now() < deadline, "{msg:?} was never sent");
                thread::sleep(Duration::from_millis(5));
            }
        }

        /// Waits until the host has sent a `start`, and returns its `match` and request ID.
        fn wait_for_start(&self) -> (Option<String>, RequestId) {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let start = self.messages().into_iter().find_map(|msg| match msg {
                    ToExtension::Start {
                        url_match,
                        request: Some(id),
                        ..
                    } => Some((url_match, id)),
                    _ => None,
                });
                if let Some(start) = start {
                    return start;
                }
                assert!(Instant::now() < deadline, "no start was sent");
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        host: Arc<Mutex<Host>>,
        captured: Captured,
        outbox: Outbox,
        _server: ControlServer,
        socket: PathBuf,
    }

    impl Fixture {
        /// A host whose extension has said hello, of the host's protocol.
        fn new() -> Self {
            Self::with(Host::introduced)
        }

        fn with(make_host: fn(Paths) -> Host) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let paths = Paths::new(tmp.path());
            fs::create_dir_all(paths.sessions()).unwrap();
            let host = Arc::new(Mutex::new(make_host(paths.clone())));
            let captured = Captured::default();
            let outbox: Outbox = Arc::new(Mutex::new(captured.clone()));
            let socket = paths.control_socket();
            let server = serve(&socket, host.clone(), outbox.clone()).unwrap();
            Self {
                _tmp: tmp,
                host,
                captured,
                outbox,
                _server: server,
                socket,
            }
        }

        /// Plays the extension: hands one message to the host.
        fn extension_sends(&self, msg: FromExtension) {
            self.host
                .lock()
                .unwrap()
                .on_extension_message(msg, &self.outbox)
                .unwrap();
        }

        fn request_in_background(&self, req: ControlRequest) -> thread::JoinHandle<ControlResponse> {
            let socket = self.socket.clone();
            thread::spawn(move || request(&socket, &req).unwrap())
        }
    }

    fn session_start(id: &str) -> FromExtension {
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

    /// The reports and the failed sessions of a `stop` reply.
    fn stopped(reply: ControlResponse) -> (Vec<String>, Vec<FailedSession>) {
        match reply {
            ControlResponse::Stopped { reports, failed, .. } => (reports, failed),
            other => panic!("stop was not answered with what it saved: {other:?}"),
        }
    }

    #[test]
    fn start_replies_once_the_extension_starts_recording() {
        let f = Fixture::new();
        let client = f.request_in_background(ControlRequest::Start {
            url_match: Some("app".into()),
            video: false,
            redact: true,
            follow: false,
        });
        assert_eq!(f.captured.wait_for_start().0.as_deref(), Some("app"));
        f.extension_sends(session_start("s1"));
        assert_eq!(client.join().unwrap(), ControlResponse::ok());
    }

    #[test]
    fn start_passes_on_what_the_recording_will_lack() {
        let f = Fixture::new();
        let client = f.request_in_background(ControlRequest::Start {
            url_match: None,
            video: true,
            redact: true,
            follow: false,
        });
        f.captured.wait_for_start();
        let FromExtension::SessionStart {
            session,
            t,
            url,
            title,
            request,
            ..
        } = session_start("s1")
        else {
            unreachable!()
        };
        let long = "x".repeat(700);
        f.extension_sends(FromExtension::SessionStart {
            session,
            t,
            url,
            title,
            request,
            limits: vec![
                "Chrome refused the debugger:\n screenshots are   skipped.\u{1b}[2J".into(),
                "  ".into(),
                long,
                "No video.".into(),
                "four".into(),
                "five".into(),
            ],
            redact: true,
        });
        let ControlResponse::Ok { limits, .. } = client.join().unwrap() else {
            panic!("not ok")
        };
        // One line each, blank ones dropped, long ones cut, four at most.
        assert_eq!(limits.len(), 4);
        // The escape character goes; what it would have done (clear the terminal) cannot.
        assert_eq!(
            limits[0],
            "Chrome refused the debugger: screenshots are skipped.[2J"
        );
        assert_eq!(limits[1].chars().count(), 600);
        assert_eq!(limits[2..], ["No video.", "four"]);
    }

    fn hello(protocol: Option<u32>) -> FromExtension {
        FromExtension::Hello {
            version: "0.1.0".into(),
            protocol,
            requests: true,
        }
    }

    #[test]
    fn start_refuses_an_extension_out_of_date() {
        let f = Fixture::with(Host::new);
        f.extension_sends(hello(None));
        let reply = request(
            &f.socket,
            &ControlRequest::Start {
                url_match: None,
                video: false,
                redact: true,
                follow: false,
            },
        )
        .unwrap();
        assert!(
            matches!(&reply, ControlResponse::Error { message }
                if message.contains("out of date") && message.contains("click Reload on stepcast")),
            "{reply:?}"
        );
        // The extension is not asked: it would record only part of the session.
        assert!(f.captured.messages().is_empty());
    }

    #[test]
    fn start_waits_a_moment_for_the_hello_of_a_host_just_started() {
        let f = Fixture::with(Host::new);
        let client = f.request_in_background(ControlRequest::Start {
            url_match: None,
            video: false,
            redact: true,
            follow: false,
        });
        thread::sleep(HELLO_WAIT / 3);
        f.extension_sends(hello(Some(crate::protocol::PROTOCOL)));
        let (_, id) = f.captured.wait_for_start();
        // The hello promised echoes: only the session-start that echoes the request answers it.
        f.extension_sends(FromExtension::SessionStart {
            limits: Vec::new(),
            session: "s1".into(),
            t: 1.0,
            url: "https://app.test".into(),
            title: String::new(),
            request: Some(id),
            redact: true,
        });
        assert_eq!(client.join().unwrap(), ControlResponse::ok());
    }

    #[test]
    fn start_does_not_overtake_the_answer_to_the_hello() {
        let f = Fixture::with(Host::new);
        // The host has read the hello and queued its answer, which it writes
        // once it has let go of the host lock.
        let answer = {
            let mut host = f.host.lock().unwrap();
            host.receive(hello(Some(crate::protocol::PROTOCOL))).unwrap();
            host.take_outgoing()
        };
        let client = f.request_in_background(ControlRequest::Start {
            url_match: None,
            video: false,
            redact: true,
            follow: false,
        });
        thread::sleep(HELLO_WAIT / 3);
        // The extension, which waits for that answer, would take a start
        // that came first for one from a host older than the field.
        assert!(
            f.captured.messages().is_empty(),
            "the start went before the answer"
        );
        for msg in &answer {
            send(&f.outbox, msg).unwrap();
        }
        f.host.lock().unwrap().hello_answered();
        let (_, id) = f.captured.wait_for_start();
        assert!(matches!(
            f.captured.messages().as_slice(),
            [ToExtension::Hello { .. }, ToExtension::Start { .. }]
        ));
        f.extension_sends(FromExtension::SessionStart {
            limits: Vec::new(),
            session: "s1".into(),
            t: 1.0,
            url: "https://app.test".into(),
            title: String::new(),
            request: Some(id),
            redact: true,
        });
        assert_eq!(client.join().unwrap(), ControlResponse::ok());
    }

    #[test]
    fn start_without_a_hello_gives_up() {
        let f = Fixture::with(Host::new);
        let began = Instant::now();
        let reply = request(
            &f.socket,
            &ControlRequest::Start {
                url_match: None,
                video: false,
                redact: true,
                follow: false,
            },
        )
        .unwrap();
        assert!(began.elapsed() >= HELLO_WAIT);
        assert_eq!(
            reply,
            ControlResponse::Error {
                message: NO_HELLO.into()
            }
        );
        assert!(f.captured.messages().is_empty());
    }

    #[test]
    fn start_relays_the_extension_error() {
        let f = Fixture::new();
        let client = f.request_in_background(ControlRequest::Start {
            url_match: None,
            video: false,
            redact: true,
            follow: false,
        });
        f.captured.wait_for_start();
        f.extension_sends(FromExtension::Error {
            error: "no tab to record".into(),
            request: None,
        });
        let reply = client.join().unwrap();
        assert!(matches!(reply, ControlResponse::Error { message } if message == "no tab to record"));
    }

    #[test]
    fn mark_is_forwarded_while_recording() {
        let f = Fixture::new();
        f.extension_sends(session_start("s1"));
        let reply = request(
            &f.socket,
            &ControlRequest::Mark {
                text: "step one".into(),
            },
        )
        .unwrap();
        assert_eq!(reply, ControlResponse::ok());
        assert!(f.captured.messages().contains(&ToExtension::Mark {
            text: "step one".into()
        }));
    }

    #[test]
    fn mark_without_recording_is_an_error() {
        let f = Fixture::new();
        let reply = request(&f.socket, &ControlRequest::Mark { text: "x".into() }).unwrap();
        assert!(matches!(reply, ControlResponse::Error { message } if message.contains("nothing")));
        assert!(f.captured.messages().is_empty());
    }

    #[test]
    fn stop_without_recording_is_an_error() {
        let f = Fixture::new();
        let reply = request(&f.socket, &ControlRequest::stop()).unwrap();
        assert!(matches!(reply, ControlResponse::Error { message } if message == NOTHING_RECORDED));
        // Sent anyway, for a tab the extension may record without the host.
        assert_eq!(f.captured.messages(), vec![ToExtension::stop()]);
    }

    #[test]
    fn stop_hands_its_title_and_description_to_the_extension() {
        let f = Fixture::new();
        f.extension_sends(session_start("s1"));
        let stop = ToExtension::Stop {
            title: "Board is empty".into(),
            description: "No runs.".into(),
        };
        let client = f.request_in_background(ControlRequest::Stop {
            title: "Board is empty".into(),
            description: "No runs.".into(),
        });
        f.captured.wait_for(&stop);
        f.extension_sends(FromExtension::SessionEnd {
            session: "s1".into(),
            t: 2.0,
            reason: "stopped".into(),
        });
        // The reply says they were passed on, so the CLI need not warn.
        let reply = client.join().unwrap();
        assert!(
            matches!(reply, ControlResponse::Stopped { details: true, .. }),
            "{reply:?}"
        );
        assert_eq!(f.captured.messages()[0], stop);
    }

    #[test]
    fn stop_ends_a_tab_whose_start_the_host_refused() {
        let f = Fixture::new();
        let refused = || session_start("../refused");
        assert!(
            f.host
                .lock()
                .unwrap()
                .on_extension_message(refused(), &f.outbox)
                .is_err()
        );
        let client = f.request_in_background(ControlRequest::stop());
        f.captured.wait_for(&ToExtension::stop());
        f.extension_sends(FromExtension::SessionEnd {
            session: "../refused".into(),
            t: 2.0,
            reason: "stopped".into(),
        });
        let reply = client.join().unwrap();
        assert!(matches!(reply, ControlResponse::Error { message } if message == NOTHING_RECORDED));
    }

    #[test]
    fn requests_after_the_extension_left_say_so() {
        let f = Fixture::new();
        f.extension_sends(session_start("s1"));
        f.host
            .lock()
            .unwrap()
            .shutdown("the browser closed the connection");
        for req in [ControlRequest::stop(), ControlRequest::Mark { text: "x".into() }] {
            let reply = request(&f.socket, &req).unwrap();
            assert!(
                matches!(&reply, ControlResponse::Error { message } if message.contains("disconnected")),
                "{reply:?}"
            );
        }
        assert!(f.captured.messages().is_empty());
    }

    /// An extension that has gone: writing to it fails.
    struct Gone;

    impl Write for Gone {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_command_the_extension_cannot_get_says_it_disconnected() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        let host = Arc::new(Mutex::new(Host::introduced(paths.clone())));
        let outbox: Outbox = Arc::new(Mutex::new(Gone));
        let _server = serve(&paths.control_socket(), host.clone(), outbox).unwrap();
        let reply = request(
            &paths.control_socket(),
            &ControlRequest::Start {
                url_match: None,
                video: false,
                redact: true,
                follow: false,
            },
        )
        .unwrap();
        assert_eq!(
            reply,
            ControlResponse::Error {
                message: DISCONNECTED.into()
            }
        );
        // The request is not left waiting for an answer.
        assert!(host.lock().unwrap().waiting.is_empty());
    }

    /// Sends `bytes` as a raw request and reads the reply.
    fn raw_request(socket: &Path, bytes: &[u8]) -> ControlResponse {
        let mut conn = UnixStream::connect(socket).unwrap();
        conn.write_all(bytes).unwrap();
        let mut line = String::new();
        BufReader::new(conn).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[test]
    fn a_request_too_large_or_not_utf8_gets_an_error_reply() {
        let f = Fixture::new();
        let mut big = br#"{"type": "mark", "text": ""#.to_vec();
        big.resize(MAX_REQUEST + 10, b'x');
        let reply = raw_request(&f.socket, &big);
        assert!(
            matches!(reply, ControlResponse::Error { message } if message == "request is larger than 64 KiB")
        );
        let reply = raw_request(&f.socket, b"{\"type\": \"mark\", \"text\": \"\xff\"}\n");
        assert!(matches!(reply, ControlResponse::Error { message } if message == "bad request: not UTF-8"));

        let mark = ControlRequest::Mark {
            text: "x".repeat(MAX_REQUEST),
        };
        let err = request(&f.socket, &mark).unwrap_err();
        assert_eq!(err.to_string(), "request is larger than 64 KiB");
    }

    #[test]
    fn a_socket_path_too_long_is_refused_plainly() {
        let tmp = tempfile::tempdir().unwrap();
        let long = tmp.path().join("x".repeat(120)).join("host.sock");
        let host = Arc::new(Mutex::new(Host::introduced(Paths::new(tmp.path()))));
        let outbox: Outbox = Arc::new(Mutex::new(Captured::default()));
        let err = format!("{:#}", serve(&long, host, outbox).err().unwrap());
        assert!(err.contains("set STEPCAST_HOME to a shorter folder"), "{err}");
    }

    #[test]
    fn mark_is_served_while_a_report_is_being_built() {
        let f = Fixture::new();
        f.extension_sends(session_start("a"));
        f.extension_sends(session_start("b"));
        let client = f.request_in_background(ControlRequest::stop());
        f.captured.wait_for(&ToExtension::stop());
        let ended = {
            let mut host = f.host.lock().unwrap();
            let end = |id: &str| FromExtension::SessionEnd {
                session: id.into(),
                t: 2.0,
                reason: "stopped".into(),
            };
            host.on_extension_message(end("a"), &f.outbox).unwrap();
            host.receive(end("b")).unwrap().unwrap()
        };
        // The host lock is free while b's report is built.
        let reply = request(&f.socket, &ControlRequest::Mark { text: "x".into() }).unwrap();
        assert!(matches!(reply, ControlResponse::Error { .. }));
        assert!(!client.is_finished());
        let built = ended.complete();
        f.host.lock().unwrap().report_built(ended, built).unwrap();
        let (reports, _) = stopped(client.join().unwrap());
        assert_eq!(reports.len(), 2, "{reports:?}");
        assert!(reports[1].ends_with("b/report.html"), "{reports:?}");
    }

    #[test]
    fn stop_replies_once_the_session_ends() {
        let f = Fixture::new();
        f.extension_sends(session_start("s1"));
        let client = f.request_in_background(ControlRequest::stop());
        f.captured.wait_for(&ToExtension::stop());
        f.extension_sends(FromExtension::SessionEnd {
            session: "s1".into(),
            t: 2.0,
            reason: "stopped".into(),
        });

        let (reports, failed) = stopped(client.join().unwrap());
        assert!(
            matches!(reports.as_slice(), [path] if path.ends_with("s1/report.html")),
            "{reports:?}"
        );
        assert!(failed.is_empty());
        assert!(
            f.captured
                .messages()
                .iter()
                .any(|m| matches!(m, ToExtension::Report { session, .. } if session == "s1"))
        );
    }

    #[test]
    fn bad_requests_get_an_error_reply() {
        let f = Fixture::new();
        let mut conn = UnixStream::connect(&f.socket).unwrap();
        conn.write_all(b"{\"type\": \"explode\"}\n").unwrap();
        let mut line = String::new();
        BufReader::new(conn).read_line(&mut line).unwrap();
        let reply: ControlResponse = serde_json::from_str(&line).unwrap();
        assert!(matches!(reply, ControlResponse::Error { message } if message.starts_with("bad request")));
    }

    #[test]
    fn stop_reports_a_failed_report_build() {
        let f = Fixture::new();
        f.extension_sends(session_start("s1"));
        // A folder where the report should go makes writing it fail.
        let blocker = Paths::new(f._tmp.path()).session("s1").join("report.html");
        fs::create_dir_all(blocker.join("taken")).unwrap();

        let client = f.request_in_background(ControlRequest::stop());
        f.captured.wait_for(&ToExtension::stop());
        let end = FromExtension::SessionEnd {
            session: "s1".into(),
            t: 2.0,
            reason: "stopped".into(),
        };
        assert!(
            f.host
                .lock()
                .unwrap()
                .on_extension_message(end, &f.outbox)
                .is_err()
        );

        // The session is listed with its folder, not as a flat error.
        let (reports, failed) = stopped(client.join().unwrap());
        assert!(reports.is_empty(), "{reports:?}");
        let dir = Paths::new(f._tmp.path()).session("s1");
        assert!(
            matches!(failed.as_slice(), [failed] if failed.session == "s1"
                && failed.dir == dir.display().to_string()
                && failed.reason.contains("report could not be built")),
            "{failed:?}"
        );
        assert!(!f.host.lock().unwrap().is_recording());
    }

    fn session_end(id: &str) -> FromExtension {
        FromExtension::SessionEnd {
            session: id.into(),
            t: 2.0,
            reason: "stopped".into(),
        }
    }

    /// Plays a host that takes its lock and keeps it until told to let go,
    /// as one stuck on a hung disk would; `then` runs first, under the lock.
    fn hold_host_lock(
        host: &Arc<Mutex<Host>>,
        then: impl FnOnce(&mut Host) + Send + 'static,
    ) -> (mpsc::Sender<()>, thread::JoinHandle<()>) {
        let (taken, is_taken) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let host = host.clone();
        let holder = thread::spawn(move || {
            let mut host = host.lock().unwrap();
            then(&mut host);
            taken.send(()).unwrap();
            let _ = released.recv();
        });
        is_taken.recv().unwrap();
        (release, holder)
    }

    #[test]
    fn stop_is_answered_when_the_host_stays_busy_after_saving_the_session() {
        let f = Fixture::new();
        f.extension_sends(session_start("s1"));
        let client = f.request_in_background(ControlRequest::stop());
        f.captured.wait_for(&ToExtension::stop());
        // The session is saved, and the host never lets go of its lock after.
        let (release, holder) = hold_host_lock(&f.host, |host| {
            assert!(host.receive(session_end("s1")).unwrap().is_some());
        });
        let asked = Instant::now();

        let (reports, failed) = stopped(client.join().unwrap());
        assert!(asked.elapsed() < STOP_CLIENT_TIMEOUT, "{:?}", asked.elapsed());
        // The report is built anyway, from what is on disk.
        assert!(
            matches!(reports.as_slice(), [path] if path.ends_with("s1/report.html")
                && Path::new(path).is_file()),
            "{reports:?}"
        );
        assert!(failed.is_empty(), "{failed:?}");
        release.send(()).unwrap();
        holder.join().unwrap();
    }

    #[test]
    fn stop_says_what_is_missing_when_the_host_stays_busy_before_saving() {
        let f = Fixture::new();
        f.extension_sends(session_start("s1"));
        let client = f.request_in_background(ControlRequest::stop());
        f.captured.wait_for(&ToExtension::stop());
        let (release, holder) = hold_host_lock(&f.host, |_| {});

        let (reports, failed) = stopped(client.join().unwrap());
        assert!(reports.is_empty(), "{reports:?}");
        let dir = Paths::new(f._tmp.path()).session("s1");
        assert!(
            matches!(failed.as_slice(), [failed] if failed.session == "s1"
                && failed.dir == dir.display().to_string()
                && failed.reason.contains("was not saved")
                && failed.reason.contains("stepcast report s1")),
            "{failed:?}"
        );
        release.send(()).unwrap();
        holder.join().unwrap();
    }

    #[test]
    fn stop_is_answered_when_the_host_is_busy_from_the_start() {
        let f = Fixture::new();
        f.extension_sends(session_start("s1"));
        let (release, holder) = hold_host_lock(&f.host, |_| {});
        let reply = f.request_in_background(ControlRequest::stop()).join().unwrap();
        assert!(
            matches!(&reply, ControlResponse::Error { message } if message.contains("busy")),
            "{reply:?}"
        );
        release.send(()).unwrap();
        holder.join().unwrap();
    }

    /// An outbox whose writes never finish: an extension that stopped reading.
    struct Blocked;
    impl Write for Blocked {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            loop {
                thread::park();
            }
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn stop_is_answered_when_the_extension_stops_reading() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        fs::create_dir_all(paths.sessions()).unwrap();
        let host = Arc::new(Mutex::new(Host::introduced(paths.clone())));
        let outbox: Outbox = Arc::new(Mutex::new(Blocked));
        let _server = serve(&paths.control_socket(), host.clone(), outbox.clone()).unwrap();
        host.lock().unwrap().receive(session_start("s1")).unwrap();
        let asked = Instant::now();
        let reply = request(&paths.control_socket(), &ControlRequest::stop()).unwrap();
        assert!(asked.elapsed() < STOP_CLIENT_TIMEOUT, "{:?}", asked.elapsed());
        assert!(
            matches!(&reply, ControlResponse::Error { message } if message.contains("has not read")),
            "{reply:?}"
        );
        assert!(host.lock().unwrap().waiting.is_empty());
    }

    #[test]
    fn second_server_on_same_socket_is_refused() {
        let f = Fixture::new();
        assert!(serve(&f.socket, f.host.clone(), f.outbox.clone()).is_err());
    }

    #[test]
    fn socket_is_private() {
        let f = Fixture::new();
        let mode = fs::metadata(&f.socket).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_file_that_is_not_a_socket_is_left_alone() {
        let f = Fixture::new();
        let path = f.socket.with_file_name("not-a-socket");
        fs::write(&path, "keep me").unwrap();
        assert!(serve(&path, f.host.clone(), f.outbox.clone()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "keep me");
    }

    #[test]
    fn a_stale_socket_is_replaced() {
        let f = Fixture::new();
        let path = f.socket.with_file_name("stale.sock");
        drop(UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        let _server = serve(&path, f.host.clone(), f.outbox.clone()).unwrap();
        assert!(UnixStream::connect(&path).is_ok());
    }

    #[test]
    fn dropping_a_server_keeps_a_socket_another_host_put_there() {
        let f = Fixture::new();
        let path = f.socket.with_file_name("shared.sock");
        let first = serve(&path, f.host.clone(), f.outbox.clone()).unwrap();
        fs::remove_file(&path).unwrap();
        let _other = UnixListener::bind(&path).unwrap();
        drop(first);
        assert!(path.exists());
    }

    #[test]
    fn a_socket_file_is_not_taken_from_the_host_that_owns_it() {
        let f = Fixture::new();
        let path = f.socket.with_file_name("owned.sock");
        // Another host owns the socket but is not listening yet (or is busy):
        // connecting fails, yet its socket file must stay.
        let _owner = take_ownership(&path).unwrap();
        drop(UnixListener::bind(&path).unwrap());
        let id = file_id(&path);
        assert!(serve(&path, f.host.clone(), f.outbox.clone()).is_err());
        assert_eq!(file_id(&path), id);
    }

    #[test]
    fn dropping_a_server_frees_the_socket_for_the_next_host() {
        let f = Fixture::new();
        let path = f.socket.with_file_name("handover.sock");
        let first = serve(&path, f.host.clone(), f.outbox.clone()).unwrap();
        assert!(serve(&path, f.host.clone(), f.outbox.clone()).is_err());
        drop(first);
        let _second = serve(&path, f.host.clone(), f.outbox.clone()).unwrap();
        assert!(UnixStream::connect(&path).is_ok());
    }

    /// Takes the socket at `name` in the fixture's folder through a slot.
    fn slot(f: &Fixture, name: &str) -> (ControlSlot, PathBuf) {
        let path = f.socket.with_file_name(name);
        let slot = serve_when_free(
            path.clone(),
            f.host.clone(),
            f.outbox.clone(),
            Duration::from_millis(10),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !slot.is_serving() {
            assert!(Instant::now() < deadline, "the slot never took the socket");
            thread::sleep(Duration::from_millis(5));
        }
        (slot, path)
    }

    #[test]
    fn a_probe_of_the_socket_is_not_taken_for_another_host() {
        let f = Fixture::new();
        let path = f.socket.with_file_name("probed.sock");
        let file = open_ownership_file(&path).unwrap();
        let probe = File::open(ownership_file(&path)).unwrap();
        // SAFETY: flock only takes a descriptor, which `probe` keeps open for the call.
        assert_eq!(unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_SH) }, 0);
        // The probe ends while the host pauses.
        let mut probe = Some(probe);
        assert!(lock_past_probes(&file, || drop(probe.take())).unwrap());

        // A host that keeps the socket is given up on.
        let second = open_ownership_file(&path).unwrap();
        assert!(!lock_past_probes(&second, || {}).unwrap());

        // A starting host serves through such a probe before it goes on.
        drop(file);
        let probe = File::open(ownership_file(&path)).unwrap();
        // SAFETY: as above.
        assert_eq!(unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_SH) }, 0);
        let mut probe = Some(probe);
        let slot = serve_when_free_pausing(
            path,
            f.host.clone(),
            f.outbox.clone(),
            Duration::from_millis(10),
            || drop(probe.take()),
        );
        assert!(slot.is_serving());
    }

    #[test]
    fn a_free_socket_is_served_before_the_host_goes_on() {
        let f = Fixture::new();
        let path = f.socket.with_file_name("ready.sock");
        // No waiting: the host reads `hello`, and logs it, right after this.
        let slot = serve_when_free(
            path.clone(),
            f.host.clone(),
            f.outbox.clone(),
            Duration::from_millis(10),
        );
        assert!(slot.is_serving());
        assert!(UnixStream::connect(&path).is_ok());
    }

    #[test]
    fn a_host_that_owns_the_socket_but_is_not_listening_yet_is_waited_for() {
        let f = Fixture::new();
        // Nothing at the path (NotFound), then a stale file (ConnectionRefused).
        for stale in [false, true] {
            let path = f.socket.with_file_name(format!("starting-{stale}.sock"));
            if stale {
                drop(UnixListener::bind(&path).unwrap());
            }
            let ownership = take_ownership(&path).unwrap();
            let (at, host, outbox) = (path.clone(), f.host.clone(), f.outbox.clone());
            let starting = thread::spawn(move || {
                thread::sleep(Duration::from_millis(100));
                serve_owned(&at, ownership, host, outbox, Arc::default()).unwrap()
            });
            let connected = connect(&path);
            let _server = starting.join().unwrap();
            assert!(connected.is_ok(), "stale={stale}: {connected:?}");
        }
    }

    #[test]
    fn a_missing_host_is_reported_at_once_and_a_stuck_one_after_the_wait() {
        let f = Fixture::new();
        let path = f.socket.with_file_name("gone.sock");
        // Left by a host that died: its lock file is there, but not locked.
        drop(take_ownership(&path).unwrap());
        drop(UnixListener::bind(&path).unwrap());
        let started = Instant::now();
        assert_eq!(connect(&path).unwrap_err().to_string(), NOT_RUNNING);
        assert!(started.elapsed() < CONNECT_WAIT, "{:?}", started.elapsed());

        let _owner = take_ownership(&path).unwrap();
        let started = Instant::now();
        assert_eq!(connect(&path).unwrap_err().to_string(), NOT_RUNNING);
        assert!(started.elapsed() >= CONNECT_WAIT, "{:?}", started.elapsed());
    }

    #[test]
    fn an_exiting_host_lets_waiting_requests_write_their_replies() {
        let f = Fixture::new();
        let (slot, path) = slot(&f, "exiting.sock");
        f.extension_sends(session_start("s1"));
        let client = thread::spawn(move || request(&path, &ControlRequest::stop()).unwrap());
        f.captured.wait_for(&ToExtension::stop());
        // Give the request a moment to register; the reply must not be lost either way.
        assert!(!slot.wait_for_replies(Duration::from_millis(20)));

        // What the host does when the browser closes the connection.
        slot.release();
        f.host
            .lock()
            .unwrap()
            .shutdown("the browser closed the connection");
        assert!(slot.wait_for_replies(Duration::from_secs(5)));
        // Saved, but without a report: it is not listed as one.
        let (reports, failed) = stopped(client.join().unwrap());
        assert!(reports.is_empty());
        assert!(
            matches!(failed.as_slice(), [f] if f.session == "s1" && f.reason.ends_with("build it with `stepcast report s1`")),
            "{failed:?}"
        );
    }

    #[test]
    fn a_released_slot_frees_the_socket_at_once() {
        let f = Fixture::new();
        let (slot, path) = slot(&f, "released.sock");
        slot.release();
        assert!(!slot.is_serving());
        assert!(!path.exists());
        let _next = serve(&path, f.host.clone(), f.outbox.clone()).unwrap();
    }

    #[test]
    fn a_waiting_host_takes_the_socket_once_it_is_free() {
        let f = Fixture::new();
        let path = f.socket.with_file_name("profiles.sock");
        let first = serve(&path, f.host.clone(), f.outbox.clone()).unwrap();
        let slot = serve_when_free(
            path.clone(),
            f.host.clone(),
            f.outbox.clone(),
            Duration::from_millis(10),
        );
        thread::sleep(Duration::from_millis(50));
        assert!(!slot.is_serving());

        drop(first);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !slot.is_serving() {
            assert!(
                Instant::now() < deadline,
                "the waiting host never took the socket"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let reply = request(&path, &ControlRequest::stop()).unwrap();
        assert!(matches!(reply, ControlResponse::Error { .. }));

        drop(slot);
        assert!(!path.exists());
    }

    /// Waits until the host has sent `count` messages to the extension.
    fn wait_for_messages(captured: &Captured, count: usize) -> Vec<ToExtension> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let messages = captured.messages();
            if messages.len() >= count {
                return messages;
            }
            assert!(Instant::now() < deadline, "only {messages:?} were sent");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn concurrent_starts_each_get_their_own_answer() {
        let f = Fixture::new();
        let first = f.request_in_background(ControlRequest::Start {
            url_match: Some("one".into()),
            video: false,
            redact: true,
            follow: false,
        });
        let second = f.request_in_background(ControlRequest::Start {
            url_match: Some("two".into()),
            video: false,
            redact: true,
            follow: false,
        });
        let requests: Vec<(String, u64)> = wait_for_messages(&f.captured, 2)
            .into_iter()
            .map(|msg| match msg {
                ToExtension::Start {
                    url_match: Some(m),
                    request: Some(id),
                    ..
                } => (m, id),
                other => panic!("{other:?}"),
            })
            .collect();
        let id_of = |m: &str| requests.iter().find(|(n, _)| n == m).unwrap().1;
        f.extension_sends(FromExtension::SessionStart {
            limits: Vec::new(),
            session: "two".into(),
            t: 1.0,
            url: "https://two.test".into(),
            title: String::new(),
            request: Some(id_of("two")),
            redact: true,
        });
        assert_eq!(second.join().unwrap(), ControlResponse::ok());
        assert!(!first.is_finished());
        f.extension_sends(FromExtension::Error {
            error: "no tab matches one".into(),
            request: Some(id_of("one")),
        });
        assert!(
            matches!(first.join().unwrap(), ControlResponse::Error { message } if message == "no tab matches one")
        );
    }

    #[test]
    fn a_session_starting_during_the_stop_grace_keeps_stop_waiting() {
        let f = Fixture::new();
        let client = f.request_in_background(ControlRequest::stop());
        f.captured.wait_for(&ToExtension::stop());
        // The extension was starting a tab as stop reached it.
        f.extension_sends(session_start("racing"));
        thread::sleep(STOP_GRACE + Duration::from_millis(200));
        assert!(!client.is_finished(), "stop gave up after the grace");
        f.extension_sends(FromExtension::SessionEnd {
            session: "racing".into(),
            t: 2.0,
            reason: "stopped".into(),
        });
        let (reports, _) = stopped(client.join().unwrap());
        assert!(
            matches!(reports.as_slice(), [path] if path.ends_with("racing/report.html")),
            "{reports:?}"
        );
    }

    #[test]
    fn a_session_starting_after_the_stop_grace_does_not_keep_stop_waiting() {
        let f = Fixture::new();
        let client = f.request_in_background(ControlRequest::stop());
        f.captured.wait_for(&ToExtension::stop());
        f.extension_sends(session_start("racing"));
        thread::sleep(STOP_GRACE + Duration::from_millis(200));
        // Started from the popup once the extension has ended every tab stop asked for.
        f.extension_sends(session_start("popup"));
        f.extension_sends(FromExtension::SessionEnd {
            session: "racing".into(),
            t: 2.0,
            reason: "stopped".into(),
        });
        let (reports, _) = stopped(client.join().unwrap());
        assert!(
            matches!(reports.as_slice(), [path] if path.ends_with("racing/report.html")),
            "{reports:?}"
        );
        assert!(f.host.lock().unwrap().is_recording());
    }

    #[test]
    fn a_panicking_request_does_not_lock_the_host_out() {
        let f = Fixture::new();
        f.extension_sends(session_start("s1"));
        let host = f.host.clone();
        let _ = thread::spawn(move || {
            let _guard = host.lock().unwrap();
            panic!("a bug in a control request");
        })
        .join();
        assert!(f.host.is_poisoned());
        let reply = request(&f.socket, &ControlRequest::Mark { text: "x".into() }).unwrap();
        assert_eq!(reply, ControlResponse::ok());
    }

    /// Panics on the first write, as a bug could; works after it.
    #[derive(Default)]
    struct PanicsOnce(bool);

    impl Write for PanicsOnce {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if !self.0 {
                self.0 = true;
                panic!("a bug");
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn commands_after_a_panic_writing_to_the_extension_say_it_disconnected() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        let host = Arc::new(Mutex::new(Host::introduced(paths.clone())));
        let outbox: Outbox = Arc::new(Mutex::new(PanicsOnce::default()));
        let _server = serve(&paths.control_socket(), host.clone(), outbox.clone()).unwrap();
        let disconnected = ControlResponse::Error {
            message: DISCONNECTED.into(),
        };
        let start = ControlRequest::Start {
            url_match: None,
            video: false,
            redact: true,
            follow: false,
        };
        assert_eq!(request(&paths.control_socket(), &start).unwrap(), disconnected);
        // A frame may have been cut short: the extension is taken as gone.
        fs::create_dir_all(paths.sessions()).unwrap();
        host.lock().unwrap().receive(session_start("s1")).unwrap();
        for req in [
            start,
            ControlRequest::Mark { text: "x".into() },
            ControlRequest::stop(),
        ] {
            assert_eq!(
                request(&paths.control_socket(), &req).unwrap(),
                disconnected,
                "{req:?}"
            );
        }
        assert!(host.lock().unwrap().waiting.is_empty());
    }

    /// An extension that goes away while a command is being written to it:
    /// the host shuts down, then the write fails.
    struct LeavesWhileWritten(Arc<Mutex<Host>>);

    impl Write for LeavesWhileWritten {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap()
                .shutdown("the browser closed the connection");
            Err(ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_command_that_fails_after_the_host_answered_gets_that_answer() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        fs::create_dir_all(paths.sessions()).unwrap();
        let host = Arc::new(Mutex::new(Host::introduced(paths.clone())));
        host.lock().unwrap().receive(session_start("s1")).unwrap();
        let outbox: Outbox = Arc::new(Mutex::new(LeavesWhileWritten(host.clone())));
        let _server = serve(&paths.control_socket(), host.clone(), outbox).unwrap();
        let (_, failed) = stopped(request(&paths.control_socket(), &ControlRequest::stop()).unwrap());
        assert!(
            matches!(failed.as_slice(), [f] if f.reason.contains("stepcast report s1")),
            "{failed:?}"
        );
    }

    #[test]
    fn the_cli_is_told_how_to_fix_a_socket_path_too_long() {
        let tmp = tempfile::tempdir().unwrap();
        let long = tmp.path().join("x".repeat(120)).join("host.sock");
        let err = format!("{:#}", request(&long, &ControlRequest::stop()).unwrap_err());
        assert!(err.contains("set STEPCAST_HOME to a shorter folder"), "{err}");
    }

    #[test]
    fn no_running_host_is_a_plain_message() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("host.sock");
        let stale = tmp.path().join("stale.sock");
        drop(UnixListener::bind(&stale).unwrap());
        for socket in [missing, stale] {
            let err = format!("{:#}", request(&socket, &ControlRequest::stop()).unwrap_err());
            assert_eq!(
                err,
                "not running: open Chrome with the stepcast extension (run `stepcast install` once first)"
            );
        }
    }

    #[test]
    fn a_host_that_closes_without_replying_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("silent.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            let (conn, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&conn).read_line(&mut line).unwrap();
        });
        assert!(request(&path, &ControlRequest::stop()).is_err());
        server.join().unwrap();
    }

    #[test]
    fn a_stop_that_times_out_still_lists_what_ended() {
        let f = Fixture::new();
        f.extension_sends(session_start("a"));
        f.extension_sends(session_start("stuck"));
        let client = f.request_in_background(ControlRequest::stop());
        f.captured.wait_for(&ToExtension::stop());
        // Only one tab ends; the other never does.
        f.extension_sends(FromExtension::SessionEnd {
            session: "a".into(),
            t: 2.0,
            reason: "stopped".into(),
        });
        let (reports, failed) = stopped(client.join().unwrap());
        assert_eq!(reports.len(), 1, "{reports:?}");
        assert!(reports[0].ends_with("a/report.html"), "{reports:?}");
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert_eq!(failed[0].session, "stuck");
        assert!(
            failed[0].reason.contains("still recording"),
            "{}",
            failed[0].reason
        );
        assert!(f.host.lock().unwrap().waiting.is_empty());
    }

    #[test]
    fn a_stop_that_times_out_with_nothing_ended_says_what_to_do_about_the_tab() {
        let f = Fixture::new();
        f.extension_sends(session_start("stuck"));
        let (reports, failed) = stopped(request(&f.socket, &ControlRequest::stop()).unwrap());
        assert!(reports.is_empty(), "{reports:?}");
        // Listed as still recording, which an agent sees as `stopped: false`.
        assert!(
            matches!(failed.as_slice(), [failed] if failed.session == "stuck"
                && failed.is_still_recording()
                && failed.reason.contains("run `stepcast stop` again, or close the tab")),
            "{failed:?}"
        );
        assert!(f.host.lock().unwrap().waiting.is_empty());
    }

    /// A fixture whose extension never reads what the host writes.
    fn blocked_fixture() -> (tempfile::TempDir, Arc<Mutex<Host>>, ControlServer, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        fs::create_dir_all(paths.sessions()).unwrap();
        let host = Arc::new(Mutex::new(Host::introduced(paths.clone())));
        let outbox: Outbox = Arc::new(Mutex::new(Blocked));
        let server = serve(&paths.control_socket(), host.clone(), outbox).unwrap();
        (tmp, host, server, paths.control_socket())
    }

    #[test]
    fn a_stop_answer_that_came_before_the_host_got_stuck_is_kept() {
        let (_tmp, host, _server, socket) = blocked_fixture();
        host.lock().unwrap().receive(session_start("s1")).unwrap();
        let client = thread::spawn(move || request(&socket, &ControlRequest::stop()).unwrap());
        // The stop is waiting (its command cannot be written), when the
        // host answers it, and then stays stuck under its lock.
        let deadline = Instant::now() + Duration::from_secs(5);
        while host.lock().unwrap().waiting.is_empty() {
            assert!(Instant::now() < deadline, "stop never waited");
            thread::sleep(Duration::from_millis(5));
        }
        let failure = ControlResponse::Error {
            message: "session s1 could not be saved: disk full".into(),
        };
        let answered = failure.clone();
        let (release, holder) = hold_host_lock(&host, move |host| host.waiting.answer_every_stop(&answered));
        assert_eq!(client.join().unwrap(), failure);
        release.send(()).unwrap();
        holder.join().unwrap();
    }

    #[test]
    fn a_stop_sent_before_the_host_got_stuck_does_not_say_it_was_not_taken() {
        let f = Fixture::new();
        let client = f.request_in_background(ControlRequest::stop());
        f.captured.wait_for(&ToExtension::stop());
        // A tab starts during the grace, and the host is stuck from then on.
        let (release, holder) = hold_host_lock(&f.host, |host| {
            host.receive(session_start("racing")).unwrap();
        });
        let reply = client.join().unwrap();
        assert!(
            matches!(&reply, ControlResponse::Error { message }
                if message.contains("the extension was asked to stop")
                && !message.contains("did not take the request")),
            "{reply:?}"
        );
        release.send(()).unwrap();
        holder.join().unwrap();
    }

    #[test]
    fn a_report_still_being_built_is_not_called_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("s1");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(store::META_FILE), "{}").unwrap();
        // The deadline has passed but for a moment of the grace.
        let deadline = Instant::now() - STUCK_REPORT_GRACE + Duration::from_millis(300);
        let slow: fn(&Path) -> Result<PathBuf> = |_| {
            thread::sleep(Duration::from_secs(2));
            bail!("too late")
        };
        let sessions = [("s1".to_string(), dir)];
        let (reports, failed) = stopped(stuck_reply_building(&sessions, deadline, true, slow).unwrap());
        assert!(reports.is_empty(), "{reports:?}");
        assert!(
            matches!(failed.as_slice(), [failed] if failed.reason.contains("still being built")
                && !failed.reason.contains("could not be read")),
            "{failed:?}"
        );
    }

    #[test]
    fn a_send_given_up_on_is_not_delivered_later() {
        let captured = Captured::default();
        let outbox: Outbox = Arc::new(Mutex::new(captured.clone()));
        // Another write holds the outbox past the wait.
        let held = outbox.lock().unwrap();
        let sent = send_within(&outbox, &ToExtension::stop(), Duration::from_millis(50));
        assert!(matches!(sent, Sent::CalledOff), "{sent:?}");
        drop(held);
        thread::sleep(Duration::from_millis(200));
        assert!(captured.messages().is_empty(), "{:?}", captured.messages());
        // A send that is not given up on goes through.
        let sent = send_within(&outbox, &ToExtension::stop(), Duration::from_secs(5));
        assert!(matches!(sent, Sent::Done(Ok(()))), "{sent:?}");
        assert_eq!(captured.messages(), [ToExtension::stop()]);
    }

    #[test]
    fn a_send_given_up_on_while_being_written_says_so() {
        let outbox: Outbox = Arc::new(Mutex::new(Blocked));
        let sent = send_within(&outbox, &ToExtension::stop(), Duration::from_millis(100));
        assert!(matches!(sent, Sent::Writing), "{sent:?}");
    }

    #[test]
    fn a_command_gets_a_moment_to_be_sent_however_long_the_lock_took() {
        let f = Fixture::new();
        let (reply, answer) = mpsc::channel();
        let id = f.host.lock().unwrap().wait_for_stop(reply);
        // The outbox is busy for a moment; the request has no time left.
        let (outbox, (taken, is_taken)) = (f.outbox.clone(), mpsc::channel());
        let releaser = thread::spawn(move || {
            let held = outbox.lock().unwrap();
            taken.send(()).unwrap();
            thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        is_taken.recv().unwrap();
        let delivery = command_within(
            &f.host,
            &f.outbox,
            id,
            &ToExtension::stop(),
            &answer,
            Duration::ZERO,
            Host::forget,
        )
        .unwrap();
        releaser.join().unwrap();
        assert!(matches!(delivery, Delivery::Sent));
        assert_eq!(f.captured.messages(), [ToExtension::stop()]);
    }

    #[test]
    fn a_note_being_written_when_mark_gives_up_may_still_be_added() {
        let (_tmp, host, _server, socket) = blocked_fixture();
        host.lock().unwrap().receive(session_start("s1")).unwrap();
        let mark = request(&socket, &ControlRequest::Mark { text: "note".into() }).unwrap();
        assert!(
            matches!(&mark, ControlResponse::Error { message } if message.contains("may still be added")),
            "{mark:?}"
        );
    }

    #[test]
    fn a_start_given_up_on_by_a_request_that_is_gone_does_not_count() {
        let f = Fixture::new();
        let req = || ControlRequest::Start {
            url_match: None,
            video: false,
            redact: true,
            follow: false,
        };
        // Start A cannot be sent, and the host is stuck past its wait: it
        // returns without the host hearing that it gave up.
        let held = f.outbox.lock().unwrap();
        let a = f.request_in_background(req());
        thread::sleep(Duration::from_millis(300));
        let (release, holder) = hold_host_lock(&f.host, |_| {});
        let reply = a.join().unwrap();
        assert!(
            matches!(&reply, ControlResponse::Error { message } if message.contains("busy")),
            "{reply:?}"
        );
        drop(held);
        release.send(()).unwrap();
        holder.join().unwrap();
        assert!(!f.host.lock().unwrap().waiting.has_starts());
        // Start B is answered too late, the only recording: it is stopped.
        let b = f.request_in_background(req());
        let (_, id) = f.captured.wait_for_start();
        b.join().unwrap();
        f.extension_sends(answering(id, "late"));
        assert!(f.captured.messages().contains(&ToExtension::stop()));
    }

    /// A `start` sent to the extension, given up on while the host was
    /// stuck past its wait: the host never heard it gave up.
    fn start_given_up_on_while_stuck(f: &Fixture) -> RequestId {
        let a = f.request_in_background(ControlRequest::Start {
            url_match: None,
            video: false,
            redact: true,
            follow: false,
        });
        let (_, id) = f.captured.wait_for_start();
        let (release, holder) = hold_host_lock(&f.host, |_| {});
        let reply = a.join().unwrap();
        assert!(
            matches!(&reply, ControlResponse::Error { message } if message.contains("in time")),
            "{reply:?}"
        );
        release.send(()).unwrap();
        holder.join().unwrap();
        id
    }

    #[test]
    fn a_late_answer_after_an_unrelated_error_is_still_stopped() {
        let f = Fixture::new();
        let id = start_given_up_on_while_stuck(&f);
        f.extension_sends(FromExtension::Error {
            error: "unrelated".into(),
            request: None,
        });
        f.extension_sends(answering(id, "late"));
        assert!(
            f.captured.messages().contains(&ToExtension::stop()),
            "the late tab was left recording"
        );
    }

    #[test]
    fn a_late_answer_after_another_start_failed_is_still_stopped() {
        let f = Fixture::new();
        let id = start_given_up_on_while_stuck(&f);
        let b = f.request_in_background(ControlRequest::Start {
            url_match: None,
            video: false,
            redact: true,
            follow: false,
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let b_id = loop {
            let later = f.captured.messages().into_iter().find_map(|m| match m {
                ToExtension::Start { request: Some(r), .. } if r != id => Some(r),
                _ => None,
            });
            if let Some(b_id) = later {
                break b_id;
            }
            assert!(Instant::now() < deadline, "the second start was never sent");
            thread::sleep(Duration::from_millis(5));
        };
        f.extension_sends(FromExtension::Error {
            error: "no tab".into(),
            request: Some(b_id),
        });
        assert!(matches!(b.join().unwrap(), ControlResponse::Error { message } if message == "no tab"));
        f.extension_sends(answering(id, "late"));
        assert!(
            f.captured.messages().contains(&ToExtension::stop()),
            "the late tab was left recording"
        );
    }

    #[test]
    fn a_start_being_written_when_the_host_got_stuck_may_still_start() {
        let (_tmp, host, _server, socket) = blocked_fixture();
        let client = thread::spawn(move || {
            request(
                &socket,
                &ControlRequest::Start {
                    url_match: None,
                    video: false,
                    redact: true,
                    follow: false,
                },
            )
            .unwrap()
        });
        // Registered, and so being written to the outbox that never takes it.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !host.lock().unwrap().waiting.has_starts() {
            assert!(Instant::now() < deadline, "start never waited");
            thread::sleep(Duration::from_millis(5));
        }
        let (release, holder) = hold_host_lock(&host, |_| {});
        let reply = client.join().unwrap();
        assert!(
            matches!(&reply, ControlResponse::Error { message }
                if message.contains("busy") && message.contains("may still start")),
            "{reply:?}"
        );
        release.send(()).unwrap();
        holder.join().unwrap();
    }

    #[test]
    fn a_start_being_written_that_was_answered_before_the_host_got_stuck_gets_its_answer() {
        let (_tmp, host, _server, socket) = blocked_fixture();
        let client = thread::spawn(move || {
            request(
                &socket,
                &ControlRequest::Start {
                    url_match: None,
                    video: false,
                    redact: true,
                    follow: false,
                },
            )
            .unwrap()
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !host.lock().unwrap().waiting.has_starts() {
            assert!(Instant::now() < deadline, "start never waited");
            thread::sleep(Duration::from_millis(5));
        }
        // The extension answers, and then the host is stuck past the wait.
        let (release, holder) = hold_host_lock(&host, |host| {
            host.waiting.answer_every_start(&ControlResponse::ok());
        });
        assert_eq!(client.join().unwrap(), ControlResponse::ok());
        release.send(()).unwrap();
        holder.join().unwrap();
    }

    #[test]
    fn giving_up_takes_the_answer_under_the_flag_lock() {
        let gave_up = GiveUp::default();
        let flag = gave_up.0.clone();
        let held = gave_up.now(|| matches!(flag.try_lock(), Err(std::sync::TryLockError::WouldBlock)));
        assert!(held, "the answer was taken without the lock");
        assert!(*flag.lock().unwrap());
    }

    #[test]
    fn waits_are_told_in_whole_seconds_rounded_up() {
        assert_eq!(whole_secs(Duration::from_millis(14_200)), 15);
        assert_eq!(whole_secs(Duration::from_secs(15)), 15);
        assert_eq!(whole_secs(Duration::from_millis(500)), 1);
    }

    #[test]
    fn start_and_mark_are_answered_when_the_host_stays_busy() {
        let f = Fixture::new();
        f.extension_sends(session_start("s1"));
        let (release, holder) = hold_host_lock(&f.host, |_| {});
        let asked = Instant::now();
        let start = f.request_in_background(ControlRequest::Start {
            url_match: None,
            video: false,
            redact: true,
            follow: false,
        });
        let mark = f.request_in_background(ControlRequest::Mark { text: "note".into() });
        for reply in [start.join().unwrap(), mark.join().unwrap()] {
            assert!(
                matches!(&reply, ControlResponse::Error { message } if message.contains("busy")),
                "{reply:?}"
            );
        }
        assert!(
            asked.elapsed() < START_TIMEOUT + STUCK_LOCK_GRACE,
            "{:?}",
            asked.elapsed()
        );
        release.send(()).unwrap();
        holder.join().unwrap();
    }

    #[test]
    fn start_and_mark_are_answered_when_the_extension_stops_reading() {
        let (_tmp, host, _server, socket) = blocked_fixture();
        let asked = Instant::now();
        let start = request(
            &socket,
            &ControlRequest::Start {
                url_match: None,
                video: false,
                redact: true,
                follow: false,
            },
        )
        .unwrap();
        // Being written when it gave up, the start may still arrive.
        assert!(
            matches!(&start, ControlResponse::Error { message }
                if message.contains("has not read") && message.contains("may still start")),
            "{start:?}"
        );
        host.lock().unwrap().receive(session_start("s1")).unwrap();
        let mark = request(&socket, &ControlRequest::Mark { text: "note".into() }).unwrap();
        assert!(
            matches!(&mark, ControlResponse::Error { message } if message.contains("note was not added")),
            "{mark:?}"
        );
        assert!(asked.elapsed() < CLIENT_TIMEOUT, "{:?}", asked.elapsed());
        assert!(host.lock().unwrap().waiting.is_empty());
    }

    #[test]
    fn serve_when_free_pauses_between_tries_for_a_probed_socket() {
        let f = Fixture::new();
        let path = f.socket.with_file_name("probed-briefly.sock");
        drop(open_ownership_file(&path).unwrap());
        let probe = File::open(ownership_file(&path)).unwrap();
        // SAFETY: flock only takes a descriptor, which `probe` keeps open for the call.
        assert_eq!(unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_SH) }, 0);
        // The probe lasts less than the tries with their pauses, and far
        // longer than the tries alone.
        let prober = thread::spawn(move || {
            thread::sleep(LOCK_RETRY * 2);
            drop(probe);
        });
        let slot = serve_when_free(path, f.host.clone(), f.outbox.clone(), Duration::from_secs(60));
        assert!(slot.is_serving(), "serve_when_free did not pause between tries");
        prober.join().unwrap();
    }

    /// A `start` whose answer the extension sends only after the host gave up.
    fn start_that_times_out(f: &Fixture) -> RequestId {
        let client = f.request_in_background(ControlRequest::Start {
            url_match: None,
            video: false,
            redact: true,
            follow: false,
        });
        let (_, id) = f.captured.wait_for_start();
        let reply = client.join().unwrap();
        assert!(
            matches!(&reply, ControlResponse::Error { message }
                if message.contains("in time") && message.ends_with("run `stepcast stop`")),
            "{reply:?}"
        );
        id
    }

    fn answering(id: RequestId, session: &str) -> FromExtension {
        let mut msg = session_start(session);
        if let FromExtension::SessionStart { request, .. } = &mut msg {
            *request = Some(id);
        }
        msg
    }

    #[test]
    fn a_start_answered_too_late_is_stopped() {
        let f = Fixture::new();
        let id = start_that_times_out(&f);
        f.extension_sends(answering(id, "late"));
        assert!(f.captured.messages().contains(&ToExtension::stop()));
        // It becomes the latest session: its report says why it is there.
        f.host.lock().unwrap().flush();
        let paths = f.host.lock().unwrap().paths.clone();
        let events = fs::read_to_string(paths.session("late").join("events.jsonl")).unwrap();
        assert!(
            events.contains("had given up") && events.contains("stopped it"),
            "{events}"
        );
    }

    #[test]
    fn a_start_answered_too_late_by_a_stuck_host_is_stopped_too() {
        let f = Fixture::new();
        let client = f.request_in_background(ControlRequest::Start {
            url_match: None,
            video: false,
            redact: true,
            follow: false,
        });
        let (_, id) = f.captured.wait_for_start();
        // The host is stuck from then on, past the start's own wait and the
        // grace it gives the lock to note the start it gave up on.
        let (release, holder) = hold_host_lock(&f.host, |_| {});
        let reply = client.join().unwrap();
        assert!(
            matches!(&reply, ControlResponse::Error { message } if message.contains("in time")),
            "{reply:?}"
        );
        release.send(()).unwrap();
        holder.join().unwrap();
        f.extension_sends(answering(id, "late"));
        assert!(f.captured.messages().contains(&ToExtension::stop()));
    }

    #[test]
    fn a_late_start_beside_another_recording_is_noted_instead() {
        let f = Fixture::new();
        f.extension_sends(session_start("mine"));
        let id = start_that_times_out(&f);
        f.extension_sends(answering(id, "late"));
        // `stop` would end the other recording too.
        assert!(!f.captured.messages().contains(&ToExtension::stop()));
        f.host.lock().unwrap().flush();
        let paths = f.host.lock().unwrap().paths.clone();
        let events = fs::read_to_string(paths.session("late").join("events.jsonl")).unwrap();
        assert!(events.contains("had given up"), "{events}");
    }

    #[test]
    fn a_reply_is_one_write() {
        struct Writes(usize);
        impl Write for Writes {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0 += 1;
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut writes = Writes(0);
        let reply = ControlResponse::Stopped {
            details: false,
            reports: vec!["/s/a/report.html".into()],
            failed: Vec::new(),
        };
        write_reply(&mut writes, &reply).unwrap();
        assert_eq!(writes.0, 1);
    }

    #[test]
    fn a_host_that_has_to_wait_for_the_socket_says_so() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("host.sock");
        let free = wait_for_ownership(&socket, || panic!("nobody owns it")).unwrap();
        let (told, waiting) = mpsc::channel();
        let second = thread::spawn(move || wait_for_ownership(&socket, || told.send(()).unwrap()).unwrap());
        // Told while the first still holds the lock, not after.
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!second.is_finished());
        drop(free);
        second.join().unwrap();
    }
}
