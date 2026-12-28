//! Runs the stepcast binary as Chrome does, as a native messaging host, and
//! plays the extension on its stdin and stdout and the CLI on its socket.

use serde_json::{Value, json};
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use stepcast::host::{control, framing};
use stepcast::protocol::{ControlRequest, ControlResponse, PROTOCOL, Record};

/// The longest a read from the host may take. It answers at once, so one that
/// sends nothing is waiting for a message that will not come.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// The host's stdout up to a deadline: a read past it fails instead of hanging.
struct Deadline<'a> {
    stdout: &'a mut ChildStdout,
    until: Instant,
}

impl Read for Deadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.until.saturating_duration_since(Instant::now());
        let mut fd = libc::pollfd {
            fd: self.stdout.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = libc::c_int::try_from(left.as_millis()).unwrap_or(libc::c_int::MAX);
        // SAFETY: `fd` is the one pollfd the count names, and lives across the call.
        match unsafe { libc::poll(&mut fd, 1, millis) } {
            0 => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the host sent nothing in time",
            )),
            // An interrupted call is retried by the caller.
            -1 => Err(io::Error::last_os_error()),
            _ => self.stdout.read(buf),
        }
    }
}

struct Host {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    home: tempfile::TempDir,
}

impl Host {
    fn start() -> Self {
        let home = tempfile::tempdir().unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_stepcast"))
            .arg("chrome-extension://x/")
            .env("STEPCAST_HOME", home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        Self {
            child,
            stdin,
            stdout,
            home,
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.home.path().join(rel)
    }

    fn socket(&self) -> PathBuf {
        self.path("host.sock")
    }

    /// Plays the extension: sends one message to the host.
    fn send(&mut self, msg: Value) {
        // Framed by hand: `framing::write` refuses the large messages the extension may send.
        let body = serde_json::to_vec(&msg).unwrap();
        let mut frame = u32::try_from(body.len()).unwrap().to_le_bytes().to_vec();
        frame.extend(body);
        self.stdin.as_mut().unwrap().write_all(&frame).unwrap();
    }

    fn stdout_within(&mut self, timeout: Duration) -> Deadline<'_> {
        Deadline {
            stdout: &mut self.stdout,
            until: Instant::now() + timeout,
        }
    }

    /// Reads the next message the host sends to the extension.
    fn receive(&mut self) -> Value {
        let read = framing::read(&mut self.stdout_within(READ_TIMEOUT));
        read.unwrap_or_else(|err| panic!("reading from the host: {err:#}\nhost.log:\n{}", self.log()))
            .expect("the host closed stdout")
    }

    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    fn signal(&self, signal: libc::c_int) {
        assert!(self.try_signal(signal), "the host is gone");
    }

    /// Sends `signal`; whether the host was still there to get it.
    fn try_signal(&self, signal: libc::c_int) -> bool {
        let pid = libc::pid_t::try_from(self.child.id()).unwrap();
        // SAFETY: kill only takes a process ID and a signal number.
        unsafe { libc::kill(pid, signal) == 0 }
    }

    fn wait_for_exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "the host did not exit");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn log(&self) -> String {
        fs::read_to_string(self.path("host.log")).unwrap_or_default()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// Whether a host accepts connections on `socket`. Its file is not enough: it
/// appears when the socket is bound, and a connection is refused until the
/// socket listens. The host ignores a connection that sends nothing.
fn serving(socket: &Path) -> bool {
    UnixStream::connect(socket).is_ok()
}

fn wait_until_served(socket: &Path) {
    wait_until("the socket is served", || serving(socket));
}

fn records(dir: &Path) -> Vec<Record> {
    stepcast::host::store::read_records(dir).unwrap()
}

/// Says hello as the extension does, and reads the host's answer.
fn say_hello(host: &mut Host) {
    host.send(json!({"type": "hello", "version": "test", "protocol": PROTOCOL, "requests": true}));
    assert_eq!(
        host.receive(),
        json!({"type": "hello", "protocol": PROTOCOL, "version": env!("CARGO_PKG_VERSION")})
    );
}

fn start_session(host: &mut Host, id: &str, marks: usize) {
    host.send(json!({"type": "session-start", "session": id, "t": 1.0, "url": "https://app.test/"}));
    for i in 0..marks {
        host.send(json!({"type": "mark", "session": id, "t": 2.0, "text": format!("note {i}")}));
    }
}

/// Waits until every mark sent so far is on disk, while the session is still open.
fn wait_for_marks(host: &Host, id: &str, marks: usize) {
    let dir = host.path(&format!("sessions/{id}"));
    wait_until("the marks are on disk", || {
        dir.join("events.jsonl").exists() && records(&dir).len() == 1 + marks
    });
}

#[test]
fn a_recording_stopped_from_the_cli_is_saved_and_the_host_exits_cleanly() {
    let mut host = Host::start();
    say_hello(&mut host);
    start_session(&mut host, "s1", 3);
    let socket = host.socket();
    wait_until_served(&socket);

    let cli = thread::spawn(move || control::request(&socket, &ControlRequest::stop()).unwrap());
    assert_eq!(host.receive(), json!({"type": "stop"}));
    host.send(json!({"type": "session-end", "session": "s1", "t": 3.0, "reason": "stopped"}));

    let dir = host.path("sessions/s1");
    let reply = cli.join().unwrap();
    assert!(
        matches!(&reply, ControlResponse::Stopped { reports, failed, .. } if reports.len() == 1 && Path::new(&reports[0]) == dir.join("report.html") && failed.is_empty()),
        "{reply:?}"
    );
    let told = host.receive();
    assert_eq!(told["type"], "report");
    assert_eq!(told["session"], "s1");

    host.close_stdin();
    assert_eq!(host.wait_for_exit().code(), Some(0));
    assert!(dir.join("meta.json").exists());
    assert_eq!(
        fs::read_to_string(host.path("latest")).unwrap(),
        dir.display().to_string(),
        "`latest` names the session folder; readers add report.html"
    );
    assert!(!host.socket().exists(), "the socket is removed on exit");
    assert!(matches!(records(&dir).last(), Some(Record::SessionEnd { reason, .. }) if reason == "stopped"));
}

#[test]
fn a_socket_file_nobody_listens_on_is_not_served_yet() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("host.sock");
    // Bound and not listening, as the host's is between its bind and its listen:
    // the file is there, and a connection is refused. A datagram socket stays
    // so, where a listener dropped here could live on in a host another test
    // is starting.
    let _bound = UnixDatagram::bind(&socket).unwrap();
    assert!(socket.exists());
    assert!(!serving(&socket));
}

#[test]
fn a_read_from_a_silent_host_fails_at_its_deadline() {
    let mut host = Host::start();
    let err = framing::read::<Value>(&mut host.stdout_within(Duration::from_millis(100))).unwrap_err();
    assert!(
        format!("{err:#}").contains("the host sent nothing in time"),
        "{err:#}"
    );
}

#[test]
fn a_killed_host_has_already_written_its_events() {
    let mut host = Host::start();
    say_hello(&mut host);
    start_session(&mut host, "s1", 50);
    wait_for_marks(&host, "s1", 50);
    host.signal(libc::SIGKILL);
    host.wait_for_exit();
    let dir = host.path("sessions/s1");
    assert_eq!(records(&dir).len(), 51);
    assert!(!dir.join("meta.json").exists());
}

#[test]
fn sigterm_saves_open_sessions() {
    let mut host = Host::start();
    say_hello(&mut host);
    start_session(&mut host, "s1", 5);
    wait_for_marks(&host, "s1", 5);
    let socket = host.socket();
    wait_until_served(&socket);
    host.signal(libc::SIGTERM);
    assert_eq!(host.wait_for_exit().code(), Some(128 + libc::SIGTERM));

    let dir = host.path("sessions/s1");
    assert!(dir.join("meta.json").exists());
    assert!(matches!(
        records(&dir).last(),
        Some(Record::SessionEnd { reason, .. }) if reason == "the host received SIGTERM"
    ));
    assert_eq!(
        fs::read_to_string(host.path("latest")).unwrap(),
        dir.display().to_string()
    );
    assert!(!host.socket().exists());
}

#[test]
fn an_extension_error_cannot_forge_or_flood_log_lines() {
    let mut host = Host::start();
    let forged = format!(
        "line one\n1766000000 [999] host started FORGED\n{}",
        "y".repeat(3_000_000)
    );
    host.send(json!({"type": "error", "error": forged}));
    host.close_stdin();
    host.wait_for_exit();
    let log = host.log();
    assert!(log.len() < 2000, "{} bytes of log", log.len());
    assert!(log.lines().all(|line| !line.starts_with("1766000000")), "{log}");
    assert!(log.contains("extension error: \"line one\\n"), "{log}");
    // Nothing is left to read: the host wrote nothing to the extension.
    let mut rest = Vec::new();
    host.stdout_within(READ_TIMEOUT).read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty());
}

#[test]
fn sigint_saves_open_sessions_and_exits_with_its_status() {
    let mut host = Host::start();
    say_hello(&mut host);
    start_session(&mut host, "s1", 2);
    wait_for_marks(&host, "s1", 2);
    host.signal(libc::SIGINT);
    assert_eq!(host.wait_for_exit().code(), Some(128 + libc::SIGINT));
    let dir = host.path("sessions/s1");
    assert!(dir.join("meta.json").exists());
    assert!(matches!(
        records(&dir).last(),
        Some(Record::SessionEnd { reason, .. }) if reason == "the host received SIGINT"
    ));
}

#[test]
fn a_browser_that_stops_reading_does_not_keep_the_host_from_saving_and_exiting() {
    let mut host = Host::start();
    say_hello(&mut host);
    start_session(&mut host, "s1", 0);
    start_session(&mut host, "s2", 1);
    wait_for_marks(&host, "s2", 1);
    let socket = host.socket();
    wait_until_served(&socket);
    // Nobody reads the host's stdout: marks fill the pipe, and their writes block.
    for _ in 0..8 {
        let socket = socket.clone();
        thread::spawn(move || {
            let mark = ControlRequest::Mark {
                text: "x".repeat(60_000),
            };
            let _ = control::request(&socket, &mark);
        });
    }
    thread::sleep(Duration::from_millis(300));
    // Telling the extension about s1's report blocks too, but not the host lock.
    host.send(json!({"type": "session-end", "session": "s1", "t": 3.0}));
    let s1 = host.path("sessions/s1");
    wait_until("s1 is saved", || s1.join("meta.json").exists());
    thread::sleep(Duration::from_millis(100));

    let begun = Instant::now();
    host.signal(libc::SIGTERM);
    assert_eq!(host.wait_for_exit().code(), Some(128 + libc::SIGTERM));
    assert!(begun.elapsed() < Duration::from_secs(5), "{:?}", begun.elapsed());
    let s2 = host.path("sessions/s2");
    assert!(s2.join("meta.json").exists());
    assert_eq!(
        fs::read_to_string(host.path("latest")).unwrap(),
        s2.display().to_string()
    );
}

#[test]
fn closing_the_connection_and_a_stop_signal_together_exit_once() {
    for delay in [0, 1, 10] {
        let mut host = Host::start();
        say_hello(&mut host);
        start_session(&mut host, "s1", 1);
        wait_for_marks(&host, "s1", 1);
        host.close_stdin();
        thread::sleep(Duration::from_millis(delay));
        host.try_signal(libc::SIGTERM);
        let code = host.wait_for_exit().code();
        assert!(
            matches!(code, Some(0) | Some(143)),
            "delay {delay} ms: exit {code:?}"
        );
        assert!(host.path("sessions/s1/meta.json").exists(), "delay {delay} ms");
        assert!(!host.socket().exists(), "delay {delay} ms");
    }
}

#[test]
fn an_out_of_date_extension_is_logged_and_stepcast_start_refuses_it() {
    let mut host = Host::start();
    // The hello of extension 0.1.0, from before the protocol.
    host.send(json!({"type": "hello", "version": "0.1.0", "requests": true}));
    let socket = host.socket();
    wait_until_served(&socket);
    let start = Command::new(env!("CARGO_BIN_EXE_stepcast"))
        .arg("start")
        .env("STEPCAST_HOME", host.path(""))
        .output()
        .unwrap();
    assert_eq!(start.status.code(), Some(1));
    let stderr = String::from_utf8(start.stderr).unwrap();
    assert!(
        stderr.starts_with(
            "stepcast: the stepcast extension in the browser is out of date \
             (extension \"0.1.0\", protocol 1; this stepcast app needs protocol "
        ) && stderr.contains("open chrome://extensions and click Reload on stepcast")
            && stderr.contains("the folder Chrome loads stepcast from is older than this app"),
        "{stderr}"
    );
    let log = host.log();
    assert!(
        log.contains("extension \"0.1.0\" (no protocol) connected"),
        "{log}"
    );
    assert!(
        log.contains(
            "error: the stepcast extension in the browser is out of date (extension \"0.1.0\", protocol 1;"
        ),
        "{log}"
    );
    host.close_stdin();
    host.wait_for_exit();
    // Nothing went to the extension: no hello it would not know, and no start.
    let mut rest = Vec::new();
    host.stdout_within(READ_TIMEOUT).read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty());
}
