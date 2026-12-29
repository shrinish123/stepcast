//! Development mode: with a `templates` folder to read from, a report takes
//! its scripts and styles from it, and without one, or with the checkout's
//! own, it is the same report.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;
use stepcast::host::store::SessionStore;
use stepcast::protocol::FromExtension;
use stepcast::report::{self, TEMPLATE_FILES, VideoMode};

fn checkout() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("templates")
}

/// A finished session `name` under `sessions`, with a replay, so every file
/// the page can hold is in it.
fn session(sessions: &Path, name: &str) -> PathBuf {
    let mut store = SessionStore::new(sessions);
    let start = FromExtension::SessionStart {
        limits: Vec::new(),
        session: name.into(),
        t: 1000.0,
        url: "https://app.test/".into(),
        title: "App".into(),
        request: None,
        redact: true,
    };
    let end = FromExtension::SessionEnd {
        session: name.into(),
        t: 2000.0,
        reason: "stopped".into(),
    };
    for message in [start, end] {
        store.handle(message).unwrap();
    }
    let dir = sessions.join(name);
    let replay = r#"{"seg":"a","events":[{"type":4,"timestamp":1000,"data":{"href":"https://app.test/","width":800,"height":600}},{"type":2,"timestamp":1001,"data":{"node":{"type":0,"childNodes":[],"id":1},"initialOffset":{"left":0,"top":0}}}]}
"#;
    fs::write(dir.join("replay.jsonl"), replay).unwrap();
    dir
}

/// A copy of the checkout's templates to change.
fn copy_of_templates(to: &Path) {
    for file in TEMPLATE_FILES {
        fs::create_dir_all(to.join(file).parent().unwrap()).unwrap();
        fs::copy(checkout().join(file), to.join(file)).unwrap();
    }
}

fn append(file: &Path, text: &str) {
    let mut content = fs::read_to_string(file).unwrap();
    content.push_str(text);
    fs::write(file, content).unwrap();
}

fn build(dir: &Path, templates: Option<&Path>) -> String {
    let path = report::build_from(dir, VideoMode::Auto, templates).unwrap();
    fs::read_to_string(path).unwrap()
}

#[test]
fn the_checkouts_templates_make_the_same_report_as_the_built_in_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = session(tmp.path(), "s1");
    let built_in = build(&dir, None);
    assert!(built_in.contains(r#"id="replay-events""#));
    assert_eq!(build(&dir, Some(&checkout())), built_in);
}

#[test]
fn changed_templates_show_in_the_report_under_their_hashes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = session(tmp.path(), "s1");
    let templates = tmp.path().join("templates");
    copy_of_templates(&templates);
    append(&templates.join("panels.css"), ".dev-panels { color: red }\n");
    append(&templates.join("report.css"), "  .dev-page { color: red }\n");
    append(&templates.join("panels.js"), "// dev panels script\n");

    let html = build(&dir, Some(&templates));

    assert!(html.contains(".dev-panels { color: red }"));
    assert!(html.contains(".dev-page { color: red }"));
    // Styles are allowed inline; a script runs only under its own hash.
    let script = fs::read_to_string(templates.join("panels.js")).unwrap();
    assert!(html.contains(&format!("<script>{script}</script>")));
    let hash = format!("'sha256-{}'", STANDARD.encode(Sha256::digest(script)));
    let built_in = build(&dir, None);
    assert!(html.contains(&hash) && !built_in.contains(&hash));
}

#[test]
fn a_missing_template_is_an_error_that_names_it() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = session(tmp.path(), "s1");
    let templates = tmp.path().join("templates");
    copy_of_templates(&templates);
    fs::remove_file(templates.join("panels.css")).unwrap();

    let err = report::build_from(&dir, VideoMode::Auto, Some(&templates)).unwrap_err();

    assert!(format!("{err:#}").contains("panels.css"), "{err:#}");
    assert!(!dir.join(report::REPORT_FILE).exists());
}

#[test]
fn carriage_returns_are_read_as_the_browser_reads_them() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = session(tmp.path(), "s1");
    let templates = tmp.path().join("templates");
    copy_of_templates(&templates);
    let script = templates.join("panels.js");
    let unix = fs::read_to_string(&script).unwrap();
    fs::write(&script, unix.replace('\n', "\r\n") + "// lone\r").unwrap();

    let html = build(&dir, Some(&templates));

    let expected = unix + "// lone\n";
    let hash = format!("'sha256-{}'", STANDARD.encode(Sha256::digest(&expected)));
    assert!(!html.contains('\r'));
    assert!(html.contains(&format!("<script>{expected}</script>")));
    assert!(html.contains(&hash));
}

#[test]
fn links_and_pipes_are_not_read_into_a_report() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = session(tmp.path(), "s1");
    let templates = tmp.path().join("templates");
    copy_of_templates(&templates);
    let outside = tmp.path().join("outside");
    copy_of_templates(&outside);
    let refused = |named: &str| {
        let err = report::build_from(&dir, VideoMode::Auto, Some(&templates)).unwrap_err();
        assert!(format!("{err:#}").contains(named), "{err:#}");
    };

    // A file that is a link.
    let style = templates.join("panels.css");
    fs::remove_file(&style).unwrap();
    symlink(outside.join("panels.css"), &style).unwrap();
    refused("panels.css");

    // A pipe, which would otherwise wait for a writer.
    fs::remove_file(&style).unwrap();
    assert!(Command::new("mkfifo").arg(&style).status().unwrap().success());
    refused("panels.css");

    // A folder that is a link out of the templates.
    fs::remove_file(&style).unwrap();
    fs::copy(outside.join("panels.css"), &style).unwrap();
    fs::remove_dir_all(templates.join("vendor")).unwrap();
    symlink(outside.join("vendor"), templates.join("vendor")).unwrap();
    refused("is outside");
}

struct Watching(Child);

impl Drop for Watching {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn watch_builds_again_when_a_template_changes() {
    let tmp = tempfile::tempdir().unwrap();
    session(&tmp.path().join("sessions"), "s1");
    let templates = tmp.path().join("templates");
    copy_of_templates(&templates);
    let mut child = Watching(
        Command::new(env!("CARGO_BIN_EXE_stepcast"))
            .args(["report", "--watch", "s1"])
            .env("STEPCAST_HOME", tmp.path())
            .env(report::TEMPLATES_VAR, &templates)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let (send, lines) = mpsc::channel();
    let stdout = BufReader::new(child.0.stdout.take().unwrap());
    std::thread::spawn(move || {
        for line in stdout.lines().map_while(Result::ok) {
            let _ = send.send(line);
        }
    });
    let next = || {
        lines
            .recv_timeout(Duration::from_secs(60))
            .expect("a report is built")
    };

    assert!(next().ends_with(report::REPORT_FILE));
    let mut said = String::new();
    BufReader::new(child.0.stderr.as_mut().unwrap())
        .read_line(&mut said)
        .unwrap();
    assert!(said.contains("reading templates from"), "{said}");
    append(&templates.join("panels.css"), ".watched { color: red }\n");
    let path = next();

    assert!(fs::read_to_string(path).unwrap().contains(".watched"));
}

/// A report of a session that followed tabs takes the tabs' script from the
/// folder too, and runs it under its own hash; one of one tab has none.
#[test]
fn a_changed_tabs_script_shows_in_a_report_of_several_tabs() {
    let tmp = tempfile::tempdir().unwrap();
    let name = "s2";
    let mut store = SessionStore::new(tmp.path());
    let messages = [
        FromExtension::SessionStart {
            limits: Vec::new(),
            session: name.into(),
            t: 1000.0,
            url: "https://app.test/".into(),
            title: "App".into(),
            request: None,
            redact: true,
        },
        FromExtension::TabOpen {
            session: name.into(),
            t: 1100.0,
            tab: 2,
            url: "https://auth.test/".into(),
            title: "Sign in".into(),
            opener: Some(1),
            missed: 0,
        },
        FromExtension::SessionEnd {
            session: name.into(),
            t: 2000.0,
            reason: "stopped".into(),
        },
    ];
    for message in messages {
        store.handle(message).unwrap();
    }
    let dir = tmp.path().join(name);
    let templates = tmp.path().join("templates");
    copy_of_templates(&templates);
    append(&templates.join("tabs.js"), "// dev tabs script\n");

    let html = build(&dir, Some(&templates));

    let script = fs::read_to_string(templates.join("tabs.js")).unwrap();
    assert!(html.contains(&format!("<script>{script}</script>")));
    let hash = format!("'sha256-{}'", STANDARD.encode(Sha256::digest(&script)));
    assert!(html.contains(&hash));
    assert!(!build(&dir, None).contains(&hash));
    // A report of one tab has no tabs' script, from the folder or not.
    let one = session(tmp.path(), "s1");
    assert!(!build(&one, Some(&templates)).contains("dev tabs script"));
}
