//! The control socket: how the CLI (and agents through it) start, mark and
//! stop recordings in a running host. One JSON request line per connection,
//! one JSON response line back.
//!
//! The socket lives in the data folder, which only its owner can open, and is
//! itself readable only by its owner. Each Chrome profile with the extension
//! runs its own host; one of them holds the socket at a time, and the others
//! keep trying so the CLI can reach one of them when the first exits.

use super::{Host, Outbox, lock, log, send};
use crate::protocol::{ControlRequest, ControlResponse, ToExtension};
use anyhow::{Context, Result, bail};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// How long `start` waits for the extension to begin recording.
const START_TIMEOUT: Duration = Duration::from_secs(15);
/// How long `stop` waits for the extension to finish the session.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the CLI waits for any reply; longer than the host's own waits.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(45);
/// How long the host waits for a client to send its request or read the reply.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REQUEST: u64 = 64 * 1024;

/// A listening control socket. Dropping it removes the socket file, unless
/// another host has replaced it since.
pub struct ControlServer {
    path: PathBuf,
    socket: Option<FileId>,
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

/// Starts listening on `path` in a background thread. Fails when another
/// host is listening there; a socket left behind by a host that exited is replaced.
pub fn serve(path: &Path, host: Arc<Mutex<Host>>, outbox: Outbox) -> Result<ControlServer> {
    if UnixStream::connect(path).is_ok() {
        bail!("another stepcast host is already listening on {}", path.display());
    }
    match fs::symlink_metadata(path) {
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
    };
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let host = host.clone();
            let outbox = outbox.clone();
            thread::spawn(move || {
                if let Err(err) = handle(conn, &host, &outbox) {
                    log::info(&format!("control connection: {err:#}"));
                }
            });
        }
    });
    Ok(server)
}

/// Holds the control socket for as long as it lives, taking it as soon as it is free.
pub struct ControlSlot {
    state: Arc<Mutex<SlotState>>,
}

#[derive(Default)]
struct SlotState {
    server: Option<ControlServer>,
    closed: bool,
}

impl ControlSlot {
    /// Whether this host holds the socket now.
    pub fn is_serving(&self) -> bool {
        self.state.lock().is_ok_and(|state| state.server.is_some())
    }
}

impl Drop for ControlSlot {
    fn drop(&mut self) {
        // Under the lock, so the retry thread cannot bind after this.
        if let Ok(mut state) = self.state.lock() {
            state.closed = true;
            state.server = None;
        }
    }
}

/// Serves the control socket at `path`, trying again every `retry` while
/// another host (another Chrome profile, or one still exiting) holds it.
pub fn serve_when_free(
    path: PathBuf,
    host: Arc<Mutex<Host>>,
    outbox: Outbox,
    retry: Duration,
) -> ControlSlot {
    let state = Arc::new(Mutex::new(SlotState::default()));
    let slot = ControlSlot { state: state.clone() };
    thread::spawn(move || {
        let mut told = false;
        loop {
            {
                let Ok(mut state) = state.lock() else { return };
                if state.closed {
                    return;
                }
                match serve(&path, host.clone(), outbox.clone()) {
                    Ok(server) => {
                        log::info(&format!("control socket ready at {}", path.display()));
                        state.server = Some(server);
                        return;
                    }
                    Err(err) if !told => {
                        log::info(&format!("control socket unavailable, will retry: {err:#}"));
                        told = true;
                    }
                    Err(_) => {}
                }
            }
            thread::sleep(retry);
        }
    });
    slot
}

fn handle(conn: UnixStream, host: &Mutex<Host>, outbox: &Outbox) -> Result<()> {
    conn.set_read_timeout(Some(CONNECTION_TIMEOUT))?;
    conn.set_write_timeout(Some(CONNECTION_TIMEOUT))?;
    let mut line = String::new();
    BufReader::new((&conn).take(MAX_REQUEST)).read_line(&mut line)?;
    if line.is_empty() {
        // A connection opened only to see whether a host is listening.
        return Ok(());
    }
    let response = match serde_json::from_str::<ControlRequest>(line.trim()) {
        Ok(request) => respond(request, host, outbox),
        Err(err) => ControlResponse::Error {
            message: format!("bad request: {err}"),
        },
    };
    let mut conn = conn;
    serde_json::to_writer(&mut conn, &response)?;
    conn.write_all(b"\n")?;
    Ok(())
}

fn respond(request: ControlRequest, host: &Mutex<Host>, outbox: &Outbox) -> ControlResponse {
    let result = match request {
        ControlRequest::Start { url_match } => send_and_wait(
            host,
            outbox,
            &ToExtension::Start { url_match },
            |host, reply| {
                host.wait_for_start(reply);
                Ok(())
            },
            START_TIMEOUT,
            "the extension did not start recording in time",
        ),
        ControlRequest::Mark { text } => mark(host, outbox, text),
        ControlRequest::Stop => send_and_wait(
            host,
            outbox,
            &ToExtension::Stop,
            |host, reply| {
                ensure_recording(host)?;
                host.wait_for_report(reply);
                Ok(())
            },
            STOP_TIMEOUT,
            "the extension did not finish the recording in time",
        ),
    };
    result.unwrap_or_else(|err| ControlResponse::Error {
        message: format!("{err:#}"),
    })
}

fn ensure_recording(host: &Host) -> Result<()> {
    if !host.is_recording() {
        bail!("nothing is being recorded");
    }
    Ok(())
}

fn mark(host: &Mutex<Host>, outbox: &Outbox, text: String) -> Result<ControlResponse> {
    ensure_recording(&*lock(host, "host")?)?;
    send(outbox, &ToExtension::Mark { text })?;
    Ok(ControlResponse::Ok)
}

/// Registers a waiting request with the host, sends `command` to the
/// extension and waits up to `timeout` for the answer. The host lock is
/// released before the command is sent, so the answer can arrive.
fn send_and_wait(
    host: &Mutex<Host>,
    outbox: &Outbox,
    command: &ToExtension,
    register: impl FnOnce(&mut Host, Sender<ControlResponse>) -> Result<()>,
    timeout: Duration,
    too_late: &str,
) -> Result<ControlResponse> {
    let (reply, answer) = mpsc::channel();
    register(&mut *lock(host, "host")?, reply)?;
    send(outbox, command)?;
    match answer.recv_timeout(timeout) {
        Ok(response) => Ok(response),
        Err(RecvTimeoutError::Timeout) => bail!("{too_late}"),
        Err(RecvTimeoutError::Disconnected) => bail!("the host stopped waiting for the extension"),
    }
}

/// Sends one request to the running host and returns its reply.
pub fn request(socket: &Path, request: &ControlRequest) -> Result<ControlResponse> {
    let mut conn = UnixStream::connect(socket).context(
        "stepcast is not running: open Chrome with the stepcast extension (run `stepcast install` once first)",
    )?;
    conn.set_read_timeout(Some(CLIENT_TIMEOUT))?;
    conn.set_write_timeout(Some(CONNECTION_TIMEOUT))?;
    serde_json::to_writer(&mut conn, request)?;
    conn.write_all(b"\n")?;
    let mut line = String::new();
    BufReader::new(conn)
        .read_line(&mut line)
        .context("waiting for the host's reply")?;
    if line.is_empty() {
        bail!("the host closed the connection without replying");
    }
    serde_json::from_str(line.trim()).context("reading the host's reply")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::framing;
    use crate::paths::Paths;
    use crate::protocol::FromExtension;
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
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let paths = Paths::new(tmp.path());
            fs::create_dir_all(paths.sessions()).unwrap();
            let host = Arc::new(Mutex::new(Host::new(paths.clone())));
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
            session: id.into(),
            t: 1.0,
            url: "https://app.test".into(),
            title: String::new(),
        }
    }

    #[test]
    fn start_replies_once_the_extension_starts_recording() {
        let f = Fixture::new();
        let start = ToExtension::Start {
            url_match: Some("app".into()),
        };
        let client = f.request_in_background(ControlRequest::Start {
            url_match: Some("app".into()),
        });
        f.captured.wait_for(&start);
        f.extension_sends(session_start("s1"));
        assert_eq!(client.join().unwrap(), ControlResponse::Ok);
    }

    #[test]
    fn start_relays_the_extension_error() {
        let f = Fixture::new();
        let client = f.request_in_background(ControlRequest::Start { url_match: None });
        f.captured.wait_for(&ToExtension::Start { url_match: None });
        f.extension_sends(FromExtension::Error {
            error: "no tab to record".into(),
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
        assert_eq!(reply, ControlResponse::Ok);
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
        let reply = request(&f.socket, &ControlRequest::Stop).unwrap();
        assert!(matches!(reply, ControlResponse::Error { message } if message.contains("nothing")));
    }

    #[test]
    fn stop_replies_once_the_session_ends() {
        let f = Fixture::new();
        f.extension_sends(session_start("s1"));
        let client = f.request_in_background(ControlRequest::Stop);
        f.captured.wait_for(&ToExtension::Stop);
        f.extension_sends(FromExtension::SessionEnd {
            session: "s1".into(),
            t: 2.0,
            reason: "stopped".into(),
        });

        let reply = client.join().unwrap();
        assert!(matches!(reply, ControlResponse::Report { path } if path.ends_with("s1")));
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
        let _second = serve(&path, f.host.clone(), f.outbox.clone()).unwrap();
        drop(first);
        assert!(path.exists());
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
        let reply = request(&path, &ControlRequest::Stop).unwrap();
        assert!(matches!(reply, ControlResponse::Error { .. }));

        drop(slot);
        assert!(!path.exists());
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
        assert!(request(&path, &ControlRequest::Stop).is_err());
        server.join().unwrap();
    }
}
