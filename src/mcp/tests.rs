//! Tests of the MCP tools against sessions recorded through the host's store,
//! and of the recording tools against a stand-in for the host's control socket.

use super::session_view::tests::{SESSION, record_sample};
use super::tools::{Output, ToolResult, Tools, definitions};
use super::{to_result, tool_list};
use crate::paths::Paths;
use crate::protocol::{ControlRequest, ControlResponse};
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
    assert_eq!(tools.len(), 11);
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
        assert_eq!(annotations.destructive_hint, Some(false), "{name}");
        assert!(tool.title.is_some(), "{name}");
    }
    let reading = [
        "list_sessions",
        "get_summary",
        "get_steps",
        "get_network",
        "get_request",
        "get_console",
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
    assert_eq!(names.len(), 11, "names are unique");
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
    assert!(e.contains("takes no arguments"), "{e}");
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

#[test]
fn get_screenshot_returns_the_jpeg() {
    let (_tmp, paths, tools) = setup();
    let by = |args: Value| match call(&tools, "get_screenshot", args) {
        Ok(Output::Image { info, jpeg }) => {
            conforms("get_screenshot", &info);
            (info, jpeg)
        }
        other => panic!("expected an image, got {other:?}"),
    };
    let (info, jpeg) = by(json!({"index": 0}));
    assert!(jpeg.starts_with(&[0xFF, 0xD8, 0xFF]));
    assert_eq!(info["label"], "after click");
    assert_eq!(info["t_ms"], 150);
    assert_eq!(by(json!({"step": 0})).1, jpeg);
    assert_eq!(by(json!({})).1, jpeg, "the last screenshot by default");

    assert!(err(&tools, "get_screenshot", json!({"index": 1})).contains("has 1"));
    assert!(
        err(&tools, "get_screenshot", json!({"step": 1})).contains("no screenshot was taken after step 1")
    );
    assert!(err(&tools, "get_screenshot", json!({"step": 99})).contains("no step 99"));
    assert!(err(&tools, "get_screenshot", json!({"index": 0, "step": 0})).contains("not both"));

    // Only files inside shots/ are read, whatever the events file says.
    let events = paths.session(SESSION).join("events.jsonl");
    let text = fs::read_to_string(&events)
        .unwrap()
        .replace("shots/0001.jpg", "../../secret.jpg");
    fs::write(&events, text).unwrap();
    assert!(err(&tools, "get_screenshot", json!({"index": 0})).contains("missing"));
}

#[test]
fn oversized_screenshots_are_refused() {
    let (_tmp, paths, tools) = setup();
    let shot = paths.session(SESSION).join("shots/0001.jpg");
    let mut big = vec![0xFF, 0xD8, 0xFF];
    big.resize(2 * 1024 * 1024, 0);
    fs::write(shot, big).unwrap();
    assert!(err(&tools, "get_screenshot", json!({"index": 0})).contains("open the report"));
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
        jpeg: vec![0xFF, 0xD8, 0xFF],
    }));
    let value = serde_json::to_value(&result).unwrap();
    assert_eq!(
        value["content"][1],
        json!({"type": "image", "data": "/9j/", "mimeType": "image/jpeg"})
    );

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
    let host = fake_host(&paths, ControlResponse::Ok, move || {
        fs::create_dir_all(new_dir).unwrap()
    });
    let out = ok(&tools, "start_recording", json!({"match": " localhost:3000 "}));
    assert_eq!(
        host.join().unwrap(),
        ControlRequest::Start {
            url_match: Some("localhost:3000".into())
        }
    );
    assert_eq!(out["recording"], true);
    assert_eq!(out["sessions"], json!([NEWER]));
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
            url_match: Some("localhost:9".into())
        }
    );
}

#[test]
fn add_note_sends_a_mark() {
    let (_tmp, paths, tools) = setup();
    let host = fake_host(&paths, ControlResponse::Ok, || {});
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
        ControlResponse::Report {
            path: report.display().to_string(),
            others: vec![paths.session(SESSION).join("report.html").display().to_string()],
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
    assert_eq!(host.join().unwrap(), ControlRequest::Stop);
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
    assert_eq!(sessions[1]["steps"], 3);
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
    let failure = format!("session {SESSION} was saved, but its report could not be built: disk full");
    let host = fake_host(
        &paths,
        ControlResponse::Report {
            path: report.display().to_string(),
            others: Vec::new(),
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
    assert_eq!(out["failed"], json!([failure]));
    let sessions = out["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2, "{out}");
    assert_eq!(sessions[0]["session"], SESSION);
    assert_eq!(sessions[0]["report"], Value::Null);
    assert_eq!(sessions[1]["report"], report.display().to_string());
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
