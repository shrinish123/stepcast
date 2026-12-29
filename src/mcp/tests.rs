//! Tests of the MCP tools against sessions recorded through the host's store,
//! and of the recording tools against a stand-in for the host's control socket.

use super::session_view::{
    self as view,
    tests::{PIXEL_WEBP, SESSION, record_sample},
};
use super::tools::{Output, ToolResult, Tools, definitions};
use super::{to_result, tool_list};
use crate::host::store::SessionStore;
use crate::image::ImageFormat;
use crate::paths::Paths;
use crate::protocol::{
    Busy, ControlRequest, ControlResponse, Element, FailedSession, FromExtension, Navigation,
    STILL_RECORDING, ShotWait, StepKind, WaitOutcome,
};
use crate::report::model::LISTED_STEPS;
use serde_json::{Map, Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::thread::{self, JoinHandle};

const NEWER: &str = "2026-12-25T09-00-00-000-t2";

fn setup() -> (tempfile::TempDir, Paths, Tools) {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(tmp.path());
    record_sample(&paths, SESSION, true);
    let tools = Tools::new(paths.clone());
    (tmp, paths, tools)
}

fn call(tools: &Tools, name: &str, args: Value) -> ToolResult {
    let Value::Object(args) = args else {
        panic!("arguments are an object")
    };
    tools.call(name, &args).expect("the tool exists")
}

/// The JSON a tool returned, checked against the tool's output schema.
fn ok(tools: &Tools, name: &str, args: Value) -> Value {
    match call(tools, name, args) {
        Ok(Output::Json(value)) => {
            conforms(name, &value);
            value
        }
        Ok(Output::Image { .. }) => panic!("{name} returned an image"),
        Err(err) => panic!("{name} failed: {err}"),
    }
}

fn err(tools: &Tools, name: &str, args: Value) -> String {
    match call(tools, name, args) {
        Err(err) => err,
        Ok(out) => panic!("{name} should have failed, got {out:?}"),
    }
}

/// The top level of `value` matches the tool's output schema: required
/// fields are present and every described field has its declared type.
fn conforms(name: &str, value: &Value) {
    let def = definitions().into_iter().find(|d| d.name == name).unwrap();
    let schema = &def.output_schema;
    assert_eq!(schema["type"], "object");
    for key in schema["required"].as_array().unwrap() {
        let key = key.as_str().unwrap();
        assert!(
            value.get(key).is_some(),
            "{name}: required field {key} missing in {value}"
        );
    }
    for (key, prop) in schema["properties"].as_object().unwrap() {
        let Some(field) = value.get(key) else { continue };
        let types: Vec<&str> = match &prop["type"] {
            Value::String(t) => vec![t.as_str()],
            Value::Array(ts) => ts.iter().map(|t| t.as_str().unwrap()).collect(),
            _ => continue,
        };
        let matches = types.iter().any(|t| match *t {
            "string" => field.is_string(),
            "integer" => field.is_u64() || field.is_i64(),
            "boolean" => field.is_boolean(),
            "array" => field.is_array(),
            "object" => field.is_object(),
            "null" => field.is_null(),
            other => panic!("unexpected schema type {other}"),
        });
        assert!(matches, "{name}: field {key} = {field} is not {types:?}");
    }
}

#[test]
fn tool_definitions_suit_mcp_clients() {
    let tools = tool_list();
    assert_eq!(tools.len(), 12);
    let mut names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    for tool in &tools {
        let name = tool.name.as_ref();
        assert!(
            name.len() <= 64 && name.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
            "{name}"
        );
        let description = tool.description.as_deref().unwrap();
        assert!(
            description.len() <= 2_000,
            "{name}: description is {} bytes",
            description.len()
        );
        assert_eq!(tool.input_schema["type"], "object", "{name}");
        assert_eq!(tool.input_schema["additionalProperties"], false, "{name}");
        assert_eq!(tool.output_schema.as_ref().unwrap()["type"], "object", "{name}");
        let annotations = tool.annotations.as_ref().unwrap();
        // Only the export replaces something: the session.har before it.
        assert_eq!(annotations.destructive_hint, Some(name == "export_har"), "{name}");
        assert!(tool.title.is_some(), "{name}");
    }
    let reading = [
        "list_sessions",
        "get_summary",
        "get_steps",
        "get_network",
        "get_request",
        "get_console",
        "get_dom_at",
    ];
    for name in reading {
        let tool = tools.iter().find(|t| t.name == name).unwrap();
        assert_eq!(
            tool.annotations.as_ref().unwrap().read_only_hint,
            Some(true),
            "{name}"
        );
        assert!(
            tool.description.as_deref().unwrap().contains("untrusted"),
            "{name}"
        );
    }
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), 12, "names are unique");
}

#[test]
fn unknown_tools_and_arguments_are_refused() {
    let (_tmp, _paths, tools) = setup();
    assert!(tools.call("run_javascript", &Map::new()).is_none());
    let e = err(&tools, "get_summary", json!({"sesion": SESSION}));
    assert!(
        e.contains("unknown argument \"sesion\"") && e.contains("session"),
        "{e}"
    );
    let e = err(&tools, "stop_recording", json!({"now": true}));
    assert!(
        e.contains("unknown argument \"now\"") && e.contains("title, description"),
        "{e}"
    );
    let e = err(&tools, "start_recording", json!({"title": "x"}));
    assert!(e.contains("unknown argument \"title\""), "{e}");
    assert!(err(&tools, "get_steps", json!({"limit": "ten"})).contains("whole number"));
    assert!(err(&tools, "get_steps", json!({"limit": 0})).contains("at least 1"));
    assert!(err(&tools, "get_steps", json!({"limit": 5000})).contains("at most 200"));
    assert!(err(&tools, "get_network", json!({"failed_only": "yes"})).contains("true or false"));
    assert!(err(&tools, "get_summary", json!({"session": 7})).contains("must be a string"));
    // `null` and whole-number floats are accepted, as some clients send them.
    ok(&tools, "get_steps", json!({"limit": 2.0, "offset": null}));
}

#[test]
fn list_sessions_is_newest_first_and_paged() {
    let (_tmp, paths, tools) = setup();
    record_sample(&paths, NEWER, false);
    let page = ok(&tools, "list_sessions", json!({"limit": 1}));
    assert_eq!(page["total"], 2);
    assert_eq!(page["next_offset"], 1);
    let first = &page["items"][0];
    assert_eq!(first["name"], NEWER);
    assert_eq!(first["complete"], false);
    assert_eq!(first["report"], Value::Null);
    assert_eq!(first["title"], "Login");
    assert_eq!(first["started"], "2025-12-24T10:00:00.000Z");

    let page = ok(&tools, "list_sessions", json!({"offset": 1}));
    assert_eq!(page["items"][0]["name"], SESSION);
    assert_eq!(page["items"][0]["complete"], true);
    assert_eq!(page["next_offset"], Value::Null);
}

#[test]
fn get_summary_defaults_to_the_newest_session() {
    let (_tmp, paths, tools) = setup();
    let summary = ok(&tools, "get_summary", json!({}));
    assert_eq!(summary["session"], SESSION);
    assert_eq!(summary["counts"]["failed_requests"], 1);
    assert_eq!(summary["report"], Value::Null);

    crate::report::build(&paths.session(SESSION)).unwrap();
    let summary = ok(&tools, "get_summary", json!({"session": SESSION}));
    assert!(summary["report"].as_str().unwrap().ends_with("report.html"));

    record_sample(&paths, NEWER, false);
    let summary = ok(&tools, "get_summary", json!({}));
    assert_eq!(summary["session"], NEWER);
    assert_eq!(summary["complete"], false);
    assert_eq!(summary["end_reason"], Value::Null);

    let e = err(&tools, "get_summary", json!({"session": "../../etc"}));
    assert!(e.contains("list_sessions"), "{e}");
}

#[test]
fn get_summary_says_which_stretches_were_recorded_without_the_debugger() {
    let (_tmp, paths, tools) = setup();
    let summary = ok(&tools, "get_summary", json!({}));
    assert_eq!(summary["debugger_free"], json!([]));
    assert_eq!(summary["screenshots_skipped"], json!([]));

    let dir = paths.session(NEWER);
    fs::create_dir_all(&dir).unwrap();
    let events = [
        json!({"type": "session-start", "t": 1000.0, "url": "https://app.test/", "title": "Checkout"}),
        json!({"type": "capture-mode", "t": 1000.0, "mode": "no-debugger", "reason": "Chrome refused the debugger"}),
        json!({"type": "shot-skipped", "t": 1500.0, "label": "start", "reason": "the tab was not on screen"}),
        json!({"type": "capture-mode", "t": 3000.0, "mode": "debugger", "reason": "Chrome let stepcast debug the tab again"}),
        json!({"type": "capture-mode", "t": 4000.0, "mode": "no-debugger", "reason": "Chrome cut off the debugger"}),
        json!({"type": "session-end", "t": 4500.0, "reason": "target_closed"}),
    ];
    let text: String = events.iter().map(|l| format!("{l}\n")).collect();
    fs::write(dir.join("events.jsonl"), text).unwrap();
    let summary = ok(&tools, "get_summary", json!({}));
    assert_eq!(
        summary["debugger_free"],
        json!([
            {"from_ms": 0, "to_ms": 2000, "reason": "Chrome refused the debugger"},
            {"from_ms": 3000, "to_ms": null, "reason": "Chrome cut off the debugger"},
        ])
    );
    assert_eq!(
        summary["screenshots_skipped"],
        json!([{"reason": "the tab was not on screen", "count": 1}])
    );
    assert_eq!(summary["end_reason"], "target_closed");
}

#[test]
fn get_summary_says_whether_the_session_has_a_video() {
    let (_tmp, paths, tools) = setup();
    assert_eq!(ok(&tools, "get_summary", json!({}))["video"], Value::Null);

    let dir = paths.session(NEWER);
    fs::create_dir_all(&dir).unwrap();
    let events = [
        json!({"type": "session-start", "t": 1000.0, "url": "https://app.test/", "title": "Video"}),
        json!({"type": "video", "t": 1200.0, "file": "video.webm", "source": "screencast", "mime": "video/webm;codecs=vp9"}),
        json!({"type": "video-end", "t": 4200.0, "reason": "stopped", "bytes": 4}),
        json!({"type": "session-end", "t": 4500.0, "reason": "stopped"}),
    ];
    let text: String = events.iter().map(|l| format!("{l}\n")).collect();
    fs::write(dir.join("events.jsonl"), text).unwrap();
    fs::write(dir.join("video.webm"), [0x1a, 0x45, 0xdf, 0xa3]).unwrap();
    let video = &ok(&tools, "get_summary", json!({}))["video"];
    assert_eq!(
        *video,
        json!({
            "recorded": true,
            "file": dir.join("video.webm").display().to_string(),
            "bytes": 4,
            "source": "screencast",
            "mime": "video/webm;codecs=vp9",
            "starts_at_ms": 200,
            "duration_ms": 3000,
            "end_reason": "stopped",
        })
    );

    let failed = [
        json!({"type": "session-start", "t": 1000.0, "url": "https://app.test/", "title": "Video"}),
        json!({"type": "video-end", "t": 1100.0, "reason": "no frames came", "bytes": 0}),
    ];
    let text: String = failed.iter().map(|l| format!("{l}\n")).collect();
    fs::write(dir.join("events.jsonl"), text).unwrap();
    assert_eq!(
        ok(&tools, "get_summary", json!({}))["video"],
        json!({"recorded": false, "error": "no frames came"})
    );
}

#[test]
fn get_steps_pages_through_the_timeline() {
    let (_tmp, _paths, tools) = setup();
    let page = ok(&tools, "get_steps", json!({"limit": 2}));
    assert_eq!(page["session"], SESSION);
    assert_eq!(page["total"], 4);
    assert_eq!(page["returned"], 2);
    assert_eq!(page["next_offset"], 2);
    assert_eq!(page["items"][0]["kind"], "click");
    assert!(page["note"].as_str().unwrap().contains("suggested_locator"));
    let rest = ok(&tools, "get_steps", json!({"offset": 2}));
    let kinds: Vec<_> = rest["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["kind"].clone())
        .collect();
    assert_eq!(kinds, [json!("input"), json!("navigation")]);
    assert_eq!(rest["items"][0]["index"], 2);
    let past_end = ok(&tools, "get_steps", json!({"offset": 10}));
    assert_eq!(past_end["returned"], 0);
    assert_eq!(past_end["next_offset"], Value::Null);
}

#[test]
fn get_network_filters_and_get_request_shows_one() {
    let (_tmp, _paths, tools) = setup();
    let all = ok(&tools, "get_network", json!({}));
    assert_eq!(all["total"], 2);
    let failed = ok(&tools, "get_network", json!({"failed_only": true}));
    assert_eq!(failed["total"], 1);
    assert_eq!(failed["items"][0]["index"], 0);
    assert_eq!(failed["items"][0]["status"], 500);
    assert_eq!(failed["items"][0]["method"], "POST");
    assert_eq!(failed["items"][0]["duration_ms"], 100);
    let by_url = ok(&tools, "get_network", json!({"url_contains": "/HOME"}));
    assert_eq!(by_url["items"][0]["index"], 1);
    let by_type = ok(
        &tools,
        "get_network",
        json!({"resource_type": "fetch", "method": "post"}),
    );
    assert_eq!(by_type["total"], 1);
    let none = ok(&tools, "get_network", json!({"resource_type": "Image"}));
    assert_eq!(none["total"], 0);
    assert_eq!(none["requests_in_session"], 2);
    assert_eq!(none["requests_omitted"], 0);
    assert_eq!(all["items"][0]["served_from"], Value::Null);
    assert_eq!(all["items"][1]["served_from"], "disk cache");

    let detail = ok(&tools, "get_request", json!({"index": 0}));
    assert_eq!(detail["details_kept"], true);
    assert_eq!(detail["request_body"], "{\"user\":\"ana\"}");
    let auth = detail["request_headers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["name"] == "Authorization")
        .unwrap();
    assert!(
        !auth["value"].as_str().unwrap().contains("secret-token-123"),
        "{auth}"
    );
    let e = err(&tools, "get_request", json!({"index": 9}));
    assert!(e.contains("has 2"), "{e}");
    assert!(err(&tools, "get_request", json!({})).contains("index is required"));
}

#[test]
fn get_console_filters_by_lowest_level() {
    let (_tmp, _paths, tools) = setup();
    assert_eq!(ok(&tools, "get_console", json!({}))["total"], 2);
    let errors = ok(&tools, "get_console", json!({"level": "error"}));
    assert_eq!(errors["total"], 1);
    assert_eq!(errors["items"][0]["text"], "login failed: 500");
    assert_eq!(errors["items"][0]["source"], "page");
    assert_eq!(ok(&tools, "get_console", json!({"level": "log"}))["total"], 2);
    assert!(err(&tools, "get_console", json!({"level": "fatal"})).contains("one of debug"));
}

#[test]
fn export_har_writes_into_the_session_folder() {
    let (_tmp, paths, tools) = setup();
    let out = ok(&tools, "export_har", json!({"session": SESSION}));
    assert_eq!(out["entries"], 2);
    let path = paths.session(SESSION).join("session.har");
    assert_eq!(out["path"], path.display().to_string());
    let har: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(har["log"]["version"], "1.2");
}

/// The picture `get_screenshot` returns for `args`, checked against its schema.
fn screenshot(tools: &Tools, args: Value) -> (Value, Vec<u8>, ImageFormat) {
    match call(tools, "get_screenshot", args) {
        Ok(Output::Image { info, bytes, format }) => {
            conforms("get_screenshot", &info);
            (info, bytes, format)
        }
        other => panic!("expected an image, got {other:?}"),
    }
}

#[test]
fn get_screenshot_returns_the_jpeg_of_an_older_session() {
    let (_tmp, paths, tools) = setup();
    let by = |args: Value| screenshot(&tools, args);
    let (info, jpeg, format) = by(json!({"index": 0}));
    assert!(jpeg.starts_with(&[0xFF, 0xD8, 0xFF]));
    assert_eq!(format, ImageFormat::Jpeg);
    assert_eq!(info["label"], "after click");
    assert_eq!(info["t_ms"], 150);
    assert_eq!(info["unchanged"], false);
    assert_eq!(by(json!({"step": 1})).1, jpeg);
    assert_eq!(by(json!({})).1, jpeg, "the last screenshot by default");

    assert!(err(&tools, "get_screenshot", json!({"index": 1})).contains("has 1"));
    assert!(err(&tools, "get_screenshot", json!({"step": 0})).contains("no step 0"));
    assert!(err(&tools, "get_screenshot", json!({"step": 99})).contains("no step 99"));
    assert!(err(&tools, "get_screenshot", json!({"index": 0, "step": 1})).contains("not both"));

    // Only files inside shots/ are read, whatever the events file says.
    let events = paths.session(SESSION).join("events.jsonl");
    let text = fs::read_to_string(&events)
        .unwrap()
        .replace("shots/0001.jpg", "../../secret.jpg");
    fs::write(&events, text).unwrap();
    assert!(err(&tools, "get_screenshot", json!({"index": 0})).contains("missing"));
}

/// A click on the button `name` in session [`NEWER`].
fn click(t: f64, name: &str) -> FromExtension {
    FromExtension::Step {
        session: NEWER.into(),
        t,
        kind: StepKind::Click,
        element: Element {
            role: "button".into(),
            name: name.into(),
            ..Element::default()
        },
        url: "https://app.test/".into(),
        value: None,
        navigation: None,
        source: None,
    }
}

/// A WebP screenshot after a click in session [`NEWER`], or an unchanged one.
fn shot_after_click(t: f64, unchanged: bool, wait: Option<ShotWait>) -> FromExtension {
    FromExtension::Shot {
        session: NEWER.into(),
        t,
        label: "after click".into(),
        data: if unchanged {
            String::new()
        } else {
            PIXEL_WEBP.into()
        },
        unchanged,
        wait,
    }
}

/// Records session [`NEWER`] from `msgs`, between its start at 1000 and its end at 3000.
fn record_newer(paths: &Paths, msgs: Vec<FromExtension>) {
    let mut store = SessionStore::new(paths.sessions());
    let start = FromExtension::SessionStart {
        limits: Vec::new(),
        session: NEWER.into(),
        t: 1000.0,
        url: "https://app.test/".into(),
        title: "App".into(),
        request: None,
        redact: true,
    };
    let end = FromExtension::SessionEnd {
        session: NEWER.into(),
        t: 3000.0,
        reason: "stopped".into(),
    };
    for msg in std::iter::once(start).chain(msgs).chain([end]) {
        store.handle(msg).unwrap();
    }
}

/// Records a session with a WebP after a click and an unchanged screenshot
/// after the next one, as the extension sends them.
fn record_webp_session(paths: &Paths) {
    record_newer(
        paths,
        vec![
            click(1100.0, "Open"),
            shot_after_click(1500.0, false, None),
            click(2100.0, "Open again"),
            shot_after_click(2500.0, true, None),
        ],
    );
}

#[test]
fn a_click_that_opens_a_page_keeps_its_screenshot() {
    let (_tmp, paths, tools) = setup();
    let navigated = FromExtension::Cdp {
        session: NEWER.into(),
        t: 1400.0,
        method: "Page.frameNavigated".into(),
        params: json!({"frame": {"id": "top", "url": "https://app.test/next"}}),
    };
    let wait = ShotWait {
        step: 1100.0,
        ms: 900,
        outcome: WaitOutcome::Settled,
        busy: vec![],
    };
    // The screenshot waited for the new page, so it comes after the page change.
    record_newer(
        &paths,
        vec![
            click(1100.0, "Next"),
            navigated,
            shot_after_click(2000.0, false, Some(wait)),
        ],
    );
    let steps = ok(&tools, "get_steps", json!({"session": NEWER}));
    let items = steps["items"].as_array().unwrap();
    let kinds: Vec<_> = items.iter().map(|item| item["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["click", "navigation"]);
    assert_eq!(items[0]["screenshot"], 0);
    assert_eq!(items[0]["screenshot_wait"]["outcome"], "settled");
    assert!(items[1].get("screenshot").is_none());
    let (info, _, _) = screenshot(&tools, json!({"session": NEWER, "step": 1}));
    assert_eq!(info["index"], 0);
}

#[test]
fn screenshots_say_how_they_waited_for_the_page_and_belong_to_their_own_step() {
    let (_tmp, paths, tools) = setup();
    let wait = |step: f64, ms: u64, outcome: WaitOutcome, busy: Vec<Busy>| {
        Some(ShotWait {
            step,
            ms,
            outcome,
            busy,
        })
    };
    // The second click came 200 ms after the first, before its page
    // settled, so the first one's screenshot was taken just after it.
    record_newer(
        &paths,
        vec![
            click(1100.0, "Open"),
            click(1300.0, "Save"),
            shot_after_click(
                1310.0,
                false,
                wait(1100.0, 210, WaitOutcome::NextStep, vec![Busy::Network]),
            ),
            shot_after_click(1900.0, true, wait(1300.0, 600, WaitOutcome::Settled, vec![])),
        ],
    );
    let steps = ok(&tools, "get_steps", json!({"session": NEWER}));
    let items = steps["items"].as_array().unwrap();
    let linked: Vec<_> = items
        .iter()
        .map(|item| {
            (
                item["element"]["name"].clone(),
                item["screenshot"].clone(),
                item["screenshot_wait"].clone(),
            )
        })
        .collect();
    assert_eq!(
        linked,
        [
            (
                json!("Open"),
                json!(0),
                json!({"step_t_ms": 100, "waited_ms": 210, "outcome": "next-step", "busy": ["network"]})
            ),
            (
                json!("Save"),
                json!(1),
                json!({"step_t_ms": 300, "waited_ms": 600, "outcome": "settled"})
            ),
        ]
    );
    let (info, _, _) = screenshot(&tools, json!({"session": NEWER, "step": 2}));
    assert_eq!(info["index"], 1);
    assert_eq!(info["unchanged"], true);
    assert_eq!(info["t_ms"], 900);
    assert_eq!(
        info["wait"],
        json!({"step_t_ms": 300, "waited_ms": 600, "outcome": "settled"})
    );
}

#[test]
fn a_screenshot_of_a_step_past_the_listed_ones_is_not_said_to_be_a_listed_steps_wait() {
    let (_tmp, paths, tools) = setup();
    // One click more than is listed, then its screenshot.
    let at = |i: usize| 1000.0 + i as f64 * 0.1;
    let unlisted = at(LISTED_STEPS);
    let mut msgs: Vec<_> = (0..=LISTED_STEPS).map(|i| click(at(i), "Next")).collect();
    msgs.push(shot_after_click(
        unlisted + 600.0,
        false,
        Some(ShotWait {
            step: unlisted,
            ms: 600,
            outcome: WaitOutcome::Settled,
            busy: vec![],
        }),
    ));
    record_newer(&paths, msgs);
    let last = LISTED_STEPS - 1;
    let page = ok(&tools, "get_steps", json!({"session": NEWER, "offset": last}));
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    // Listed with the step before it, whose wait it was not.
    assert_eq!(items[0]["screenshot"], 0);
    assert!(items[0].get("screenshot_wait").is_none(), "{}", items[0]);
    let (info, _, _) = screenshot(&tools, json!({"session": NEWER, "step": LISTED_STEPS}));
    assert_eq!(info["index"], 0);
    // The screenshot itself still says which step it waited for.
    assert_eq!(info["wait"]["step_t_ms"], unlisted.round() as i64 - 1000);
    let e = err(
        &tools,
        "get_screenshot",
        json!({"session": NEWER, "step": LISTED_STEPS + 1}),
    );
    assert!(e.contains("no step"), "{e}");
}

/// A click on a submit button reports a submit too, which is dropped as the
/// click's act: a screenshot that waited for the submit is the click's.
#[test]
fn a_screenshot_that_waited_for_a_dropped_submit_belongs_to_its_click() {
    let (_tmp, paths, tools) = setup();
    let submitted = FromExtension::Step {
        session: NEWER.into(),
        t: 1101.0,
        kind: StepKind::Submit,
        element: Element::default(),
        url: "https://app.test/".into(),
        value: None,
        navigation: None,
        source: None,
    };
    let wait = ShotWait {
        step: 1101.0,
        ms: 400,
        outcome: crate::protocol::WaitOutcome::Settled,
        busy: Vec::new(),
    };
    record_newer(
        &paths,
        vec![
            click(1100.0, "Sign in"),
            submitted,
            // A note and a page change between the click and its screenshot.
            FromExtension::Mark {
                session: NEWER.into(),
                t: 1200.0,
                text: "during the load".into(),
            },
            FromExtension::Cdp {
                session: NEWER.into(),
                t: 1300.0,
                method: "Page.frameNavigated".into(),
                params: json!({"frame": {"id": "top", "url": "https://app.test/home"}}),
            },
            shot_after_click(1501.0, false, Some(wait)),
        ],
    );
    let steps = ok(&tools, "get_steps", json!({"session": NEWER}));
    let items = steps["items"].as_array().unwrap();
    let click_item = items.iter().find(|item| item["step"] == 1).unwrap();
    assert_eq!(click_item["screenshot"], 0, "{click_item}");
    assert!(click_item.get("screenshot_wait").is_some(), "{click_item}");
    let (info, _, _) = screenshot(&tools, json!({"session": NEWER, "step": 1}));
    assert_eq!(info["index"], 0);
    assert_eq!(info["wait"]["step_t_ms"], 100, "the click's time: {info}");
    assert_eq!(info["wait"]["waited_ms"], 401, "{info}");
}

/// The report numbers steps only, while `index` counts notes and page
/// changes too: "step 3" must mean the same to both.
#[test]
fn steps_and_screenshots_are_found_by_the_number_the_report_shows() {
    let (_tmp, paths, tools) = setup();
    let note = |t: f64| FromExtension::Mark {
        session: NEWER.into(),
        t,
        text: "Look here".into(),
    };
    let page_change = |t: f64, url: &str| FromExtension::Cdp {
        session: NEWER.into(),
        t,
        method: "Page.frameNavigated".into(),
        params: json!({"frame": {"id": "top", "url": url}}),
    };
    let typed = FromExtension::Step {
        session: NEWER.into(),
        t: 1700.0,
        kind: StepKind::Navigate,
        element: Element::default(),
        url: "https://app.test/typed".into(),
        value: None,
        navigation: Some(Navigation::Open),
        source: None,
    };
    // A click on a submit button reports the submit too, at once: one step
    // in the report and here.
    let submitted = FromExtension::Step {
        session: NEWER.into(),
        t: 1110.0,
        kind: StepKind::Submit,
        element: Element::default(),
        url: "https://app.test/".into(),
        value: None,
        navigation: None,
        source: None,
    };
    record_newer(
        &paths,
        vec![
            note(1050.0),
            click(1100.0, "First"),
            submitted,
            note(1200.0),
            page_change(1600.0, "https://app.test/redirected"),
            typed,
            note(1800.0),
            note(1850.0),
            click(2100.0, "Third"),
            shot_after_click(2500.0, false, None),
        ],
    );

    let steps = ok(&tools, "get_steps", json!({"session": NEWER}));
    let items = steps["items"].as_array().unwrap();
    let numbered: Vec<_> = items
        .iter()
        .map(|item| (item["kind"].as_str().unwrap(), item["step"].as_u64()))
        .collect();
    assert_eq!(
        numbered,
        [
            ("note", None),
            ("click", Some(1)),
            ("note", None),
            ("navigation", None),
            ("navigate", Some(2)),
            ("note", None),
            ("note", None),
            ("click", Some(3)),
        ]
    );

    let loaded = view::load(NEWER, &paths.session(NEWER)).unwrap();
    let page = crate::report::view::ReportPage::new(&loaded.recording, &|_| None);
    let shown: Vec<_> = page
        .timeline
        .iter()
        .filter(|row| row.numbered)
        .map(|row| row.marker.parse::<u64>().unwrap())
        .collect();
    let listed: Vec<_> = items.iter().filter_map(|item| item["step"].as_u64()).collect();
    assert_eq!(listed, shown);

    let from = ok(
        &tools,
        "get_steps",
        json!({"session": NEWER, "step": 3, "limit": 1}),
    );
    assert_eq!(from["items"][0]["element"]["name"], "Third");
    assert_eq!(from["offset"], items.len() - 1);
    let (info, _, _) = screenshot(&tools, json!({"session": NEWER, "step": 3}));
    assert_eq!(info["index"], 0);
    let none = err(&tools, "get_screenshot", json!({"session": NEWER, "step": 2}));
    assert!(none.contains("no screenshot was taken after step 2"), "{none}");
    let past = err(&tools, "get_steps", json!({"session": NEWER, "step": 4}));
    assert!(past.contains("the session has 3 steps"), "{past}");
    let both = err(
        &tools,
        "get_steps",
        json!({"session": NEWER, "step": 1, "offset": 0}),
    );
    assert!(both.contains("not both"), "{both}");
}

#[test]
fn get_screenshot_returns_webp_and_says_which_are_unchanged() {
    let (_tmp, paths, tools) = setup();
    record_webp_session(&paths);
    let by = |args: Value| screenshot(&tools, args);
    let (info, webp, format) = by(json!({"session": NEWER, "step": 1}));
    assert_eq!(format, ImageFormat::Webp);
    assert!(webp.starts_with(b"RIFF"));
    assert_eq!(
        (info["index"].clone(), info["unchanged"].clone()),
        (json!(0), json!(false))
    );
    let (info, repeated, format) = by(json!({"session": NEWER, "step": 2}));
    assert_eq!(
        (info["index"].clone(), info["unchanged"].clone()),
        (json!(1), json!(true))
    );
    assert_eq!(
        (repeated, format),
        (webp, ImageFormat::Webp),
        "the picture it repeats"
    );
    assert_eq!(info["t_ms"], 1500);
    assert_eq!(info["screenshots"], 2);
    assert!(info.get("wait").is_none(), "recorded without one: {info}");

    // The MIME type comes from the bytes, which the client decodes.
    let shot = paths.session(NEWER).join("shots/0001.webp");
    fs::write(&shot, [0xFF, 0xD8, 0xFF, 0xE0]).unwrap();
    assert_eq!(by(json!({"session": NEWER, "index": 0})).2, ImageFormat::Jpeg);
    fs::write(&shot, b"<html>").unwrap();
    let message = err(&tools, "get_screenshot", json!({"session": NEWER, "index": 0}));
    assert!(message.contains("neither a WebP nor a JPEG"), "{message}");
}

#[test]
fn oversized_screenshots_are_refused() {
    let (_tmp, paths, tools) = setup();
    let shot = paths.session(SESSION).join("shots/0001.jpg");
    let mut big = vec![0xFF, 0xD8, 0xFF];
    big.resize(2 * 1024 * 1024, 0);
    fs::write(&shot, big).unwrap();
    let message = err(&tools, "get_screenshot", json!({"index": 0}));
    assert!(message.contains("open the report"), "{message}");
    let shown = std::path::absolute(&shot).unwrap();
    assert!(shown.is_absolute());
    assert!(message.contains(&shown.display().to_string()), "{message}");
}

#[test]
fn reading_tools_follow_a_session_as_it_grows() {
    let (_tmp, paths, tools) = setup();
    assert_eq!(ok(&tools, "get_console", json!({}))["total"], 2);
    let events = paths.session(SESSION).join("events.jsonl");
    let mut text = fs::read_to_string(&events).unwrap();
    text.push_str(
        r#"{"type":"cdp","t":1766570402500.0,"method":"Runtime.exceptionThrown","params":{"exceptionDetails":{"text":"Uncaught boom"}}}"#,
    );
    text.push('\n');
    fs::write(&events, text).unwrap();
    assert_eq!(
        ok(&tools, "get_console", json!({}))["total"],
        3,
        "the cached copy was refreshed"
    );
}

#[test]
fn large_pages_are_cut_by_size() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(tmp.path());
    let dir = paths.session(SESSION);
    fs::create_dir_all(&dir).unwrap();
    let mut lines =
        vec![json!({"type": "session-start", "t": 0.0, "url": "https://a.test/", "title": ""}).to_string()];
    for i in 0..200 {
        lines.push(
            json!({"type": "cdp", "t": f64::from(i), "method": "Runtime.consoleAPICalled",
                "params": {"type": "log", "args": [{"type": "string", "value": "x".repeat(1_900)}]}})
            .to_string(),
        );
    }
    fs::write(dir.join("events.jsonl"), lines.join("\n") + "\n").unwrap();
    let tools = Tools::new(paths);
    let page = ok(&tools, "get_console", json!({"limit": 200}));
    let returned = page["returned"].as_u64().unwrap();
    assert!(returned > 0 && returned < 200, "{returned}");
    assert_eq!(page["truncated_by_size"], true);
    assert_eq!(page["next_offset"], returned);
    assert!(page.to_string().len() < 45_000);
}

#[test]
fn results_become_mcp_tool_results() {
    let result = to_result(Ok(Output::Json(json!({"a": 1}))));
    let value = serde_json::to_value(&result).unwrap();
    assert_eq!(value["structuredContent"], json!({"a": 1}));
    assert_eq!(value["content"][0], json!({"type": "text", "text": "{\"a\":1}"}));
    assert_eq!(value["isError"], false);

    let result = to_result(Ok(Output::Image {
        info: json!({"index": 0}),
        bytes: vec![0xFF, 0xD8, 0xFF],
        format: ImageFormat::Jpeg,
    }));
    let value = serde_json::to_value(&result).unwrap();
    assert_eq!(
        value["content"][1],
        json!({"type": "image", "data": "/9j/", "mimeType": "image/jpeg"})
    );
    let result = to_result(Ok(Output::Image {
        info: json!({"index": 0}),
        bytes: b"RIFF\0\0\0\0WEBP".to_vec(),
        format: ImageFormat::Webp,
    }));
    let value = serde_json::to_value(&result).unwrap();
    assert_eq!(value["content"][1]["mimeType"], "image/webp");

    let value = serde_json::to_value(to_result(Err("no session".into()))).unwrap();
    assert_eq!(value["isError"], true);
    assert_eq!(value["content"][0]["text"], "no session");
    assert!(value.get("structuredContent").is_none());
}

// --- Recording tools, against a stand-in for the host -----------------------

/// Answers one request on the control socket with `reply`, after running
/// `before_reply` (to change the session folders the way the host would).
/// Returns the request it received.
fn fake_host(
    paths: &Paths,
    reply: ControlResponse,
    before_reply: impl FnOnce() + Send + 'static,
) -> JoinHandle<ControlRequest> {
    let listener = UnixListener::bind(paths.control_socket()).unwrap();
    thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&conn).read_line(&mut line).unwrap();
        before_reply();
        serde_json::to_writer(&mut conn, &reply).unwrap();
        conn.write_all(b"\n").unwrap();
        serde_json::from_str(line.trim()).unwrap()
    })
}

#[test]
fn start_recording_names_the_new_session() {
    let (_tmp, paths, tools) = setup();
    let new_dir = paths.session(NEWER);
    let host = fake_host(&paths, ControlResponse::ok(), move || {
        fs::create_dir_all(new_dir).unwrap()
    });
    let out = ok(&tools, "start_recording", json!({"match": " localhost:3000 "}));
    assert_eq!(
        host.join().unwrap(),
        ControlRequest::Start {
            url_match: Some("localhost:3000".into()),
            video: false,
            redact: true,
        }
    );
    assert_eq!(out["recording"], true);
    assert_eq!(out["sessions"], json!([NEWER]));
    assert_eq!(out["limits"], json!([]));
}

#[test]
fn start_recording_says_what_the_recording_will_lack() {
    let (_tmp, paths, tools) = setup();
    let limits = vec!["Chrome refused the debugger: screenshots are skipped.".to_owned()];
    let host = fake_host(
        &paths,
        ControlResponse::Ok {
            limits: limits.clone(),
            redacted: true,
        },
        || {},
    );
    let out = ok(&tools, "start_recording", json!({}));
    host.join().unwrap();
    assert_eq!(out["limits"], json!(limits));
}

#[test]
fn start_recording_asks_for_video_only_when_told_to() {
    let (_tmp, paths, tools) = setup();
    let host = fake_host(&paths, ControlResponse::ok(), || {});
    let out = ok(&tools, "start_recording", json!({"video": true}));
    assert_eq!(
        host.join().unwrap(),
        ControlRequest::Start {
            url_match: None,
            video: true,
            redact: true,
        }
    );
    assert_eq!(out["video"], true);
    assert!(err(&tools, "start_recording", json!({"video": "yes"})).contains("true or false"));
}

#[test]
fn start_recording_turns_redaction_off_only_when_told_to() {
    let (_tmp, paths, tools) = setup();
    let host = fake_host(
        &paths,
        ControlResponse::Ok {
            limits: Vec::new(),
            redacted: false,
        },
        || {},
    );
    let out = ok(&tools, "start_recording", json!({"redact": false}));
    assert_eq!(
        host.join().unwrap(),
        ControlRequest::Start {
            url_match: None,
            video: false,
            redact: false,
        }
    );
    assert_eq!(out["redact"], false);
    for bad in [json!("false"), json!(0)] {
        assert!(
            err(&tools, "start_recording", json!({"redact": bad})).contains("true or false"),
            "{bad}"
        );
    }
}

#[test]
fn start_recording_relays_the_extension_error() {
    let (_tmp, paths, tools) = setup();
    let host = fake_host(
        &paths,
        ControlResponse::Error {
            message: "no tab matches localhost:9".into(),
        },
        || {},
    );
    assert_eq!(
        err(&tools, "start_recording", json!({"match": "localhost:9"})),
        "no tab matches localhost:9"
    );
    assert_eq!(
        host.join().unwrap(),
        ControlRequest::Start {
            url_match: Some("localhost:9".into()),
            video: false,
            redact: true,
        }
    );
}

#[test]
fn add_note_sends_a_mark() {
    let (_tmp, paths, tools) = setup();
    let host = fake_host(&paths, ControlResponse::ok(), || {});
    let out = ok(&tools, "add_note", json!({"text": "Submitted the form"}));
    assert_eq!(out["added"], true);
    assert_eq!(
        host.join().unwrap(),
        ControlRequest::Mark {
            text: "Submitted the form".into()
        }
    );
    // Refused before reaching the host (there is no host listening any more).
    assert!(err(&tools, "add_note", json!({"text": "  "})).contains("text is required"));
    assert!(err(&tools, "add_note", json!({"text": "x".repeat(3_000)})).contains("too long"));
    // 2,000 characters are allowed however many bytes they take.
    fs::remove_file(paths.control_socket()).unwrap();
    let host = fake_host(&paths, ControlResponse::ok(), || {});
    ok(&tools, "add_note", json!({"text": "é".repeat(2_000)}));
    host.join().unwrap();
}

#[test]
fn stop_recording_sends_its_title_and_description_to_the_host() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(tmp.path());
    let tools = Tools::new(paths.clone());
    let stopped = || ControlResponse::Stopped {
        details: false,
        reports: Vec::new(),
        failed: Vec::new(),
    };
    let host = fake_host(&paths, stopped(), || {});
    let out = ok(
        &tools,
        "stop_recording",
        json!({"title": " Board is empty ", "description": "No runs.\nNone at all."}),
    );
    // The fake host does not say it passed them on, as a host older than the field would not.
    assert_eq!(
        out["warning"],
        json!(crate::cli::record::DETAILS_DROPPED),
        "{out}"
    );
    assert_eq!(
        host.join().unwrap(),
        ControlRequest::Stop {
            title: "Board is empty".into(),
            description: "No runs.\nNone at all.".into(),
        }
    );
    // Refused before reaching the host.
    fs::remove_file(paths.control_socket()).unwrap();
    assert!(err(&tools, "stop_recording", json!({"title": "x".repeat(201)})).contains("too long"));
    assert!(err(&tools, "stop_recording", json!({"description": 3})).contains("must be a string"));
}

#[test]
fn stop_recording_returns_every_stopped_session_with_counts() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(tmp.path());
    // Two tabs being recorded: sessions without meta.json yet.
    record_sample(&paths, SESSION, false);
    record_sample(&paths, NEWER, false);
    let tools = Tools::new(paths.clone());
    let finished = paths.clone();
    let report = paths.session(NEWER).join("report.html");
    let host = fake_host(
        &paths,
        ControlResponse::Stopped {
            details: false,
            reports: vec![
                paths.session(SESSION).join("report.html").display().to_string(),
                report.display().to_string(),
            ],
            failed: Vec::new(),
        },
        move || {
            for name in [SESSION, NEWER] {
                fs::write(
                    finished.session(name).join("meta.json"),
                    r#"{"redactions":1,"screenshots":1}"#,
                )
                .unwrap();
                crate::report::build(&finished.session(name)).unwrap();
            }
        },
    );
    let out = ok(&tools, "stop_recording", json!({}));
    assert_eq!(host.join().unwrap(), ControlRequest::stop());
    assert_eq!(out["report"], report.display().to_string());
    assert_eq!(out["reports"].as_array().unwrap().len(), 2);
    assert_eq!(out["reports"][1], report.display().to_string());
    assert_eq!(out["failed"], json!([]));
    let sessions = out["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0]["session"], SESSION);
    assert_eq!(sessions[1]["session"], NEWER);
    assert_eq!(sessions[1]["report"], report.display().to_string());
    assert_eq!(sessions[1]["complete"], true);
    // The note is not a step, here as in get_summary.
    assert_eq!(sessions[1]["steps"], 2);
    assert_eq!(sessions[1]["notes"], 1);
    // Read once: the reading tools called next find it in memory.
    assert_eq!(tools.cached(), [SESSION, NEWER].map(|name| paths.session(name)));
    let summary = ok(&tools, "get_summary", json!({"session": NEWER}));
    assert_eq!(summary["counts"]["steps"], 2);
    assert_eq!(summary["counts"]["notes"], 1);
    assert_eq!(sessions[1]["failed_requests"], 1);
    assert_eq!(sessions[1]["console_errors"], 1);
    assert_eq!(sessions[1]["dropped_events"], 0);
}

#[test]
fn stop_recording_lists_sessions_saved_without_a_report() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(tmp.path());
    record_sample(&paths, SESSION, false);
    record_sample(&paths, NEWER, false);
    let tools = Tools::new(paths.clone());
    let finished = paths.clone();
    let report = paths.session(NEWER).join("report.html");
    let failure = FailedSession {
        session: SESSION.into(),
        dir: paths.session(SESSION).display().to_string(),
        reason: format!("session {SESSION} was saved, but its report could not be built: disk full"),
    };
    let host = fake_host(
        &paths,
        ControlResponse::Stopped {
            details: false,
            reports: vec![report.display().to_string()],
            failed: vec![failure.clone()],
        },
        move || {
            for name in [SESSION, NEWER] {
                fs::write(finished.session(name).join("meta.json"), "{}").unwrap();
            }
            crate::report::build(&finished.session(NEWER)).unwrap();
        },
    );
    let out = ok(&tools, "stop_recording", json!({}));
    host.join().unwrap();
    assert_eq!(
        out["failed"],
        json!([{"session": SESSION, "dir": failure.dir, "reason": failure.reason}])
    );
    let sessions = out["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2, "{out}");
    assert_eq!(sessions[0]["session"], SESSION);
    assert_eq!(sessions[0]["report"], Value::Null);
    // The reading tools work on a session saved without a report.
    assert_eq!(sessions[0]["complete"], true);
    assert_eq!(sessions[0]["steps"], 2);
    assert_eq!(sessions[0]["notes"], 1);
    assert_eq!(sessions[1]["report"], report.display().to_string());
    let summary = ok(&tools, "get_summary", json!({"session": failure.session}));
    assert_eq!(summary["report"], Value::Null);
}

#[test]
fn stop_recording_with_no_report_built_returns_a_null_report() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(tmp.path());
    record_sample(&paths, SESSION, false);
    let tools = Tools::new(paths.clone());
    let finished = paths.clone();
    let failure = FailedSession {
        session: SESSION.into(),
        dir: paths.session(SESSION).display().to_string(),
        reason: "the host exited before building its report".into(),
    };
    let host = fake_host(
        &paths,
        ControlResponse::Stopped {
            details: false,
            reports: Vec::new(),
            failed: vec![failure],
        },
        move || fs::write(finished.session(SESSION).join("meta.json"), "{}").unwrap(),
    );
    let out = ok(&tools, "stop_recording", json!({}));
    host.join().unwrap();
    assert_eq!(out["stopped"], true);
    assert_eq!(out["report"], Value::Null);
    assert_eq!(out["reports"], json!([]));
    assert_eq!(out["failed"][0]["session"], SESSION);
    assert_eq!(out["sessions"][0]["session"], SESSION);
}

#[test]
fn stop_recording_says_a_tab_still_recording_was_not_stopped() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(tmp.path());
    record_sample(&paths, SESSION, false);
    let tools = Tools::new(paths.clone());
    let host = fake_host(
        &paths,
        ControlResponse::Stopped {
            details: false,
            reports: Vec::new(),
            failed: vec![FailedSession {
                session: SESSION.into(),
                dir: paths.session(SESSION).display().to_string(),
                reason: format!("session {SESSION} {STILL_RECORDING}: the extension did not end it in time"),
            }],
        },
        || {},
    );
    let out = ok(&tools, "stop_recording", json!({}));
    host.join().unwrap();
    assert_eq!(out["stopped"], false, "{out}");
}

#[test]
fn stop_recording_never_reads_outside_the_sessions_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::new(tmp.path());
    let tools = Tools::new(paths.clone());
    let host = fake_host(
        &paths,
        ControlResponse::Stopped {
            details: false,
            reports: Vec::new(),
            failed: vec![FailedSession {
                session: "../outside".into(),
                dir: "/elsewhere".into(),
                reason: "saving session ../outside: no".into(),
            }],
        },
        || {},
    );
    let out = ok(&tools, "stop_recording", json!({}));
    host.join().unwrap();
    assert_eq!(out["sessions"][0]["session"], "../outside");
    assert!(
        out["sessions"][0]["error"]
            .as_str()
            .unwrap()
            .contains("no session named"),
        "{out}"
    );
}

/// A session of `count` successful GETs, written as stored records.
fn record_requests(paths: &Paths, name: &str, count: usize) {
    let dir = paths.session(name);
    fs::create_dir_all(&dir).unwrap();
    let mut lines =
        vec![json!({"type": "session-start", "t": 0.0, "url": "https://app.test/", "title": "Big"})];
    for i in 0..count {
        let id = i.to_string();
        let t = i as f64;
        lines.push(json!({"type": "cdp", "t": t, "method": "Network.requestWillBeSent", "params": {
            "requestId": id, "type": "Fetch", "request": {"method": "GET", "url": format!("https://app.test/{i}"),
            "headers": {"Accept": "*/*"}}}}));
        lines.push(json!({"type": "cdp", "t": t, "method": "Network.responseReceived", "params": {
            "requestId": id, "type": "Fetch", "response": {"status": 200, "mimeType": "text/plain", "headers": {}}}}));
        lines.push(
            json!({"type": "cdp", "t": t, "method": "Network.loadingFinished", "params": {"requestId": id}}),
        );
    }
    lines.push(json!({"type": "session-end", "t": count as f64, "reason": "stopped"}));
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    fs::write(dir.join("events.jsonl"), text).unwrap();
    fs::write(
        dir.join("meta.json"),
        r#"{"redactions":0,"screenshots":0,"dropped":3}"#,
    )
    .unwrap();
}

#[test]
fn requests_past_the_detail_limit_say_their_details_were_not_kept() {
    use crate::report::model::DETAILED_REQUESTS;
    let (_tmp, paths, tools) = setup();
    record_requests(&paths, NEWER, DETAILED_REQUESTS + 1);
    let summary = ok(&tools, "get_summary", json!({"session": NEWER}));
    assert_eq!(summary["counts"]["requests"], DETAILED_REQUESTS + 1);
    assert_eq!(summary["omitted"]["request_details"], 1);
    assert_eq!(summary["omitted"]["requests"], 0);
    assert_eq!(summary["complete"], true);
    assert_eq!(summary["meta_problem"], Value::Null);
    assert_eq!(summary["dropped_events"], 3);

    let kept = ok(&tools, "get_request", json!({"session": NEWER, "index": 0}));
    assert_eq!(kept["details_kept"], true);
    let last = ok(
        &tools,
        "get_request",
        json!({"session": NEWER, "index": DETAILED_REQUESTS}),
    );
    assert_eq!(last["details_kept"], false);
    assert_eq!(last["request_headers"], json!([]));
    assert!(last["note"].as_str().unwrap().contains("size limits"), "{last}");
}

#[test]
fn recording_tools_say_when_the_host_is_not_running() {
    let (_tmp, _paths, tools) = setup();
    for name in ["start_recording", "stop_recording"] {
        let e = err(&tools, name, json!({}));
        assert!(
            e.contains("not running") && e.contains("stepcast install"),
            "{name}: {e}"
        );
    }
    let e = err(&tools, "add_note", json!({"text": "hi"}));
    assert!(e.contains("not running"), "{e}");
}

// --- Result sizes, the cache and odd folders ---------------------------------

/// Characters Claude Code shows of a text result before saving it to a file.
const CLIENT_LIMIT: usize = 50_000;

/// The size of a tool's result as sent: structured content plus its text.
fn sent_size(tools: &Tools, name: &str, args: Value) -> usize {
    let result = to_result(call(tools, name, args));
    let value = serde_json::to_value(&result).unwrap();
    assert_eq!(value["isError"], false, "{name}: {}", value["content"][0]["text"]);
    value.to_string().len()
}

/// A session where everything is as large as the model keeps it: requests
/// with 100 headers of 2,000 characters each way and a long body, long
/// console messages, notes and typed values full of characters JSON escapes.
fn record_huge_values(paths: &Paths, name: &str) {
    use crate::protocol::{Element, Record, StepKind};
    let dir = paths.session(name);
    fs::create_dir_all(&dir).unwrap();
    let quoted = "\"q\" ".repeat(1_000);
    let headers: Map<String, Value> = (0..100)
        .map(|i| (format!("X-Header-{i}"), json!("v".repeat(2_000))))
        .collect();
    let mut records = vec![Record::SessionStart {
        t: 0.0,
        url: format!("https://app.test/{}", "u".repeat(3_000)),
        title: quoted.clone(),
        redacted: true,
    }];
    for i in 0..20 {
        let t = f64::from(i);
        let id = i.to_string();
        records.push(Record::Cdp {
            t,
            method: "Network.requestWillBeSent".into(),
            params: json!({"requestId": id, "type": "Fetch", "request": {"method": "POST",
                "url": format!("https://app.test/{i}/{}", "p".repeat(3_900)), "headers": headers, "postData": quoted}}),
        });
        records.push(Record::Cdp {
            t,
            method: "Network.responseReceived".into(),
            params: json!({"requestId": id, "type": "Fetch", "response": {"status": 500,
                "mimeType": "text/plain", "headers": headers}}),
        });
        records.push(Record::Cdp {
            t,
            method: "Network.loadingFinished".into(),
            params: json!({"requestId": id}),
        });
        records.push(Record::Cdp {
            t,
            method: "Runtime.consoleAPICalled".into(),
            params: json!({"type": "error", "args": [{"type": "string", "value": quoted}]}),
        });
        records.push(Record::Mark {
            t,
            text: quoted.clone(),
        });
        let long = "\"".repeat(200);
        records.push(Record::Step {
            t,
            kind: StepKind::Input,
            element: Element {
                tag: long.clone(),
                role: long.clone(),
                name: long.clone(),
                testid: long.clone(),
                testid_attr: long.clone(),
                id: long.clone(),
                placeholder: long.clone(),
                input_type: long.clone(),
            },
            url: format!("https://app.test/{}", "\"".repeat(3_000)),
            value: Some(quoted.clone()),
            navigation: None,
            source: None,
        });
    }
    records.push(Record::SessionEnd {
        t: 100.0,
        reason: "stopped".into(),
    });
    let text: String = records
        .iter()
        .map(|r| serde_json::to_string(r).unwrap() + "\n")
        .collect();
    fs::write(dir.join("events.jsonl"), text).unwrap();
}

#[test]
fn get_request_fits_a_request_with_100_long_headers_each_way() {
    let (_tmp, paths, tools) = setup();
    record_huge_values(&paths, NEWER);
    let size = sent_size(&tools, "get_request", json!({"session": NEWER, "index": 0}));
    assert!(size < CLIENT_LIMIT, "{size} bytes");

    let detail = ok(&tools, "get_request", json!({"session": NEWER, "index": 0}));
    let shown_req = detail["request_headers"].as_array().unwrap().len();
    let shown_resp = detail["response_headers"].as_array().unwrap().len();
    // Both lists get a share of the room.
    assert!(shown_req > 0 && shown_resp > 0, "{shown_req} {shown_resp}");
    assert_eq!(detail["request_headers_cut"], 100 - shown_req);
    assert_eq!(detail["response_headers_cut"], 100 - shown_resp);
    assert_eq!(detail["header_values_cut"], 200);
    let value = detail["request_headers"][0]["value"].as_str().unwrap();
    assert!(
        value.starts_with(&"v".repeat(1_000)) && value.contains("1000 more bytes"),
        "{value}"
    );
    let note = detail["note"].as_str().unwrap();
    assert!(note.contains("export_har") && note.contains("left out"), "{note}");
    assert!(detail["request_body"].is_string());

    // The HAR keeps every header in full.
    let har = ok(&tools, "export_har", json!({"session": NEWER}));
    let har: Value = serde_json::from_slice(&fs::read(har["path"].as_str().unwrap()).unwrap()).unwrap();
    let entry = &har["log"]["entries"][0];
    assert_eq!(entry["request"]["headers"].as_array().unwrap().len(), 100);
    assert_eq!(entry["response"]["headers"][99]["value"], "v".repeat(2_000));
}

#[test]
fn a_small_request_shows_every_header_and_no_cut_note() {
    let (_tmp, _paths, tools) = setup();
    let detail = ok(&tools, "get_request", json!({"index": 0}));
    assert_eq!(detail["request_headers_cut"], 0);
    assert_eq!(detail["response_headers_cut"], 0);
    assert_eq!(detail["header_values_cut"], 0);
    assert!(!detail["note"].as_str().unwrap().contains("left out"), "{detail}");
}

#[test]
fn every_reading_tool_stays_under_what_clients_show() {
    let (_tmp, paths, tools) = setup();
    record_huge_values(&paths, NEWER);
    let session = json!(NEWER);
    for (name, args) in [
        ("list_sessions", json!({"limit": 100})),
        ("get_summary", json!({"session": session})),
        ("get_steps", json!({"session": session, "limit": 200})),
        ("get_network", json!({"session": session, "limit": 200})),
        ("get_request", json!({"session": session, "index": 19})),
        ("get_console", json!({"session": session, "limit": 200})),
        ("export_har", json!({"session": session})),
    ] {
        let size = sent_size(&tools, name, args);
        assert!(size < CLIENT_LIMIT, "{name}: {size} bytes");
    }
}

#[test]
fn the_cache_keeps_the_last_few_sessions_and_notices_changes() {
    let (_tmp, paths, tools) = setup();
    let names = [
        "2026-12-25T09-00-00-000-a",
        "2026-12-25T09-00-00-000-b",
        "2026-12-25T09-00-00-000-c",
        "2026-12-25T09-00-00-000-d",
    ];
    for name in names {
        record_sample(&paths, name, true);
    }
    let load = |name: &str| tools.session(Some(name)).unwrap();
    let a = load(names[0]);
    let b = load(names[1]);
    // Going back and forth reads neither again.
    assert!(std::sync::Arc::ptr_eq(&a, &load(names[0])));
    assert!(std::sync::Arc::ptr_eq(&b, &load(names[1])));
    let c = load(names[2]);
    // A fourth session pushes out the one used longest ago: a.
    load(names[3]);
    assert!(std::sync::Arc::ptr_eq(&b, &load(names[1])));
    assert!(std::sync::Arc::ptr_eq(&c, &load(names[2])));
    assert!(!std::sync::Arc::ptr_eq(&a, &load(names[0])));

    // A session whose events file changed is read again.
    let before = load(names[1]);
    let events = paths.session(names[1]).join("events.jsonl");
    let mut text = fs::read_to_string(&events).unwrap();
    text.push_str("{\"type\":\"mark\",\"t\":1766570401900,\"text\":\"late\"}\n");
    fs::write(&events, text).unwrap();
    let after = load(names[1]);
    assert!(!std::sync::Arc::ptr_eq(&before, &after));
    assert_eq!(
        after.recording.timeline.len(),
        before.recording.timeline.len() + 1
    );
}

#[test]
fn a_session_that_fails_to_load_is_not_cached() {
    let (_tmp, paths, tools) = setup();
    let events = paths.session(SESSION).join("events.jsonl");
    let good = fs::read_to_string(&events).unwrap();
    // Not one record in it: a bad line among good ones is only skipped.
    fs::write(&events, format!("{}\n", "x".repeat(good.len() - 1))).unwrap();
    let written = fs::metadata(&events).unwrap().modified().unwrap();
    assert!(tools.session(Some(SESSION)).is_err());
    // Fixed in place, with the same size and time: the same stamp. Had the
    // error been kept, this would fail again.
    fs::write(&events, good).unwrap();
    fs::File::options()
        .write(true)
        .open(&events)
        .unwrap()
        .set_modified(written)
        .unwrap();
    assert!(tools.session(Some(SESSION)).is_ok());
}

#[test]
fn linked_session_folders_are_skipped() {
    let (tmp, paths, tools) = setup();
    let outside = tmp.path().join("elsewhere");
    let real = Paths::new(&outside);
    record_sample(&real, NEWER, true);
    std::os::unix::fs::symlink(real.session(NEWER), paths.session(NEWER)).unwrap();
    let list = ok(&tools, "list_sessions", json!({}));
    assert_eq!(list["total"], 1, "{list}");
    assert_eq!(list["items"][0]["name"], SESSION);
    // Not the default either, though it is the newest name.
    assert_eq!(ok(&tools, "get_summary", json!({}))["session"], SESSION);
    assert!(err(&tools, "get_summary", json!({"session": NEWER})).contains("no session named"));
}

#[test]
fn a_huge_first_line_is_not_read_whole() {
    let (_tmp, paths, tools) = setup();
    let dir = paths.session(NEWER);
    fs::create_dir_all(&dir).unwrap();
    let start =
        json!({"type": "session-start", "t": 0.0, "url": "https://a.test/", "title": "t".repeat(100_000)});
    fs::write(dir.join("events.jsonl"), format!("{start}\n")).unwrap();
    let list = ok(&tools, "list_sessions", json!({}));
    assert_eq!(list["items"][0]["name"], NEWER);
    assert_eq!(list["items"][0]["title"], Value::Null);
    assert_eq!(list["items"][1]["title"], "Login");
}

#[test]
fn string_limits_count_characters() {
    let (_tmp, _paths, tools) = setup();
    // 2,000 characters, 4,000 bytes: allowed.
    let page = ok(&tools, "get_network", json!({"url_contains": "é".repeat(2_000)}));
    assert_eq!(page["total"], 0);
    let e = err(&tools, "get_network", json!({"url_contains": "é".repeat(2_001)}));
    assert!(e.contains("2001 characters, at most 2000"), "{e}");
    for def in definitions() {
        for (arg, schema) in def.input_schema["properties"].as_object().unwrap() {
            if schema["type"] == "string" && schema.get("enum").is_none() {
                assert!(
                    schema["maxLength"].is_u64(),
                    "{}.{arg} has no maxLength",
                    def.name
                );
            }
        }
    }
}

#[test]
fn steps_show_page_changes_joined_in_one_row() {
    let (_tmp, paths, tools) = setup();
    let dir = paths.session(NEWER);
    fs::create_dir_all(&dir).unwrap();
    let navigated = |t: f64, url: &str| {
        json!({"type": "cdp", "t": t, "method": "Page.frameNavigated",
            "params": {"frame": {"id": "1", "url": url}}})
    };
    let lines = [
        json!({"type": "session-start", "t": 0.0, "url": "https://app.test/", "title": "App"}),
        navigated(10.0, "https://app.test/a"),
        navigated(20.0, "https://app.test/b"),
        navigated(30.0, "https://app.test/c"),
        json!({"type": "session-end", "t": 40.0, "reason": "stopped"}),
    ];
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    fs::write(dir.join("events.jsonl"), text).unwrap();
    fs::write(dir.join("meta.json"), "{}").unwrap();
    let out = ok(&tools, "get_steps", json!({"session": NEWER}));
    let items = out["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{out}");
    assert_eq!(items[0]["kind"], "navigation");
    assert_eq!(items[0]["url"], "https://app.test/c");
    assert_eq!(items[0]["first_url"], "https://app.test/a");
    assert_eq!(items[0]["count"], 3);
    let summary = ok(&tools, "get_summary", json!({"session": NEWER}));
    assert_eq!(summary["counts"]["navigations"], 3);
    assert_eq!(summary["omitted"]["navigations"], 0);
}

#[test]
fn summary_counts_steps_and_notes_past_the_listed_rows() {
    use crate::protocol::Record;
    use crate::report::model::LISTED_STEPS;
    let (_tmp, paths, tools) = setup();
    let dir = paths.session(NEWER);
    fs::create_dir_all(&dir).unwrap();
    let mark = serde_json::to_string(&Record::Mark {
        t: 1.0,
        text: "n".into(),
    })
    .unwrap();
    fs::write(
        dir.join("events.jsonl"),
        format!("{mark}\n").repeat(LISTED_STEPS + 3),
    )
    .unwrap();
    let summary = ok(&tools, "get_summary", json!({"session": NEWER}));
    assert_eq!(summary["counts"]["notes"], LISTED_STEPS + 3);
    assert_eq!(summary["counts"]["steps"], 0);
}

#[test]
fn get_request_clips_a_url_and_body_that_escaping_makes_huge() {
    use crate::protocol::Record;
    let (_tmp, paths, tools) = setup();
    let dir = paths.session(NEWER);
    fs::create_dir_all(&dir).unwrap();
    // Each control character is sent as 13 bytes.
    let record = Record::Cdp {
        t: 1.0,
        method: "Network.requestWillBeSent".into(),
        params: json!({"requestId": "1", "type": "Fetch", "request": {
            "method": "POST",
            "url": format!("https://app.test/{}", "p".repeat(3_900)),
            "headers": {"X-One": "v".repeat(2_000)},
            "postData": "\u{1}".repeat(4_000),
        }}),
    };
    let text = serde_json::to_string(&record).unwrap() + "\n";
    fs::write(dir.join("events.jsonl"), text).unwrap();
    let args = json!({"session": NEWER, "index": 0});
    let size = sent_size(&tools, "get_request", args.clone());
    assert!(size < CLIENT_LIMIT, "{size} bytes");
    let detail = ok(&tools, "get_request", args);
    assert!(
        super::session_view::wire_size(&detail) <= super::session_view::MAX_RESULT_BYTES,
        "{}",
        super::session_view::wire_size(&detail)
    );
    assert_eq!(detail["request_body_cut"], true);
    let body = detail["request_body"].as_str().unwrap();
    assert!(
        body.starts_with('\u{1}') && body.contains("more bytes"),
        "{}",
        body.len()
    );
    // The URL and the one header still fit whole.
    assert_eq!(detail["url"].as_str().unwrap().len(), 17 + 3_900);
    assert_eq!(detail["url_cut"], false);
    assert_eq!(detail["request_headers_cut"], 0);
    assert!(detail["note"].as_str().unwrap().contains("cut short here"));
}

#[test]
fn links_inside_a_session_folder_are_not_followed() {
    use std::os::unix::fs::symlink;
    for file in ["events.jsonl", "meta.json"] {
        let (tmp, paths, tools) = setup();
        let inside = paths.session(SESSION).join(file);
        let outside = tmp.path().join(file);
        fs::rename(&inside, &outside).unwrap();
        symlink(&outside, &inside).unwrap();
        if file == "events.jsonl" {
            let e = err(&tools, "get_summary", json!({"session": SESSION}));
            assert!(e.contains("not a regular file"), "{e}");
            assert!(crate::report::build(&paths.session(SESSION)).is_err());
            let listed = ok(&tools, "list_sessions", json!({}));
            assert_eq!(listed["items"][0]["url"], Value::Null);
        } else {
            let summary = ok(&tools, "get_summary", json!({"session": SESSION}));
            assert!(
                summary["meta_problem"]
                    .as_str()
                    .is_some_and(|p| p.contains("could not be read")),
                "{summary}"
            );
        }
    }
}

#[test]
fn a_linked_replay_is_not_followed() {
    let (tmp, paths, _tools) = setup();
    let outside = tmp.path().join("replay.jsonl");
    fs::write(&outside, "{\"type\":4,\"data\":{},\"timestamp\":0}\n").unwrap();
    std::os::unix::fs::symlink(&outside, paths.session(SESSION).join("replay.jsonl")).unwrap();
    let report = crate::report::build(&paths.session(SESSION)).unwrap();
    let html = fs::read_to_string(report).unwrap();
    assert!(html.contains("replay.jsonl could not be opened"));
    assert!(!html.contains(r#"id="replay-events">"#));
}

#[test]
fn a_linked_screenshot_folder_is_not_followed() {
    let (tmp, paths, tools) = setup();
    let inside = paths.session(SESSION).join("shots");
    let outside = tmp.path().join("shots");
    fs::rename(&inside, &outside).unwrap();
    std::os::unix::fs::symlink(&outside, &inside).unwrap();
    let e = err(&tools, "get_screenshot", json!({"session": SESSION}));
    assert!(e.contains("missing from the session folder"), "{e}");
}

#[test]
fn a_huge_offset_reads_as_the_end() {
    let (_tmp, _paths, tools) = setup();
    for offset in [json!(1e30), json!(u64::MAX), json!(1_000)] {
        let page = ok(&tools, "get_steps", json!({"offset": offset}));
        assert_eq!(page["offset"], page["total"], "{offset}");
        assert_eq!(page["returned"], 0);
        assert_eq!(page["next_offset"], Value::Null);
    }
}

/// Saves a replay for the sample session through the host's store, so it
/// is redacted as a real one: a page at the start, a paragraph changed at
/// 1,766,570,400,300 and a password typed at 1,766,570,400,600.
fn record_with_replay(paths: &Paths, id: &str) {
    let mut store = SessionStore::new(paths.sessions());
    let t0 = 1_766_570_400_000.0;
    let msgs = vec![
        FromExtension::SessionStart {
            limits: Vec::new(),
            session: id.into(),
            t: t0,
            url: "https://app.test/login".into(),
            title: "Login".into(),
            request: None,
            redact: true,
        },
        FromExtension::Step {
            session: id.into(),
            t: t0 + 100.0,
            kind: StepKind::Click,
            element: Element::default(),
            url: "https://app.test/login".into(),
            value: None,
            navigation: None,
            source: None,
        },
        FromExtension::Shot {
            session: id.into(),
            t: t0 + 150.0,
            label: "after click".into(),
            data: PIXEL_WEBP.into(),
            unchanged: false,
            wait: None,
        },
        FromExtension::Replay {
            session: id.into(),
            segment: "seg".into(),
            seq: 0,
            events: vec![
                json!({"type": 4, "timestamp": t0 + 10.0, "data": {"href": "https://app.test/login?token=abc", "width": 800, "height": 600}}),
                json!({"type": 2, "timestamp": t0 + 10.0, "data": {"initialOffset": {"top": 0, "left": 0}, "node":
                    {"type": 0, "id": 1, "childNodes": [{"type": 2, "id": 2, "tagName": "body", "attributes": {}, "childNodes": [
                        {"type": 2, "id": 3, "tagName": "p", "attributes": {}, "childNodes": [
                            {"type": 3, "id": 4, "textContent": "key Bearer abc123def456ghi789"}]},
                        {"type": 2, "id": 5, "tagName": "input", "attributes": {"type": "password"}, "childNodes": []}]}]}}}),
                json!({"type": 3, "timestamp": t0 + 300.0, "data": {"source": 0, "adds": [], "removes": [], "attributes": [],
                    "texts": [{"id": 4, "value": "Signed in"}]}}),
                json!({"type": 3, "timestamp": t0 + 600.0, "data": {"source": 5, "id": 5, "text": "hunter2-password", "isChecked": false}}),
            ],
        },
        FromExtension::SessionEnd {
            session: id.into(),
            t: t0 + 1000.0,
            reason: "stopped".into(),
        },
    ];
    for msg in msgs {
        store.handle(msg).unwrap();
    }
}

#[test]
fn get_dom_at_rebuilds_the_redacted_page_at_a_step_or_a_time() {
    let (_tmp, paths, tools) = setup();
    record_with_replay(&paths, NEWER);
    // At step 1, its screenshot's time: the first page, its token masked.
    let at_step = ok(&tools, "get_dom_at", json!({"session": NEWER, "step": 1}));
    let html = at_step["html"].as_str().unwrap();
    assert!(html.starts_with("<body><p>"), "{html}");
    assert!(!html.contains("abc123def456ghi789"), "{html}");
    assert!(
        !at_step["url"].as_str().unwrap().contains("token=abc"),
        "{at_step}"
    );
    assert_eq!(
        (
            at_step["snapshot_t_ms"].as_i64(),
            at_step["changes_applied"].as_u64()
        ),
        (Some(10), Some(0))
    );
    assert_eq!(at_step["next_offset"], Value::Null);
    assert_eq!(at_step["total_bytes"].as_u64(), Some(html.len() as u64));
    // By time, after the paragraph changed.
    let later = ok(&tools, "get_dom_at", json!({"session": NEWER, "t_ms": 400}));
    assert!(
        later["html"].as_str().unwrap().contains("<p>Signed in</p>"),
        "{later}"
    );
    assert_eq!(later["t_ms"], 300);
    // As the replay ends: the password typed is masked.
    let end = ok(&tools, "get_dom_at", json!({"session": NEWER}));
    let html = end["html"].as_str().unwrap();
    assert!(!html.contains("hunter2"), "{html}");
    assert!(html.contains("value=\"*"), "{html}");
    assert!(end["note"].as_str().unwrap().contains("untrusted"));

    assert!(
        err(&tools, "get_dom_at", json!({"session": NEWER, "t_ms": 1})).contains("first page is at t_ms 10")
    );
    assert!(
        err(
            &tools,
            "get_dom_at",
            json!({"session": NEWER, "t_ms": 1, "step": 1})
        )
        .contains("not both")
    );
    assert!(err(&tools, "get_dom_at", json!({"session": NEWER, "step": 9})).contains("no step 9"));
    assert!(
        err(
            &tools,
            "get_dom_at",
            json!({"session": NEWER, "offset": 1_000_000})
        )
        .contains("next_offset")
    );
    // The sample session has no replay.
    assert!(err(&tools, "get_dom_at", json!({"session": SESSION})).contains("no page replay"));
}

#[test]
fn get_dom_at_pages_a_large_page() {
    let (_tmp, paths, tools) = setup();
    record_with_replay(&paths, NEWER);
    // A page whose HTML is far larger than one result: written as the host
    // would leave it, quotes and all.
    let dir = paths.session(NEWER);
    let children: Vec<Value> = (0..5_000)
        .map(|i| json!({"type": 2, "id": 10 + i, "tagName": "a", "attributes": {"title": "say \"hi\""}, "childNodes": [{"type": 3, "id": 100_000 + i, "textContent": "line\n\t"}]}))
        .collect();
    let snapshot = json!({"type": 2, "timestamp": 1_766_570_400_010.0_f64, "data": {"initialOffset": {"top": 0, "left": 0},
        "node": {"type": 0, "id": 1, "childNodes": children}}});
    fs::write(
        dir.join(crate::host::replay::REPLAY_FILE),
        format!("{snapshot}\n"),
    )
    .unwrap();
    let mut offset = 0;
    let mut html = String::new();
    let mut pages = 0;
    loop {
        pages += 1;
        let page = ok(&tools, "get_dom_at", json!({"session": NEWER, "offset": offset}));
        assert!(
            view::wire_size(&page) <= view::MAX_RESULT_BYTES,
            "{}",
            view::wire_size(&page)
        );
        html.push_str(page["html"].as_str().unwrap());
        match page["next_offset"].as_u64() {
            Some(next) => offset = next,
            None => break,
        }
    }
    assert_eq!(
        html.matches("<a title=\"say &quot;hi&quot;\">line\n\t</a>")
            .count(),
        5_000
    );
    // The replay was read once for all the pages, not once a page.
    assert!(pages > 2, "{pages}");
    assert_eq!(tools.dom_reads(), 1);
}

#[test]
fn get_dom_at_reads_the_replay_again_once_it_changed() {
    let (_tmp, paths, tools) = setup();
    record_with_replay(&paths, NEWER);
    let first = ok(&tools, "get_dom_at", json!({"session": NEWER}));
    ok(&tools, "get_dom_at", json!({"session": NEWER}));
    assert_eq!(tools.dom_reads(), 1);
    // Another moment, or with the stylesheets, is another page.
    ok(&tools, "get_dom_at", json!({"session": NEWER, "t_ms": 400}));
    ok(&tools, "get_dom_at", json!({"session": NEWER, "styles": true}));
    assert_eq!(tools.dom_reads(), 3);
    // A replay that changed since is read again.
    let replay = paths.session(NEWER).join(crate::host::replay::REPLAY_FILE);
    let snapshot = json!({"type": 2, "timestamp": 1_766_570_400_900.0_f64, "data": {"initialOffset": {"top": 0, "left": 0},
        "node": {"type": 0, "id": 1, "childNodes": [{"type": 2, "id": 2, "tagName": "b", "attributes": {}, "childNodes": []}]}}});
    let mut text = fs::read_to_string(&replay).unwrap();
    text.push_str(&format!("{snapshot}\n"));
    fs::write(&replay, text).unwrap();
    let again = ok(&tools, "get_dom_at", json!({"session": NEWER}));
    assert_eq!(tools.dom_reads(), 4);
    assert_ne!(first["html"], again["html"]);
    assert_eq!(again["html"], "<b></b>");
    // Only the last few pages are kept.
    for t_ms in 0..10 {
        ok(
            &tools,
            "get_dom_at",
            json!({"session": NEWER, "t_ms": 900 + t_ms}),
        );
    }
    assert!(tools.doms_cached() <= 4);
}

#[test]
fn get_dom_at_keeps_pages_in_memory_up_to_a_size() {
    let (_tmp, paths, tools) = setup();
    record_with_replay(&paths, NEWER);
    let page = ok(&tools, "get_dom_at", json!({"session": NEWER}));
    let size = page["html"].as_str().unwrap().len();
    assert!(size > 0);
    // A page larger than the cache holds is not kept: read again each time.
    let mut small = Tools::new(paths.clone());
    small.set_dom_bytes(size - 1);
    ok(&small, "get_dom_at", json!({"session": NEWER}));
    ok(&small, "get_dom_at", json!({"session": NEWER}));
    assert_eq!(small.dom_reads(), 2);
    assert_eq!(small.doms_cached(), 0);
    // Room for one page: a new one takes the place of the oldest. Both
    // moments are past the last change, so the pages are the same size.
    let mut one = Tools::new(paths.clone());
    one.set_dom_bytes(size + size / 2);
    ok(&one, "get_dom_at", json!({"session": NEWER, "t_ms": 100_000}));
    ok(&one, "get_dom_at", json!({"session": NEWER, "t_ms": 100_001}));
    assert_eq!(one.doms_cached(), 1);
    ok(&one, "get_dom_at", json!({"session": NEWER, "t_ms": 100_001}));
    assert_eq!(one.dom_reads(), 2);
    ok(&one, "get_dom_at", json!({"session": NEWER, "t_ms": 100_000}));
    assert_eq!(one.dom_reads(), 3);
}
