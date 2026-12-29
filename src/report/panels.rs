//! The data the network and console panels draw from, written into the
//! report as JSON for `templates/panels.js`. The network panel reads the
//! session's HAR ([`super::har`]), the same document "Download HAR" saves,
//! with a row of report-only facts beside each entry: when it happened in
//! the recording, how the table labels it, and why a body or a timing is
//! missing when one is.

use super::har;
use super::model::{
    ConsoleMessage, ConsoleSource, Entry, MessageKind, Recording, Request, ResponseBody, Target, socket_note,
};
use super::view::{describe_step, status_label};
use crate::protocol::{Millis, Navigation};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use flate2::Compression;
use flate2::write::GzEncoder;
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::BufWriter;

/// The network panel's data, `{page, har, rows, total, bodies}`, as
/// gzip-compressed JSON in base64, which the report's script inflates
/// (with `DecompressionStream`, as the replay's events). Response bodies are
/// written once each (see [`har::BodyTable`]).
pub fn network_packed(rec: &Recording) -> String {
    packed(&Network(rec))
}

/// The console panel's data, `{rows, total, fromExtensions, events}`,
/// packed the same way.
pub fn console_packed(rec: &Recording) -> String {
    packed(&Console(rec))
}

/// `value` as JSON, gzip-compressed as it is written, in base64: the text
/// is never held whole, and base64 has nothing HTML would read.
fn packed(value: &impl Serialize) -> String {
    // serde_json writes in small pieces; the compressor wants big ones.
    let mut gzip = BufWriter::with_capacity(1 << 16, GzEncoder::new(Vec::new(), Compression::default()));
    // Writing to memory cannot fail, nor can serializing these values.
    let _ = serde_json::to_writer(&mut gzip, value);
    let bytes = gzip
        .into_inner()
        .ok()
        .and_then(|gzip| gzip.finish().ok())
        .unwrap_or_default();
    STANDARD.encode(bytes)
}

/// Packed data as a value again, for tests.
#[cfg(test)]
pub fn unpack(packed: &str) -> Value {
    use std::io::Read;
    let bytes = STANDARD.decode(packed).unwrap();
    let mut text = String::new();
    flate2::read::GzDecoder::new(&bytes[..])
        .read_to_string(&mut text)
        .unwrap();
    serde_json::from_str(&text).unwrap()
}

/// The network panel's data as a value, for tests.
#[cfg(test)]
pub fn network(rec: &Recording) -> Value {
    serde_json::to_value(Network(rec)).unwrap()
}

// The data is written as it is serialized, a request or a message at a
// time: a session of thousands of requests with their bodies never holds
// its whole JSON as values, only as the text written.

struct Network<'a>(&'a Recording);

impl Serialize for Network<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let rec = self.0;
        let bodies = RefCell::new(har::BodyTable::default());
        let mut map = serializer.serialize_map(Some(5))?;
        map.serialize_entry("page", &rec.url)?;
        map.serialize_entry(
            "har",
            &har::SharedHar {
                rec,
                bodies: Some(&bodies),
            },
        )?;
        map.serialize_entry("rows", &NetworkRows(rec))?;
        map.serialize_entry("total", &rec.totals.requests)?;
        map.serialize_entry("bodies", &bodies.borrow().bodies)?;
        if rec.has_tabs() {
            map.serialize_entry("tabs", &tabs(rec))?;
        }
        map.end()
    }
}

struct NetworkRows<'a>(&'a Recording);

impl Serialize for NetworkRows<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let rec = self.0;
        let mut seq = serializer.serialize_seq(Some(rec.requests.len()))?;
        for (i, r) in rec.requests.iter().enumerate() {
            let mut row = network_row(rec, i, r, rec.started_at);
            if rec.has_tabs() {
                row["tab"] = r.tab.into();
            }
            seq.serialize_element(&row)?;
        }
        seq.end()
    }
}

struct Console<'a>(&'a Recording);

impl Serialize for Console<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let rec = self.0;
        let mut map = serializer.serialize_map(Some(4))?;
        map.serialize_entry("rows", &ConsoleRows(rec))?;
        map.serialize_entry("total", &rec.totals.console)?;
        map.serialize_entry("fromExtensions", &rec.totals.console_from_extensions)?;
        map.serialize_entry("events", &console_events(rec))?;
        if rec.has_tabs() {
            map.serialize_entry("tabs", &tabs(rec))?;
        }
        map.end()
    }
}

struct ConsoleRows<'a>(&'a Recording);

impl Serialize for ConsoleRows<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let rec = self.0;
        // Failed-load messages link to their request, by Chrome's ID in its
        // tab: two tabs' IDs can be alike.
        let requests: HashMap<(u32, &str), usize> = rec
            .requests
            .iter()
            .enumerate()
            .map(|(i, r)| ((r.tab, r.id.as_str()), i))
            .collect();
        let mut seq = serializer.serialize_seq(Some(rec.console.len()))?;
        for (i, m) in rec.console.iter().enumerate() {
            let mut row = console_row(i, m, rec.started_at, &requests);
            if rec.has_tabs() {
                row["tab"] = m.tab.into();
            }
            seq.serialize_element(&row)?;
        }
        seq.end()
    }
}

/// What else happened, for the console to mix in among its messages when
/// the reader asks (as Jam's console does), so an error shows with what led
/// to it: page changes (`page`), failed requests (`failed`), the person's
/// clicks, typing and submits (`activity`), and the moment the video
/// started (`video`). Each is `{kind, at, text}`, in time order; a failed
/// request also names its row in the Network pane (`request`). The Steps
/// pane already lists the steps; these are only their echo.
fn console_events(rec: &Recording) -> Vec<Value> {
    let start = rec.started_at;
    let mut events: Vec<(Millis, Value)> = Vec::new();
    let page = |at: Millis, how: Option<Navigation>, url: &str| {
        let text = match how {
            None | Some(Navigation::Open) => format!("Navigated to {url}"),
            Some(Navigation::Back) => format!("Went back to {url}"),
            Some(Navigation::Forward) => format!("Went forward to {url}"),
            Some(Navigation::Reload) => format!("Reloaded {url}"),
        };
        json!({"kind": "page", "at": ms(at, start), "how": how, "text": text})
    };
    for (i, entry) in rec.timeline.iter().enumerate() {
        let at = entry.at();
        let mut event = match entry {
            Entry::Step {
                navigation: Some(how),
                url,
                ..
            } => page(at, Some(*how), url),
            Entry::Step {
                kind, element, value, ..
            } => json!({
                "kind": "activity",
                "at": ms(at, start),
                "act": kind,
                "text": describe_step(*kind, element, value.as_deref(), rec.unredacted),
            }),
            Entry::Navigation { url, .. } => page(at, None, url),
            Entry::FailedRequest { index, .. } => {
                let Some(r) = rec.requests.get(*index) else {
                    continue;
                };
                json!({
                    "kind": "failed",
                    "at": ms(at, start),
                    "request": format!("request-{}", index + 1),
                    "text": format!("{} {} {}", r.method, status_label(r), r.url),
                })
            }
            // A page's own event is among the messages already.
            Entry::Note { .. }
            | Entry::Event { .. }
            | Entry::Screenshot { .. }
            | Entry::ConsoleError { .. } => continue,
        };
        if rec.has_tabs() {
            event["tab"] = rec.entry_tab(i).into();
        }
        events.push((at, event));
    }
    if let Some(video) = &rec.video {
        events.push((
            video.started_at,
            json!({"kind": "video", "at": ms(video.started_at, start), "text": "Video started"}),
        ));
    }
    // The timeline is in time order; the video's start goes in its place.
    events.sort_by(|a, b| a.0.total_cmp(&b.0));
    events.into_iter().map(|(_, event)| event).collect()
}

fn ms(at: Millis, start: Millis) -> i64 {
    (at - start).max(0.0).round() as i64
}

/// The type chip a request falls under, as DevTools groups them.
pub fn category(r: &Request) -> &'static str {
    match r.resource_type.as_str() {
        "XHR" | "Fetch" | "EventSource" | "Preflight" => "fetch",
        "Document" => "doc",
        "Script" => "js",
        "Stylesheet" => "css",
        "Image" => "img",
        "Media" => "media",
        "Font" => "font",
        "WebSocket" => "ws",
        "Manifest" | "TextTrack" | "Ping" | "CSPViolationReport" | "Other" | "" => "other",
        _ => "other",
    }
}

fn network_row(rec: &Recording, index: usize, r: &Request, start: Millis) -> Value {
    let status = match (&r.failure, r.status) {
        (_, Some(_)) if r.error_status() => "error",
        _ if r.canceled => "canceled",
        (Some(_), _) => "failed",
        (None, Some(_)) => "ok",
        // A socket open at the stop, its answer unknown (open before the recording).
        (None, None) if r.is_open_socket() => "open",
        (None, None) => "pending",
    };
    json!({
        "id": format!("request-{}", index + 1),
        "at": ms(r.started_at, start),
        "resp": r.responded_at.map(|t| ms(t, start)),
        "end": r.finished_at.map(|t| ms(t, start)),
        "dur": r.duration(),
        "cat": category(r),
        "state": status,
        "bad": r.failed(),
        "failure": r.failure,
        "from": r.served_from,
        "urlCut": r.url_cut,
        "df": r.debugger_free,
        "target": target(r.target.as_ref()),
        "detail": r.detail.is_some(),
        "wire": r.detail.as_ref().is_some_and(|d| d.wire_request_headers.is_some()),
        "bodyCut": r.detail.as_ref().is_some_and(|d| d.body_cut),
        "responseNote": response_note(rec, r),
        "timingNote": timing_note(r),
        "ws": socket_row(r, start),
    })
}

/// What the Messages tab of a WebSocket shows beside the messages its HAR
/// entry has (`_webSocketMessages`): the recording's start, to place them
/// (`t0`, ms since the epoch), the frame errors, and why messages are
/// missing (`note`). `None` for other requests.
fn socket_row(r: &Request, start: Millis) -> Option<Value> {
    let detail = r.detail.as_ref()?;
    let socket = detail.socket.as_deref()?;
    let errors: Vec<Value> = socket
        .messages
        .iter()
        .filter(|m| m.kind == MessageKind::Error)
        .map(|m| json!({"at": ms(m.at, start), "text": m.data}))
        .collect();
    Some(json!({
        "t0": start,
        "errors": errors,
        "note": socket_note(detail),
        "before": socket.opened_before,
    }))
}

/// Why the response body is not in the report, or `None` when it is.
fn response_note(rec: &Recording, r: &Request) -> Option<String> {
    let Some(detail) = &r.detail else {
        return Some(format!(
            "Not kept: the report keeps the headers and bodies of the first {} requests of each kind.",
            super::text::count(super::model::DETAILED_REQUESTS)
        ));
    };
    match &detail.response_body {
        Some(ResponseBody::Kept { .. }) => return None,
        Some(ResponseBody::Omitted(reason)) if reason == "binary body" => {
            return Some(match r.resource_size {
                Some(size) => format!("[binary: {size} bytes, {}]", or_unknown(&r.mime_type)),
                None => format!("[binary body, {}]", or_unknown(&r.mime_type)),
            });
        }
        Some(ResponseBody::Omitted(reason)) => return Some(format!("Not captured: {reason}.")),
        None => {}
    }
    let no_body = |why: &str| Some(format!("No body: {why}."));
    if r.debugger_free {
        return Some(
            "Not recorded: response bodies need Chrome's debugger, and this request was recorded without it."
                .into(),
        );
    }
    if let Some(failure) = &r.failure
        && r.status.is_none()
    {
        return no_body(&format!("the request failed before a response came ({failure})"));
    }
    match r.status {
        None => return no_body("no response came while recording"),
        Some(s @ (100..=199 | 204 | 205 | 304)) => return no_body(&format!("a {s} response has none")),
        Some(s @ 300..=399) => return no_body(&format!("a {s} redirect")),
        _ => {}
    }
    if r.method.eq_ignore_ascii_case("HEAD") || r.method.eq_ignore_ascii_case("OPTIONS") {
        return no_body(&format!("a {} request has none", r.method.to_ascii_uppercase()));
    }
    if !rec.bodies_recorded {
        return Some("Not recorded: this session was recorded by a stepcast extension that did not keep response bodies.".into());
    }
    let kind = match category(r) {
        "js" => Some("scripts"),
        "css" => Some("stylesheets"),
        "font" => Some("fonts"),
        "media" => Some("media"),
        "img" => Some("images over 64 KiB or of this type"),
        _ => None,
    };
    Some(match kind {
        Some(kind) => format!(
            "Not kept: stepcast keeps bodies of documents, fetch/XHR calls and failed requests, not of {kind}."
        ),
        None => "Not captured: Chrome had no body for it, or the recording stopped first.".into(),
    })
}

fn or_unknown(mime: &str) -> &str {
    if mime.is_empty() { "unknown type" } else { mime }
}

fn timing_note(r: &Request) -> Option<&'static str> {
    if r.timing.phases().is_some() {
        None
    } else if r.debugger_free {
        Some(
            "Recorded without Chrome's debugger: only when the request started, got its response and ended is known.",
        )
    } else if r.served_from.is_some() {
        Some("Served without the network, so there is no connection timing.")
    } else {
        Some("Chrome gave no timing for this request.")
    }
}

/// The tabs of a session that followed tabs, for the panes' tab filter:
/// `[{n, label}]`, in the order they joined.
pub fn tabs(rec: &Recording) -> Value {
    rec.tabs
        .iter()
        .map(|tab| json!({"n": tab.number, "label": tab.label()}))
        .collect()
}

fn console_row(
    index: usize,
    m: &ConsoleMessage,
    start: Millis,
    requests: &HashMap<(u32, &str), usize>,
) -> Value {
    let stack: Vec<Value> = m
        .stack
        .iter()
        .map(|f| json!([f.function, f.url, f.line, f.column, f.async_from]))
        .collect();
    json!({
        "id": format!("console-{}", index + 1),
        "at": ms(m.at, start),
        "level": m.level.label(),
        "source": match m.source {
            ConsoleSource::Page => "page",
            ConsoleSource::Exception => "exception",
            ConsoleSource::Custom => "custom",
            ConsoleSource::Browser => "browser",
            ConsoleSource::Network => "network",
        },
        "kind": m.kind,
        "text": m.text,
        "cut": m.cut,
        "args": m.args,
        "stack": stack,
        "loc": m.location.as_ref().map(|(url, line, column)| json!([url, line, column])),
        "depth": m.depth,
        "request": m.request.as_deref().and_then(|id| requests.get(&(m.tab, id))).map(|i| format!("request-{}", i + 1)),
        "problem": m.is_problem(),
        "target": target(m.target.as_ref()),
    })
}

/// The frame on another site or the worker a row came from, for its tag:
/// `{type, label, origin}`, or null for the tab's own document.
fn target(target: Option<&Target>) -> Value {
    target.map_or(
        Value::Null,
        |t| json!({"type": t.kind, "label": t.label(), "origin": t.origin}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Record;
    use crate::report::model::tests::cdp;

    #[test]
    fn packed_data_comes_back_the_same() {
        let value = json!({"a": "</script><!-- x", "b": [1, 2]});
        let text = packed(&value);
        assert!(!text.contains('<'));
        assert_eq!(unpack(&text), value);
    }

    #[test]
    fn identical_bodies_are_written_once() {
        let body = "x".repeat(500);
        let mut records = Vec::new();
        for id in ["1", "2"] {
            records.push(cdp(
                1.0,
                "Network.requestWillBeSent",
                json!({"requestId": id, "type": "Fetch",
                "request": {"method": "GET", "url": "https://a.test/poll", "headers": {}}}),
            ));
            records.push(cdp(
                2.0,
                "Network.responseReceived",
                json!({"requestId": id,
                "response": {"status": 200, "headers": {}, "mimeType": "text/plain"}}),
            ));
            records.push(cdp(3.0, "Network.loadingFinished", json!({"requestId": id})));
            records.push(cdp(
                3.5,
                "Network.responseBody",
                json!({"requestId": id, "mimeType": "text/plain",
                "base64Encoded": false, "body": body}),
            ));
        }
        let data = unpack(&network_packed(&Recording::from_records(&records, None)));
        assert_eq!(data["bodies"].as_array().unwrap().len(), 1);
        let entries = data["har"]["log"]["entries"].as_array().unwrap();
        assert!(entries.iter().all(|e| e["response"]["content"]["_bodyRef"] == 0));
        assert!(
            entries
                .iter()
                .all(|e| e["response"]["content"].get("text").is_none())
        );
    }

    #[test]
    fn rows_say_which_frame_or_worker_they_came_from() {
        let worker = json!({"type": "service_worker", "origin": "http://127.0.0.1:4100"});
        let records = vec![
            cdp(
                1.0,
                "Network.requestWillBeSent",
                json!({"requestId": "1", "type": "Fetch",
                "request": {"method": "GET", "url": "https://a.test/api", "headers": {}}}),
            ),
            cdp(
                2.0,
                "Network.requestWillBeSent",
                json!({"requestId": "2", "type": "Fetch",
                "request": {"method": "GET", "url": "http://127.0.0.1:4100/sw", "headers": {}},
                "stepcastTarget": worker}),
            ),
            cdp(
                3.0,
                "Runtime.consoleAPICalled",
                json!({"type": "log",
                "args": [{"type": "string", "value": "hi"}], "stepcastTarget": worker}),
            ),
            cdp(
                4.0,
                "Runtime.consoleAPICalled",
                json!({"type": "log",
                "args": [{"type": "string", "value": "hi"}]}),
            ),
        ];
        let rec = Recording::from_records(&records, None);
        let rows = network(&rec)["rows"].clone();
        assert_eq!(rows[0]["target"], Value::Null);
        assert_eq!(
            rows[1]["target"],
            json!({"type": "service_worker", "label": "service worker", "origin": "http://127.0.0.1:4100"})
        );
        let console = unpack(&console_packed(&rec))["rows"].clone();
        assert_eq!(console[0]["target"]["label"], "service worker");
        assert_eq!(console[1]["target"], Value::Null);
    }

    #[test]
    fn missing_bodies_say_why() {
        let records = vec![
            cdp(
                1.0,
                "Network.requestWillBeSent",
                json!({"requestId": "1", "type": "Script",
                "request": {"method": "GET", "url": "https://a.test/app.js", "headers": {}}}),
            ),
            cdp(
                2.0,
                "Network.responseReceived",
                json!({"requestId": "1",
                "response": {"status": 200, "headers": {}, "mimeType": "text/javascript"}}),
            ),
            cdp(3.0, "Network.loadingFinished", json!({"requestId": "1"})),
            cdp(
                4.0,
                "Network.requestWillBeSent",
                json!({"requestId": "2", "type": "Fetch",
                "request": {"method": "GET", "url": "https://a.test/api", "headers": {}}}),
            ),
            cdp(
                5.0,
                "Network.responseReceived",
                json!({"requestId": "2",
                "response": {"status": 200, "headers": {}, "mimeType": "application/json"}}),
            ),
            cdp(6.0, "Network.loadingFinished", json!({"requestId": "2"})),
            cdp(
                6.5,
                "Network.responseBody",
                json!({"requestId": "2", "mimeType": "application/json",
                "base64Encoded": false, "body": "{\"ok\":true}", "size": 11}),
            ),
        ];
        let rec = Recording::from_records(&records, None);
        let data = network(&rec);
        let rows = data["rows"].as_array().unwrap();
        assert!(
            rows[0]["responseNote"]
                .as_str()
                .unwrap()
                .contains("not of scripts"),
            "{}",
            rows[0]
        );
        assert!(rows[1]["responseNote"].is_null());
        assert_eq!(
            data["har"]["log"]["entries"][1]["response"]["content"]["text"],
            "{\"ok\":true}"
        );
        assert_eq!(rows[1]["cat"], "fetch");
    }

    #[test]
    fn the_console_can_mix_in_page_changes_failed_requests_and_steps() {
        let t0 = 1_000_000.0;
        let line = |value: Value| serde_json::from_value::<Record>(value).unwrap();
        let step = |t: Millis, kind: &str, name: &str, value: Option<&str>, navigation: Option<&str>| {
            line(json!({"type": "step", "t": t0 + t, "kind": kind,
                "element": {"tag": "button", "role": "button", "name": name},
                "url": "https://a.test/cart", "value": value, "navigation": navigation}))
        };
        let records = vec![
            line(json!({"type": "session-start", "t": t0, "url": "https://a.test/", "title": "Shop"})),
            line(
                json!({"type": "video", "t": t0 + 50.0, "file": "video.webm", "source": "tab", "mime": "video/webm"}),
            ),
            step(100.0, "navigate", "", None, Some("back")),
            step(2000.0, "click", "Pay", None, None),
            line(json!({"type": "step", "t": t0 + 2500.0, "kind": "input",
                "element": {"tag": "input", "name": "Password", "inputType": "password"},
                "url": "https://a.test/cart", "value": "hunter2", "navigation": null})),
            cdp(
                t0 + 3000.0,
                "Network.requestWillBeSent",
                json!({"requestId": "1", "type": "Fetch",
                "request": {"method": "POST", "url": "https://a.test/api/pay", "headers": {}}}),
            ),
            cdp(
                t0 + 3200.0,
                "Network.responseReceived",
                json!({"requestId": "1", "response": {"status": 500, "headers": {}, "mimeType": "text/plain"}}),
            ),
            cdp(t0 + 3300.0, "Network.loadingFinished", json!({"requestId": "1"})),
            cdp(
                t0 + 3400.0,
                "Runtime.consoleAPICalled",
                json!({"type": "error", "args": [{"type": "string", "value": "payment failed"}]}),
            ),
        ];
        let rec = Recording::from_records(&records, None);
        let data = unpack(&console_packed(&rec));
        let events = data["events"].as_array().unwrap();
        let brief: Vec<(&str, i64, &str)> = events
            .iter()
            .map(|e| {
                (
                    e["kind"].as_str().unwrap(),
                    e["at"].as_i64().unwrap(),
                    e["text"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            brief,
            [
                ("video", 50, "Video started"),
                ("page", 100, "Went back to https://a.test/cart"),
                ("activity", 2000, "Clicked button “Pay”"),
                ("activity", 2500, "Entered a password in input “Password”"),
                ("failed", 3200, "POST 500 https://a.test/api/pay"),
            ]
        );
        assert_eq!(events[1]["how"], "back");
        assert_eq!(events[2]["act"], "click");
        assert_eq!(events[4]["request"], "request-1");
        // The console's own rows are as they were, and the steps stay steps.
        assert_eq!(data["rows"].as_array().unwrap().len(), 1);
        assert_eq!(rec.steps(), 3);
    }

    #[test]
    fn a_page_change_no_step_made_is_mixed_in_too() {
        let records = vec![
            cdp(
                1.0,
                "Page.frameNavigated",
                json!({"frame": {"id": "top", "url": "https://a.test/login"}}),
            ),
            cdp(
                5000.0,
                "Page.frameNavigated",
                json!({"frame": {"id": "top", "url": "https://a.test/home"}}),
            ),
        ];
        let rec = Recording::from_records(&records, None);
        let events = unpack(&console_packed(&rec))["events"].clone();
        let texts: Vec<&str> = events
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["text"].as_str().unwrap())
            .collect();
        assert_eq!(
            texts,
            [
                "Navigated to https://a.test/login",
                "Navigated to https://a.test/home"
            ]
        );
        assert_eq!(events[0]["how"], Value::Null);
    }
}
