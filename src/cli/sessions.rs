//! Saved sessions on disk: finding one by name, the latest report, and the list.

use crate::paths::Paths;
use crate::report::REPORT_FILE;
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// A saved session, as shown by `stepcast list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Session {
    pub name: String,
    /// The session's report, or `None` when it has not been built.
    pub report: Option<PathBuf>,
}

/// The folder of the session called `name`. Only plain folder names are
/// accepted, so a name can never point outside the sessions folder.
pub fn dir(paths: &Paths, name: &str) -> Result<PathBuf> {
    let dir = paths.session(name);
    if !is_plain_name(name) || !dir.is_dir() {
        bail!("no session named {name:?}; see `stepcast list`");
    }
    Ok(dir)
}

/// The report of the session called `name`, which must already be built.
pub fn report(paths: &Paths, name: &str) -> Result<PathBuf> {
    let report = dir(paths, name)?.join(REPORT_FILE);
    if !report.is_file() {
        bail!("session {name:?} has no report yet; build it with `stepcast report {name}`");
    }
    Ok(report)
}

/// The report of the most recently finished session.
pub fn latest_report(paths: &Paths) -> Result<PathBuf> {
    let latest = match fs::read_to_string(paths.latest()) {
        Ok(latest) => PathBuf::from(latest.trim()),
        Err(err) if err.kind() == ErrorKind::NotFound => {
            bail!("no report yet: record a session first")
        }
        Err(err) => {
            return Err(err).with_context(|| format!("reading {}", paths.latest().display()));
        }
    };
    if !latest.is_file() {
        bail!(
            "the latest report, {}, no longer exists; see `stepcast list`",
            latest.display()
        );
    }
    Ok(latest)
}

/// Every saved session, oldest first (session names start with their start time).
pub fn list(paths: &Paths) -> Result<Vec<Session>> {
    let entries = match fs::read_dir(paths.sessions()) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(err).with_context(|| format!("reading {}", paths.sessions().display()));
        }
    };
    let mut sessions = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let report = path.join(REPORT_FILE);
        sessions.push(Session {
            name: name.to_owned(),
            report: report.is_file().then_some(report),
        });
    }
    sessions.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(sessions)
}

/// True for a single, ordinary path component such as `2026-12-24T10-00-00-000`.
fn is_plain_name(name: &str) -> bool {
    let mut components = Path::new(name).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(only)), None) if only == name
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths_with_sessions(names: &[&str]) -> (tempfile::TempDir, Paths) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path());
        for name in names {
            fs::create_dir_all(paths.session(name)).unwrap();
        }
        (tmp, paths)
    }

    #[test]
    fn names_cannot_leave_the_sessions_folder() {
        let (tmp, paths) = paths_with_sessions(&["s1"]);
        fs::create_dir_all(tmp.path().join("outside")).unwrap();
        assert!(dir(&paths, "s1").is_ok());
        for bad in [
            "",
            ".",
            "..",
            "../outside",
            "s1/",
            "s1/.",
            "./s1",
            "/tmp",
            "missing",
        ] {
            assert!(dir(&paths, bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn report_needs_a_built_report() {
        let (_tmp, paths) = paths_with_sessions(&["s1"]);
        let err = report(&paths, "s1").unwrap_err();
        assert!(err.to_string().contains("stepcast report s1"), "{err}");

        fs::write(paths.session("s1").join(REPORT_FILE), "<html>").unwrap();
        assert_eq!(
            report(&paths, "s1").unwrap(),
            paths.session("s1").join(REPORT_FILE)
        );
    }

    #[test]
    fn latest_report_follows_the_latest_file() {
        let (_tmp, paths) = paths_with_sessions(&["s1"]);
        let err = latest_report(&paths).unwrap_err();
        assert!(err.to_string().contains("no report yet"), "{err}");

        let report = paths.session("s1").join(REPORT_FILE);
        fs::write(paths.latest(), format!("{}\n", report.display())).unwrap();
        let err = latest_report(&paths).unwrap_err();
        assert!(err.to_string().contains("no longer exists"), "{err}");

        fs::write(&report, "<html>").unwrap();
        assert_eq!(latest_report(&paths).unwrap(), report);
    }

    #[test]
    fn list_is_sorted_and_marks_sessions_without_a_report() {
        let (_tmp, paths) = paths_with_sessions(&["2026-12-24T10", "2026-12-23T09"]);
        fs::write(paths.session("2026-12-23T09").join(REPORT_FILE), "<html>").unwrap();
        fs::write(paths.sessions().join("stray-file"), "").unwrap();

        assert_eq!(
            list(&paths).unwrap(),
            vec![
                Session {
                    name: "2026-12-23T09".into(),
                    report: Some(paths.session("2026-12-23T09").join(REPORT_FILE)),
                },
                Session {
                    name: "2026-12-24T10".into(),
                    report: None,
                },
            ]
        );
    }

    #[test]
    fn list_is_empty_before_the_first_recording() {
        let (_tmp, paths) = paths_with_sessions(&[]);
        assert_eq!(list(&paths).unwrap(), vec![]);
        fs::create_dir_all(paths.sessions()).unwrap();
        assert_eq!(list(&paths).unwrap(), vec![]);
    }
}
