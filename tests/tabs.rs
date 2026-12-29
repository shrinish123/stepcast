//! Sessions that follow tabs: what the host saves of each tab, and how the
//! report model tells the tabs apart.

use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use stepcast::host::store::{EVENTS_FILE, SessionStore};
use stepcast::protocol::{Element, FromExtension, Record, StepKind};
use stepcast::report::model::{Entry, FIRST_TAB};
use stepcast::report::read_recording;

const ID: &str = "2026-12-29T10-00-00-000-t7";
const T0: f64 = 1_767_002_400_000.0;
/// The start of a JPEG, as the extension sends it.
const JPEG: &str = "/9j/4AAQ";

fn scoped(tab: u32) -> String {
    if tab == FIRST_TAB {
        ID.to_string()
    } else {
        format!("{ID}:{tab}")
    }
}

fn start() -> FromExtension {
    FromExtension::SessionStart {
        session: ID.into(),
        t: T0,
        url: "https://app.test/".into(),
        title: "App".into(),
        request: None,
        limits: Vec::new(),
        redact: true,
    }
}

fn open(tab: u32, t: f64, url: &str, title: &str, opener: Option<u32>) -> FromExtension {
    FromExtension::TabOpen {
        session: ID.into(),
        t: T0 + t,
        tab,
        url: url.into(),
        title: title.into(),
        opener,
        missed: 0,
    }
}

fn close(tab: u32, t: f64) -> FromExtension {
    FromExtension::TabClose {
        session: ID.into(),
        t: T0 + t,
        tab,
        reason: "target_closed".into(),
        title: String::new(),
    }
}

fn step(tab: u32, t: f64, kind: StepKind, name: &str, url: &str, value: Option<&str>) -> FromExtension {
    FromExtension::Step {
        session: scoped(tab),
        t: T0 + t,
        kind,
        element: Element {
            tag: if kind == StepKind::Switch {
                String::new()
            } else {
                "button".into()
            },
            name: name.into(),
            input_type: if kind == StepKind::Input {
                "password".into()
            } else {
                String::new()
            },
            ..Element::default()
        },
        url: url.into(),
        value: value.map(str::to_string),
        navigation: None,
        source: None,
    }
}

fn shot(tab: u32, t: f64, label: &str, unchanged: bool) -> FromExtension {
    FromExtension::Shot {
        session: scoped(tab),
        t: T0 + t,
        label: label.into(),
        data: if unchanged { String::new() } else { JPEG.into() },
        unchanged,
        wait: None,
    }
}

fn cdp(tab: u32, t: f64, method: &str, params: Value) -> FromExtension {
    FromExtension::Cdp {
        session: scoped(tab),
        t: T0 + t,
        method: method.into(),
        params,
    }
}

fn request(tab: u32, t: f64, id: &str, url: &str, status: u16) -> Vec<FromExtension> {
    vec![
        cdp(
            tab,
            t,
            "Network.requestWillBeSent",
            json!({"requestId": id, "type": "Fetch", "request": {"method": "GET", "url": url}}),
        ),
        cdp(
            tab,
            t + 1.0,
            "Network.responseReceived",
            json!({"requestId": id, "type": "Fetch", "response": {"url": url, "status": status, "headers": {}, "mimeType": "application/json"}}),
        ),
        cdp(tab, t + 2.0, "Network.loadingFinished", json!({"requestId": id})),
    ]
}

fn end(t: f64) -> FromExtension {
    FromExtension::SessionEnd {
        session: ID.into(),
        t: T0 + t,
        reason: "stopped".into(),
    }
}

fn record(dir: &Path, messages: Vec<FromExtension>) -> std::path::PathBuf {
    let mut store = SessionStore::new(dir);
    let mut saved = None;
    for message in messages {
        if let Some(path) = store.handle(message).unwrap() {
            saved = Some(path);
        }
    }
    saved.expect("the session ended")
}

/// A sign-in popup (tab 2) the first tab opened, and a help tab (3).
fn three_tabs() -> Vec<FromExtension> {
    let mut messages = vec![
        start(),
        shot(1, 10.0, "start", false),
        step(1, 100.0, StepKind::Click, "Sign in", "https://app.test/", None),
        open(
            2,
            150.0,
            "https://auth.test/authorize?client_secret=SECRET_IN_URL",
            "Sign in",
            Some(1),
        ),
        step(
            2,
            160.0,
            StepKind::Switch,
            "Sign in",
            "https://auth.test/authorize",
            None,
        ),
        shot(2, 170.0, "after switch", false),
        step(
            2,
            200.0,
            StepKind::Input,
            "Password",
            "https://auth.test/authorize",
            Some("hunter2-SECRET"),
        ),
        // Unchanged: it stands for tab 2's last screenshot, not tab 1's.
        shot(2, 210.0, "after input", true),
    ];
    // The same request id in two tabs: two requests.
    messages.extend(request(1, 220.0, "1000.1", "https://app.test/api/me", 401));
    messages.extend(request(2, 230.0, "1000.1", "https://auth.test/token", 200));
    messages.extend([
        cdp(
            2,
            240.0,
            "Runtime.consoleAPICalled",
            json!({"type": "error", "args": [{"type": "string", "value": "popup failed"}], "timestamp": T0 + 240.0}),
        ),
        open(3, 250.0, "https://app.test/help", "Help", Some(1)),
        shot(3, 260.0, "start", false),
        close(2, 300.0),
        // After its close, nothing more of tab 2 is taken.
        step(2, 310.0, StepKind::Click, "Late", "https://auth.test/", None),
        step(1, 320.0, StepKind::Switch, "App", "https://app.test/", None),
        shot(1, 330.0, "after switch", true),
        end(400.0),
    ]);
    messages
}

fn records(dir: &Path) -> Vec<Value> {
    fs::read_to_string(dir.join(EVENTS_FILE))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn each_tab_records_under_its_own_tab_and_a_session_of_one_tab_writes_no_marker() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = record(tmp.path(), three_tabs());
    let lines = records(&dir);
    let markers: Vec<u64> = lines
        .iter()
        .filter(|line| line["type"] == "in-tab")
        .map(|line| line["tab"].as_u64().unwrap())
        .collect();
    assert_eq!(markers, [2, 1, 2, 1, 3, 1], "{lines:#?}");
    assert!(
        !fs::read_to_string(dir.join(EVENTS_FILE))
            .unwrap()
            .contains("SECRET"),
        "{lines:#?}"
    );
    assert!(!lines.iter().any(|line| line["element"]["name"] == "Late"));
    let unchanged: Vec<&Value> = lines.iter().filter(|line| line["unchanged"] == true).collect();
    // Tab 2's unchanged screenshot names tab 2's, tab 1's names tab 1's.
    assert_eq!(unchanged[0]["file"], "shots/0002.jpg");
    assert_eq!(unchanged[1]["file"], "shots/0001.jpg");

    let one = tempfile::tempdir().unwrap();
    let dir = record(
        one.path(),
        vec![
            start(),
            step(1, 100.0, StepKind::Click, "Go", "https://app.test/", None),
            end(200.0),
        ],
    );
    assert!(!records(&dir).iter().any(|line| line["type"] == "in-tab"));
    assert!(!records(&dir).iter().any(|line| line["type"] == "tab-open"));
    let rec = read_recording(&dir).unwrap();
    assert!(rec.tabs.is_empty() && rec.entry_tabs.is_empty() && !rec.has_tabs());
}

#[test]
fn messages_of_a_tab_that_never_joined_or_a_bad_tab_name_are_dropped() {
    let tmp = tempfile::tempdir().unwrap();
    let mut messages = vec![
        start(),
        step(4, 10.0, StepKind::Click, "Stray", "https://x.test/", None),
    ];
    for name in [
        format!("{ID}:01"),
        format!("{ID}:1"),
        format!("{ID}:+2"),
        format!("{ID}:x"),
    ] {
        messages.push(FromExtension::Mark {
            session: name,
            t: T0 + 20.0,
            text: "stray".into(),
        });
    }
    // A number taken, the first tab's, or past the limit cannot join.
    messages.push(open(2, 30.0, "https://a.test/", "A", None));
    messages.push(end(40.0));
    let mut store = SessionStore::new(tmp.path());
    let mut dir = None;
    for message in messages {
        if let Ok(Some(path)) = store.handle(message) {
            dir = Some(path);
        }
    }
    let dir = dir.unwrap();
    let lines = records(&dir);
    assert!(
        !lines
            .iter()
            .any(|line| line["type"] == "mark" || line["type"] == "step"),
        "{lines:#?}"
    );
    let mut store = SessionStore::new(tmp.path().join("b"));
    store
        .handle(FromExtension::SessionStart {
            session: "s".into(),
            t: T0,
            url: String::new(),
            title: String::new(),
            request: None,
            limits: Vec::new(),
            redact: true,
        })
        .unwrap();
    for tab in [1, 17] {
        let refused = store.handle(FromExtension::TabOpen {
            session: "s".into(),
            t: T0,
            tab,
            url: String::new(),
            title: String::new(),
            opener: None,
            missed: 0,
        });
        assert!(refused.is_err(), "tab {tab}");
    }
}

#[test]
fn the_model_reads_each_tab_apart_and_merges_them_in_time_order() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = record(tmp.path(), three_tabs());
    let rec = read_recording(&dir).unwrap();
    assert!(rec.has_tabs());
    let tabs: Vec<(u32, Option<u32>, bool)> = rec
        .tabs
        .iter()
        .map(|t| (t.number, t.opener, t.closed_at.is_some()))
        .collect();
    assert_eq!(tabs, [(1, None, false), (2, Some(1), true), (3, Some(1), false)]);
    assert_eq!(rec.tab(2).unwrap().label(), "Tab 2: Sign in");
    assert!(!rec.tab(2).unwrap().url.contains("SECRET"));
    // Steps, in time order, each with its tab.
    let steps: Vec<(u32, StepKind)> = rec
        .timeline
        .iter()
        .enumerate()
        .filter_map(|(i, entry)| match entry {
            Entry::Step { kind, .. } => Some((rec.entry_tab(i), *kind)),
            _ => None,
        })
        .collect();
    assert_eq!(
        steps,
        [
            (1, StepKind::Click),
            (2, StepKind::Switch),
            (2, StepKind::Input),
            (1, StepKind::Switch)
        ]
    );
    let shots: Vec<(u32, String)> = rec
        .timeline
        .iter()
        .enumerate()
        .filter_map(|(i, entry)| match entry {
            Entry::Screenshot { file, .. } => Some((rec.entry_tab(i), file.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        shots,
        [
            (1, "shots/0001.jpg".into()),
            (2, "shots/0002.jpg".into()),
            (2, "shots/0002.jpg".into()),
            (3, "shots/0003.jpg".into()),
            (1, "shots/0001.jpg".into()),
        ]
    );
    // Both requests with one Chrome id are kept, each of its tab.
    let requests: Vec<(u32, &str, Option<u16>)> = rec
        .requests
        .iter()
        .map(|r| (r.tab, r.url.as_str(), r.status))
        .collect();
    assert_eq!(
        requests,
        [
            (1, "https://app.test/api/me", Some(401)),
            (2, "https://auth.test/token", Some(200))
        ]
    );
    assert_eq!(rec.console.len(), 1);
    assert_eq!(rec.console[0].tab, 2);
    assert_eq!(rec.totals.requests, 2);
    assert_eq!(rec.totals.console_errors, 1);
    // The failed request's and the console error's timeline entries point at them after the merge.
    for (i, entry) in rec.timeline.iter().enumerate() {
        match entry {
            Entry::FailedRequest { index, .. } => {
                assert_eq!(rec.requests[*index].url, "https://app.test/api/me");
                assert_eq!(rec.entry_tab(i), 1);
            }
            Entry::ConsoleError { index, .. } => {
                assert_eq!(rec.console[*index].text, "popup failed");
                assert_eq!(rec.entry_tab(i), 2);
            }
            _ => {}
        }
    }
    let times: Vec<f64> = rec.timeline.iter().map(Entry::at).collect();
    assert!(times.windows(2).all(|w| w[0] <= w[1]), "{times:?}");
    assert_eq!(rec.timeline.len(), rec.entry_tabs.len());
}

#[test]
fn each_tab_has_a_replay_file_of_its_own() {
    let tmp = tempfile::tempdir().unwrap();
    let snapshot = |t: f64| {
        vec![
            json!({"type": 4, "timestamp": T0 + t, "data": {"href": "https://a.test/", "width": 800, "height": 600}}),
            json!({"type": 2, "timestamp": T0 + t, "data": {"node": {"type": 0, "id": 1, "childNodes": []}, "initialOffset": {"top": 0, "left": 0}}}),
        ]
    };
    let replay = |tab: u32, t: f64| FromExtension::Replay {
        session: scoped(tab),
        segment: "seg-1".into(),
        seq: 0,
        events: snapshot(t),
    };
    let dir = record(
        tmp.path(),
        vec![
            start(),
            replay(1, 10.0),
            open(2, 20.0, "https://b.test/", "B", Some(1)),
            replay(2, 30.0),
            end(40.0),
        ],
    );
    assert!(dir.join("replay.jsonl").is_file());
    assert!(dir.join("replay-tab2.jsonl").is_file());
    let meta: Value = serde_json::from_slice(&fs::read(dir.join("meta.json")).unwrap()).unwrap();
    assert_eq!(meta["replay"]["events"], 2);
    assert_eq!(meta["tab_replays"]["2"]["events"], 2);
    let rec = read_recording(&dir).unwrap();
    assert_eq!(rec.tab(2).unwrap().replay.as_ref().unwrap().events, 2);
    assert!(rec.tab(1).unwrap().replay.is_some());
}

#[test]
fn the_new_records_read_back() {
    for line in [
        r#"{"type":"in-tab","tab":2}"#,
        r#"{"type":"tab-open","t":1.0,"tab":2,"url":"u","title":"t","opener":1}"#,
        r#"{"type":"tab-close","t":2.0,"tab":2,"reason":"target_closed"}"#,
    ] {
        let record = Record::from_json(line.as_bytes()).unwrap();
        assert_eq!(serde_json::to_string(&record).unwrap(), line);
    }
}

#[test]
fn a_tab_that_could_not_join_is_said_not_recorded_and_a_tab_is_named_by_its_later_title() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = record(
        tmp.path(),
        vec![
            start(),
            FromExtension::TabSkipped {
                session: ID.into(),
                t: T0 + 10.0,
                url: "https://auth.test/silent?access_token=SECRET_SKIPPED".into(),
                reason: "closed, or could not be recorded, before joining".into(),
            },
            // Joined on its way to its first page: no title yet.
            open(2, 20.0, "https://auth.test/", "", Some(1)),
            step(2, 30.0, StepKind::Switch, "Sign in", "https://auth.test/", None),
            open(3, 40.0, "https://help.test/", "", Some(1)),
            FromExtension::TabClose {
                session: ID.into(),
                t: T0 + 50.0,
                tab: 3,
                reason: "target_closed".into(),
                title: "Help centre".into(),
            },
            end(60.0),
        ],
    );
    assert!(
        !fs::read_to_string(dir.join(EVENTS_FILE))
            .unwrap()
            .contains("SECRET_SKIPPED")
    );
    let rec = read_recording(&dir).unwrap();
    assert_eq!(rec.tabs_skipped.len(), 1);
    assert_eq!(rec.tabs_skipped[0].count, 1);
    assert_eq!(rec.tab(2).unwrap().label(), "Tab 2: Sign in");
    assert_eq!(rec.tab(3).unwrap().label(), "Tab 3: Help centre");
    let html = fs::read_to_string(stepcast::report::build(&dir).unwrap()).unwrap();
    assert!(
        html.contains("A tab opened during the recording (https://auth.test/silent"),
        "notice"
    );
    assert!(html.contains("was not recorded (closed, or could not be recorded, before joining)"));
}

#[test]
fn the_agent_brief_marks_steps_requests_and_errors_with_their_tab_only_with_tabs() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = record(tmp.path(), three_tabs());
    let brief = stepcast::report::brief::brief(&read_recording(&dir).unwrap(), None);
    assert!(brief.contains("[tab 1] Clicked"), "{brief}");
    assert!(brief.contains("[tab 2] Switched to tab 2: Sign in"), "{brief}");
    assert!(brief.contains("[tab 1] 0.2s GET 401"), "{brief}");
    assert!(brief.contains("[tab 2] 0.2s popup failed"), "{brief}");
    let one = tempfile::tempdir().unwrap();
    let dir = record(
        one.path(),
        vec![
            start(),
            step(1, 100.0, StepKind::Click, "Go", "https://app.test/", None),
            end(200.0),
        ],
    );
    let brief = stepcast::report::brief::brief(&read_recording(&dir).unwrap(), None);
    assert!(!brief.contains("[tab"), "{brief}");
}
