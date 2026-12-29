//! HAR 1.2 of a recording's requests, built from the report's parsed
//! requests: what MCP's `export_har` writes and what a report's "Download
//! HAR" saves. Everything in it was redacted when the session was recorded.
//! It holds what the report keeps: the listed requests, with headers and
//! bodies for the first of them, and values cut at the report's limits;
//! entries and the log say in a `comment` what was left out.
//!
//! Format: <http://www.softwareishard.com/blog/har-12-spec/>. Fields that
//! start with `_` are stepcast's (and Chrome's, for `_initiator`,
//! `_priority`, `_resourceType` and `_transferSize`).

use super::model::{Headers, MessageKind, Recording, Request, ResponseBody};
use crate::mcp::session_view::iso8601;
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::HashMap;

pub const PAGE_ID: &str = "page_1";

/// The URL a socket open before the recording has in a HAR, which wants
/// one: its own is unknown, and this one is plainly not real.
pub const OPENED_BEFORE_URL: &str = "wss://opened-before-recording.invalid/";

/// The HAR document for a recording, as a value (for tests and small
/// sessions); [`Har`] writes the same document without building it.
pub fn build(rec: &Recording) -> Value {
    serde_json::to_value(Har(rec)).unwrap_or(Value::Null)
}

/// The HAR document of a recording, serialized one entry at a time, so a
/// large session never holds the whole document as values.
pub struct Har<'a>(pub &'a Recording);

impl Serialize for Har<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SharedHar {
            rec: self.0,
            bodies: None,
        }
        .serialize(serializer)
    }
}

/// The response bodies of a HAR written once each: an entry whose body is
/// one written before carries `_bodyRef`, its index in [`BodyTable::bodies`],
/// in place of `content.text`. The report's script puts the text back.
#[derive(Default)]
pub struct BodyTable<'a> {
    index: HashMap<&'a str, usize>,
    pub bodies: Vec<&'a str>,
}

/// Bodies shorter than this are written where they are: a reference would
/// save little.
const SHARED_BODY: usize = 256;

impl<'a> BodyTable<'a> {
    fn index_of(&mut self, text: &'a str) -> usize {
        let next = self.bodies.len();
        *self.index.entry(text).or_insert_with(|| {
            self.bodies.push(text);
            next
        })
    }
}

/// [`Har`], with bodies in a table when one is given.
pub struct SharedHar<'a, 'b> {
    pub rec: &'a Recording,
    pub bodies: Option<&'b RefCell<BodyTable<'a>>>,
}

impl Serialize for SharedHar<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry("log", &Log(self))?;
        map.end()
    }
}

struct Log<'s, 'a, 'b>(&'s SharedHar<'a, 'b>);

impl Serialize for Log<'_, '_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let head = head(self.0.rec);
        let mut map = serializer.serialize_map(None)?;
        for (key, value) in head.as_object().into_iter().flatten() {
            if key == "comment" {
                map.serialize_entry("entries", &Entries(self.0))?;
            }
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

struct Entries<'s, 'a, 'b>(&'s SharedHar<'a, 'b>);

impl Serialize for Entries<'_, '_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let rec = self.0.rec;
        let mut seq = serializer.serialize_seq(Some(rec.requests.len()))?;
        for request in &rec.requests {
            let shared = match (self.0.bodies, kept_body(request)) {
                (Some(table), Some(text)) if text.len() >= SHARED_BODY => {
                    Some(table.borrow_mut().index_of(text))
                }
                _ => None,
            };
            // A shared body is not copied into the entry at all.
            let mut entry = entry_with(request, shared.is_none());
            if let Some(index) = shared
                && let Some(fields) = entry["response"]["content"].as_object_mut()
            {
                fields.insert("_bodyRef".into(), json!(index));
            }
            seq.serialize_element(&entry)?;
        }
        seq.end()
    }
}

/// The text of a request's response body, when the report kept it.
fn kept_body(request: &Request) -> Option<&str> {
    match request.detail.as_ref()?.response_body.as_ref()? {
        ResponseBody::Kept { text, .. } => Some(text),
        ResponseBody::Omitted(_) => None,
    }
}

/// The log's fields but its entries, which go before its comment.
fn head(rec: &Recording) -> Value {
    let mut comment = if rec.unredacted {
        "Recorded by stepcast with redaction off: nothing in it is masked."
    } else {
        "Recorded and redacted by stepcast."
    }
    .to_owned();
    if !rec.bodies_recorded {
        comment.push_str(" Response bodies were not recorded in this session.");
    }
    let omitted = rec.requests_omitted();
    if omitted > 0 {
        comment.push_str(&format!(
            " {omitted} more requests were counted but not kept, because of the size limits."
        ));
    }
    json!({
            "version": "1.2",
            "creator": {"name": "stepcast", "version": env!("CARGO_PKG_VERSION")},
            "pages": [{
                "startedDateTime": iso8601(rec.started_at),
                "id": PAGE_ID,
                "title": if rec.title.is_empty() { &rec.url } else { &rec.title },
                "pageTimings": {"onContentLoad": -1, "onLoad": -1},
            }],
            "comment": comment,
    })
}

/// `HTTP/1.1`, `HTTP/2`, `HTTP/3` of Chrome's `http/1.1`, `h2`, `h3`.
pub fn http_version(protocol: &str) -> String {
    match protocol.to_ascii_lowercase().as_str() {
        // HAR wants some version; Chrome gave none (the request failed first).
        "" => "unknown".into(),
        "h2" | "http/2" | "http/2.0" => "HTTP/2".into(),
        "h3" | "http/3" => "HTTP/3".into(),
        other if other.starts_with("h3-") => "HTTP/3".into(),
        other => other.to_ascii_uppercase(),
    }
}

/// The headers the report shows for a request: as sent on the wire when
/// recorded, otherwise as the page asked for them.
pub fn request_headers(request: &Request) -> Option<&Headers> {
    let d = request.detail.as_ref()?;
    Some(d.wire_request_headers.as_ref().unwrap_or(&d.request_headers))
}

pub fn response_headers(request: &Request) -> Option<&Headers> {
    let d = request.detail.as_ref()?;
    Some(d.wire_response_headers.as_ref().unwrap_or(&d.response_headers))
}

pub fn entry(request: &Request) -> Value {
    entry_with(request, true)
}

/// [`entry`], with the response body's text left out when `with_text` is false.
fn entry_with(request: &Request, with_text: bool) -> Value {
    let since_start = |at: f64| (at - request.started_at).max(0.0);
    let phases = request.timing.phases();
    let timings = match &phases {
        // Chrome's own timing, as DevTools' HAR export gives it.
        Some(p) => {
            let optional = |v: Option<f64>| json!(v.unwrap_or(-1.0));
            let wait = p.wait.unwrap_or(0.0);
            let receive = p.receive.unwrap_or(0.0);
            json!({
                "blocked": optional(p.blocked),
                "dns": optional(p.dns),
                "connect": optional(p.connect),
                "ssl": optional(p.ssl),
                "send": p.send.unwrap_or(0.0),
                "wait": wait,
                "receive": receive,
            })
        }
        // Without it, the time to the response is `wait` and the rest is
        // `receive`. A request that ended without a response (it failed or
        // was cancelled) spent all its time waiting for one.
        None => {
            let (wait, receive) = match (request.responded_at, request.finished_at) {
                (Some(responded), Some(finished)) => {
                    (since_start(responded), (finished - responded).max(0.0))
                }
                (Some(responded), None) => (since_start(responded), 0.0),
                (None, Some(finished)) => (since_start(finished), 0.0),
                (None, None) => (0.0, 0.0),
            };
            json!({"send": 0, "wait": wait, "receive": receive})
        }
    };
    // HAR's `time` is the sum of the timings that apply (SSL is inside connect).
    let time: f64 = ["blocked", "dns", "connect", "send", "wait", "receive"]
        .iter()
        .filter_map(|key| timings[key].as_f64())
        .filter(|v| *v > 0.0)
        .sum();
    let detail = request.detail.as_ref();
    let no_headers = Headers::default();
    let sent_headers = request_headers(request).unwrap_or(&no_headers);
    let received_headers = response_headers(request).unwrap_or(&no_headers);
    let body = detail.and_then(|d| d.body.as_ref());
    let body_cut = detail.is_some_and(|d| d.body_cut);
    let version = http_version(&request.protocol);
    let mut content = json!({
        "size": request.resource_size.unwrap_or(0),
        "mimeType": request.mime_type,
    });
    let response_body = detail.and_then(|d| d.response_body.as_ref());
    match response_body {
        Some(ResponseBody::Kept {
            text,
            base64,
            cut,
            size,
            ..
        }) => {
            if with_text {
                content["text"] = json!(text);
            }
            if *base64 {
                content["encoding"] = json!("base64");
            }
            if let Some(size) = size {
                content["size"] = json!(size);
            }
            if *cut {
                content["comment"] = json!("stepcast: the body was cut short");
            }
        }
        Some(ResponseBody::Omitted(reason)) => {
            content["comment"] = json!(format!("stepcast: body not kept: {reason}"));
        }
        None => {}
    }
    let mut entry = json!({
        "pageref": PAGE_ID,
        "startedDateTime": iso8601(request.started_at),
        "time": time,
        "request": {
            "method": request.method,
            "url": request.url,
            "httpVersion": version,
            "cookies": cookies(sent_headers),
            "headers": headers(sent_headers),
            "queryString": query_string(&request.url),
            "headersSize": -1,
            // The size is unknown once the body was cut, or when it was not kept.
            "bodySize": match (detail, body) {
                (None, _) => -1,
                (Some(_), Some(_)) if body_cut => -1,
                (Some(_), Some(body)) => body.len() as i64,
                (Some(_), None) => 0,
            },
        },
        "response": {
            "status": request.status.unwrap_or(0),
            "statusText": request.status_text,
            "httpVersion": version,
            "cookies": [],
            "headers": headers(received_headers),
            "content": content,
            "redirectURL": header(received_headers, "location").unwrap_or_default(),
            "headersSize": -1,
            "bodySize": request.encoded_body_size.map_or(-1, |n| n as i64),
        },
        "cache": {},
        "timings": timings,
        "_resourceType": request.resource_type,
    });
    if let Some(ip) = server_ip(&request.remote_address) {
        entry["serverIPAddress"] = json!(ip);
    }
    if let Some(size) = request.transfer_size {
        entry["response"]["_transferSize"] = json!(size);
    }
    if !request.priority.is_empty() {
        entry["_priority"] = json!(request.priority);
    }
    if let Some(initiator) = &request.initiator {
        let mut value = json!({"type": initiator.kind});
        if !initiator.url.is_empty() {
            value["url"] = json!(initiator.url);
        }
        if let Some(line) = initiator.line {
            value["lineNumber"] = json!(line);
        }
        if let Some(column) = initiator.column {
            value["columnNumber"] = json!(column);
        }
        if !initiator.stack.is_empty() {
            let frames: Vec<Value> = initiator
                .stack
                .iter()
                .map(|f| {
                    let mut frame = json!({"functionName": f.function, "url": f.url,
                        "lineNumber": f.line, "columnNumber": f.column});
                    if let Some(from) = &f.async_from {
                        frame["_asyncFrom"] = json!(from);
                    }
                    frame
                })
                .collect();
            value["stack"] = json!({"callFrames": frames});
        }
        entry["_initiator"] = value;
    }
    if let Some(body) = body {
        let mime = header(sent_headers, "content-type").unwrap_or_default();
        entry["request"]["postData"] = json!({"mimeType": mime, "text": body});
    }
    let mut left_out = Vec::new();
    if detail.is_none() {
        left_out.push("headers and body were not kept, because of the size limits".to_owned());
    }
    if request.url_cut {
        left_out.push("the URL was cut short".to_owned());
    }
    if body_cut {
        left_out.push("the request body was cut short".to_owned());
    }
    let headers_omitted = sent_headers.omitted + received_headers.omitted;
    if headers_omitted > 0 {
        left_out.push(format!("{headers_omitted} headers were left out"));
    }
    if let Some(socket) = detail.and_then(|d| d.socket.as_deref()) {
        entry["_webSocketMessages"] = websocket_messages(socket);
        if socket.opened_before {
            entry["_webSocketOpenedBefore"] = json!(true);
            // HAR wants a URI; the socket's own is unknown. `.invalid`
            // is reserved for names that never resolve (RFC 6761).
            if request.url.is_empty() {
                entry["request"]["url"] = json!(OPENED_BEFORE_URL);
            }
        }
        if let Some(note) = detail.and_then(super::model::socket_note) {
            let mut note = note.trim_end_matches('.').to_owned();
            if let Some(first) = note.get_mut(..1) {
                first.make_ascii_lowercase();
            }
            left_out.push(note);
        }
    }
    if !left_out.is_empty() {
        entry["comment"] = json!(format!("stepcast: {}.", left_out.join("; ")));
    }
    if let Some(failure) = &request.failure {
        entry["response"]["_error"] = json!(failure);
    }
    if request.canceled {
        entry["_canceled"] = json!(true);
    }
    entry
}

/// A socket's messages as Chrome's HAR export writes them (`type` send or
/// receive, `time` in seconds since the epoch, `opcode`, `data`), with
/// `_size` and `_cut` of stepcast's. A binary frame's bytes are not
/// recorded: its `data` is empty. Frame errors are not messages; the
/// report shows them from its own rows.
fn websocket_messages(socket: &super::model::Socket) -> Value {
    let messages: Vec<Value> = socket
        .messages
        .iter()
        .filter(|m| m.kind != MessageKind::Error)
        .map(|m| {
            let mut message = json!({
                "type": m.kind.label(),
                "time": m.at / 1000.0,
                "opcode": m.opcode,
                "data": m.data.as_deref().unwrap_or_default(),
            });
            if let Some(size) = m.size {
                message["_size"] = json!(size);
            }
            if m.cut {
                message["_cut"] = json!(true);
            }
            if m.data.is_none() && m.opcode == 1 {
                message["_omitted"] = json!(true);
            }
            message
        })
        .collect();
    json!(messages)
}

/// `93.184.216.34` of `93.184.216.34:443`, `::1` of `[::1]:8080`.
fn server_ip(address: &str) -> Option<&str> {
    if address.is_empty() {
        return None;
    }
    if let Some(rest) = address.strip_prefix('[') {
        return rest.split(']').next();
    }
    Some(address.rsplit_once(':').map_or(address, |(ip, _)| ip))
}

fn headers(headers: &Headers) -> Vec<Value> {
    headers
        .list
        .iter()
        .map(|(name, value)| json!({"name": name, "value": value}))
        .collect()
}

/// The cookies of a `Cookie` header, values as recorded (redacted).
fn cookies(headers: &Headers) -> Vec<Value> {
    headers
        .list
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("cookie"))
        .flat_map(|(_, value)| value.split(';'))
        .filter_map(|pair| {
            let (name, value) = pair.trim().split_once('=')?;
            Some(json!({"name": name, "value": value}))
        })
        .collect()
}

fn header(headers: &Headers, name: &str) -> Option<String> {
    headers
        .list
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.clone())
}

/// The URL's query parameters, as written (not percent-decoded).
pub fn query_string(url: &str) -> Vec<Value> {
    let without_fragment = url.split('#').next().unwrap_or_default();
    let Some((_, query)) = without_fragment.split_once('?') else {
        return Vec::new();
    };
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            json!({"name": name, "value": value})
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::model::RequestDetail;

    #[test]
    fn chromes_timing_and_bodies_make_it_into_the_entry() {
        let request = Request {
            method: "GET".into(),
            url: "https://a.test/api".into(),
            started_at: 1000.0,
            status: Some(200),
            status_text: "OK".into(),
            protocol: "h2".into(),
            remote_address: "[2001:db8::1]:443".into(),
            mime_type: "application/json".into(),
            timing: crate::report::detail::Timing {
                sent: Some(10.0),
                response: crate::report::detail::ResponseTiming::read(
                    &serde_json::json!({"requestTime": 10.002,
                    "sendStart": 1.0, "sendEnd": 1.5, "receiveHeadersEnd": 21.5}),
                ),
                finished: Some(10.030),
            },
            detail: Some(RequestDetail {
                response_body: Some(ResponseBody::Kept {
                    text: "{\"ok\":true}".into(),
                    base64: false,
                    mime: "application/json".into(),
                    cut: false,
                    size: Some(11),
                }),
                ..RequestDetail::default()
            }),
            ..Request::default()
        };
        let e = entry(&request);
        assert_eq!(e["request"]["httpVersion"], "HTTP/2");
        assert_eq!(e["serverIPAddress"], "2001:db8::1");
        assert_eq!(e["response"]["content"]["text"], "{\"ok\":true}");
        assert_eq!(e["response"]["content"]["size"], 11);
        let wait = e["timings"]["wait"].as_f64().unwrap();
        assert!((wait - 20.0).abs() < 0.01, "{wait}");
        assert_eq!(e["timings"]["dns"], -1.0);
        let time = e["time"].as_f64().unwrap();
        assert!((time - 29.0).abs() < 0.01, "{time}");
    }
}
