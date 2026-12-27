//! The data the network and console panels draw from, written into the
//! report as JSON for `templates/panels.js`. The network panel reads the
//! session's HAR ([`super::har`]), the same document "Download HAR" saves,
//! with a row of report-only facts beside each entry: when it happened in
//! the recording, how the table labels it, and why a body or a timing is
//! missing when one is.

use super::har;
use super::model::{ConsoleMessage, ConsoleSource, Recording, Request, ResponseBody, Target};
use crate::protocol::Millis;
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

/// The console panel's data, `{rows, total, fromExtensions}`, packed the
/// same way.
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
        map.end()
    }
}

struct NetworkRows<'a>(&'a Recording);

impl Serialize for NetworkRows<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let rec = self.0;
        let mut seq = serializer.serialize_seq(Some(rec.requests.len()))?;
        for (i, r) in rec.requests.iter().enumerate() {
            seq.serialize_element(&network_row(rec, i, r, rec.started_at))?;
        }
        seq.end()
    }
}

struct Console<'a>(&'a Recording);

impl Serialize for Console<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let rec = self.0;
        let mut map = serializer.serialize_map(Some(3))?;
        map.serialize_entry("rows", &ConsoleRows(rec))?;
        map.serialize_entry("total", &rec.totals.console)?;
        map.serialize_entry("fromExtensions", &rec.totals.console_from_extensions)?;
        map.end()
    }
}

struct ConsoleRows<'a>(&'a Recording);

impl Serialize for ConsoleRows<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let rec = self.0;
        // Failed-load messages link to their request, by Chrome's ID.
        let requests: HashMap<&str, usize> = rec
            .requests
            .iter()
            .enumerate()
            .map(|(i, r)| (r.id.as_str(), i))
            .collect();
        let mut seq = serializer.serialize_seq(Some(rec.console.len()))?;
        for (i, m) in rec.console.iter().enumerate() {
            seq.serialize_element(&console_row(i, m, rec.started_at, &requests))?;
        }
        seq.end()
    }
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
    })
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

fn console_row(index: usize, m: &ConsoleMessage, start: Millis, requests: &HashMap<&str, usize>) -> Value {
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
        "request": m.request.as_deref().and_then(|id| requests.get(id)).map(|i| format!("request-{}", i + 1)),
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
}
