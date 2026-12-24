//! Runs the stepcast binary as Chrome does, as a native messaging host, and
//! plays the extension on its stdin and stdout and the CLI on its socket.

use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use stepcast::host::{control, framing};
use stepcast::protocol::{ControlRequest, ControlResponse, Record};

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

    /// Reads the next message the host sends to the extension.
    fn receive(&mut self) -> Value {
        framing::read(&mut self.stdout)
            .unwrap()
            .expect("the host closed stdout")
    }

    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    fn signal(&self, signal: libc::c_int) {
        let pid = libc::pid_t::try_from(self.child.id()).unwrap();
        // SAFETY: kill only takes a process ID and a signal number.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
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

fn records(dir: &Path) -> Vec<Record> {
    stepcast::host::store::read_records(dir).unwrap()
}

fn start_session(host: &mut Host, id: &str, marks: usize) {
    host.send(json!({"type": "hello", "version": "test"}));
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
    start_session(&mut host, "s1", 3);
    let socket = host.socket();
    wait_until("the socket is served", || socket.exists());

    let cli = thread::spawn(move || control::request(&socket, &ControlRequest::Stop).unwrap());
    assert_eq!(host.receive(), json!({"type": "stop"}));
    host.send(json!({"type": "session-end", "session": "s1", "t": 3.0, "reason": "stopped"}));

    let dir = host.path("sessions/s1");
    let reply = cli.join().unwrap();
    assert!(
        matches!(&reply, ControlResponse::Report { path, others, failed } if Path::new(path) == dir && others.is_empty() && failed.is_empty()),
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
        dir.display().to_string()
    );
    assert!(!host.socket().exists(), "the socket is removed on exit");
    assert!(matches!(records(&dir).last(), Some(Record::SessionEnd { reason, .. }) if reason == "stopped"));
}

#[test]
fn a_killed_host_has_already_written_its_events() {
    let mut host = Host::start();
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
    start_session(&mut host, "s1", 5);
    wait_for_marks(&host, "s1", 5);
    let socket = host.socket();
    wait_until("the socket is served", || socket.exists());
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
    host.stdout.read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty());
}
