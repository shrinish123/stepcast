//! The host's side of the contract with the extension. The extension's side is
//! extension/test/messages.test.js; both read tests/fixtures/extension-protocol.json.

use serde_json::{Value, json};
use stepcast::protocol::{FromExtension, ToExtension};
use stepcast::redact::{Redactor, Verdict};

const RECORDED_EVENTS_JS: &str = include_str!("../extension/src/recorded-events.js");
const FIXTURE: &str = include_str!("fixtures/extension-protocol.json");

/// The names in `RECORDED_EVENTS`. Every entry must be a plain quoted string,
/// so a list this parser cannot read fails the test instead of shrinking it.
fn recorded_events() -> Vec<String> {
    let code: String = RECORDED_EVENTS_JS
        .lines()
        .map(|line| line.split("//").next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n");
    let start = code
        .find("new Set([")
        .expect("RECORDED_EVENTS = new Set([ in recorded-events.js")
        + "new Set([".len();
    let end = start + code[start..].find("])").expect("end of RECORDED_EVENTS");
    code[start..end]
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let unquoted = entry
                .strip_prefix('\'')
                .and_then(|e| e.strip_suffix('\''))
                .or_else(|| entry.strip_prefix('"').and_then(|e| e.strip_suffix('"')));
            match unquoted {
                Some(name) if !name.is_empty() && !name.contains(['\'', '"']) => name.to_string(),
                _ => panic!("RECORDED_EVENTS entry is not a quoted event name: {entry}"),
            }
        })
        .collect()
}

fn fixture(direction: &str) -> Vec<Value> {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture is JSON");
    fixture[direction].as_array().expect("fixture direction").clone()
}

/// The `type` of each variant. A new variant does not compile here until it
/// is named, and the tests below then ask for it in the fixture.
fn from_extension_type(msg: &FromExtension) -> &'static str {
    match msg {
        FromExtension::Hello { .. } => "hello",
        FromExtension::Error { .. } => "error",
        FromExtension::SessionStart { .. } => "session-start",
        FromExtension::Cdp { .. } => "cdp",
        FromExtension::Step { .. } => "step",
        FromExtension::Mark { .. } => "mark",
        FromExtension::Shot { .. } => "shot",
        FromExtension::Replay { .. } => "replay",
        FromExtension::SessionEnd { .. } => "session-end",
        FromExtension::VideoStart { .. } => "video-start",
        FromExtension::VideoChunk { .. } => "video-chunk",
        FromExtension::VideoEnd { .. } => "video-end",
        FromExtension::CaptureMode { .. } => "capture-mode",
        FromExtension::ShotSkipped { .. } => "shot-skipped",
    }
}
const FROM_EXTENSION_TYPES: [&str; 14] = [
    "hello",
    "error",
    "session-start",
    "cdp",
    "step",
    "mark",
    "shot",
    "replay",
    "session-end",
    "video-start",
    "video-chunk",
    "video-end",
    "capture-mode",
    "shot-skipped",
];

fn to_extension_type(msg: &ToExtension) -> &'static str {
    match msg {
        ToExtension::Start { .. } => "start",
        ToExtension::Stop => "stop",
        ToExtension::Mark { .. } => "mark",
        ToExtension::Report { .. } => "report",
        ToExtension::ReportFailed { .. } => "report-failed",
        ToExtension::VideoStop { .. } => "video-stop",
    }
}
const TO_EXTENSION_TYPES: [&str; 6] = ["start", "stop", "mark", "report", "report-failed", "video-stop"];

#[test]
fn every_recorded_event_has_a_redaction_rule() {
    let events = recorded_events();
    assert!(!events.is_empty(), "no events parsed from recorded-events.js");
    let mut redactor = Redactor::new();
    for method in &events {
        let verdict = redactor.redact_cdp_event(method, &mut json!({}));
        assert_eq!(
            verdict,
            Verdict::Keep,
            "{method} is recorded but has no redaction rule"
        );
    }
}

#[test]
fn the_host_reads_every_extension_message_without_losing_a_field() {
    let mut seen = Vec::new();
    for message in fixture("fromExtension") {
        let parsed: FromExtension =
            serde_json::from_value(message.clone()).unwrap_or_else(|err| panic!("{err}: {message}"));
        seen.push(from_extension_type(&parsed));
        // A field the host does not know would be dropped silently.
        assert_eq!(serde_json::to_value(&parsed).unwrap(), message);
    }
    for kind in FROM_EXTENSION_TYPES {
        assert!(seen.contains(&kind), "no {kind} message in the fixture");
    }
}

#[test]
fn the_host_sends_only_messages_the_extension_knows() {
    let mut seen = Vec::new();
    for message in fixture("toExtension") {
        let parsed: ToExtension =
            serde_json::from_value(message.clone()).unwrap_or_else(|err| panic!("{err}: {message}"));
        seen.push(to_extension_type(&parsed));
        assert_eq!(serde_json::to_value(&parsed).unwrap(), message);
    }
    for kind in TO_EXTENSION_TYPES {
        assert!(seen.contains(&kind), "no {kind} message in the fixture");
    }
}

/// `request` is optional on both sides, and so is the `hello` that promises
/// it, so the round trips above would pass with them left out everywhere;
/// the fixture must carry them where they can go.
#[test]
fn the_fixture_carries_the_start_request_both_ways() {
    let carries = |direction: &str, kind: &str| {
        fixture(direction)
            .iter()
            .any(|m| m["type"] == kind && m["request"].is_u64())
    };
    assert!(carries("toExtension", "start"), "no start with a request");
    assert!(
        carries("fromExtension", "session-start"),
        "no session-start echoing a request"
    );
    assert!(carries("fromExtension", "error"), "no error echoing a request");
    assert!(
        fixture("toExtension")
            .iter()
            .any(|m| m["type"] == "start" && m["video"] == true),
        "no start asking for video"
    );
    assert!(
        fixture("fromExtension")
            .iter()
            .any(|m| m["type"] == "hello" && m["requests"] == true),
        "no hello saying the extension echoes requests"
    );
}

/// `unchanged` is optional too, and is left out when false, so the round
/// trip above would pass without it; the fixture must carry it.
#[test]
fn the_fixture_carries_an_unchanged_screenshot() {
    let shots: Vec<Value> = fixture("fromExtension")
        .into_iter()
        .filter(|m| m["type"] == "shot")
        .collect();
    assert!(
        shots.iter().any(|m| m["unchanged"] == true && m["data"] == ""),
        "no unchanged screenshot"
    );
    assert!(
        shots.iter().any(|m| m.get("unchanged").is_none()),
        "no screenshot sent whole"
    );
}
