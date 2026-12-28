//! WebSockets as the report sees them: a request made of the socket's
//! creation and handshake, with the messages sent and received over it,
//! frame errors among them, and the end at its close.
//!
//! Chrome tells of a socket with events of its own, never
//! `requestWillBeSent`: `webSocketCreated` (its URL and initiator), then the
//! handshake's request and response, the frames, and `webSocketClosed`. A
//! socket recorded without the debugger is a request like any other
//! (chrome.webRequest sees its handshake), with no messages.
//!
//! Messages are capped: [`MAX_MESSAGES`] a socket, [`MAX_MESSAGES_KEPT`]
//! in a report, and their text counts toward the report's bodies
//! ([`super::MAX_BODIES`]); past those, messages are counted, not kept, as
//! are those the extension left out (`Network.webSocketFramesOmitted`).

use super::{
    MAX_BODIES, MAX_NAME, Millis, RecordingBuilder, Request, RequestDetail, clipped, headers, respond, text,
    truncate,
};
use serde_json::Value;

/// Messages kept of one socket, as many as the extension sends
/// (MAX_FRAMES in extension/src/websocket-frames.js).
pub const MAX_MESSAGES: usize = 1_000;
/// Messages kept in one report, of all its sockets.
pub const MAX_MESSAGES_KEPT: usize = 50_000;
/// Characters kept of one message, as many as the host keeps
/// (`websocket::MAX_PAYLOAD` in src/redact).
const MAX_MESSAGE: usize = 64 * 1024;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Socket {
    /// In the order they came.
    pub messages: Vec<Message>,
    /// Messages that came past the report's limits, not kept.
    pub omitted: usize,
    /// Messages the extension did not send, past its limits.
    pub omitted_by_extension: usize,
    /// Bytes of those, as far as the extension counted.
    pub omitted_bytes: u64,
}

impl Socket {
    /// Messages sent or received that are not in `messages`.
    pub fn left_out(&self) -> usize {
        self.omitted.saturating_add(self.omitted_by_extension)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageKind {
    Sent,
    Received,
    /// Chrome could not read a frame (`webSocketFrameError`); `data` is its error.
    Error,
}

impl MessageKind {
    /// As the report's script and MCP name it.
    pub fn label(self) -> &'static str {
        match self {
            MessageKind::Sent => "send",
            MessageKind::Received => "receive",
            MessageKind::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub at: Millis,
    pub kind: MessageKind,
    /// 1 text, 2 binary (and 0 for an error).
    pub opcode: u8,
    /// Bytes of the payload as it was sent, when known.
    pub size: Option<u64>,
    /// The payload's text, redacted; `None` for a binary frame, whose
    /// bytes are not recorded, and for text left out past the report's
    /// bodies.
    pub data: Option<String>,
    /// `data` is only the start of the payload.
    pub cut: bool,
}

impl Request {
    /// A WebSocket whose handshake was answered and that was still open
    /// when the recording stopped.
    pub fn is_open_socket(&self) -> bool {
        self.resource_type == "WebSocket" && self.status.is_some() && self.finished_at.is_none()
    }
}

impl RecordingBuilder {
    pub(super) fn socket_event(&mut self, t: Millis, method: &str, params: &Value) {
        match method {
            "Network.webSocketCreated" => self.socket_created(t, params),
            "Network.webSocketWillSendHandshakeRequest" => {
                if let Some(request) = self.open_request(params) {
                    request.timing.sent = params["timestamp"].as_f64();
                    // The headers as sent on the wire, cookies included.
                    if let Some(detail) = &mut request.detail {
                        let sent = headers(&params["request"]["headers"]);
                        detail.wire_request_headers = Some(sent.clone());
                        detail.request_headers = sent;
                    }
                }
            }
            "Network.webSocketHandshakeResponseReceived" => {
                if let Some(request) = self.open_request(params) {
                    request.responded_at = Some(t);
                    respond(request, &params["response"]);
                    // A refused upgrade ends the socket; Chrome closes it next.
                    if request.error_status() {
                        self.break_navigation();
                    }
                }
            }
            "Network.webSocketFrameSent" => self.message(t, MessageKind::Sent, params),
            "Network.webSocketFrameReceived" => self.message(t, MessageKind::Received, params),
            "Network.webSocketFrameError" => self.message(t, MessageKind::Error, params),
            "Network.webSocketFramesOmitted" => {
                let frames = params["frames"].as_u64().unwrap_or(0);
                let bytes = params["bytes"].as_u64().unwrap_or(0);
                if let Some(socket) = self.socket_of(params) {
                    // The extension's count so far, of the socket's whole life.
                    let reported = usize::try_from(frames).unwrap_or(usize::MAX);
                    socket.omitted_by_extension = socket.omitted_by_extension.max(reported);
                    socket.omitted_bytes = socket.omitted_bytes.max(bytes);
                }
            }
            "Network.webSocketClosed" => {
                if let Some(mut request) = self.take_open_request(params) {
                    request.finished_at = Some(t);
                    request.timing.finished = params["timestamp"].as_f64();
                    self.settle(request);
                }
            }
            _ => {}
        }
    }

    fn socket_created(&mut self, t: Millis, params: &Value) {
        let id = text(&params["requestId"]);
        if id.is_empty() || self.open.contains_key(&id) {
            return;
        }
        // As a request's start: the same limits on what it keeps.
        let start = serde_json::json!({
            "requestId": id,
            "request": {"url": params["url"], "method": "GET"},
            "type": "WebSocket",
            "initiator": params["initiator"],
            "stepcastTarget": params["stepcastTarget"],
        });
        let mut request = self.new_request(t, &start);
        if let Some(detail) = &mut request.detail {
            detail.socket = Some(Box::default());
        }
        self.insert_open(id, request);
    }

    /// The socket a request ID names, while it is open.
    fn socket_of(&mut self, params: &Value) -> Option<&mut Socket> {
        self.open_request(params)?.detail.as_mut()?.socket.as_deref_mut()
    }

    fn message(&mut self, at: Millis, kind: MessageKind, params: &Value) {
        let room = MAX_BODIES.saturating_sub(self.body_chars);
        let full = self.messages_kept >= MAX_MESSAGES_KEPT;
        let Some(socket) = self.socket_of(params) else {
            return;
        };
        if full || socket.messages.len() >= MAX_MESSAGES {
            socket.omitted += 1;
            return;
        }
        let frame = &params["response"];
        let (opcode, size, data, cut) = match kind {
            MessageKind::Error => {
                let error = truncate(params["errorMessage"].as_str().unwrap_or_default(), MAX_NAME);
                (0, None, Some(error), false)
            }
            _ => {
                let opcode = frame["opcode"].as_u64().map_or(0, |op| op.min(15) as u8);
                let given = frame["payloadLength"].as_u64();
                match frame["payloadData"].as_str().filter(|_| opcode == 1) {
                    Some(payload) => {
                        let (data, cut) = clipped(payload, MAX_MESSAGE);
                        let cut = cut || frame["stepcastCut"].as_bool().unwrap_or(false);
                        let size = given.or((!cut).then_some(payload.len() as u64));
                        // Past the report's bodies, the message is listed without its text.
                        let data = (data.len() <= room).then_some(data);
                        (opcode, size, data, cut)
                    }
                    None => (opcode, given, None, false),
                }
            }
        };
        let chars = data.as_ref().map_or(0, String::len);
        socket.messages.push(Message {
            at,
            kind,
            opcode,
            size,
            data,
            cut,
        });
        self.body_chars += chars;
        self.messages_kept += 1;
    }
}

/// Why a socket's messages are not all in the report, or `None` when they are.
pub fn socket_note(detail: &RequestDetail) -> Option<String> {
    let socket = detail.socket.as_deref()?;
    let textless = socket
        .messages
        .iter()
        .filter(|m| m.data.is_none() && m.opcode == 1)
        .count();
    let mut notes = Vec::new();
    let left_out = socket.left_out();
    if left_out > 0 {
        notes.push(format!(
            "{} more {} left out: a recording keeps the first {} messages of a socket",
            super::super::text::count(left_out),
            if left_out == 1 {
                "message was"
            } else {
                "messages were"
            },
            super::super::text::count(MAX_MESSAGES),
        ));
    }
    if textless > 0 {
        notes.push(format!(
            "the text of {} was not kept, past the report's {} MiB of bodies",
            super::super::text::count(textless),
            MAX_BODIES >> 20
        ));
    }
    (!notes.is_empty()).then(|| {
        let mut note = notes.join("; ");
        if let Some(first) = note.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        note.push('.');
        note
    })
}

#[cfg(test)]
mod tests {
    use super::super::tests::cdp;
    use super::super::{Recording, RecordingBuilder};
    use super::*;
    use crate::protocol::Record;
    use serde_json::json;

    fn build(records: &[Record]) -> Recording {
        let mut builder = RecordingBuilder::default();
        for record in records {
            builder.add(record);
        }
        builder.finish(None)
    }

    fn socket(id: &str, t: Millis) -> Vec<Record> {
        vec![
            cdp(
                t,
                "Network.webSocketCreated",
                json!({"requestId": id, "url": "wss://x.test/live",
                "initiator": {"type": "script", "url": "https://x.test/app.js"}}),
            ),
            cdp(
                t + 1.0,
                "Network.webSocketWillSendHandshakeRequest",
                json!({"requestId": id, "timestamp": 1.0,
                "request": {"headers": {"Sec-WebSocket-Protocol": "graphql-ws"}}}),
            ),
            cdp(
                t + 5.0,
                "Network.webSocketHandshakeResponseReceived",
                json!({"requestId": id, "timestamp": 1.005,
                "response": {"status": 101, "statusText": "Switching Protocols", "headers": {"Upgrade": "websocket"}}}),
            ),
        ]
    }

    fn frame(t: Millis, id: &str, sent: bool, payload: &str) -> Record {
        let method = if sent {
            "Network.webSocketFrameSent"
        } else {
            "Network.webSocketFrameReceived"
        };
        cdp(
            t,
            method,
            json!({"requestId": id, "timestamp": t / 1000.0,
            "response": {"opcode": 1, "mask": sent, "payloadData": payload}}),
        )
    }

    #[test]
    fn a_socket_is_a_request_with_its_messages() {
        let mut records = socket("9.1", 100.0);
        records.push(frame(110.0, "9.1", true, r#"{"type":"connection_init"}"#));
        records.push(frame(120.0, "9.1", false, r#"{"type":"connection_ack"}"#));
        records.push(cdp(
            125.0,
            "Network.webSocketFrameReceived",
            json!({"requestId": "9.1",
            "response": {"opcode": 2, "payloadLength": 512}}),
        ));
        records.push(cdp(
            130.0,
            "Network.webSocketFrameError",
            json!({"requestId": "9.1", "errorMessage": "Invalid frame header"}),
        ));
        records.push(cdp(
            140.0,
            "Network.webSocketClosed",
            json!({"requestId": "9.1", "timestamp": 1.04}),
        ));
        let rec = build(&records);
        assert_eq!(rec.requests.len(), 1);
        let r = &rec.requests[0];
        assert_eq!(
            (r.method.as_str(), r.url.as_str(), r.resource_type.as_str()),
            ("GET", "wss://x.test/live", "WebSocket")
        );
        assert_eq!(
            (r.status, r.status_text.as_str()),
            (Some(101), "Switching Protocols")
        );
        assert_eq!(
            (r.started_at, r.responded_at, r.finished_at),
            (100.0, Some(105.0), Some(140.0))
        );
        assert!(!r.failed());
        let detail = r.detail.as_ref().unwrap();
        assert_eq!(
            detail.request_headers.list,
            vec![("Sec-WebSocket-Protocol".into(), "graphql-ws".into())]
        );
        let socket = detail.socket.as_deref().unwrap();
        let kinds: Vec<_> = socket
            .messages
            .iter()
            .map(|m| (m.at, m.kind, m.opcode, m.size))
            .collect();
        assert_eq!(
            kinds,
            vec![
                (110.0, MessageKind::Sent, 1, Some(26)),
                (120.0, MessageKind::Received, 1, Some(25)),
                (125.0, MessageKind::Received, 2, Some(512)),
                (130.0, MessageKind::Error, 0, None),
            ]
        );
        assert_eq!(
            socket.messages[0].data.as_deref(),
            Some(r#"{"type":"connection_init"}"#)
        );
        assert_eq!(socket.messages[2].data, None);
        assert_eq!(socket.messages[3].data.as_deref(), Some("Invalid frame header"));
        assert_eq!(socket_note(detail), None);
        assert_eq!(rec.totals.pending_requests, 0);
    }

    #[test]
    fn a_socket_still_open_is_listed_as_answered_not_pending() {
        let mut records = socket("1", 0.0);
        records.push(frame(10.0, "1", true, "ping"));
        let rec = build(&records);
        assert_eq!(rec.totals.pending_requests, 0);
        assert!(rec.requests[0].is_open_socket());
        assert_eq!(
            rec.requests[0]
                .detail
                .as_ref()
                .unwrap()
                .socket
                .as_ref()
                .unwrap()
                .messages
                .len(),
            1
        );
        // One whose handshake never got an answer is pending, as a request is.
        let rec = build(&socket("2", 0.0)[..1]);
        assert_eq!(rec.totals.pending_requests, 1);
    }

    #[test]
    fn messages_past_the_limits_are_counted_and_said() {
        let mut records = socket("1", 0.0);
        for i in 0..MAX_MESSAGES + 25 {
            records.push(frame(10.0 + i as f64, "1", i % 2 == 0, "tick"));
        }
        // The extension left out 300 more before the host saw them.
        records.push(cdp(
            9000.0,
            "Network.webSocketFramesOmitted",
            json!({"requestId": "1", "frames": 300, "bytes": 1200}),
        ));
        records.push(cdp(9001.0, "Network.webSocketClosed", json!({"requestId": "1"})));
        let rec = build(&records);
        let detail = rec.requests[0].detail.as_ref().unwrap();
        let socket = detail.socket.as_deref().unwrap();
        assert_eq!(socket.messages.len(), MAX_MESSAGES);
        // Those past the report's limit, and those the extension left out.
        assert_eq!(
            (socket.omitted, socket.omitted_by_extension, socket.left_out()),
            (25, 300, 325)
        );
        assert_eq!(socket.omitted_bytes, 1200);
        let note = socket_note(detail).unwrap();
        assert!(note.starts_with("325 more messages were left out"), "{note}");
    }

    #[test]
    fn a_long_message_is_cut_and_says_so() {
        let mut records = socket("1", 0.0);
        records.push(cdp(
            10.0,
            "Network.webSocketFrameReceived",
            json!({"requestId": "1",
            "response": {"opcode": 1, "payloadData": "abc", "stepcastCut": true, "payloadLength": 90_000}}),
        ));
        records.push(frame(11.0, "1", false, &"x".repeat(MAX_MESSAGE + 10)));
        let rec = build(&records);
        let socket = rec.requests[0]
            .detail
            .as_ref()
            .unwrap()
            .socket
            .as_deref()
            .unwrap();
        assert_eq!(
            (socket.messages[0].cut, socket.messages[0].size),
            (true, Some(90_000))
        );
        assert!(socket.messages[1].cut);
        assert!(socket.messages[1].data.as_ref().unwrap().len() <= MAX_MESSAGE + 3);
    }

    #[test]
    fn the_har_and_the_network_panel_carry_the_messages() {
        let mut records = socket("9.1", 1000.0);
        records.push(frame(1500.0, "9.1", true, "hello"));
        records.push(cdp(
            1600.0,
            "Network.webSocketFrameReceived",
            json!({"requestId": "9.1",
            "response": {"opcode": 2, "payloadLength": 64}}),
        ));
        records.push(cdp(
            1700.0,
            "Network.webSocketFrameError",
            json!({"requestId": "9.1", "errorMessage": "bad frame"}),
        ));
        records.push(cdp(
            1800.0,
            "Network.webSocketFramesOmitted",
            json!({"requestId": "9.1", "frames": 2, "bytes": 10}),
        ));
        let mut rec = build(&records);
        rec.started_at = 1000.0;
        let har = crate::report::har::build(&rec);
        let entry = &har["log"]["entries"][0];
        assert_eq!(entry["_resourceType"], "WebSocket");
        assert_eq!(
            entry["_webSocketMessages"],
            json!([
                {"type": "send", "time": 1.5, "opcode": 1, "data": "hello", "_size": 5},
                {"type": "receive", "time": 1.6, "opcode": 2, "data": "", "_size": 64},
            ])
        );
        assert!(
            entry["comment"]
                .as_str()
                .unwrap()
                .contains("2 more messages were left out"),
            "{entry}"
        );
        let network = crate::report::panels::network(&rec);
        let row = &network["rows"][0];
        assert_eq!(row["cat"], "ws");
        assert_eq!(row["ws"]["t0"], 1000.0);
        assert_eq!(row["ws"]["errors"], json!([{"at": 700, "text": "bad frame"}]));
        assert!(row["ws"]["note"].as_str().unwrap().starts_with("2 more messages"));
        assert_eq!(row["wire"], true);
    }

    #[test]
    fn frames_of_sockets_never_seen_open_are_ignored() {
        let rec = build(&[
            frame(1.0, "nope", true, "hi"),
            cdp(2.0, "Network.webSocketClosed", json!({"requestId": "nope"})),
        ]);
        assert!(rec.requests.is_empty());
    }
}
