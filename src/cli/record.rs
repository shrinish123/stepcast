//! `start`, `mark` and `stop`: requests to the running native host over its
//! control socket.

use crate::host::control;
use crate::host::store::{MAX_DETAILS_DESCRIPTION_SENT, MAX_DETAILS_TITLE_SENT, cut_between_words};
use crate::protocol::{ControlRequest, ControlResponse, FailedSession};
use crate::report::REPORT_FILE;
use anyhow::{Result, anyhow, bail};
use std::path::Path;

/// What a `start` began.
#[derive(Debug, PartialEq, Eq)]
pub struct Started {
    /// What the recording will lack, said for people (screenshots or video
    /// Chrome will not allow), empty when nothing; an older host says
    /// nothing either way.
    pub limits: Vec<String>,
    /// Whether the recording is redacted: true unless the host says it
    /// started with redaction off (a host older than that setting never does).
    pub redacted: bool,
}

/// Asks the extension to record the first tab whose URL contains `url_match`,
/// or the active tab, to film it when `video` is set, and to record it with
/// redaction off when `redact` is not, and to follow the tabs it opens into
/// the same recording when `follow` is set.
pub fn start(
    socket: &Path,
    url_match: Option<String>,
    video: bool,
    redact: bool,
    follow: bool,
) -> Result<Started> {
    let request = ControlRequest::Start {
        url_match,
        video,
        redact,
        follow,
    };
    match control::request(socket, &request)? {
        ControlResponse::Ok { limits, redacted } => Ok(Started { limits, redacted }),
        other => Err(unexpected(other)),
    }
}

/// Adds a note to the current recording. The words are joined with spaces.
pub fn mark(socket: &Path, words: &[String]) -> Result<()> {
    let text = note(words)?;
    expect_ok(control::request(socket, &ControlRequest::Mark { text })?)
}

/// Stops recording and returns what the host saved: the report paths, one
/// per recorded tab, oldest first, so the newest report is last, and the
/// sessions that ended without a report. The host's error (nothing is being
/// recorded, a timeout, the extension gone) is this command's error.
///
/// `title` and `description`, either of which may be empty, are saved in
/// every session it stops, for its report.
pub fn stop(socket: &Path, title: &str, description: &str) -> Result<Stopped> {
    // Cut to what the host takes in, which it redacts before it cuts them to
    // what it keeps: a long description still fits the request and stops.
    let request = ControlRequest::Stop {
        title: cut_between_words(title, MAX_DETAILS_TITLE_SENT),
        description: cut_between_words(description, MAX_DETAILS_DESCRIPTION_SENT),
    };
    let given = matches!(&request, ControlRequest::Stop { title, description } if !title.is_empty() || !description.is_empty());
    let reply = control::request(socket, &request)?;
    let passed_on = matches!(reply, ControlResponse::Stopped { details: true, .. });
    let mut stopped = expect_stopped(reply)?;
    stopped.details_dropped = given && !passed_on;
    Ok(stopped)
}

/// What `stepcast stop` and the MCP stop tool say when [`Stopped::details_dropped`].
pub const DETAILS_DROPPED: &str = "the running host is older than this stepcast and did not save the title or \
     description; quit and reopen Chrome to start the new host";

/// What `stop` saved: report paths, oldest first, and the sessions that
/// have no report, each with its folder and the reason. A session folder in
/// place of a report path (an older host's way of saying the browser closed
/// first) is taken as a session without a report, so a folder is never
/// printed as a report.
#[derive(Debug, PartialEq, Eq)]
pub struct Stopped {
    pub reports: Vec<String>,
    pub failed: Vec<FailedSession>,
    /// A title or description was given, but the host did not say it passed
    /// them on: a host older than this CLI, which drops them.
    pub details_dropped: bool,
}

impl Stopped {
    /// One line per session without a report, for stderr.
    pub fn failure_lines(&self) -> Vec<String> {
        self.failed.iter().map(failure_line).collect()
    }
}

/// The host's line for a session without a report, or one made from its
/// name and folder if the host gave no reason.
fn failure_line(failed: &FailedSession) -> String {
    if !failed.reason.trim().is_empty() {
        return failed.reason.clone();
    }
    let FailedSession { session, dir, .. } = failed;
    format!(
        "session {session} was saved in {dir}, but has no report; build it with `stepcast report {session}`"
    )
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
        ControlResponse::Ok { .. } => Ok(()),
        other => Err(unexpected(other)),
    }
}

fn expect_stopped(response: ControlResponse) -> Result<Stopped> {
    match response {
        ControlResponse::Stopped {
            reports, mut failed, ..
        } => {
            let (reports, folders): (Vec<_>, Vec<_>) = reports.into_iter().partition(|p| is_report(p));
            failed.extend(folders.iter().map(|dir| saved_without_report(dir)));
            Ok(Stopped {
                reports,
                failed,
                details_dropped: false,
            })
        }
        other => Err(unexpected(other)),
    }
}

/// Whether `path` is a built report, not a session folder.
fn is_report(path: &str) -> bool {
    let path = Path::new(path);
    path.file_name().is_some_and(|name| name == REPORT_FILE) && !path.is_dir()
}

fn saved_without_report(dir: &str) -> FailedSession {
    let session = Path::new(dir)
        .file_name()
        .map_or_else(|| dir.to_owned(), |n| n.to_string_lossy().into_owned());
    let reason = format!(
        "session {session} was saved in {dir}, but the browser closed before its report was built; \
         build it with `stepcast report {session}`"
    );
    FailedSession {
        session,
        dir: dir.to_owned(),
        reason,
    }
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

    /// A `stopped` reply with these reports and no failed session.
    fn stopped_reply(reports: &[&str]) -> ControlResponse {
        ControlResponse::Stopped {
            details: false,
            reports: reports.iter().map(|&r| r.to_owned()).collect(),
            failed: Vec::new(),
        }
    }

    fn failed(session: &str, reason: &str) -> FailedSession {
        FailedSession {
            session: session.into(),
            dir: format!("/s/{session}"),
            reason: reason.into(),
        }
    }

    #[test]
    fn stop_returns_failed_sessions_beside_the_reports() {
        let b = failed(
            "b",
            "session b was saved in /s/b, but its report could not be built: disk full; \
             rebuild it with `stepcast report b`",
        );
        let reply = ControlResponse::Stopped {
            details: false,
            reports: vec!["/s/a/report.html".into()],
            failed: vec![b.clone()],
        };
        let (_tmp, socket, _host) = fake_host(reply);
        let stopped = stop(&socket, "", "").unwrap();
        assert_eq!(stopped.reports, ["/s/a/report.html"]);
        assert_eq!(stopped.failed, std::slice::from_ref(&b));
        assert_eq!(stopped.failure_lines(), [b.reason]);
    }

    #[test]
    fn a_failed_session_without_a_reason_is_still_named() {
        let stopped = Stopped {
            reports: Vec::new(),
            failed: vec![failed("b", "")],
            details_dropped: false,
        };
        assert_eq!(
            stopped.failure_lines(),
            ["session b was saved in /s/b, but has no report; build it with `stepcast report b`"]
        );
    }

    #[test]
    fn session_folders_in_a_stop_reply_are_not_reports() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("2026-12-24T10-00-00-000-t2");
        std::fs::create_dir_all(&folder).unwrap();
        let folder = folder.to_str().unwrap();
        let stopped = expect_stopped(stopped_reply(&["/s/a/report.html", "/s/b", folder])).unwrap();
        assert_eq!(stopped.reports, ["/s/a/report.html"]);
        assert_eq!(
            stopped.failure_lines(),
            [
                "session b was saved in /s/b, but the browser closed before its report was built; \
                 build it with `stepcast report b`"
                    .to_owned(),
                format!(
                    "session 2026-12-24T10-00-00-000-t2 was saved in {folder}, but the browser \
                     closed before its report was built; build it with `stepcast report 2026-12-24T10-00-00-000-t2`"
                ),
            ]
        );
        assert_eq!(stopped.failed[0].session, "b");
        assert_eq!(stopped.failed[0].dir, "/s/b");
    }

    fn sent(handle: std::thread::JoinHandle<String>) -> ControlRequest {
        serde_json::from_str(handle.join().unwrap().trim()).unwrap()
    }

    #[test]
    fn start_sends_the_match() {
        let (_tmp, socket, host) = fake_host(ControlResponse::ok());
        start(&socket, Some("localhost:3000".into()), false, true, false).unwrap();
        assert_eq!(
            sent(host),
            ControlRequest::Start {
                url_match: Some("localhost:3000".into()),
                video: false,
                redact: true,
                follow: false,
            }
        );
    }

    #[test]
    fn start_asks_for_redaction_off() {
        let (_tmp, socket, host) = fake_host(ControlResponse::Ok {
            limits: Vec::new(),
            redacted: false,
        });
        assert!(!start(&socket, None, false, false, false).unwrap().redacted);
        assert_eq!(
            sent(host),
            ControlRequest::Start {
                url_match: None,
                video: false,
                redact: false,
                follow: false,
            }
        );
    }

    #[test]
    fn start_returns_what_the_recording_will_lack() {
        let limits = vec!["No video.".to_owned()];
        let (_tmp, socket, _host) = fake_host(ControlResponse::Ok {
            limits: limits.clone(),
            redacted: true,
        });
        assert_eq!(start(&socket, None, true, true, false).unwrap().limits, limits);
        let (_tmp, socket, _host) = fake_host(ControlResponse::ok());
        assert!(
            start(&socket, None, false, true, false)
                .unwrap()
                .limits
                .is_empty()
        );
    }

    /// A CLI or MCP server from before `limits` (a long-lived MCP server
    /// meets a host updated meanwhile) still reads a start answer with them
    /// as done, and an `ok` without them reads as before.
    #[test]
    fn a_start_answer_with_limits_is_still_ok_to_an_older_reader() {
        #[derive(serde::Deserialize, Debug, PartialEq)]
        #[serde(tag = "type", rename_all = "kebab-case")]
        enum Before {
            Ok,
        }
        let with = serde_json::to_string(&ControlResponse::Ok {
            limits: vec!["No video.".into()],
            redacted: true,
        })
        .unwrap();
        assert_eq!(with, r#"{"type":"ok","limits":["No video."]}"#);
        assert_eq!(serde_json::from_str::<Before>(&with).unwrap(), Before::Ok);
        assert_eq!(
            serde_json::to_string(&ControlResponse::ok()).unwrap(),
            r#"{"type":"ok"}"#
        );
    }

    #[test]
    fn start_asks_for_video_when_told_to() {
        let (_tmp, socket, host) = fake_host(ControlResponse::ok());
        start(&socket, None, true, true, false).unwrap();
        assert_eq!(
            sent(host),
            ControlRequest::Start {
                url_match: None,
                video: true,
                redact: true,
                follow: false,
            }
        );
    }

    #[test]
    fn mark_joins_the_words() {
        let (_tmp, socket, host) = fake_host(ControlResponse::ok());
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
        let (_tmp, socket, host) = fake_host(stopped_reply(&["/home/me/.stepcast/sessions/s1/report.html"]));
        assert_eq!(
            stop(&socket, "", "").unwrap().reports,
            ["/home/me/.stepcast/sessions/s1/report.html"]
        );
        assert_eq!(sent(host), ControlRequest::stop());
    }

    #[test]
    fn stop_sends_its_title_and_description_trimmed() {
        let (_tmp, socket, host) = fake_host(stopped_reply(&["/s/a/report.html"]));
        stop(&socket, "  Board is empty ", "No runs.\nNone at all.\n").unwrap();
        assert_eq!(
            sent(host),
            ControlRequest::Stop {
                title: "Board is empty".into(),
                description: "No runs.\nNone at all.".into(),
            }
        );
    }

    #[test]
    fn a_long_description_is_cut_to_fit_the_request_and_still_stops() {
        let (_tmp, socket, host) = fake_host(stopped_reply(&["/s/a/report.html"]));
        // 70 KiB: over the host's request limit as it was given.
        let long = "éé ".repeat(12 * 1024);
        stop(&socket, &"ab ".repeat(400), &long).unwrap();
        let ControlRequest::Stop { title, description } = sent(host) else {
            panic!("not a stop");
        };
        // Cut between words, at most the size the host takes in.
        assert_eq!(title, "ab ".repeat(133).trim_end());
        assert_eq!(description, "éé ".repeat(2667).trim_end());
        assert!(description.chars().count() <= MAX_DETAILS_DESCRIPTION_SENT);
    }

    #[test]
    fn a_host_that_does_not_say_it_passed_the_title_on_is_said_to_have_dropped_it() {
        // A host older than the field: its reply has no `details`.
        let (_tmp, socket, _host) = fake_host(stopped_reply(&["/s/a/report.html"]));
        assert!(stop(&socket, "Board is empty", "").unwrap().details_dropped);
        // Nothing given: nothing dropped.
        let (_tmp, socket, _host) = fake_host(stopped_reply(&["/s/a/report.html"]));
        assert!(!stop(&socket, "", "").unwrap().details_dropped);
        // A host that passed them on says so.
        let reply = ControlResponse::Stopped {
            details: true,
            reports: vec!["/s/a/report.html".into()],
            failed: Vec::new(),
        };
        let (_tmp, socket, _host) = fake_host(reply);
        assert!(!stop(&socket, "Board is empty", "").unwrap().details_dropped);
    }

    #[test]
    fn stop_returns_every_tab_report_newest_last() {
        let (_tmp, socket, _host) = fake_host(stopped_reply(&["/s/a/report.html", "/s/b/report.html"]));
        assert_eq!(
            stop(&socket, "", "").unwrap().reports,
            ["/s/a/report.html", "/s/b/report.html"]
        );
    }

    #[test]
    fn host_errors_become_command_errors() {
        let (_tmp, socket, _host) = fake_host(ControlResponse::Error {
            message: "nothing is being recorded".into(),
        });
        assert_eq!(
            stop(&socket, "", "").unwrap_err().to_string(),
            "nothing is being recorded"
        );
    }

    #[test]
    fn sessions_saved_without_any_report_are_listed_not_an_error() {
        // What the host answers when the browser closed before any report was built.
        let a = failed(
            "a",
            "session a was saved in /s/a, but the host exited before building its report \
             (the browser closed the connection); build it with `stepcast report a`",
        );
        let reply = ControlResponse::Stopped {
            details: false,
            reports: Vec::new(),
            failed: vec![a.clone()],
        };
        let (_tmp, socket, _host) = fake_host(reply);
        let stopped = stop(&socket, "", "").unwrap();
        assert!(stopped.reports.is_empty());
        assert_eq!(stopped.failed, [a]);
    }

    #[test]
    fn unexpected_replies_are_errors() {
        assert!(expect_stopped(ControlResponse::ok()).is_err());
        let err = expect_ok(stopped_reply(&["x"])).unwrap_err();
        assert!(err.to_string().contains("unexpected reply"), "{err}");
    }

    #[test]
    fn a_missing_host_says_how_to_start_it() {
        let tmp = tempfile::tempdir().unwrap();
        let err = stop(&tmp.path().join("host.sock"), "", "").unwrap_err();
        assert!(err.to_string().contains("not running"), "{err}");
    }
}
