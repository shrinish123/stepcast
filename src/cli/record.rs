//! `start`, `mark` and `stop`: requests to the running native host over its
//! control socket.

use crate::host::control;
use crate::protocol::{ControlRequest, ControlResponse};
use crate::report::REPORT_FILE;
use anyhow::{Result, anyhow, bail};
use std::path::Path;

/// Asks the extension to record the first tab whose URL contains `url_match`,
/// or the active tab.
pub fn start(socket: &Path, url_match: Option<String>) -> Result<()> {
    expect_ok(control::request(socket, &ControlRequest::Start { url_match })?)
}

/// Adds a note to the current recording. The words are joined with spaces.
pub fn mark(socket: &Path, words: &[String]) -> Result<()> {
    let text = note(words)?;
    expect_ok(control::request(socket, &ControlRequest::Mark { text })?)
}

/// Stops recording and returns the report paths the host built: one per
/// recorded tab, oldest first, so the newest report is last. When no session
/// that ended has a report (each was saved, but its build failed or the host
/// exited first), the host answers with an error naming each, with the
/// `stepcast report` command that builds it; that is this command's error.
pub fn stop(socket: &Path) -> Result<Stopped> {
    expect_report(control::request(socket, &ControlRequest::Stop)?)
}

/// What `stop` saved: report paths, oldest first, and sessions whose report
/// could not be built (each with the reason). The host lists sessions saved
/// without a report in `failed`; a session folder in place of a report path
/// is still taken as one, so a folder is never printed as a report.
#[derive(Debug, PartialEq, Eq)]
pub struct Stopped {
    pub reports: Vec<String>,
    pub failed: Vec<String>,
}

fn note(words: &[String]) -> Result<String> {
    let text = words.join(" ");
    let text = text.trim();
    if text.is_empty() {
        bail!("the note is empty");
    }
    Ok(text.to_owned())
}

fn expect_ok(response: ControlResponse) -> Result<()> {
    match response {
        ControlResponse::Ok => Ok(()),
        other => Err(unexpected(other)),
    }
}

fn expect_report(response: ControlResponse) -> Result<Stopped> {
    match response {
        // `others` are the reports of other tabs that ended while stop waited, oldest first.
        ControlResponse::Report {
            path,
            mut others,
            failed,
            ..
        } => {
            others.push(path);
            let (reports, folders): (Vec<_>, Vec<_>) = others.into_iter().partition(|p| is_report(p));
            let mut failed = failed;
            failed.extend(folders.iter().map(|dir| saved_without_report(dir)));
            Ok(Stopped { reports, failed })
        }
        other => Err(unexpected(other)),
    }
}

/// Whether `path` is a built report, not a session folder.
fn is_report(path: &str) -> bool {
    let path = Path::new(path);
    path.file_name().is_some_and(|name| name == REPORT_FILE) && !path.is_dir()
}

fn saved_without_report(dir: &str) -> String {
    let name = Path::new(dir)
        .file_name()
        .map_or_else(|| dir.to_owned(), |n| n.to_string_lossy().into_owned());
    format!(
        "session {name} was saved in {dir}, but the browser closed before its report was built; \
         run `stepcast report {name}`"
    )
}

fn unexpected(response: ControlResponse) -> anyhow::Error {
    match response {
        ControlResponse::Error { message } => anyhow!(message),
        other => anyhow!("unexpected reply from the host: {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    /// A host stand-in that answers one request with `reply` and returns the request.
    fn fake_host(
        reply: ControlResponse,
    ) -> (
        tempfile::TempDir,
        std::path::PathBuf,
        std::thread::JoinHandle<String>,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("host.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let handle = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&conn).read_line(&mut line).unwrap();
            serde_json::to_writer(&mut conn, &reply).unwrap();
            conn.write_all(b"\n").unwrap();
            line
        });
        (tmp, socket, handle)
    }

    /// A `report` reply, built from JSON so the tests keep compiling when the
    /// reply gains fields.
    fn report_reply(path: &str, others: &[&str]) -> ControlResponse {
        serde_json::from_value(serde_json::json!({ "type": "report", "path": path, "others": others }))
            .unwrap()
    }

    #[test]
    fn stop_returns_failed_sessions_beside_the_reports() {
        let reply = serde_json::from_value(serde_json::json!({
            "type": "report", "path": "/s/a/report.html",
            "failed": ["session b was saved in /s/b, but its report could not be built: disk full"]
        }))
        .unwrap();
        let (_tmp, socket, _host) = fake_host(reply);
        let stopped = stop(&socket).unwrap();
        assert_eq!(stopped.reports, ["/s/a/report.html"]);
        assert_eq!(stopped.failed.len(), 1);
    }

    #[test]
    fn session_folders_in_a_stop_reply_are_not_reports() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("2026-12-24T10-00-00-000-t2");
        std::fs::create_dir_all(&folder).unwrap();
        let folder = folder.to_str().unwrap();
        let stopped = expect_report(report_reply(folder, &["/s/a/report.html", "/s/b"])).unwrap();
        assert_eq!(stopped.reports, ["/s/a/report.html"]);
        assert_eq!(
            stopped.failed,
            [
                "session b was saved in /s/b, but the browser closed before its report was built; \
                 run `stepcast report b`"
                    .to_owned(),
                format!(
                    "session 2026-12-24T10-00-00-000-t2 was saved in {folder}, but the browser \
                     closed before its report was built; run `stepcast report 2026-12-24T10-00-00-000-t2`"
                ),
            ]
        );
    }

    fn sent(handle: std::thread::JoinHandle<String>) -> ControlRequest {
        serde_json::from_str(handle.join().unwrap().trim()).unwrap()
    }

    #[test]
    fn start_sends_the_match() {
        let (_tmp, socket, host) = fake_host(ControlResponse::Ok);
        start(&socket, Some("localhost:3000".into())).unwrap();
        assert_eq!(
            sent(host),
            ControlRequest::Start {
                url_match: Some("localhost:3000".into())
            }
        );
    }

    #[test]
    fn mark_joins_the_words() {
        let (_tmp, socket, host) = fake_host(ControlResponse::Ok);
        mark(&socket, &["Submitted".into(), "the".into(), "form".into()]).unwrap();
        assert_eq!(
            sent(host),
            ControlRequest::Mark {
                text: "Submitted the form".into()
            }
        );
    }

    #[test]
    fn blank_notes_are_refused_before_reaching_the_host() {
        let missing = Path::new("/nonexistent/host.sock");
        for words in [vec![], vec![String::new()], vec!["  ".into(), "\t".into()]] {
            let err = mark(missing, &words).unwrap_err();
            assert_eq!(err.to_string(), "the note is empty", "{words:?}");
        }
    }

    #[test]
    fn stop_returns_the_report_path() {
        let (_tmp, socket, host) = fake_host(report_reply("/home/me/.stepcast/sessions/s1/report.html", &[]));
        assert_eq!(
            stop(&socket).unwrap().reports,
            ["/home/me/.stepcast/sessions/s1/report.html"]
        );
        assert_eq!(sent(host), ControlRequest::Stop);
    }

    #[test]
    fn stop_returns_every_tab_report_newest_last() {
        let (_tmp, socket, _host) = fake_host(report_reply("/s/b/report.html", &["/s/a/report.html"]));
        assert_eq!(
            stop(&socket).unwrap().reports,
            ["/s/a/report.html", "/s/b/report.html"]
        );
    }

    #[test]
    fn host_errors_become_command_errors() {
        let (_tmp, socket, _host) = fake_host(ControlResponse::Error {
            message: "nothing is being recorded".into(),
        });
        assert_eq!(
            stop(&socket).unwrap_err().to_string(),
            "nothing is being recorded"
        );
    }

    #[test]
    fn sessions_saved_without_any_report_are_the_stop_error() {
        // What the host answers when the browser closed before any report was built.
        let message = "session a was saved in /s/a, but the host exited before building its report \
                       (the browser closed the connection); build it with `stepcast report a`; \
                       session b was saved in /s/b, but its report could not be built: disk full; \
                       rebuild it with `stepcast report b`";
        let (_tmp, socket, _host) = fake_host(ControlResponse::Error {
            message: message.into(),
        });
        assert_eq!(stop(&socket).unwrap_err().to_string(), message);
    }

    #[test]
    fn unexpected_replies_are_errors() {
        assert!(expect_report(ControlResponse::Ok).is_err());
        let err = expect_ok(report_reply("x", &[])).unwrap_err();
        assert!(err.to_string().contains("unexpected reply"), "{err}");
    }

    #[test]
    fn a_missing_host_says_how_to_start_it() {
        let tmp = tempfile::tempdir().unwrap();
        let err = stop(&tmp.path().join("host.sock")).unwrap_err();
        assert!(err.to_string().contains("not running"), "{err}");
    }
}
