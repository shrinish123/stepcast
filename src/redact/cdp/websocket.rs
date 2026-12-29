//! Redaction for the WebSocket events of the DevTools Protocol: a socket's
//! creation, its handshake (request and response headers), the frames sent
//! and received, frame errors and its close. And one event of stepcast's,
//! `Network.webSocketFramesOmitted`, the frames the extension left out of a
//! socket past its limits (counts only).
//!
//! The handshake's headers are redacted as a request's and a response's
//! are. A text frame's payload is redacted as a request body of the same
//! text is ([`Redactor::redact_body`]: JSON, forms, text), with two shapes
//! read on top of that: Socket.IO packets (`42["login",{"token":…}]`, a
//! packet type and an optional namespace before JSON) and STOMP frames
//! (`CONNECT\npasscode:…\n\n…`, headers before a body). What those two
//! readings keep is checked against the request body's reading of the
//! whole text, and anything the latter hides is hidden too
//! ([`no_weaker`]). A binary frame (any opcode but 1) keeps its size and
//! opcode, not its bytes: there is no telling what they hold.
//!
//! A payload the extension sent only the start of (`stepcastCut`) loses the
//! value it was cut in, as a response body cut short does, and one longer
//! than [`MAX_PAYLOAD`] is cut so here.

use super::super::rules::{self, KeyContext};
use super::super::{MASK, Redactor, repair, text};
use super::{
    MAX_CUT_RUN, cut_member_name, cut_value_start, mask_html_fields, mask_html_in_strings,
    mask_values_of_cut_pairs, may_hold_html_fields, object, response_fields, url_field,
};
use serde_json::{Map, Value};
use std::ops::Range;

/// UTF-16 units of a text frame kept at most, as the extension cuts them
/// (MAX_PAYLOAD in extension/src/websocket-frames.js); a longer one is cut
/// here too, so a frame from elsewhere costs no more to read.
pub(crate) const MAX_PAYLOAD: usize = 64 * 1024;

/// The event types of WebSockets stepcast stores.
pub(super) const EVENTS: [&str; 8] = [
    "Network.webSocketCreated",
    "Network.webSocketWillSendHandshakeRequest",
    "Network.webSocketHandshakeResponseReceived",
    "Network.webSocketFrameSent",
    "Network.webSocketFrameReceived",
    "Network.webSocketFrameError",
    "Network.webSocketClosed",
    "Network.webSocketFramesOmitted",
];

/// Redacts the fields a WebSocket event keeps secrets in; the JSON pointers
/// of those it redacted, or `None` for another event.
pub(super) fn apply_rules(
    r: &mut Redactor,
    method: &str,
    params: &mut Map<String, Value>,
) -> Option<&'static [&'static str]> {
    Some(match method {
        "Network.webSocketCreated" => {
            url_field(r, params, "url");
            if let Some(initiator) = params.get_mut("initiator") {
                r.redact_value(initiator);
            }
            &["/url", "/initiator"]
        }
        "Network.webSocketWillSendHandshakeRequest" => {
            if let Some(request) = object(params, "request") {
                if let Some(headers) = request.get_mut("headers") {
                    subprotocols(r, headers);
                    r.redact_headers(headers);
                }
                request.remove("headersText");
            }
            &["/request/headers"]
        }
        "Network.webSocketHandshakeResponseReceived" => {
            if let Some(response) = object(params, "response") {
                for key in ["headers", "requestHeaders"] {
                    if let Some(headers) = response.get_mut(key) {
                        subprotocols(r, headers);
                    }
                }
                response_fields(r, response);
            }
            &["/response/url", "/response/headers", "/response/requestHeaders"]
        }
        "Network.webSocketFrameSent" | "Network.webSocketFrameReceived" => {
            if let Some(frame) = object(params, "response") {
                frame_payload(r, frame);
            }
            &["/response/payloadData"]
        }
        // Chrome's error text, and the counts of frames left out: the
        // general pass reads them.
        "Network.webSocketFrameError" | "Network.webSocketClosed" | "Network.webSocketFramesOmitted" => &[],
        _ => return None,
    })
}

/// Credentials sent as WebSocket subprotocols (`Sec-WebSocket-Protocol`),
/// where a browser cannot set an `Authorization` header: AWS AppSync's
/// `header-<base64url JSON>`, which holds the `Authorization` or `x-api-key`
/// of the API, is masked after its prefix when its JSON holds anything the
/// rules mask (or is not JSON at all), so `header-[redacted]` is left.
/// Kubernetes' `base64url.bearer.authorization.k8s.io.<token>`, and tokens
/// of other shapes, are found by the header's text rules after this.
fn subprotocols(r: &mut Redactor, headers: &mut Value) {
    let Value::Object(map) = headers else { return };
    for (name, value) in map.iter_mut() {
        if !name.eq_ignore_ascii_case("sec-websocket-protocol") {
            continue;
        }
        let Value::String(list) = value else { continue };
        if !list.contains("header-") {
            continue;
        }
        let masked: Vec<String> = list
            .split(',')
            .map(|protocol| {
                let lead = &protocol[..protocol.len() - protocol.trim_start().len()];
                let token = protocol.trim();
                match token.strip_prefix("header-") {
                    Some(encoded) if !encoded.is_empty() && !super::super::is_masked(encoded) => {
                        format!("{lead}header-{}", appsync_header(r, encoded))
                    }
                    _ => protocol.to_string(),
                }
            })
            .collect();
        *list = masked.join(",");
    }
}

/// The base64url JSON of an AppSync `header-` subprotocol, masked when it
/// holds a secret or cannot be read.
fn appsync_header(r: &mut Redactor, encoded: &str) -> String {
    use base64::Engine as _;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded.trim_end_matches('='))
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let Some(mut value) = decoded else {
        return r.mask(encoded);
    };
    let before = r.count;
    r.redact_value(&mut value);
    if r.count == before {
        encoded.to_string()
    } else {
        r.mask_only(encoded)
    }
}

/// A frame's payload: text redacted ([`text_payload`]), bytes dropped.
fn frame_payload(r: &mut Redactor, frame: &mut Map<String, Value>) {
    let text = frame.get("opcode").and_then(Value::as_u64) == Some(1);
    let Some(Value::String(mut payload)) = frame.remove("payloadData") else {
        return;
    };
    if !text {
        // Base64 of the bytes: its length says theirs.
        let padding = payload.bytes().rev().take_while(|&b| b == b'=').count().min(2);
        let size = (payload.len() / 4 * 3).saturating_sub(padding);
        frame.entry("payloadLength").or_insert(Value::from(size));
        return;
    }
    let mut cut = frame.get("stepcastCut").and_then(Value::as_bool) == Some(true);
    // A byte is at most one UTF-16 unit: only a longer text needs counting.
    if payload.len() > MAX_PAYLOAD && payload.encode_utf16().nth(MAX_PAYLOAD).is_some() {
        let end = payload
            .char_indices()
            .scan(0, |units, (at, c)| {
                *units += c.len_utf16();
                Some((at, *units))
            })
            .find(|&(_, units)| units > MAX_PAYLOAD)
            .map_or(payload.len(), |(at, _)| at);
        frame.entry("payloadLength").or_insert(Value::from(payload.len()));
        payload.truncate(end);
        cut = true;
        frame.insert("stepcastCut".into(), Value::Bool(true));
    }
    let redacted = text_payload(r, &payload, cut);
    frame.insert("payloadData".into(), Value::String(redacted));
}

/// A text frame's payload redacted, at least as a request body of the same
/// text is (see the module's comment). What it masks is remembered apart
/// from what the rest of the session made remembered
/// ([`Redactor::reading_frame`]).
pub(super) fn text_payload(r: &mut Redactor, payload: &str, cut: bool) -> String {
    r.reading_frame(|r| read_payload(r, payload, cut))
}

/// Where a payload sent in part was cut in JSON: how many containers it
/// left open, and the start of the member name it came in, for the rule on
/// cut name and value pairs ([`mask_values_of_cut_pairs`]).
type Cut = Option<(usize, String)>;

fn read_payload(r: &mut Redactor, payload: &str, cut: bool) -> String {
    let before = r.count;
    let (prefix, rest) = socket_io(payload).unwrap_or(("", payload));
    let mut rest = rest.to_string();
    let cut = cut.then(|| {
        let name = cut_member_name(&rest);
        (cut_tail(r, &mut rest), name)
    });
    if prefix.is_empty() && !is_stomp(&rest) {
        return message_body(r, &rest, cut);
    }
    let whole = format!("{prefix}{rest}");
    // Read as a request's body first, before the shape's reading has
    // remembered anything, so it reads as a request's body would.
    let base = r.body_redacted(&whole, None);
    let extra = if prefix.is_empty() {
        stomp(r, &rest)
    } else {
        body_ranges(r, &rest, Some("application/json"), cut)
            .into_iter()
            .map(|range| range.start + prefix.len()..range.end + prefix.len())
            .collect()
    };
    no_weaker(r, before, &whole, &base, extra)
}

/// A message that is not of a shape read on its own: as a request body of
/// the same text, with what a response body gets on top (the HTML form
/// fields and meta tags in it, `_csrf_token`, `authenticity_token`, and the
/// name and value pairs a cut came in).
fn message_body(r: &mut Redactor, body: &str, cut: Cut) -> String {
    let trimmed = body.trim();
    if trimmed.starts_with(['{', '['])
        && let Ok(mut value) = serde_json::from_str::<Value>(trimmed)
    {
        let before = r.count;
        r.redact_value(&mut value);
        if let Some((open, name)) = &cut {
            r.adding(|r| mask_values_of_cut_pairs(r, &mut value, *open, name));
        }
        // After the request body's rules, so it only adds to what they mask.
        if may_hold_html_fields(body) {
            mask_html_in_strings(r, &mut value);
        }
        if r.aws_event {
            r.mask_aws_secrets(&mut value);
        }
        // Nothing masked: the message as it came, formatting and all.
        return if r.count == before {
            body.to_string()
        } else {
            value.to_string()
        };
    }
    let mut text = r.body_redacted(body, None);
    mask_html_fields(r, "", &mut text);
    text
}

/// The value a payload was cut in goes, as a response body's does: dropped
/// when short, masked when a long run (a token of several KiB). A JSON
/// payload is then closed where its last whole value ended. Returns how
/// many containers that left open.
fn cut_tail(r: &mut Redactor, body: &mut String) -> usize {
    let start = cut_value_start(body);
    if body.len() - start <= MAX_CUT_RUN {
        body.truncate(start);
    } else {
        let masked = r.mask(&body[start..]);
        body.truncate(start);
        body.push_str(&masked);
    }
    if body.trim_start().starts_with(['{', '['])
        && let Some((closed, open)) = repair::close_json(body)
    {
        *body = closed;
        return open;
    }
    0
}

/// A Socket.IO (or Engine.IO) packet's head and its JSON: `42` (a message
/// that is an event) and an optional acknowledgement ID, or the packet
/// type, a namespace (`/chat,`) and an optional ID, then an array or object. `None` for other text.
fn socket_io(payload: &str) -> Option<(&str, &str)> {
    let bytes = payload.as_bytes();
    let digits = |from: usize| bytes[from..].iter().take_while(|b| b.is_ascii_digit()).count();
    let mut at = digits(0);
    if at == 0 || at > 10 {
        return None;
    }
    if bytes.get(at) == Some(&b'/') {
        let name = bytes[at..]
            .iter()
            .take_while(|&&b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
            .count();
        if bytes.get(at + name) != Some(&b',') {
            return None;
        }
        at += name + 1;
    }
    at += digits(at);
    matches!(bytes.get(at), Some(b'[' | b'{')).then(|| payload.split_at(at))
}

/// The commands a STOMP frame starts with, client's and server's.
const STOMP_COMMANDS: [&str; 15] = [
    "CONNECT",
    "STOMP",
    "CONNECTED",
    "SEND",
    "SUBSCRIBE",
    "UNSUBSCRIBE",
    "ACK",
    "NACK",
    "BEGIN",
    "COMMIT",
    "ABORT",
    "DISCONNECT",
    "MESSAGE",
    "RECEIPT",
    "ERROR",
];

/// What a STOMP frame's reading masks in it, as ranges of the frame: each
/// header by its name, as an HTTP header is, and whole when its name is a
/// secret's (`passcode`); the body as a request body of its `content-type`.
/// `payload` is a STOMP frame ([`is_stomp`]).
fn stomp(r: &mut Redactor, payload: &str) -> Vec<Range<usize>> {
    let command = payload.split('\n').next().unwrap_or_default();
    let mut ranges = Vec::new();
    let mut at = command.len() + 1;
    let mut content_type = None;
    while at <= payload.len() {
        let end = payload[at..].find('\n').map_or(payload.len(), |i| at + i);
        let line = &payload[at..end];
        let content = line.trim_end_matches('\r');
        if content.is_empty() {
            let start = (end + 1).min(payload.len());
            let body = &payload[start..];
            let body = &body[..body.find('\0').unwrap_or(body.len())];
            if !body.is_empty() {
                ranges.extend(
                    body_ranges(r, body, content_type.as_deref(), None)
                        .into_iter()
                        .map(|range| range.start + start..range.end + start),
                );
            }
            break;
        }
        match content.split_once(':') {
            Some((name, value)) => {
                if name.eq_ignore_ascii_case("content-type") {
                    content_type = Some(value.to_string());
                }
                let from = at + name.len() + 1;
                let out = stomp_header(r, name, value);
                ranges.extend(
                    masks_in(value, &out)
                        .into_iter()
                        .map(|range| range.start + from..range.end + from),
                );
            }
            // Not a header: read as text.
            None => {
                let out = r.redact_text(content);
                ranges.extend(
                    masks_in(content, &out)
                        .into_iter()
                        .map(|range| range.start + at..range.end + at),
                );
            }
        }
        at = end + 1;
    }
    ranges
}

/// Whether `payload` is a STOMP frame: a command, then a line break.
fn is_stomp(payload: &str) -> bool {
    payload
        .split_once('\n')
        .is_some_and(|(command, _)| STOMP_COMMANDS.contains(&command.trim_end_matches('\r')))
}

/// One STOMP header's value: masked whole under a secret's name, else as an
/// HTTP header of that name is.
fn stomp_header(r: &mut Redactor, name: &str, value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    if rules::is_sensitive_key(name, KeyContext::Data) && !rules::keeps_auth_scheme(name) {
        return r.mask_key(name, value);
    }
    r.header_value_changed(name, value)
        .unwrap_or_else(|| value.to_string())
}

/// Where `out` masks `text`, or all of it when `out` is not `text` with
/// parts masked.
fn masks_in(text: &str, out: &str) -> Vec<Range<usize>> {
    if out == text {
        return Vec::new();
    }
    text::masked_ranges(text, out).unwrap_or_else(|| std::iter::once(0..text.len()).collect())
}

/// What a request body's reading of `body` masks in it, as ranges of it. A
/// JSON body is read by the JSON rules, and what they change is found in
/// the text again ([`json_changes`]); another body's reading is lined up
/// with it, or adds nothing when it cannot be (the whole text's reading
/// still applies, see [`no_weaker`]).
fn body_ranges(r: &mut Redactor, body: &str, content_type: Option<&str>, cut: Cut) -> Vec<Range<usize>> {
    let lead = body.len() - body.trim_start().len();
    let trimmed = body.trim();
    if trimmed.starts_with(['{', '['])
        && let Ok(mut redacted) = serde_json::from_str::<Value>(trimmed)
    {
        let before = r.count;
        r.redact_value(&mut redacted);
        if let Some((open, name)) = &cut {
            r.adding(|r| mask_values_of_cut_pairs(r, &mut redacted, *open, name));
        }
        if may_hold_html_fields(trimmed) {
            mask_html_in_strings(r, &mut redacted);
        }
        // Nothing masked, nothing to find (the common case): parsed once.
        if r.count == before {
            return Vec::new();
        }
        let Ok(original) = serde_json::from_str::<Value>(trimmed) else {
            return Vec::new();
        };
        return json_changes(trimmed, &original, &redacted)
            .into_iter()
            .map(|range| range.start + lead..range.end + lead)
            .collect();
    }
    let out = r.body_redacted(body, content_type);
    if out == body {
        return Vec::new();
    }
    text::masked_ranges(body, &out).unwrap_or_default()
}

/// The places in `text`, the JSON `original` was parsed from, of what
/// `redacted` changed: a string's contents (a key's too), a number, or the
/// whole of a value the rules replaced. Nothing when `text` holds other
/// values than `original` (a repeated key, which parsing keeps once).
fn json_changes(text: &str, original: &Value, redacted: &Value) -> Vec<Range<usize>> {
    let tokens = json_tokens(text);
    if tokens.len() != scalars(original) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut next = 0;
    changes(text, &tokens, &mut next, original, redacted, &mut out);
    out
}

/// The spans of the strings, numbers and literals of a JSON text, in order.
fn json_tokens(text: &str) -> Vec<Range<usize>> {
    let b = text.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        match b[i] {
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i = (i + 1).min(b.len());
            }
            b'-' | b'0'..=b'9' => {
                while i < b.len() && matches!(b[i], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') {
                    i += 1;
                }
            }
            b't' | b'f' | b'n' => {
                while i < b.len() && b[i].is_ascii_alphabetic() {
                    i += 1;
                }
            }
            _ => {
                i += 1;
                continue;
            }
        }
        tokens.push(start..i);
    }
    tokens
}

/// Keys, strings, numbers and literals in `value`: its tokens but brackets.
fn scalars(value: &Value) -> usize {
    match value {
        Value::Object(map) => map.values().map(|v| 1 + scalars(v)).sum(),
        Value::Array(items) => items.iter().map(scalars).sum(),
        _ => 1,
    }
}

fn changes(
    text: &str,
    tokens: &[Range<usize>],
    next: &mut usize,
    original: &Value,
    redacted: &Value,
    out: &mut Vec<Range<usize>>,
) {
    // A string's contents, without its quotes.
    let inside = |range: &Range<usize>| {
        if text.as_bytes().get(range.start) == Some(&b'"') && range.len() >= 2 {
            range.start + 1..range.end - 1
        } else {
            range.clone()
        }
    };
    match (original, redacted) {
        (Value::Object(a), Value::Object(b)) if a.len() == b.len() => {
            for ((ka, va), (kb, vb)) in a.iter().zip(b) {
                if ka != kb {
                    out.push(inside(&tokens[*next]));
                }
                *next += 1;
                changes(text, tokens, next, va, vb, out);
            }
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            for (va, vb) in a.iter().zip(b) {
                changes(text, tokens, next, va, vb, out);
            }
        }
        (Value::Object(_) | Value::Array(_), _) => {
            // Replaced whole: from its first token to its last.
            let n = scalars(original);
            if n > 0 {
                out.push(tokens[*next].start..tokens[*next + n - 1].end);
            }
            *next += n;
        }
        (a, b) => {
            if a != b {
                out.push(inside(&tokens[*next]));
            }
            *next += 1;
        }
    }
}

/// `original` as the request body's reading of the whole of it redacts
/// it, with `extra` masked too, so a frame read by its shape is never
/// redacted less than the same text sent as a request's body, nor less
/// than its shape's reading. When the body's reading cannot be lined up
/// with `original`, it is the answer.
fn no_weaker(
    r: &mut Redactor,
    before: usize,
    original: &str,
    base: &str,
    extra: Vec<Range<usize>>,
) -> String {
    if extra.is_empty() {
        return base.to_string();
    }
    let out = text::with_masks(original, base, extra).unwrap_or_else(|| base.to_string());
    // Each mask once, not once a reading.
    r.count = before
        + out
            .matches(MASK)
            .count()
            .saturating_sub(original.matches(MASK).count());
    out
}

#[cfg(test)]
mod tests {
    use super::super::super::{MASK, Redactor, Verdict};
    use super::{MAX_PAYLOAD, socket_io, text_payload};
    use serde_json::{Value, json};

    fn frame(r: &mut Redactor, method: &str, opcode: u64, payload: &str) -> Value {
        let mut p = json!({"requestId": "7.1", "timestamp": 12.5,
            "response": {"opcode": opcode, "mask": true, "payloadData": payload}});
        assert_eq!(r.redact_cdp_event(method, &mut p), Verdict::Keep);
        p
    }

    fn sent(r: &mut Redactor, payload: &str) -> String {
        frame(r, "Network.webSocketFrameSent", 1, payload)["response"]["payloadData"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// What the same text sent as a request's body comes out as.
    fn as_request_body(payload: &str) -> String {
        let mut p = json!({"requestId": "1", "request": {"url": "https://x.test/", "method": "POST",
            "headers": {}, "postData": payload}});
        let _ = Redactor::new().redact_cdp_event("Network.requestWillBeSent", &mut p);
        p["request"]["postData"].as_str().unwrap().to_string()
    }

    #[test]
    fn every_websocket_event_is_kept_and_redacted() {
        let mut r = Redactor::new();
        let mut created = json!({"requestId": "7.1", "url": "wss://x.test/live?token=SECRET_URL",
            "initiator": {"type": "script", "url": "https://x.test/app.js?key=SECRET_INIT"}});
        assert_eq!(
            r.redact_cdp_event("Network.webSocketCreated", &mut created),
            Verdict::Keep
        );
        let out = created.to_string();
        assert!(
            !out.contains("SECRET_URL") && !out.contains("SECRET_INIT"),
            "{out}"
        );
        assert!(out.contains("wss://x.test/live"), "{out}");

        let mut request = json!({"requestId": "7.1", "timestamp": 1.0, "wallTime": 1.7e9,
            "request": {"headers": {"Cookie": "sid=SECRET_SID", "Sec-WebSocket-Protocol": "graphql-ws",
                "Authorization": "Bearer SECRET_BEARER", "Sec-WebSocket-Key": "dGhlIHNhbXBsZSBub25jZQ=="}}});
        assert_eq!(
            r.redact_cdp_event("Network.webSocketWillSendHandshakeRequest", &mut request),
            Verdict::Keep
        );
        let out = request.to_string();
        assert!(
            !out.contains("SECRET_SID") && !out.contains("SECRET_BEARER"),
            "{out}"
        );
        assert!(
            out.contains("Bearer [redacted]") && out.contains("graphql-ws"),
            "{out}"
        );
        assert!(
            out.contains("dGhlIHNhbXBsZSBub25jZQ=="),
            "the handshake key is no secret: {out}"
        );

        let mut response = json!({"requestId": "7.1", "timestamp": 1.1, "response": {"status": 101,
            "statusText": "Switching Protocols",
            "headers": {"Set-Cookie": "sid=SECRET_SET; Path=/", "Upgrade": "websocket"},
            "headersText": "HTTP/1.1 101\r\nSet-Cookie: sid=SECRET_SET",
            "requestHeaders": {"Cookie": "sid=SECRET_SID"},
            "requestHeadersText": "GET /live HTTP/1.1\r\nCookie: sid=SECRET_SID"}});
        assert_eq!(
            r.redact_cdp_event("Network.webSocketHandshakeResponseReceived", &mut response),
            Verdict::Keep
        );
        let out = response.to_string();
        assert!(
            !out.contains("SECRET_SET") && !out.contains("SECRET_SID"),
            "{out}"
        );
        assert!(response["response"].get("headersText").is_none(), "{out}");
        assert_eq!(response["response"]["status"], 101);

        let mut error = json!({"requestId": "7.1", "timestamp": 2.0,
            "errorMessage": "Invalid frame header; token=SECRET_ERR"});
        assert_eq!(
            r.redact_cdp_event("Network.webSocketFrameError", &mut error),
            Verdict::Keep
        );
        assert!(!error.to_string().contains("SECRET_ERR"), "{error}");
        let mut closed = json!({"requestId": "7.1", "timestamp": 3.0});
        assert_eq!(
            r.redact_cdp_event("Network.webSocketClosed", &mut closed),
            Verdict::Keep
        );
        let mut omitted = json!({"requestId": "7.1", "frames": 40, "bytes": 81920});
        assert_eq!(
            r.redact_cdp_event("Network.webSocketFramesOmitted", &mut omitted),
            Verdict::Keep
        );
        assert_eq!(omitted["frames"], 40);
    }

    #[test]
    fn a_binary_frame_keeps_its_size_and_opcode_not_its_bytes() {
        let mut r = Redactor::new();
        // "password=hunter2" as bytes: whatever they hold, they go.
        let p = frame(
            &mut r,
            "Network.webSocketFrameReceived",
            2,
            "cGFzc3dvcmQ9aHVudGVyMg==",
        );
        assert!(p["response"].get("payloadData").is_none(), "{p}");
        assert_eq!(p["response"]["payloadLength"], 16);
        assert_eq!(p["response"]["opcode"], 2);
        // A size the extension gave is kept as it gave it.
        let mut given =
            json!({"requestId": "1", "response": {"opcode": 2, "payloadData": "", "payloadLength": 9000}});
        let _ = r.redact_cdp_event("Network.webSocketFrameSent", &mut given);
        assert_eq!(given["response"]["payloadLength"], 9000);
        // Any other opcode, or none, is not text either.
        for opcode in [json!(8), json!(9), Value::Null] {
            let mut p = json!({"requestId": "1", "response": {"opcode": opcode, "payloadData": "token=abc"}});
            let _ = r.redact_cdp_event("Network.webSocketFrameSent", &mut p);
            assert!(p["response"].get("payloadData").is_none(), "{p}");
        }
    }

    #[test]
    fn json_payloads_are_redacted_as_request_bodies() {
        let cases = [
            // GraphQL over WebSocket (graphql-ws, subscriptions-transport-ws).
            r#"{"type":"connection_init","payload":{"Authorization":"Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnX2FiY2RlZjEyMzQ","authToken":"q8Zr4LmN2pXv7TkW9sYb"}}"#,
            r#"{"id":"1","type":"subscribe","payload":{"query":"mutation Login($password: String!) { login(password: $password) { token } }","variables":{"password":"hunter22"}}}"#,
            // Auth messages of trading and chat APIs.
            r#"{"action":"auth","api_key":"PKX81Kq0Pw2LmNb7Vc6X","secret":"Zx81Kq0Pw2LmNb7Vc6XzQ"}"#,
            r#"{"op":"login","args":[{"apiKey":"Zz9Yy8Xx7Ww6Vv5","passphrase":"correct horse"}]}"#,
            r#"["password","hunter22"]"#,
            r#"{"event":"pusher:subscribe","data":{"auth":"a1b2c3:9f8e7d6c5b4a39281706f5e4d3c2b1a0","channel":"private-user"}}"#,
        ];
        for payload in cases {
            let mut r = Redactor::new();
            let out = sent(&mut r, payload);
            assert_eq!(out, as_request_body(payload), "{payload}");
            for secret in [
                "c2lnX2FiY2RlZjEyMzQ",
                "q8Zr4LmN2pXv7TkW9sYb",
                "hunter22",
                "PKX81Kq0Pw2LmNb7Vc6X",
                "Zx81Kq0Pw2LmNb7Vc6XzQ",
                "Zz9Yy8Xx7Ww6Vv5",
                "correct horse",
                "9f8e7d6c5b4a39281706f5e4d3c2b1a0",
            ] {
                assert!(!out.contains(secret), "{secret} in {out}");
            }
        }
        // Nothing to mask: the payload as it came, number formatting and all.
        let mut r = Redactor::new();
        let plain = r#"{"type":"ticker","price":1.50,"size":3e2}"#;
        assert_eq!(sent(&mut r, plain), plain);
    }

    #[test]
    fn socket_io_packets_are_read_past_their_head() {
        assert_eq!(socket_io(r#"42["a",1]"#), Some(("42", r#"["a",1]"#)));
        assert_eq!(
            socket_io(r#"40/chat,{"token":"x"}"#),
            Some(("40/chat,", r#"{"token":"x"}"#))
        );
        assert_eq!(socket_io(r#"4217["a"]"#), Some(("4217", r#"["a"]"#)));
        assert_eq!(socket_io(r#"431/admin,5[{}]"#), Some(("431/admin,5", "[{}]")));
        for other in [
            "2",
            "3probe",
            "hello",
            "",
            "12345678901[1]",
            "4/x?token=y,{}",
            r#"{"a":1}"#,
        ] {
            assert_eq!(socket_io(other), None, "{other}");
        }
        let cases = [
            (r#"40{"token":"q8Zr4LmN2pXv7TkW9sYb"}"#, "q8Zr4LmN2pXv7TkW9sYb"),
            (r#"40/admin,{"auth":{"password":"hunter22"}}"#, "hunter22"),
            (r#"42["login",{"user":"sam","password":"hunter22"}]"#, "hunter22"),
            (r#"42["password","hunter22"]"#, "hunter22"),
            (
                r#"421["auth","Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnX2FiY2RlZjEyMzQ"]"#,
                "c2lnX2FiY2RlZjEyMzQ",
            ),
            (r#"430[{"session":"s3cr3tSig123abcXYZ"}]"#, "s3cr3tSig123abcXYZ"),
        ];
        for (payload, secret) in cases {
            let mut r = Redactor::new();
            let out = sent(&mut r, payload);
            assert!(!out.contains(secret), "{payload} => {out}");
            assert!(out.contains(MASK), "{out}");
            // The packet's head is kept.
            assert_eq!(&out[..2], &payload[..2], "{out}");
            assert!(!as_request_body(payload).contains(MASK) || !out.contains(secret));
        }
        let mut r = Redactor::new();
        assert_eq!(
            sent(&mut r, r#"42["chat",{"text":"hello"}]"#),
            r#"42["chat",{"text":"hello"}]"#
        );
    }

    #[test]
    fn stomp_frames_have_their_headers_and_body_redacted() {
        let cases = [
            (
                "CONNECT\naccept-version:1.2\nhost:x.test\nlogin:sam\npasscode:hunter22\n\n\0",
                "hunter22",
            ),
            (
                "STOMP\r\nAuthorization:Bearer q8Zr4LmN2pXv7TkW9sYb\r\n\r\n\0",
                "q8Zr4LmN2pXv7TkW9sYb",
            ),
            (
                "CONNECT\nX-Auth-Token:Zx81Kq0Pw2LmNb7Vc6Xz\nheart-beat:0,0\n\n\0",
                "Zx81Kq0Pw2LmNb7Vc6Xz",
            ),
            (
                "SEND\ndestination:/app/login\ncontent-type:application/json\n\n{\"password\":\"hunter22\"}\0",
                "hunter22",
            ),
            (
                "MESSAGE\ndestination:/user/queue\ncontent-type:application/x-www-form-urlencoded\n\ntoken=s3cr3tSig123abc&a=1\0",
                "s3cr3tSig123abc",
            ),
            (
                "SUBSCRIBE\nid:0\ndestination:/topic/x\napi_key:PKX81Kq0Pw2LmNb7Vc6X\n\n\0",
                "PKX81Kq0Pw2LmNb7Vc6X",
            ),
        ];
        for (payload, secret) in cases {
            let mut r = Redactor::new();
            let out = sent(&mut r, payload);
            assert!(!out.contains(secret), "{payload:?} => {out:?}");
            let command = payload.split('\n').next().unwrap();
            assert!(out.starts_with(command), "{out:?}");
            assert!(out.ends_with('\0'), "{out:?}");
        }
        let mut r = Redactor::new();
        let out = sent(&mut r, "CONNECT\nlogin:sam\npasscode:hunter22\n\n\0");
        assert_eq!(out, format!("CONNECT\nlogin:sam\npasscode:{MASK}\n\n\0"));
        // A frame with nothing secret comes out as it went in.
        let plain = "MESSAGE\ndestination:/topic/prices\nmessage-id:42\n\n{\"price\":12.5}\0";
        assert_eq!(sent(&mut r, plain), plain);
    }

    #[test]
    fn a_shaped_reading_never_shows_what_the_body_reading_hides() {
        // Text the body rules hide that a packet's own reading might keep.
        let cases = [
            "42[\"note\",\"password=hunter22 and more\"]",
            "CONNECT\nnote:password=hunter22\n\n\0",
            "SEND\ndestination:/x\n\nuser=sam&password=hunter22\0",
            "42[\"x\",\"ghp_abcdefghijklmnopqrstuvwxyz0123\"]",
        ];
        for payload in cases {
            let mut r = Redactor::new();
            let out = text_payload(&mut r, payload, false);
            let body = as_request_body(payload);
            for secret in ["hunter22", "ghp_abcdefghijklmnopqrstuvwxyz0123"] {
                if !body.contains(secret) {
                    assert!(
                        !out.contains(secret),
                        "{payload:?} => {out:?} (as a body: {body:?})"
                    );
                }
            }
        }
    }

    #[test]
    fn a_payload_cut_short_loses_the_value_it_was_cut_in() {
        let mut r = Redactor::new();
        let mut p = json!({"requestId": "1", "response": {"opcode": 1, "stepcastCut": true, "payloadLength": 90000,
            "payloadData": r#"{"items":[{"id":1,"name":"a"}],"session":"q8Zr4Lm"#}});
        let _ = r.redact_cdp_event("Network.webSocketFrameReceived", &mut p);
        let out = p["response"]["payloadData"].as_str().unwrap();
        assert!(!out.contains("q8Zr4Lm"), "{out}");
        assert!(serde_json::from_str::<Value>(out).is_ok(), "closed again: {out}");
        assert_eq!(p["response"]["payloadLength"], 90000);

        // One longer than the extension sends is cut here.
        let long = format!(
            r#"{{"filler":"{}","token":"q8Zr4LmN2pXv7TkW9sYb"}}"#,
            "x ".repeat(MAX_PAYLOAD)
        );
        let mut p = json!({"requestId": "1", "response": {"opcode": 1, "payloadData": long}});
        let _ = r.redact_cdp_event("Network.webSocketFrameReceived", &mut p);
        let out = p["response"]["payloadData"].as_str().unwrap();
        assert!(out.encode_utf16().count() <= MAX_PAYLOAD + 2, "{}", out.len());
        assert!(!out.contains("q8Zr4LmN2pXv7TkW9sYb"));
        assert_eq!(p["response"]["stepcastCut"], true);
        assert_eq!(p["response"]["payloadLength"], long.len());
    }

    #[test]
    fn a_secret_seen_in_a_frame_is_remembered_elsewhere() {
        let mut r = Redactor::new();
        let _ = sent(&mut r, r#"{"type":"auth","token":"Q8zr4LmN2pXv7TkW9sYbHcJ"}"#);
        let mut later =
            json!({"type": "log", "args": [{"type": "string", "value": "got Q8zr4LmN2pXv7TkW9sYbHcJ back"}]});
        let _ = r.redact_cdp_event("Runtime.consoleAPICalled", &mut later);
        assert!(!later.to_string().contains("Q8zr4LmN2pXv7TkW9sYbHcJ"), "{later}");
    }

    #[test]
    fn a_flood_of_tokens_in_messages_never_pushes_out_what_the_session_remembered() {
        let mut r = Redactor::new();
        let mut login = json!({"requestId": "1", "request": {"url": "https://x.test/login", "method": "POST",
            "headers": {"Content-Type": "application/json"},
            "postData": "{\"user\":\"sam\",\"password\":\"Tr0ub4dor&3xyz\"}"}});
        let _ = r.redact_cdp_event("Network.requestWillBeSent", &mut login);
        // Far more new tokens than the memory holds (1,024 values).
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        for i in 0..3000 {
            let token: String = (0..24)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789"[(seed % 57) as usize] as char
                })
                .collect();
            let out = sent(
                &mut r,
                &format!("{{\"type\":\"tick\",\"seq\":{i},\"token\":\"{token}\"}}"),
            );
            assert!(!out.contains(&token), "{out}");
        }
        let mut console =
            json!({"type": "log", "args": [{"type": "string", "value": "retrying with Tr0ub4dor&3xyz"}]});
        let _ = r.redact_cdp_event("Runtime.consoleAPICalled", &mut console);
        assert!(!console.to_string().contains("Tr0ub4dor&3xyz"), "{console}");
        // A token a message gave is still masked elsewhere while it is among the newest.
        let mut later =
            json!({"type": "log", "args": [{"type": "string", "value": "token Q8zr4LmN2pXv7TkW9sYbHcJ"}]});
        let _ = sent(&mut r, r#"{"type":"auth","token":"Q8zr4LmN2pXv7TkW9sYbHcJ"}"#);
        let _ = r.redact_cdp_event("Runtime.consoleAPICalled", &mut later);
        assert!(!later.to_string().contains("Q8zr4LmN2pXv7TkW9sYbHcJ"), "{later}");
    }

    #[test]
    fn html_fields_in_messages_are_masked_as_in_response_bodies() {
        for payload in [
            r#"{"html":"<form><input type=\"hidden\" name=\"authenticity_token\" value=\"Q8zr4LmN2pXv7TkW9sYbHcJ\"></form>"}"#,
            r#"<meta name="csrf-token" content="Q8zr4LmN2pXv7TkW9sYbHcJ"><input name="_csrf_token" value="Q8zr4LmN2pXv7TkW9sYbHcJ">"#,
        ] {
            let mut r = Redactor::new();
            let p = frame(&mut r, "Network.webSocketFrameReceived", 1, payload);
            let out = p["response"]["payloadData"].as_str().unwrap();
            assert!(!out.contains("Q8zr4LmN2pXv7TkW9sYbHcJ"), "{out}");
        }
    }

    #[test]
    fn a_name_and_value_pair_a_cut_came_in_is_masked_as_in_response_bodies() {
        let mut r = Redactor::new();
        let mut p = json!({"requestId": "1", "response": {"opcode": 1, "stepcastCut": true,
            "payloadData": r#"{"fields":[{"value":"Zz9Yy8Xx7Ww6Vv5Uu4","na"#}});
        let _ = r.redact_cdp_event("Network.webSocketFrameReceived", &mut p);
        let out = p["response"]["payloadData"].as_str().unwrap();
        assert!(!out.contains("Zz9Yy8Xx7Ww6Vv5Uu4"), "{out}");
    }

    #[test]
    fn credentials_sent_as_subprotocols_are_masked() {
        let mut r = Redactor::new();
        let protocols = "graphql-ws, header-eyJob3N0IjogInguYXBwc3luYy1hcGkudXMtZWFzdC0xLmFtYXpvbmF3cy5jb20iLCAiQXV0aG9yaXphdGlvbiI6ICJleUpoYkdjaU9pSklVekkxTmlKOS5leUp6ZFdJaU9pSXhJbjAuYzJsblgyRmlZMlJsWmpFeU16USJ9, header-eyJob3N0IjogInguZXhhbXBsZS5jb20ifQ, base64url.bearer.authorization.k8s.io.ZXlKaGJHY2lPaUpTVXpJMU5pSjk";
        let mut p = json!({"requestId": "1", "request": {"headers": {"Sec-WebSocket-Protocol": protocols}}});
        let _ = r.redact_cdp_event("Network.webSocketWillSendHandshakeRequest", &mut p);
        let out = p["request"]["headers"]["Sec-WebSocket-Protocol"]
            .as_str()
            .unwrap();
        assert!(
            out.starts_with(&format!(
                "graphql-ws, header-{MASK}, header-eyJob3N0IjogInguZXhhbXBsZS5jb20ifQ, "
            )),
            "{out}"
        );
        assert!(!out.contains("ZXlKaGJHY2lPaUpTVXpJMU5pSjk"), "{out}");
        let mut response = json!({"requestId": "1", "response": {"status": 101,
            "headers": {"Sec-WebSocket-Protocol": "header-eyJob3N0IjogInguYXBwc3luYy1hcGkudXMtZWFzdC0xLmFtYXpvbmF3cy5jb20iLCAiQXV0aG9yaXphdGlvbiI6ICJleUpoYkdjaU9pSklVekkxTmlKOS5leUp6ZFdJaU9pSXhJbjAuYzJsblgyRmlZMlJsWmpFeU16USJ9"},
            "requestHeaders": {"sec-websocket-protocol": "graphql-ws,header-eyJob3N0IjogInguYXBwc3luYy1hcGkudXMtZWFzdC0xLmFtYXpvbmF3cy5jb20iLCAiQXV0aG9yaXphdGlvbiI6ICJleUpoYkdjaU9pSklVekkxTmlKOS5leUp6ZFdJaU9pSXhJbjAuYzJsblgyRmlZMlJsWmpFeU16USJ9"}}});
        let _ = r.redact_cdp_event("Network.webSocketHandshakeResponseReceived", &mut response);
        assert!(!response.to_string().contains("eyJob3N0IjogInguYXBwc3luYy1hcGkudXMtZWFzdC0xLmFtYXpvbmF3cy5jb20iLCAiQXV0aG9yaXphdGlvbiI6ICJleUpoYkdjaU9pSklVekkxTmlKOS5leUp6ZFdJaU9pSXhJbjAuYzJsblgyRmlZMlJsWmpFeU16USJ9"), "{response}");
    }

    #[test]
    fn a_label_a_message_made_remembered_never_hides_a_worker_secret() {
        let mut r = Redactor::new();
        // A message that makes `password:` remembered, as a value.
        let _ = sent(&mut r, r#"{"password":"password:"}"#);
        let mut entry = json!({"entry": {"source": "worker", "level": "info",
            "text": "password: %s Q8zr4LmN2pXv7TkW9sYbHcJ", "timestamp": 1}});
        let _ = r.redact_cdp_event("Log.entryAdded", &mut entry);
        assert!(!entry.to_string().contains("Q8zr4LmN2pXv7TkW9sYbHcJ"), "{entry}");
        let mut main = Redactor::new();
        let mut plain = json!({"entry": {"source": "worker", "level": "info",
            "text": "password: %s Q8zr4LmN2pXv7TkW9sYbHcJ", "timestamp": 1}});
        let _ = main.redact_cdp_event("Log.entryAdded", &mut plain);
        assert!(
            !plain.to_string().contains("Q8zr4LmN2pXv7TkW9sYbHcJ"),
            "the rule masks it without the message too: {plain}"
        );
    }

    #[test]
    fn a_redactor_that_masks_nothing_keeps_frames_as_they_came() {
        let mut off = Redactor::off();
        let mut p = json!({"requestId": "1", "response": {"opcode": 1, "payloadData": "{\"password\":\"hunter22\"}"}});
        let before = p.clone();
        assert_eq!(
            off.redact_cdp_event("Network.webSocketFrameSent", &mut p),
            Verdict::Keep
        );
        assert_eq!(p, before);
    }
}
