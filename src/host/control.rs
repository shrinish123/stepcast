//! The control socket: how the CLI (and agents through it) start, mark and
//! stop recordings in a running host. One JSON request line per connection,
//! one JSON response line back. The socket is readable only by its owner.

use super::{Host, Outbox, send};
use crate::protocol::{ControlRequest, ControlResponse, ToExtension};
use anyhow::{Context, Result, bail};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long `stop` waits for the extension to finish the session.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REQUEST: u64 = 64 * 1024;

/// Removes the socket file when the host exits.
pub struct ControlServer {
    path: PathBuf,
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Starts listening on `path` in a background thread.
pub fn serve(path: &Path, host: Arc<Mutex<Host>>, outbox: Outbox) -> Result<ControlServer> {
    if UnixStream::connect(path).is_ok() {
        bail!("another stepcast host is already listening on {}", path.display());
    }
    let _ = fs::remove_file(path);
    let listener = UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let host = host.clone();
            let outbox = outbox.clone();
            std::thread::spawn(move || {
                let _ = handle(conn, &host, &outbox);
            });
        }
    });
    Ok(ControlServer {
        path: path.to_path_buf(),
    })
}

fn handle(conn: UnixStream, host: &Arc<Mutex<Host>>, outbox: &Outbox) -> Result<()> {
    let mut line = String::new();
    BufReader::new((&conn).take(MAX_REQUEST)).read_line(&mut line)?;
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

fn respond(request: ControlRequest, host: &Arc<Mutex<Host>>, outbox: &Outbox) -> ControlResponse {
    let result = match request {
        ControlRequest::Start { url_match } => {
            send(outbox, &ToExtension::Start { url_match }).map(|_| ControlResponse::Ok)
        }
        ControlRequest::Mark { text } => {
            send(outbox, &ToExtension::Mark { text }).map(|_| ControlResponse::Ok)
        }
        ControlRequest::Stop => stop(host, outbox),
    };
    result.unwrap_or_else(|err| ControlResponse::Error {
        message: format!("{err:#}"),
    })
}

fn stop(host: &Arc<Mutex<Host>>, outbox: &Outbox) -> Result<ControlResponse> {
    let (reply, report) = mpsc::channel();
    {
        let mut host = host.lock().map_err(|_| anyhow::anyhow!("host lock poisoned"))?;
        if !host.is_recording() {
            bail!("nothing is being recorded");
        }
        host.wait_for_report(reply);
    }
    send(outbox, &ToExtension::Stop)?;
    report
        .recv_timeout(STOP_TIMEOUT)
        .context("the extension did not finish the recording in time")
}

/// Sends one request to the running host and returns its reply.
pub fn request(socket: &Path, request: &ControlRequest) -> Result<ControlResponse> {
    let mut conn = UnixStream::connect(socket).context(
        "stepcast is not running: open Chrome with the stepcast extension (run `stepcast install` once first)",
    )?;
    serde_json::to_writer(&mut conn, request)?;
    conn.write_all(b"\n")?;
    let mut line = String::new();
    BufReader::new(conn).read_line(&mut line)?;
    serde_json::from_str(line.trim()).context("reading the host's reply")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::framing;
    use crate::paths::Paths;
    use crate::protocol::FromExtension;
    use std::io::Cursor;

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
    }

    fn setup() -> (
        tempfile::TempDir,
        Arc<Mutex<Host>>,
        Captured,
        Outbox,
        ControlServer,
        PathBuf,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        fs::create_dir_all(paths.sessions()).unwrap();
        let host = Arc::new(Mutex::new(Host::new(paths.clone())));
        let captured = Captured::default();
        let outbox: Outbox = Arc::new(Mutex::new(captured.clone()));
        let socket = paths.control_socket();
        let server = serve(&socket, host.clone(), outbox.clone()).unwrap();
        (tmp, host, captured, outbox, server, socket)
    }

    #[test]
    fn start_and_mark_are_forwarded() {
        let (_tmp, _host, captured, _outbox, _server, socket) = setup();
        let reply = request(
            &socket,
            &ControlRequest::Start {
                url_match: Some("app".into()),
            },
        )
        .unwrap();
        assert_eq!(reply, ControlResponse::Ok);
        let reply = request(
            &socket,
            &ControlRequest::Mark {
                text: "step one".into(),
            },
        )
        .unwrap();
        assert_eq!(reply, ControlResponse::Ok);
        assert_eq!(
            captured.messages(),
            vec![
                ToExtension::Start {
                    url_match: Some("app".into())
                },
                ToExtension::Mark {
                    text: "step one".into()
                },
            ]
        );
    }

    #[test]
    fn stop_without_recording_is_an_error() {
        let (_tmp, _host, _captured, _outbox, _server, socket) = setup();
        let reply = request(&socket, &ControlRequest::Stop).unwrap();
        assert!(matches!(reply, ControlResponse::Error { message } if message.contains("nothing")));
    }

    #[test]
    fn stop_replies_once_the_session_ends() {
        let (_tmp, host, captured, outbox, _server, socket) = setup();
        let start = FromExtension::SessionStart {
            session: "s1".into(),
            t: 1.0,
            url: "https://app.test".into(),
            title: String::new(),
        };
        host.lock().unwrap().on_extension_message(start, &outbox).unwrap();

        let client = std::thread::spawn(move || request(&socket, &ControlRequest::Stop).unwrap());
        // Wait until the host has forwarded Stop, then let the extension end the session.
        while !captured.messages().contains(&ToExtension::Stop) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let end = FromExtension::SessionEnd {
            session: "s1".into(),
            t: 2.0,
            reason: "stopped".into(),
        };
        host.lock().unwrap().on_extension_message(end, &outbox).unwrap();

        let reply = client.join().unwrap();
        assert!(matches!(reply, ControlResponse::Report { path } if path.ends_with("s1")));
        assert!(
            captured
                .messages()
                .iter()
                .any(|m| matches!(m, ToExtension::Report { session, .. } if session == "s1"))
        );
    }

    #[test]
    fn second_server_on_same_socket_is_refused() {
        let (_tmp, host, _captured, outbox, _server, socket) = setup();
        assert!(serve(&socket, host, outbox).is_err());
    }
}
