//! Messages exchanged between the extension, the native host and the CLI,
//! and the records stored for each session.
//!
//! Every message is a JSON object with a `type` field.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// Reads a missing or `null` value as the type's default. Page scripts often
/// send `null` for text they could not find.
fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// Milliseconds since the Unix epoch, as reported by the browser.
pub type Millis = f64;

/// Identifies a `start` the host sent to the extension, so that the
/// extension's answer reaches the CLI request that asked for it.
pub type RequestId = u64;

/// The version of the messages the extension and the host exchange, and of
/// those the extension's own parts (its page scripts and its offscreen
/// document) send its service worker. Raise it by one whenever any of them
/// changes, in this constant and in `PROTOCOL` in extension/src/messages.js
/// and extension/content/*.js; tests/extension_contract.rs and
/// extension/test/protocol.test.js fail until every copy agrees.
///
/// Each side says its value in its `hello`, and the host records only with
/// an extension of the same value. That catches more than a new message
/// sent to an old host: Chrome keeps running the service worker it
/// registered for an unpacked extension, across browser restarts, until the
/// extension is reloaded or its manifest version changes, while it reads the
/// page scripts and the manifest from disk again. An extension folder updated
/// in place can so run yesterday's worker with today's page scripts, and
/// record nothing but its screenshots, without an error anywhere.
///
/// 1 is every extension from before the field existed (version 0.1.0),
/// whose `hello` has no `protocol`. 3 added the `environment` message.
pub const PROTOCOL: u32 = 3;

/// For `skip_serializing_if`: a `false` flag is left out, so messages and
/// records without it look as they did before it existed (`video`,
/// `unchanged`).
fn is_false(flag: &bool) -> bool {
    !*flag
}

/// How the extension films the tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoSource {
    /// `chrome.tabCapture`: the tab as Chrome renders it, for recordings a
    /// person starts from the popup.
    Tab,
    /// The DevTools Protocol's `Page.startScreencast` frames, encoded in the
    /// extension: for recordings an agent starts, which tab capture refuses
    /// (it needs the person to have invoked the extension on the tab).
    Screencast,
}

impl VideoSource {
    /// How the report and the MCP tools name it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Tab => "tab capture",
            Self::Screencast => "screencast",
        }
    }
}

/// How the extension records a tab: through Chrome's debugger, or without
/// it, which Chrome refuses or cuts off on pages that hold a frame of
/// another extension (a password manager's, say). Without it, network
/// requests come from `chrome.webRequest` (no bodies), console calls from a
/// script in the page, and screenshots only of the tab its window shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CaptureMode {
    Debugger,
    NoDebugger,
}

/// Sent by the extension to the native host.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum FromExtension {
    /// The first message on a connection. `version` is the extension's
    /// manifest version, for the log. `protocol` is its [`PROTOCOL`]: the
    /// host records only for an extension of its own, and answers a `hello`
    /// that has one with its own [`ToExtension::Hello`]. An extension from
    /// before the field (protocol 1) leaves it out.
    ///
    /// `requests` says the extension echoes the `request` of each
    /// [`ToExtension::Start`] in the `session-start` or `error` that answers
    /// it, so the host matches answers to requests from the very first
    /// `start`. An extension that leaves it out (an older one) still works;
    /// see [`ToExtension::Start`].
    ///
    /// Every field may be missing, so that any `hello` is read and an
    /// extension too old to say much is still told it is out of date.
    Hello {
        #[serde(default, deserialize_with = "null_as_default")]
        version: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        protocol: Option<u32>,
        #[serde(default)]
        requests: bool,
    },
    /// Something the extension could not do. An error that answers a
    /// [`ToExtension::Start`] echoes its `request`.
    Error {
        error: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
    },
    /// A tab started recording. `request` echoes the [`ToExtension::Start`]
    /// that asked for it; a recording started another way (the popup) has none.
    SessionStart {
        session: String,
        t: Millis,
        url: String,
        #[serde(default, deserialize_with = "null_as_default")]
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
    },
    /// A Chrome DevTools Protocol event from the recorded tab.
    Cdp {
        session: String,
        t: Millis,
        method: String,
        params: Value,
    },
    /// A click, input or submit seen in the page.
    Step {
        session: String,
        t: Millis,
        kind: StepKind,
        #[serde(default, deserialize_with = "null_as_default")]
        element: Element,
        url: String,
        #[serde(default)]
        value: Option<String>,
    },
    /// A note added by a person or an agent with `stepcast mark`.
    Mark {
        session: String,
        t: Millis,
        text: String,
    },
    /// A screenshot, base64-encoded: a WebP, or a JPEG where the browser
    /// cannot encode WebP. `unchanged` says it looks the same as the last
    /// screenshot sent, which then stands for it; `data` is empty. A step's
    /// screenshot says how it waited for the page in `wait`.
    Shot {
        session: String,
        t: Millis,
        label: String,
        data: String,
        #[serde(default, skip_serializing_if = "is_false")]
        unchanged: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait: Option<ShotWait>,
    },
    /// A batch of rrweb events from the recorded tab's page, for the replay.
    /// Each document the tab shows is recorded as its own segment, which
    /// starts with a full snapshot of the page; later events change that
    /// snapshot, so they are only of use while every batch before them in
    /// the segment arrived.
    Replay {
        session: String,
        /// Names the segment: one recording of one document.
        segment: String,
        /// Counts the segment's batches from 0.
        seq: u64,
        events: Vec<Value>,
    },
    SessionEnd {
        session: String,
        t: Millis,
        #[serde(default, deserialize_with = "null_as_default")]
        reason: String,
    },
    /// The video of a session began at `t`: its WebM bytes follow in
    /// `video-chunk` messages.
    VideoStart {
        session: String,
        t: Millis,
        source: VideoSource,
        mime: String,
    },
    /// The next piece of a session's video, base64, encoded by `t`. `seq`
    /// counts the pieces from 0, so the host can tell when one went missing.
    VideoChunk {
        session: String,
        t: Millis,
        seq: u64,
        data: String,
    },
    /// A session's video stopped (the recording stopped, the tab closed, an
    /// error); its last piece came before this. Sent without a `video-start`
    /// when a video was asked for but could not start, with the reason.
    VideoEnd {
        session: String,
        t: Millis,
        #[serde(default, deserialize_with = "null_as_default")]
        reason: String,
    },
    /// From `t` on, the session is recorded in `mode`, for `reason`. A
    /// session starts with the debugger unless its first `capture-mode`
    /// says otherwise.
    CaptureMode {
        session: String,
        t: Millis,
        mode: CaptureMode,
        #[serde(default, deserialize_with = "null_as_default")]
        reason: String,
    },
    /// A screenshot labelled `label` was not taken, for `reason`: without
    /// the debugger, Chrome captures only the tab its window shows.
    ShotSkipped {
        session: String,
        t: Millis,
        label: String,
        #[serde(default, deserialize_with = "null_as_default")]
        reason: String,
    },
    /// The browser and the page the session is recorded in, at its start,
    /// when it changed (a new page), and at its end.
    Environment {
        session: String,
        t: Millis,
        phase: EnvironmentPhase,
        #[serde(default)]
        info: Environment,
    },
}

/// When an [`Environment`] was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EnvironmentPhase {
    Start,
    Change,
    End,
}

/// What a report says of where it was recorded, and nothing more: no
/// fingerprint beyond these. Each part is left out when it could not be read
/// (a page that cannot be scripted has no viewport; a browser without
/// `navigator.connection` has no connection).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Environment {
    /// The browser's brand and its full version (`Google Chrome`, `143.0.7499.40`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser: Option<Software>,
    /// The platform and its version, as the browser reports them (`macOS`,
    /// `15.6.1`; Windows 11 reports 13 or more).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<Software>,
    /// The page's viewport, in CSS pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub viewport: Option<Size>,
    /// The screen, in CSS pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen: Option<Size>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_pixel_ratio: Option<f64>,
    /// The tab's zoom: 1 is 100 %.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zoom: Option<f64>,
    /// The browser's language (`en-US`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// The IANA time zone (`Asia/Kolkata`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// Minutes ahead of UTC then (330 for India).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub utc_offset_minutes: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection: Option<Connection>,
    /// The tab's address and title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The extension's manifest version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extension_version: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Software {
    #[serde(deserialize_with = "null_as_default")]
    pub name: String,
    #[serde(deserialize_with = "null_as_default")]
    pub version: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

/// `navigator.connection`: the browser's estimate of the network.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Connection {
    /// `4g`, `3g`, `2g` or `slow-2g`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_type: Option<String>,
    /// Megabits a second.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub downlink: Option<f64>,
    /// Round-trip time in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt: Option<f64>,
}

/// Sent by the native host to the extension.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ToExtension {
    /// The answer to a [`FromExtension::Hello`] that has a `protocol`: the
    /// host's [`PROTOCOL`] and its version, so that the extension refuses
    /// to record for a host of another protocol, which would lose what it
    /// does not understand. An older extension, which does not know this
    /// message, is never sent it.
    Hello {
        protocol: u32,
        version: String,
    },
    /// Record the first tab whose URL contains `url_match`, or the active tab.
    ///
    /// The extension echoes `request` in the `session-start` or `error` that
    /// answers it. Once the extension has said so in its `hello`, a
    /// `session-start` or `error` without `request` answers no `start` (it
    /// was started from the popup, or is about something else). An extension
    /// that does not say so still works: the host takes any `session-start`
    /// or `error` as the answer to every `start` waiting, until the first
    /// echo it sees. Request IDs are below 2^53, so JavaScript echoes them
    /// exactly, and differ from one host process to the next.
    ///
    /// `video` asks for a video of the tab too.
    Start {
        #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
        url_match: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
        #[serde(default, skip_serializing_if = "is_false")]
        video: bool,
    },
    Stop,
    Mark {
        text: String,
    },
    /// Stop the video of `session`: the host saves no more of it, because
    /// it reached its size limit or a piece of it was lost. `reason` says
    /// which, for people.
    VideoStop {
        session: String,
        reason: String,
    },
    /// A report was built for a finished session.
    Report {
        session: String,
        path: String,
    },
    /// A finished session has no report: building it failed, the host was
    /// stopped first, or the session could not be saved. `reason` is one
    /// line for people, the [`FailedSession::reason`] a `stop` gets.
    ReportFailed {
        session: String,
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StepKind {
    Click,
    Input,
    Submit,
}

/// How a step's screenshot waited for the page to settle after the step
/// (extension/src/settle.js): taken once the network and the page were
/// quiet, at the cap, or at once because the next step came first.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct ShotWait {
    /// The `t` of the step the screenshot was taken after.
    pub step: Millis,
    /// Milliseconds from the step to the screenshot.
    pub ms: u64,
    pub outcome: WaitOutcome,
    /// What was still busy when the screenshot was taken; empty once the
    /// page settled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub busy: Vec<Busy>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum WaitOutcome {
    /// The network and the page were quiet.
    Settled,
    /// The page was still busy when the wait ran out.
    Timeout,
    /// The next step came first, so the screenshot shows what this step
    /// left at that moment.
    NextStep,
}

/// What kept the page busy while a step's screenshot waited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Busy {
    /// A new top-level document was on its way, or not yet watched.
    Navigation,
    /// Requests were in flight, or had only just finished.
    Network,
    /// The DOM was still changing.
    Dom,
    /// Animations were still running.
    Animation,
}

/// What the page told us about the element a step acted on.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Element {
    #[serde(deserialize_with = "null_as_default")]
    pub tag: String,
    #[serde(deserialize_with = "null_as_default")]
    pub role: String,
    /// Accessible name: aria-label, label text, button text or placeholder.
    #[serde(deserialize_with = "null_as_default")]
    pub name: String,
    #[serde(deserialize_with = "null_as_default")]
    pub testid: String,
    #[serde(deserialize_with = "null_as_default")]
    pub id: String,
    #[serde(deserialize_with = "null_as_default")]
    pub input_type: String,
    #[serde(deserialize_with = "null_as_default")]
    pub placeholder: String,
}

/// One line of a session's `events.jsonl`, written after redaction.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Record {
    SessionStart {
        t: Millis,
        url: String,
        title: String,
    },
    Cdp {
        t: Millis,
        method: String,
        params: Value,
    },
    Step {
        t: Millis,
        kind: StepKind,
        element: Element,
        url: String,
        value: Option<String>,
    },
    Mark {
        t: Millis,
        text: String,
    },
    /// A screenshot saved next to the events file. An `unchanged` one looked
    /// the same as the screenshot before it, and names that one's file. A
    /// step's screenshot says how it waited for the page in `wait`; the
    /// others, and those of sessions recorded before it existed, have none.
    Shot {
        t: Millis,
        label: String,
        file: String,
        #[serde(default, skip_serializing_if = "is_false")]
        unchanged: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait: Option<ShotWait>,
    },
    SessionEnd {
        t: Millis,
        reason: String,
    },
    /// The video of the tab began at `t`, saved as `file` next to the events
    /// file.
    Video {
        t: Millis,
        file: String,
        source: VideoSource,
        mime: String,
    },
    /// The video stopped at `t` with `bytes` saved; `reason` says why (see
    /// [`crate::host::video`]). Without a [`Record::Video`] before it, a
    /// video was asked for but did not start, and `reason` says why.
    VideoEnd {
        t: Millis,
        reason: String,
        bytes: u64,
    },
    /// From `t` on, the session was recorded in `mode`; see
    /// [`FromExtension::CaptureMode`].
    CaptureMode {
        t: Millis,
        mode: CaptureMode,
        reason: String,
    },
    /// A screenshot that was not taken, and why.
    ShotSkipped {
        t: Millis,
        label: String,
        reason: String,
    },
    /// Where the session was recorded, redacted; `host` is the version of
    /// the stepcast that saved it.
    Environment {
        t: Millis,
        phase: EnvironmentPhase,
        info: Environment,
        #[serde(default)]
        host: String,
    },
}

/// A request from the CLI to the native host, one JSON line per connection.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ControlRequest {
    /// Record a tab; `video` films it too.
    Start {
        #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
        url_match: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        video: bool,
    },
    Mark {
        text: String,
    },
    /// Stop recording; the reply comes once the reports are built.
    Stop,
}

/// The native host's one-line reply to a [`ControlRequest`].
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ControlResponse {
    Ok,
    /// What a `stop` saved. `stop` ends every tab being recorded when it is
    /// asked, and each tab is its own session with its own report; the reply
    /// lists every session that ended while it waited, with a report or
    /// without one.
    ///
    /// When no session ended, the reply is an [`ControlResponse::Error`]
    /// instead: "nothing is being recorded", or why the host could not wait
    /// (it timed out, or the extension disconnected).
    Stopped {
        /// The report files built, in the order their sessions ended, so the
        /// newest is last. Empty when no session got one.
        #[serde(default)]
        reports: Vec<String>,
        /// The sessions that ended without a report, in the order they
        /// ended. Empty when every session has its report.
        #[serde(default)]
        failed: Vec<FailedSession>,
    },
    /// The request failed: nothing is being recorded, the extension did not
    /// answer in time, or it disconnected.
    Error {
        message: String,
    },
}

/// A session that ended without a report, in a [`ControlResponse::Stopped`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct FailedSession {
    /// The session's name, which `stepcast report` takes.
    pub session: String,
    /// The session's folder: what was recorded is there.
    pub dir: String,
    /// One line for people, naming the session and saying why it has no
    /// report and what to do:
    /// - "session X was saved in DIR, but its report could not be built:
    ///   ...; rebuild it with `stepcast report X`";
    /// - "session X was saved in DIR, but the host exited before building
    ///   its report (...); build it with `stepcast report X`", when the
    ///   browser closed the connection or the host was stopped;
    /// - "saving session X: ...", when the session could not be saved;
    /// - "session X: the host hit an internal error while saving it ...".
    pub reason: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extension_messages_parse() {
        let msg: FromExtension = serde_json::from_value(json!({
            "type": "step", "session": "s1", "t": 1.0, "kind": "click",
            "element": {"tag": "button", "role": "button", "name": "Create", "inputType": ""},
            "url": "https://x.test"
        }))
        .unwrap();
        let FromExtension::Step {
            kind, element, value, ..
        } = msg
        else {
            panic!("not a step")
        };
        assert_eq!(kind, StepKind::Click);
        assert_eq!(element.name, "Create");
        assert_eq!(value, None);
    }

    #[test]
    fn start_command_uses_match_key() {
        let json = serde_json::to_value(ToExtension::Start {
            url_match: Some("smartui".into()),
            request: None,
            video: false,
        })
        .unwrap();
        assert_eq!(json, json!({"type": "start", "match": "smartui"}));
        let json = serde_json::to_value(ToExtension::Start {
            url_match: None,
            request: Some(7),
            video: true,
        })
        .unwrap();
        assert_eq!(json, json!({"type": "start", "request": 7, "video": true}));
        let json = serde_json::to_value(ToExtension::Stop).unwrap();
        assert_eq!(json, json!({"type": "stop"}));
        let json = serde_json::to_value(ToExtension::ReportFailed {
            session: "s1".into(),
            reason: "disk full".into(),
        })
        .unwrap();
        assert_eq!(
            json,
            json!({"type": "report-failed", "session": "s1", "reason": "disk full"})
        );
    }

    #[test]
    fn a_stop_reply_lists_reports_and_failed_sessions() {
        let one = ControlResponse::Stopped {
            reports: vec!["/r/a/report.html".into()],
            failed: Vec::new(),
        };
        let json = serde_json::to_value(&one).unwrap();
        assert_eq!(
            json,
            json!({"type": "stopped", "reports": ["/r/a/report.html"], "failed": []})
        );
        assert_eq!(serde_json::from_value::<ControlResponse>(json).unwrap(), one);

        let failed: ControlResponse = serde_json::from_value(json!({
            "type": "stopped",
            "failed": [{"session": "b", "dir": "/r/b", "reason": "session b was saved in /r/b, but ..."}]
        }))
        .unwrap();
        assert_eq!(
            failed,
            ControlResponse::Stopped {
                reports: Vec::new(),
                failed: vec![FailedSession {
                    session: "b".into(),
                    dir: "/r/b".into(),
                    reason: "session b was saved in /r/b, but ...".into(),
                }],
            }
        );
    }

    #[test]
    fn hello_says_its_protocol_and_an_old_one_none() {
        let old: FromExtension =
            serde_json::from_value(json!({"type": "hello", "version": "0.1.0", "requests": true})).unwrap();
        assert!(matches!(old, FromExtension::Hello { protocol: None, .. }));
        let new: FromExtension =
            serde_json::from_value(json!({"type": "hello", "version": "0.1.1", "protocol": PROTOCOL}))
                .unwrap();
        assert!(matches!(
            new,
            FromExtension::Hello {
                protocol: Some(PROTOCOL),
                ..
            }
        ));
        // Any hello is read, so that the extension can be told it is out of date.
        for bare in [
            json!({"type": "hello"}),
            json!({"type": "hello", "version": null}),
        ] {
            let parsed: FromExtension = serde_json::from_value(bare).unwrap();
            assert!(
                matches!(parsed, FromExtension::Hello { protocol: None, ref version, .. } if version.is_empty())
            );
        }
        assert_eq!(
            serde_json::to_value(ToExtension::Hello {
                protocol: 2,
                version: "0.1.0".into()
            })
            .unwrap(),
            json!({"type": "hello", "protocol": 2, "version": "0.1.0"})
        );
    }

    #[test]
    fn hello_says_whether_the_extension_echoes_requests() {
        let old: FromExtension =
            serde_json::from_value(json!({"type": "hello", "version": "0.1.0"})).unwrap();
        assert!(matches!(old, FromExtension::Hello { requests: false, .. }));
        let new: FromExtension =
            serde_json::from_value(json!({"type": "hello", "version": "0.2.0", "requests": true})).unwrap();
        assert!(matches!(new, FromExtension::Hello { requests: true, .. }));
    }

    #[test]
    fn request_ids_are_optional_both_ways() {
        let old: FromExtension =
            serde_json::from_value(json!({"type": "session-start", "session": "s1", "t": 1.0, "url": "u"}))
                .unwrap();
        assert!(matches!(old, FromExtension::SessionStart { request: None, .. }));
        let echoed: FromExtension = serde_json::from_value(
            json!({"type": "session-start", "session": "s1", "t": 1.0, "url": "u", "request": 3}),
        )
        .unwrap();
        assert!(matches!(
            echoed,
            FromExtension::SessionStart { request: Some(3), .. }
        ));
        let error: FromExtension =
            serde_json::from_value(json!({"type": "error", "error": "no tab", "request": 4})).unwrap();
        assert!(matches!(error, FromExtension::Error { request: Some(4), .. }));
        let error = FromExtension::Error {
            error: "no tab".into(),
            request: None,
        };
        assert_eq!(
            serde_json::to_value(error).unwrap(),
            json!({"type": "error", "error": "no tab"})
        );
    }

    #[test]
    fn video_is_off_unless_asked_for() {
        let old: ControlRequest = serde_json::from_value(json!({"type": "start"})).unwrap();
        assert_eq!(
            old,
            ControlRequest::Start {
                url_match: None,
                video: false
            }
        );
        let with_video = ControlRequest::Start {
            url_match: None,
            video: true,
        };
        let json = serde_json::to_value(&with_video).unwrap();
        assert_eq!(json, json!({"type": "start", "video": true}));
        assert_eq!(
            serde_json::from_value::<ControlRequest>(json).unwrap(),
            with_video
        );
    }

    #[test]
    fn video_messages_parse() {
        let start: FromExtension = serde_json::from_value(json!({
            "type": "video-start", "session": "s1", "t": 1.0, "source": "screencast", "mime": "video/webm"
        }))
        .unwrap();
        assert!(matches!(
            start,
            FromExtension::VideoStart {
                source: VideoSource::Screencast,
                ..
            }
        ));
        let end: FromExtension =
            serde_json::from_value(json!({"type": "video-end", "session": "s1", "t": 2.0, "reason": null}))
                .unwrap();
        assert!(matches!(end, FromExtension::VideoEnd { reason, .. } if reason.is_empty()));
        let unknown =
            json!({"type": "video-start", "session": "s1", "t": 1.0, "source": "desktop", "mime": ""});
        assert!(serde_json::from_value::<FromExtension>(unknown).is_err());
    }

    #[test]
    fn screenshots_are_unchanged_only_when_they_say_so() {
        let whole: FromExtension = serde_json::from_value(json!({
            "type": "shot", "session": "s1", "t": 1.0, "label": "start", "data": "UklGR"
        }))
        .unwrap();
        assert!(matches!(whole, FromExtension::Shot { unchanged: false, .. }));
        let same: FromExtension = serde_json::from_value(json!({
            "type": "shot", "session": "s1", "t": 1.0, "label": "after click", "data": "", "unchanged": true
        }))
        .unwrap();
        assert!(matches!(same, FromExtension::Shot { unchanged: true, .. }));

        // Records written before `unchanged` existed read as whole
        // screenshots, and whole ones are still written without it, so an
        // older stepcast reads them too.
        let old: Record = serde_json::from_value(
            json!({"type": "shot", "t": 1.0, "label": "start", "file": "shots/0001.jpg"}),
        )
        .unwrap();
        assert!(matches!(old, Record::Shot { unchanged: false, .. }));
        assert_eq!(
            serde_json::to_value(&old).unwrap(),
            json!({"type": "shot", "t": 1.0, "label": "start", "file": "shots/0001.jpg"})
        );
        let repeat = Record::Shot {
            t: 2.0,
            label: "after click".into(),
            file: "shots/0001.jpg".into(),
            unchanged: true,
            wait: None,
        };
        assert_eq!(serde_json::to_value(&repeat).unwrap()["unchanged"], true);
    }

    #[test]
    fn a_step_screenshot_says_how_it_waited_and_others_say_nothing() {
        let settled: FromExtension = serde_json::from_value(json!({
            "type": "shot", "session": "s1", "t": 9.0, "label": "after click", "data": "UklGR",
            "wait": {"step": 1.5, "ms": 480, "outcome": "settled"}
        }))
        .unwrap();
        let FromExtension::Shot { wait: Some(wait), .. } = settled else {
            panic!("no wait: {settled:?}")
        };
        assert_eq!(
            wait,
            ShotWait {
                step: 1.5,
                ms: 480,
                outcome: WaitOutcome::Settled,
                busy: vec![],
            }
        );
        // Nothing busy is left out, as `unchanged: false` is.
        assert_eq!(
            serde_json::to_value(&wait).unwrap(),
            json!({"step": 1.5, "ms": 480, "outcome": "settled"})
        );

        let busy: ShotWait = serde_json::from_value(json!({
            "step": 1.5, "ms": 3000, "outcome": "timeout", "busy": ["navigation", "network", "dom", "animation"]
        }))
        .unwrap();
        assert_eq!(busy.outcome, WaitOutcome::Timeout);
        assert_eq!(
            busy.busy,
            [Busy::Navigation, Busy::Network, Busy::Dom, Busy::Animation]
        );
        let next: ShotWait =
            serde_json::from_value(json!({"step": 1.5, "ms": 20, "outcome": "next-step", "busy": ["dom"]}))
                .unwrap();
        assert_eq!(next.outcome, WaitOutcome::NextStep);

        // Records written before `wait` existed read without one, and
        // records without one are written as before.
        let old: Record = serde_json::from_value(
            json!({"type": "shot", "t": 1.0, "label": "after click", "file": "shots/0001.webp"}),
        )
        .unwrap();
        assert!(matches!(old, Record::Shot { wait: None, .. }));
        assert_eq!(
            serde_json::to_value(&old).unwrap(),
            json!({"type": "shot", "t": 1.0, "label": "after click", "file": "shots/0001.webp"})
        );
    }

    #[test]
    fn capture_modes_and_skipped_screenshots_parse() {
        let mode: FromExtension = serde_json::from_value(json!({
            "type": "capture-mode", "session": "s1", "t": 1.0, "mode": "no-debugger", "reason": "refused"
        }))
        .unwrap();
        assert!(matches!(
            mode,
            FromExtension::CaptureMode {
                mode: CaptureMode::NoDebugger,
                ..
            }
        ));
        let unknown = json!({"type": "capture-mode", "session": "s1", "t": 1.0, "mode": "cdp", "reason": ""});
        assert!(serde_json::from_value::<FromExtension>(unknown).is_err());
        let record = Record::CaptureMode {
            t: 2.0,
            mode: CaptureMode::Debugger,
            reason: "again".into(),
        };
        assert_eq!(
            serde_json::to_value(&record).unwrap(),
            json!({"type": "capture-mode", "t": 2.0, "mode": "debugger", "reason": "again"})
        );
        let skipped: FromExtension = serde_json::from_value(
            json!({"type": "shot-skipped", "session": "s1", "t": 1.0, "label": "end", "reason": null}),
        )
        .unwrap();
        assert!(matches!(skipped, FromExtension::ShotSkipped { reason, .. } if reason.is_empty()));
    }

    #[test]
    fn null_text_from_the_page_reads_as_empty() {
        let msg: FromExtension = serde_json::from_value(json!({
            "type": "step", "session": "s1", "t": 1.0, "kind": "click",
            "element": {"tag": "a", "name": null, "testid": null, "inputType": null},
            "url": "https://x.test", "value": null
        }))
        .unwrap();
        let FromExtension::Step { element, value, .. } = msg else {
            panic!("not a step")
        };
        assert_eq!(element.tag, "a");
        assert_eq!(element.name, "");
        assert_eq!(value, None);

        let msg: FromExtension = serde_json::from_value(json!({
            "type": "step", "session": "s1", "t": 1.0, "kind": "click", "element": null, "url": "u"
        }))
        .unwrap();
        assert!(matches!(msg, FromExtension::Step { element, .. } if element == Element::default()));

        let msg: FromExtension = serde_json::from_value(json!({
            "type": "session-start", "session": "s1", "t": 1.0, "url": "u", "title": null
        }))
        .unwrap();
        assert!(matches!(msg, FromExtension::SessionStart { title, .. } if title.is_empty()));

        let msg: FromExtension =
            serde_json::from_value(json!({"type": "session-end", "session": "s1", "t": 1.0, "reason": null}))
                .unwrap();
        assert!(matches!(msg, FromExtension::SessionEnd { reason, .. } if reason.is_empty()));
    }
}
