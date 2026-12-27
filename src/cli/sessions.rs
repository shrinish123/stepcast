//! Saved sessions on disk: finding one by name, the latest report, and the list.
//!
//! The host writes `meta.json` when a session ends: when it is stopped, and
//! also when the browser closes or the extension reloads mid-recording (the
//! host saves every open session on its way out, but builds no report then,
//! so `stepcast report <name>` builds it later). A session folder without
//! `meta.json` is still being recorded, or the host was killed or crashed
//! before it could save it; only then is `stepcast report --force` needed.

use crate::host::store::{META_FILE, is_session_name};
use crate::paths::Paths;
use crate::report::REPORT_FILE;
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// A saved session, as shown by `stepcast list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Session {
    pub name: String,
    /// The session's report, or `None` when it has not been built.
    pub report: Option<PathBuf>,
    /// Whether the session ended (it has `meta.json`): false while it is
    /// being recorded, and for a session whose host was killed or crashed.
    pub complete: bool,
}

/// The folder of the session called `name`. Only names the host could have
/// given a session are accepted, so a name can never point outside the
/// sessions folder.
pub fn dir(paths: &Paths, name: &str) -> Result<PathBuf> {
    let dir = paths.session(name);
    if !is_session_name(name) || !dir.is_dir() {
        bail!("no session named {name:?}; see `stepcast list`");
    }
    Ok(dir)
}

/// Whether the session in `dir` has ended (see the module docs).
pub fn is_complete(dir: &Path) -> bool {
    // Not through a link, which the report does not read either.
    fs::symlink_metadata(dir.join(META_FILE)).is_ok_and(|meta| meta.is_file())
}

/// The folder of the session called `name`, for building its report. A
/// session that has not ended is refused unless `force` is set: it may still
/// be recording, and the host builds the report itself when it stops.
pub fn dir_to_build(paths: &Paths, name: &str, force: bool) -> Result<PathBuf> {
    let dir = dir(paths, name)?;
    if !force && !is_complete(&dir) {
        bail!(
            "session {name:?} has not ended: it may still be recording (run `stepcast stop` \
             and the report is built then), or its host was killed before it could save it. \
             To build a report from what was saved, run `stepcast report --force {name}`"
        );
    }
    Ok(dir)
}

/// The report of the session called `name`, which must already be built.
pub fn report(paths: &Paths, name: &str) -> Result<PathBuf> {
    let dir = dir(paths, name)?;
    let report = dir.join(REPORT_FILE);
    if report.is_file() {
        return Ok(report);
    }
    if !is_complete(&dir) {
        bail!(
            "session {name:?} has no report: it may still be recording, so stop it first \
             (`stepcast stop`); if its host was killed mid-recording, build one with \
             `stepcast report --force {name}`"
        );
    }
    bail!("session {name:?} has no report yet; build it with `stepcast report {name}`");
}

/// The report of the most recently finished session, from the `latest` file
/// the host writes. It names the session's folder, so this is the folder's
/// `report.html`, or an error saying why there is none yet (still being
/// built, the browser closed first, or the session has not ended) and how to
/// build it. An older host wrote the report's own path there; that still works.
pub fn latest_report(paths: &Paths) -> Result<PathBuf> {
    let Some(latest) = read_latest(paths)? else {
        bail!("no report yet: record a session first");
    };
    if latest.is_dir() {
        let report = latest.join(REPORT_FILE);
        if report.is_file() {
            return Ok(report);
        }
        if let Some(name) = session_name_of(paths, &latest) {
            return self::report(paths, &name);
        }
        bail!(
            "the latest session, {}, has no report; see `stepcast list`",
            latest.display()
        );
    }
    if !latest.is_file() {
        bail!(
            "the latest report, {}, no longer exists; see `stepcast list`",
            latest.display()
        );
    }
    Ok(latest)
}

/// The path in the `latest` file; `None` when there is none yet, or it is empty.
fn read_latest(paths: &Paths) -> Result<Option<PathBuf>> {
    match fs::read_to_string(paths.latest()) {
        Ok(latest) if latest.trim().is_empty() => Ok(None),
        Ok(latest) => Ok(Some(PathBuf::from(latest.trim()))),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("reading {}", paths.latest().display())),
    }
}

/// The name of the session whose folder is `dir`, when `dir` is in this
/// stepcast folder's sessions folder.
fn session_name_of(paths: &Paths, dir: &Path) -> Option<String> {
    let name = dir.file_name()?.to_str()?;
    (is_session_name(name) && same_path(dir, &paths.session(name))).then(|| name.to_owned())
}

fn same_path(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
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
        if !is_session_name(name) {
            continue;
        }
        let report = path.join(REPORT_FILE);
        sessions.push(Session {
            name: name.to_owned(),
            report: report.is_file().then_some(report),
            complete: is_complete(&path),
        });
    }
    sessions.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(sessions)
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

    fn finish(paths: &Paths, name: &str) {
        fs::write(paths.session(name).join(META_FILE), "{}").unwrap();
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
    fn session_names_follow_the_hosts_rule() {
        let longest = "a".repeat(64);
        for good in ["s1", "2026-12-24T10-00-00-000-t2", "a.b_c-d", longest.as_str()] {
            assert!(is_session_name(good), "{good:?}");
        }
        let too_long = "a".repeat(65);
        for bad in ["", ".hidden", "a b", "a/b", "é", "a\nb", too_long.as_str()] {
            assert!(!is_session_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn report_needs_a_built_report() {
        let (_tmp, paths) = paths_with_sessions(&["s1"]);
        finish(&paths, "s1");
        let err = report(&paths, "s1").unwrap_err();
        assert!(
            err.to_string().contains("build it with `stepcast report s1`"),
            "{err}"
        );

        fs::write(paths.session("s1").join(REPORT_FILE), "<html>").unwrap();
        assert_eq!(
            report(&paths, "s1").unwrap(),
            paths.session("s1").join(REPORT_FILE)
        );
    }

    #[test]
    fn report_of_an_unfinished_session_says_it_may_be_recording() {
        let (_tmp, paths) = paths_with_sessions(&["s1"]);
        let err = report(&paths, "s1").unwrap_err().to_string();
        assert!(err.contains("may still be recording"), "{err}");
        assert!(err.contains("stepcast report --force s1"), "{err}");

        // A report built with --force opens.
        fs::write(paths.session("s1").join(REPORT_FILE), "<html>").unwrap();
        assert!(report(&paths, "s1").is_ok());
    }

    #[test]
    fn building_an_unfinished_session_needs_force() {
        let (_tmp, paths) = paths_with_sessions(&["s1"]);
        let err = dir_to_build(&paths, "s1", false).unwrap_err().to_string();
        assert!(err.contains("has not ended"), "{err}");
        assert!(err.contains("--force"), "{err}");
        assert_eq!(dir_to_build(&paths, "s1", true).unwrap(), paths.session("s1"));

        finish(&paths, "s1");
        assert_eq!(dir_to_build(&paths, "s1", false).unwrap(), paths.session("s1"));
        assert!(dir_to_build(&paths, "missing", true).is_err());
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
    fn latest_report_of_an_empty_latest_file() {
        let (_tmp, paths) = paths_with_sessions(&[]);
        for empty in ["", "\n", "  "] {
            fs::write(paths.latest(), empty).unwrap();
            let err = latest_report(&paths).unwrap_err();
            assert!(err.to_string().contains("no report yet"), "{empty:?}: {err}");
        }
    }

    #[test]
    fn latest_report_follows_a_session_folder() {
        let (tmp, paths) = paths_with_sessions(&["s1", "s2"]);
        finish(&paths, "s1");
        fs::write(paths.latest(), paths.session("s1").display().to_string()).unwrap();
        let err = latest_report(&paths).unwrap_err().to_string();
        assert!(err.contains("build it with `stepcast report s1`"), "{err}");

        fs::write(paths.session("s1").join(REPORT_FILE), "<html>").unwrap();
        assert_eq!(
            latest_report(&paths).unwrap(),
            paths.session("s1").join(REPORT_FILE)
        );

        // A session that has not ended.
        fs::write(paths.latest(), paths.session("s2").display().to_string()).unwrap();
        let err = latest_report(&paths).unwrap_err().to_string();
        assert!(err.contains("--force s2"), "{err}");

        // A folder outside the sessions folder is not looked up by name.
        let other = tmp.path().join("elsewhere/s1");
        fs::create_dir_all(&other).unwrap();
        fs::write(paths.latest(), other.display().to_string()).unwrap();
        let err = latest_report(&paths).unwrap_err().to_string();
        assert!(err.contains("has no report"), "{err}");
    }

    #[test]
    fn list_is_sorted_and_says_which_sessions_ended() {
        let (_tmp, paths) =
            paths_with_sessions(&["2026-12-24T10", "2026-12-23T09", "2026-12-22T08", ".hidden"]);
        fs::write(paths.session("2026-12-23T09").join(REPORT_FILE), "<html>").unwrap();
        finish(&paths, "2026-12-23T09");
        finish(&paths, "2026-12-22T08");
        fs::write(paths.sessions().join("stray-file"), "").unwrap();

        assert_eq!(
            list(&paths).unwrap(),
            vec![
                Session {
                    name: "2026-12-22T08".into(),
                    report: None,
                    complete: true,
                },
                Session {
                    name: "2026-12-23T09".into(),
                    report: Some(paths.session("2026-12-23T09").join(REPORT_FILE)),
                    complete: true,
                },
                Session {
                    name: "2026-12-24T10".into(),
                    report: None,
                    complete: false,
                },
            ]
        );
    }

    #[test]
    fn a_linked_meta_json_does_not_end_a_session() {
        let (tmp, paths) = paths_with_sessions(&["s1"]);
        fs::write(tmp.path().join(META_FILE), "{}").unwrap();
        std::os::unix::fs::symlink(tmp.path().join(META_FILE), paths.session("s1").join(META_FILE)).unwrap();
        assert!(!list(&paths).unwrap()[0].complete);
        assert!(dir_to_build(&paths, "s1", false).is_err());
    }

    #[test]
    fn list_is_empty_before_the_first_recording() {
        let (_tmp, paths) = paths_with_sessions(&[]);
        assert_eq!(list(&paths).unwrap(), vec![]);
        fs::create_dir_all(paths.sessions()).unwrap();
        assert_eq!(list(&paths).unwrap(), vec![]);
    }
}
