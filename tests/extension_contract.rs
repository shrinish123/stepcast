//! The host's side of the contract with the extension. The extension's side is
//! extension/test/messages.test.js; both read tests/fixtures/extension-protocol.json.

use serde_json::{Value, json};
use stepcast::protocol::{FromExtension, PROTOCOL, ToExtension};
use stepcast::redact::{Redactor, Verdict};

const RECORDED_EVENTS_JS: &str = include_str!("../extension/src/recorded-events.js");
const FIXTURE: &str = include_str!("fixtures/extension-protocol.json");
const MESSAGES_JS: &str = include_str!("../extension/src/messages.js");

/// The protocol and the fixture as they were when the protocol was last
/// raised; see [`a_changed_fixture_is_a_reason_to_raise_the_protocol`].
const PINNED_FIXTURE: (u32, u64) = (9, 15079249341014676691);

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
        FromExtension::Classify { .. } => "classify",
        FromExtension::Details { .. } => "details",
        FromExtension::Shot { .. } => "shot",
        FromExtension::Replay { .. } => "replay",
        FromExtension::SessionEnd { .. } => "session-end",
        FromExtension::VideoStart { .. } => "video-start",
        FromExtension::VideoChunk { .. } => "video-chunk",
        FromExtension::VideoEnd { .. } => "video-end",
        FromExtension::CaptureMode { .. } => "capture-mode",
        FromExtension::ShotSkipped { .. } => "shot-skipped",
        FromExtension::Environment { .. } => "environment",
    }
}
const FROM_EXTENSION_TYPES: [&str; 17] = [
    "hello",
    "error",
    "session-start",
    "cdp",
    "step",
    "mark",
    "classify",
    "details",
    "shot",
    "replay",
    "session-end",
    "video-start",
    "video-chunk",
    "video-end",
    "capture-mode",
    "shot-skipped",
    "environment",
];

fn to_extension_type(msg: &ToExtension) -> &'static str {
    match msg {
        ToExtension::Hello { .. } => "hello",
        ToExtension::Start { .. } => "start",
        ToExtension::Stop { .. } => "stop",
        ToExtension::Mark { .. } => "mark",
        ToExtension::Report { .. } => "report",
        ToExtension::ReportFailed { .. } => "report-failed",
        ToExtension::VideoStop { .. } => "video-stop",
        ToExtension::Classified { .. } => "classified",
    }
}
const TO_EXTENSION_TYPES: [&str; 8] = [
    "hello",
    "start",
    "stop",
    "mark",
    "report",
    "report-failed",
    "video-stop",
    "classified",
];

/// The value of `export const PROTOCOL = N;` in messages.js.
fn extension_protocol() -> u32 {
    let line = MESSAGES_JS
        .lines()
        .find_map(|line| line.trim().strip_prefix("export const PROTOCOL = "))
        .expect("export const PROTOCOL = N; in extension/src/messages.js");
    line.strip_suffix(';')
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or_else(|| panic!("PROTOCOL in messages.js is not a plain number: {line}"))
}

#[test]
fn the_extension_and_the_host_speak_one_protocol() {
    assert_eq!(
        extension_protocol(),
        PROTOCOL,
        "PROTOCOL differs between extension/src/messages.js and src/protocol.rs"
    );
    // Both hellos in the fixture carry it, so either side's test fails
    // until its builder or its parser sends this value.
    for direction in ["fromExtension", "toExtension"] {
        let hellos: Vec<Value> = fixture(direction)
            .into_iter()
            .filter(|m| m["type"] == "hello")
            .collect();
        assert!(!hellos.is_empty(), "no hello {direction}");
        for hello in hellos {
            assert_eq!(hello["protocol"], PROTOCOL, "{direction}: {hello}");
        }
    }
}

/// FNV-1a: a digest that stays the same from one Rust release to the next.
fn digest(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// A reminder, as the protocol is raised by hand: the fixture pins every
/// message, so a change to it is usually a change to a message, which an
/// extension or a host of the old protocol would not understand.
#[test]
fn a_changed_fixture_is_a_reason_to_raise_the_protocol() {
    let now = (PROTOCOL, digest(FIXTURE.as_bytes()));
    assert_eq!(
        now, PINNED_FIXTURE,
        "tests/fixtures/extension-protocol.json changed. If a message between the extension and \
         the host changed, raise PROTOCOL in src/protocol.rs, extension/src/messages.js, \
         extension/content/*.js and the fixture's hellos. Then, or if no message changed, set \
         PINNED_FIXTURE to the new (protocol, digest)"
    );
}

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
    // `redact` is left out when true, so the round trips pass without it.
    for (direction, kind) in [("toExtension", "start"), ("fromExtension", "session-start")] {
        assert!(
            fixture(direction)
                .iter()
                .any(|m| m["type"] == kind && m["redact"] == false),
            "no {kind} with redaction off"
        );
    }
    assert!(
        fixture("fromExtension")
            .iter()
            .any(|m| m["type"] == "hello" && m["requests"] == true),
        "no hello saying the extension echoes requests"
    );
}

/// A page-change step's `source`, and a stop's and its details' `title` and
/// `description`, are left out when there are none, so the round trips
/// above would pass without them; the fixture must carry them.
#[test]
fn the_fixture_carries_the_navigation_source_and_the_stop_details() {
    let from = fixture("fromExtension");
    assert!(
        from.iter()
            .any(|m| m["type"] == "step" && m["kind"] == "navigate" && m["source"].is_string()),
        "no page-change step with a source"
    );
    assert!(
        from.iter()
            .any(|m| m["type"] == "step" && m["kind"] == "navigate" && m.get("source").is_none()),
        "no page-change step without a source"
    );
    assert!(
        from.iter()
            .any(|m| m["type"] == "details" && m["title"].is_string() && m["description"].is_string()),
        "no details with a title and a description"
    );
    assert!(
        fixture("toExtension")
            .iter()
            .any(|m| m["type"] == "stop" && m["title"].is_string() && m["description"].is_string()),
        "no stop with a title and a description"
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

/// The extension asks about no more field values than the host answers for.
#[test]
fn the_classify_caps_are_the_same_on_both_sides() {
    use stepcast::protocol::{MAX_CLASSIFY_CHARS, MAX_CLASSIFY_VALUES};
    for (name, value) in [
        ("MAX_CLASSIFY_VALUES", MAX_CLASSIFY_VALUES),
        ("MAX_CLASSIFY_CHARS", MAX_CLASSIFY_CHARS),
    ] {
        let line = format!("export const {name} = {value};");
        assert!(
            MESSAGES_JS.lines().any(|l| l.trim() == line),
            "{line} in messages.js"
        );
    }
}

/// The popup says what the host will cut: its kept sizes are the host's.
#[test]
fn the_popup_says_the_sizes_the_host_keeps() {
    use stepcast::host::store::{MAX_DETAILS_DESCRIPTION, MAX_DETAILS_TITLE};
    const POPUP_JS: &str = include_str!("../extension/popup/popup.js");
    for line in [
        format!("const KEPT_TITLE = {MAX_DETAILS_TITLE};"),
        format!("const KEPT_DESCRIPTION = {MAX_DETAILS_DESCRIPTION};"),
    ] {
        assert!(POPUP_JS.lines().any(|l| l.trim() == line), "{line} in popup.js");
    }
}
