//! Writes each recording to `sessions/<id>/`: redacted events in
//! `events.jsonl`, screenshots in `shots/`, and a summary in `meta.json`.

use crate::protocol::{FromExtension, Record};
use crate::redact::{Redactor, Verdict};
use anyhow::{Context, Result, bail};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

/// Written when a session ends.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    pub redactions: usize,
    pub screenshots: usize,
}

struct OpenSession {
    dir: PathBuf,
    events: BufWriter<File>,
    redactor: Redactor,
    screenshots: usize,
}

impl OpenSession {
    fn append(&mut self, record: &Record) -> Result<()> {
        serde_json::to_writer(&mut self.events, record)?;
        self.events.write_all(b"\n")?;
        Ok(())
    }
}

/// The sessions currently being recorded.
pub struct SessionStore {
    sessions_dir: PathBuf,
    open: HashMap<String, OpenSession>,
}

impl SessionStore {
    pub fn new(sessions_dir: impl Into<PathBuf>) -> Self {
        Self {
            sessions_dir: sessions_dir.into(),
            open: HashMap::new(),
        }
    }

    /// Handles one message from the extension. Returns the folder of a session
    /// that just ended, so the caller can build its report.
    pub fn handle(&mut self, msg: FromExtension) -> Result<Option<PathBuf>> {
        match msg {
            FromExtension::SessionStart {
                session,
                t,
                url,
                title,
            } => {
                self.start(&session, t, &url, title)?;
            }
            FromExtension::Cdp {
                session,
                t,
                method,
                mut params,
            } => {
                if let Some(s) = self.open.get_mut(&session) {
                    // Event types without a redaction rule are never stored.
                    if s.redactor.redact_cdp_event(&method, &mut params) == Verdict::Keep {
                        s.append(&Record::Cdp { t, method, params })?;
                    }
                }
            }
            FromExtension::Step {
                session,
                t,
                kind,
                element,
                url,
                value,
            } => {
                if let Some(s) = self.open.get_mut(&session) {
                    let url = s.redactor.redact_url(&url);
                    let value = value.map(|v| s.redactor.redact_text(&v));
                    s.append(&Record::Step {
                        t,
                        kind,
                        element,
                        url,
                        value,
                    })?;
                }
            }
            FromExtension::Mark { session, t, text } => {
                if let Some(s) = self.open.get_mut(&session) {
                    let text = s.redactor.redact_text(&text);
                    s.append(&Record::Mark { t, text })?;
                }
            }
            FromExtension::Shot {
                session,
                t,
                label,
                data,
            } => {
                if let Some(s) = self.open.get_mut(&session) {
                    let file = save_screenshot(s, &data)?;
                    s.append(&Record::Shot { t, label, file })?;
                }
            }
            FromExtension::SessionEnd { session, t, reason } => {
                return self.finish(&session, t, reason).map(Some);
            }
            FromExtension::Hello { .. } | FromExtension::Error { .. } => {}
        }
        Ok(None)
    }

    fn start(&mut self, id: &str, t: f64, url: &str, title: String) -> Result<()> {
        if self.open.contains_key(id) {
            bail!("session {id} is already being recorded");
        }
        let dir = self.session_dir(id)?;
        fs::create_dir_all(dir.join("shots")).with_context(|| format!("creating {}", dir.display()))?;
        let events = File::create(dir.join("events.jsonl"))?;
        let mut session = OpenSession {
            dir,
            events: BufWriter::new(events),
            redactor: Redactor::new(),
            screenshots: 0,
        };
        let url = session.redactor.redact_url(url);
        let title = session.redactor.redact_text(&title);
        session.append(&Record::SessionStart { t, url, title })?;
        self.open.insert(id.to_string(), session);
        Ok(())
    }

    fn finish(&mut self, id: &str, t: f64, reason: String) -> Result<PathBuf> {
        let Some(mut session) = self.open.remove(id) else {
            bail!("session {id} is not being recorded");
        };
        session.append(&Record::SessionEnd { t, reason })?;
        session.events.flush()?;
        let meta = SessionMeta {
            redactions: session.redactor.count(),
            screenshots: session.screenshots,
        };
        fs::write(session.dir.join("meta.json"), serde_json::to_vec_pretty(&meta)?)?;
        Ok(session.dir)
    }

    /// Session IDs come from the extension; keep them to a safe file name.
    fn session_dir(&self, id: &str) -> Result<PathBuf> {
        let safe = !id.is_empty()
            && id.len() <= 64
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            && !id.starts_with('.');
        if !safe {
            bail!("invalid session id {id:?}");
        }
        Ok(self.sessions_dir.join(id))
    }

    pub fn is_recording(&self) -> bool {
        !self.open.is_empty()
    }
}

fn save_screenshot(session: &mut OpenSession, base64_jpeg: &str) -> Result<String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(base64_jpeg)
        .context("decoding screenshot")?;
    session.screenshots += 1;
    let file = format!("shots/{:04}.jpg", session.screenshots);
    fs::write(session.dir.join(&file), bytes)?;
    Ok(file)
}

/// Reads a finished session's records back, for the report.
pub fn read_records(dir: &Path) -> Result<Vec<Record>> {
    let text = fs::read_to_string(dir.join("events.jsonl"))?;
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .enumerate()
        .map(|(i, line)| serde_json::from_str(line).with_context(|| format!("events.jsonl line {}", i + 1)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Element, StepKind};
    use serde_json::json;

    fn start(id: &str) -> FromExtension {
        FromExtension::SessionStart {
            session: id.into(),
            t: 1000.0,
            url: "https://app.test/login?token=abc".into(),
            title: "Login".into(),
        }
    }

    #[test]
    fn records_a_session_with_redaction() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        store
            .handle(FromExtension::Cdp {
                session: "s1".into(),
                t: 1100.0,
                method: "Network.requestWillBeSent".into(),
                params: json!({"requestId": "1", "request": {"url": "https://app.test/api", "method": "POST",
                    "headers": {"Authorization": "Bearer secret-token-123"}}}),
            })
            .unwrap();
        store
            .handle(FromExtension::Step {
                session: "s1".into(),
                t: 1200.0,
                kind: StepKind::Input,
                element: Element::default(),
                url: "https://app.test/login".into(),
                value: Some("Bearer abc123def456ghi".into()),
            })
            .unwrap();
        store
            .handle(FromExtension::Shot {
                session: "s1".into(),
                t: 1300.0,
                label: "start".into(),
                data: "/9j/4AAQ".into(),
            })
            .unwrap();
        assert!(store.is_recording());
        let dir = store
            .handle(FromExtension::SessionEnd {
                session: "s1".into(),
                t: 2000.0,
                reason: "stopped".into(),
            })
            .unwrap()
            .expect("session folder");
        assert!(!store.is_recording());

        let raw = fs::read_to_string(dir.join("events.jsonl")).unwrap();
        assert!(!raw.contains("secret-token-123"));
        assert!(!raw.contains("token=abc"));
        let records = read_records(&dir).unwrap();
        assert_eq!(records.len(), 5);
        assert!(matches!(&records[3], Record::Shot { file, .. } if file == "shots/0001.jpg"));
        assert!(dir.join("shots/0001.jpg").exists());

        let meta: SessionMeta = serde_json::from_slice(&fs::read(dir.join("meta.json")).unwrap()).unwrap();
        assert_eq!(meta.screenshots, 1);
        assert_eq!(meta.redactions, 3);
    }

    #[test]
    fn unknown_event_types_are_not_stored() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        store.handle(start("s1")).unwrap();
        store
            .handle(FromExtension::Cdp {
                session: "s1".into(),
                t: 1.5,
                method: "Network.webSocketFrameSent".into(),
                params: json!({"response": {"payloadData": "token=abc"}}),
            })
            .unwrap();
        let dir = store
            .handle(FromExtension::SessionEnd {
                session: "s1".into(),
                t: 2.0,
                reason: String::new(),
            })
            .unwrap()
            .unwrap();
        let records = read_records(&dir).unwrap();
        assert!(records.iter().all(|r| !matches!(r, Record::Cdp { .. })));
    }

    #[test]
    fn rejects_unsafe_session_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        for bad in ["../escape", "", ".hidden", "a/b"] {
            assert!(store.handle(start(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn events_for_unknown_sessions_are_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = SessionStore::new(tmp.path());
        let msg = FromExtension::Mark {
            session: "nope".into(),
            t: 1.0,
            text: "x".into(),
        };
        assert!(store.handle(msg).unwrap().is_none());
    }
}
