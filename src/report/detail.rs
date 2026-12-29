//! The finer details of requests and console messages that the network and
//! console panels show, read from the DevTools Protocol events as recorded:
//! where a request came from, its timing, stack frames, and console
//! arguments kept as values to expand. Every value here was redacted by the
//! host before it was saved; this only picks out and cuts down what the
//! report keeps.

use super::text::truncate;
use serde_json::{Map, Value};

/// Stack frames kept of one stack trace.
pub const MAX_FRAMES: usize = 30;
/// Stack frames kept of a request's initiator: a page's requests share
/// deep framework stacks, which would otherwise weigh more than the
/// requests themselves.
pub const MAX_INITIATOR_FRAMES: usize = 10;
/// Characters kept of a URL or function name in a stack frame.
const MAX_FRAME_TEXT: usize = 500;
/// Properties kept of one object preview; Chrome itself sends at most 100.
const MAX_PROPERTIES: usize = 100;
/// Characters kept of a value inside a preview.
const MAX_PREVIEW_TEXT: usize = 1000;
/// Characters kept of a console argument's own value or description.
const MAX_ARG_TEXT: usize = 4000;
/// Arguments kept of one console call.
pub const MAX_ARGS: usize = 20;
/// Previews inside previews kept, below the argument itself.
const MAX_PREVIEW_DEPTH: usize = 3;

/// One frame of a stack trace. Lines and columns are 0-based, as Chrome
/// sends them; the report shows them 1-based.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Frame {
    pub function: String,
    pub url: String,
    pub line: u64,
    pub column: u64,
    /// Set on the first frame of an async parent stack: `Promise.then`,
    /// `setTimeout`, ...
    pub async_from: Option<String>,
}

/// What made a request: the parser, a script (with its stack), a preload,
/// a preflight, or something else.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Initiator {
    pub kind: String,
    pub url: String,
    pub line: Option<u64>,
    pub column: Option<u64>,
    pub stack: Vec<Frame>,
}

/// Chrome's timing of a request, as recorded, for [`Timing::phases`]: only
/// the numbers it needs, so thousands of requests stay small.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Timing {
    /// `requestWillBeSent.timestamp`, in seconds on Chrome's monotonic clock.
    pub sent: Option<f64>,
    /// `response.timing`, when the response came with one.
    pub response: Option<ResponseTiming>,
    /// `loadingFinished.timestamp` or `loadingFailed.timestamp`, in seconds.
    pub finished: Option<f64>,
}

/// `response.timing`: `request_time` in seconds, the rest in ms after it,
/// negative when the request had no such part (as Chrome sends them).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ResponseTiming {
    pub request_time: f64,
    pub dns: (f64, f64),
    pub connect: (f64, f64),
    pub ssl: (f64, f64),
    pub send: (f64, f64),
    pub headers_start: f64,
    pub headers_end: f64,
}

impl ResponseTiming {
    /// From `response.timing`; `None` without its `requestTime`.
    pub fn read(timing: &Value) -> Option<Self> {
        let at = |name: &str| timing[name].as_f64().unwrap_or(-1.0);
        Some(Self {
            request_time: timing["requestTime"].as_f64()?,
            dns: (at("dnsStart"), at("dnsEnd")),
            connect: (at("connectStart"), at("connectEnd")),
            ssl: (at("sslStart"), at("sslEnd")),
            send: (at("sendStart"), at("sendEnd")),
            headers_start: at("receiveHeadersStart"),
            headers_end: at("receiveHeadersEnd"),
        })
    }
}

/// How long each part of a request took, in milliseconds; `None` for the
/// parts it did not have (a reused connection has no DNS or connect).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Phases {
    /// Queued and stalled, from the request to its start on the network.
    pub blocked: Option<f64>,
    pub dns: Option<f64>,
    /// Including SSL, as HAR counts it.
    pub connect: Option<f64>,
    pub ssl: Option<f64>,
    pub send: Option<f64>,
    /// Waiting for the server: the time to the first byte.
    pub wait: Option<f64>,
    pub receive: Option<f64>,
}

impl Timing {
    /// The phases of the request, when Chrome's response timing was recorded.
    pub fn phases(&self) -> Option<Phases> {
        let timing = self.response?;
        let known = |v: f64| (v >= 0.0).then_some(v);
        let span = |(start, end): (f64, f64)| match (known(start), known(end)) {
            (Some(start), Some(end)) if end >= start => Some(end - start),
            _ => None,
        };
        let blocked = self
            .sent
            .map(|sent| (timing.request_time - sent) * 1000.0)
            .filter(|ms| *ms >= 0.0);
        let send_end = known(timing.send.1);
        // Newer Chrome says when the first header byte came.
        let headers = known(timing.headers_start)
            .filter(|v| *v > 0.0)
            .or_else(|| known(timing.headers_end));
        let wait = match (send_end, headers) {
            (Some(send), Some(headers)) if headers >= send => Some(headers - send),
            _ => None,
        };
        let receive = match (self.finished, known(timing.headers_end)) {
            (Some(finished), Some(end)) => Some(((finished - timing.request_time) * 1000.0 - end).max(0.0)),
            _ => None,
        };
        Some(Phases {
            blocked,
            dns: span(timing.dns),
            connect: span(timing.connect),
            ssl: span(timing.ssl),
            send: span(timing.send),
            wait,
            receive,
        })
    }
}

fn short(value: &Value, max: usize) -> String {
    truncate(value.as_str().unwrap_or_default(), max)
}

fn number(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_f64().filter(|v| *v >= 0.0).map(|v| v as u64))
}

/// The frames of a `Runtime.StackTrace`, with those of its async parents
/// after them, up to [`MAX_FRAMES`].
pub fn stack(trace: &Value) -> Vec<Frame> {
    stack_of(trace, MAX_FRAMES)
}

fn stack_of(trace: &Value, max: usize) -> Vec<Frame> {
    let mut frames = Vec::new();
    let mut trace = trace;
    let mut parent: Option<String> = None;
    // A parent chain is short; the cap guards against a crafted one.
    for _ in 0..10 {
        let Some(calls) = trace["callFrames"].as_array() else {
            break;
        };
        for (i, call) in calls.iter().enumerate() {
            if frames.len() == max {
                return frames;
            }
            frames.push(Frame {
                function: short(&call["functionName"], MAX_FRAME_TEXT),
                url: short(&call["url"], MAX_FRAME_TEXT),
                line: number(&call["lineNumber"]).unwrap_or(0),
                column: number(&call["columnNumber"]).unwrap_or(0),
                async_from: if i == 0 { parent.take() } else { None },
            });
        }
        let next = &trace["parent"];
        if !next.is_object() {
            break;
        }
        parent = Some(
            trace["parent"]["description"]
                .as_str()
                .filter(|d| !d.is_empty())
                .map_or_else(|| "async".to_string(), |d| truncate(d, 100)),
        );
        trace = next;
    }
    frames
}

/// The sourceURL of stepcast's page console wrapper, which a console call's
/// stack can start with while it is in the page.
const WRAPPER_URL: &str = "stepcast-page-console.js";

/// The frame a reader looks for first: the top one with a script URL that
/// is the page's, past anonymous code and other extensions' scripts that
/// wrap `fetch`, `XMLHttpRequest` or the console.
pub fn page_frame(stack: &[Frame]) -> Option<&Frame> {
    // stepcast's own console wrapper (content/page-console.js names itself so).
    let named = |f: &&Frame| !f.url.is_empty() && f.url != WRAPPER_URL;
    stack
        .iter()
        .filter(named)
        .find(|f| !f.url.starts_with("chrome-extension://"))
        .or_else(|| stack.iter().find(named))
}

/// A request's initiator, when Chrome said one.
pub fn initiator(value: &Value) -> Option<Initiator> {
    let kind = value["type"].as_str()?;
    let stack = stack_of(&value["stack"], MAX_INITIATOR_FRAMES);
    let url = value["url"]
        .as_str()
        .filter(|u| !u.is_empty())
        .map(|u| truncate(u, MAX_FRAME_TEXT))
        .or_else(|| page_frame(&stack).map(|frame| frame.url.clone()))
        .unwrap_or_default();
    let (line, column) = match number(&value["lineNumber"]) {
        Some(line) => (Some(line), number(&value["columnNumber"])),
        None => match page_frame(&stack) {
            Some(frame) if frame.url == url => (Some(frame.line), Some(frame.column)),
            _ => (None, None),
        },
    };
    Some(Initiator {
        kind: truncate(kind, 50),
        url,
        line,
        column,
        stack,
    })
}

/// A console argument (`Runtime.RemoteObject`) cut down to what the
/// report shows: its type, value or description, and its preview, with
/// long text cut and object IDs left out.
pub fn remote_object(arg: &Value) -> Value {
    let Some(fields) = arg.as_object() else {
        return Value::Object(Map::new());
    };
    let mut kept = Map::new();
    for (name, value) in fields {
        let value = match (name.as_str(), value) {
            ("type" | "subtype" | "className", Value::String(text)) => Value::String(truncate(text, 100)),
            ("value" | "description" | "unserializableValue", Value::String(text)) => {
                Value::String(truncate(text, MAX_ARG_TEXT))
            }
            // A value Chrome gave whole (`returnByValue`): kept as text.
            ("value", Value::Object(_) | Value::Array(_)) => {
                Value::String(truncate(&value.to_string(), MAX_ARG_TEXT))
            }
            ("value", Value::Number(_) | Value::Bool(_) | Value::Null) => value.clone(),
            ("preview", Value::Object(_)) => preview(value, MAX_PREVIEW_DEPTH),
            _ => continue,
        };
        kept.insert(name.clone(), value);
    }
    Value::Object(kept)
}

/// An `ObjectPreview` (or the `PropertyPreview` inside one), `depth`
/// levels deep at most.
fn preview(value: &Value, depth: usize) -> Value {
    let Some(fields) = value.as_object() else {
        return Value::Null;
    };
    let mut kept = Map::new();
    for (name, value) in fields {
        let value = match (name.as_str(), value) {
            ("type" | "subtype" | "name", Value::String(text)) => Value::String(truncate(text, 200)),
            ("description" | "value", Value::String(text)) => Value::String(truncate(text, MAX_PREVIEW_TEXT)),
            ("overflow", Value::Bool(_)) => value.clone(),
            ("properties", Value::Array(items)) => {
                let mut items: Vec<Value> = items
                    .iter()
                    .take(MAX_PROPERTIES)
                    .map(|p| preview(p, depth))
                    .collect();
                items.retain(|p| !p.is_null());
                if fields["properties"]
                    .as_array()
                    .is_some_and(|all| all.len() > MAX_PROPERTIES)
                {
                    kept.insert("overflow".into(), Value::Bool(true));
                }
                Value::Array(items)
            }
            ("entries", Value::Array(items)) if depth > 0 => Value::Array(
                items
                    .iter()
                    .take(MAX_PROPERTIES)
                    .map(|entry| {
                        let mut pair = Map::new();
                        for side in ["key", "value"] {
                            if entry[side].is_object() {
                                pair.insert(side.into(), preview(&entry[side], depth - 1));
                            }
                        }
                        Value::Object(pair)
                    })
                    .collect(),
            ),
            ("valuePreview", Value::Object(_)) if depth > 0 => preview(value, depth - 1),
            _ => continue,
        };
        if !kept.contains_key(name) {
            kept.insert(name.clone(), value);
        }
    }
    Value::Object(kept)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_page_frame_is_never_stepcasts_console_wrapper() {
        let frame = |url: &str| Frame {
            function: "f".into(),
            url: url.into(),
            line: 1,
            column: 1,
            async_from: None,
        };
        let stack = [frame(WRAPPER_URL), frame("https://app.test/app.js")];
        assert_eq!(page_frame(&stack).unwrap().url, "https://app.test/app.js");
        // Only the wrapper: no frame to point at.
        assert!(page_frame(&[frame(WRAPPER_URL)]).is_none());
    }

    #[test]
    fn phases_follow_chromes_timing() {
        let timing = Timing {
            sent: Some(100.0),
            response: ResponseTiming::read(&json!({"requestTime": 100.010, "dnsStart": 0.5, "dnsEnd": 2.5,
                "connectStart": 2.5, "connectEnd": 10.0, "sslStart": 5.0, "sslEnd": 10.0, "sendStart": 10.5,
                "sendEnd": 11.0, "receiveHeadersEnd": 61.0, "proxyStart": -1, "proxyEnd": -1})),
            finished: Some(100.081),
        };
        let p = timing.phases().unwrap();
        let close = |a: Option<f64>, b: f64| assert!((a.unwrap() - b).abs() < 0.01, "{a:?} != {b}");
        close(p.blocked, 10.0);
        close(p.dns, 2.0);
        close(p.connect, 7.5);
        close(p.ssl, 5.0);
        close(p.send, 0.5);
        close(p.wait, 50.0);
        close(p.receive, 10.0);
        assert!(Timing::default().phases().is_none());
    }

    #[test]
    fn stacks_keep_their_async_parents() {
        let frames = stack(
            &json!({"callFrames": [{"functionName": "load", "url": "https://a.test/app.js",
            "lineNumber": 9, "columnNumber": 4}],
            "parent": {"description": "Promise.then", "callFrames": [{"functionName": "", "url": "https://a.test/app.js",
            "lineNumber": 1, "columnNumber": 0}]}}),
        );
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].function, "load");
        assert_eq!(frames[1].async_from.as_deref(), Some("Promise.then"));
    }

    #[test]
    fn initiators_point_at_their_script() {
        let init = initiator(&json!({"type": "script", "stack": {"callFrames": [
            {"functionName": "f", "url": "https://a.test/a.js", "lineNumber": 3, "columnNumber": 7}]}}))
        .unwrap();
        assert_eq!(
            (init.kind.as_str(), init.url.as_str(), init.line),
            ("script", "https://a.test/a.js", Some(3))
        );
        let parser =
            initiator(&json!({"type": "parser", "url": "https://a.test/", "lineNumber": 12})).unwrap();
        assert_eq!(parser.line, Some(12));
        assert!(initiator(&json!(null)).is_none());
    }

    #[test]
    fn console_arguments_lose_ids_and_long_text() {
        let arg = remote_object(
            &json!({"type": "object", "objectId": "1.2.3", "className": "Object",
            "description": "Object", "preview": {"type": "object", "overflow": false, "properties": [
                {"name": "a", "type": "object", "value": "Object", "valuePreview": {"type": "object", "overflow": false,
                    "properties": [{"name": "b", "type": "string", "value": "x".repeat(5000)}]}}]}}),
        );
        assert!(arg.get("objectId").is_none());
        let inner = &arg["preview"]["properties"][0]["valuePreview"]["properties"][0]["value"];
        assert!(inner.as_str().unwrap().chars().count() <= MAX_PREVIEW_TEXT + 1);
    }
}
