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
/// whose `hello` has no `protocol`. 3 added limits to `session-start`; 4
/// added the `environment` message; 5 added page-change steps (`navigate`,
/// with their `navigation`) and the `page` reports the step listener sends
/// the service worker for them; 6 added `typing` to those reports, and
/// `replace` for a document that replaced the one before it; 7 added
/// `redact` to `start` and `session-start`, for a recording made with
/// redaction off; 8 added `source` to page-change steps (how the tab got to
/// the page, from `chrome.webNavigation`), the `details` message and the
/// `title` and `description` of `stop`; 9 added `testidAttr` to a step's
/// element, the attribute its test id came from (`data-testid` or
/// `data-test`), and the `classify` request with its `classified` answer,
/// which say which field values a screenshot covers; 10 added the
/// `custom` reports of the page's own logs and events (which the extension
/// sends on as `Runtime.consoleAPICalled` events marked `stepcast.custom`),
/// the `posts` question their content script asks, and `ordinal` to a
/// step's element; 11 added following the tabs a recorded tab opens:
/// `follow` in `start`, the `tab-open`, `tab-close` and `tab-skipped`
/// messages, the messages of a followed tab sent under its scoped session
/// name (see [`scoped_session`]), and `switch` steps.
pub const PROTOCOL: u32 = 11;

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// The most values a [`FromExtension::Classify`] is answered for, and the
/// longest value, in characters, read: past them a value is masked. The
/// extension sends no more (extension/src/field-mask.js).
pub const MAX_CLASSIFY_VALUES: usize = 200;
pub const MAX_CLASSIFY_CHARS: usize = 20_000;

/// The tab a recording started in. The tabs it follows are numbered from 2,
/// in the order they joined.
pub const FIRST_TAB: u32 = 1;

/// Splits the session a message names into the session and its tab: a
/// followed tab's messages name `<session>:<tab>`, the first tab's the
/// session alone ([`FIRST_TAB`]). A session name never holds a `:` (see
/// `store::is_session_name`), so the split is never ambiguous. `None` for a
/// tab number that is not one, or [`FIRST_TAB`] written out.
pub fn scoped_session(name: &str) -> Option<(&str, u32)> {
    match name.rsplit_once(':') {
        None => Some((name, FIRST_TAB)),
        Some((session, tab)) => {
            // Written as the extension writes it: no sign, no leading zero.
            let n = tab
                .parse::<u32>()
                .ok()
                .filter(|n| *n > FIRST_TAB && n.to_string() == tab)?;
            Some((session, n))
        }
    }
}

/// For `skip_serializing_if`: a `false` flag is left out, so messages and
/// records without it look as they did before it existed (`video`,
/// `unchanged`).
fn is_false(flag: &bool) -> bool {
    !*flag
}

/// For `skip_serializing_if`: a count of none is left out.
fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

/// For `skip_serializing_if`: a `true` flag that is true by default
/// (`redact`) is left out, so messages and records of a session recorded
/// as usual look as they did before it existed.
fn is_true(flag: &bool) -> bool {
    *flag
}

/// For `#[serde(default = "...")]`: a missing `redact` is redaction on.
fn yes() -> bool {
    true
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
    /// `limits` says, for people, what the recording will lack: a tab Chrome
    /// refused the debugger has screenshots only while it is the tab showing
    /// in its window, and no video. Empty, and left out, when it lacks nothing.
    /// `redact: false` says the person turned redaction off for this
    /// recording (the popup's "Hide secrets", or the start that asked for
    /// it): the host then saves what the tab sent as it is. Left out, it is
    /// on.
    SessionStart {
        session: String,
        t: Millis,
        url: String,
        #[serde(default, deserialize_with = "null_as_default")]
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
        #[serde(
            default,
            deserialize_with = "null_as_default",
            skip_serializing_if = "Vec::is_empty"
        )]
        limits: Vec<String>,
        #[serde(default = "yes", skip_serializing_if = "is_true")]
        redact: bool,
    },
    /// A Chrome DevTools Protocol event from the recorded tab.
    // Also read by `direct::Cdp` (see `FromExtension::from_json`): a change to
    // these fields or their serde attributes must be made there too.
    Cdp {
        session: String,
        t: Millis,
        method: String,
        params: Value,
    },
    /// A click, input or submit seen in the page, or a page change of the
    /// tab that is a step of its own (`navigate`, to `url`), which says what
    /// it did in `navigation` and has no element.
    Step {
        session: String,
        t: Millis,
        kind: StepKind,
        #[serde(default, deserialize_with = "null_as_default")]
        element: Element,
        url: String,
        #[serde(default)]
        value: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        navigation: Option<Navigation>,
        /// How a `navigate` step got to its page, when Chrome said.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<NavigationSource>,
    },
    /// A note added by a person or an agent with `stepcast mark`.
    Mark {
        session: String,
        t: Millis,
        text: String,
    },
    /// Asks which of `values`, what the ordinary fields of `session`'s tab
    /// hold just before a screenshot, the host would mask, as it masks a
    /// step's value: the extension covers those fields in the screenshot,
    /// so a screenshot hides what the steps hide. Answered by a
    /// [`ToExtension::Classified`] with the same `request`; nothing is saved.
    Classify {
        session: String,
        request: u64,
        values: Vec<String>,
    },
    /// What the person (the popup's Stop) or the agent (`stop` with a
    /// title or a description) said the recording shows, sent just before
    /// its `session-end`. Either may be empty, and is then left out.
    Details {
        session: String,
        t: Millis,
        #[serde(
            default,
            deserialize_with = "null_as_default",
            skip_serializing_if = "String::is_empty"
        )]
        title: String,
        #[serde(
            default,
            deserialize_with = "null_as_default",
            skip_serializing_if = "String::is_empty"
        )]
        description: String,
    },
    /// A screenshot, base64-encoded: a WebP, or a JPEG where the browser
    /// cannot encode WebP. `unchanged` says it looks the same as the last
    /// screenshot sent, which then stands for it; `data` is empty. A step's
    /// screenshot says how it waited for the page in `wait`.
    // Also read by `direct::Shot` (see `FromExtension::from_json`): a change to
    // these fields or their serde attributes must be made there too.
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
    // Also read by `direct::Replay` (see `FromExtension::from_json`): a change to
    // these fields or their serde attributes must be made there too.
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
    /// A tab joined the recording `session` at `t`: one the recorded tabs
    /// opened (a popup, a link opened in a new tab) while the recording
    /// follows them, or one the person added from the popup. Numbered from
    /// 2 ([`FIRST_TAB`] is the one the recording started in); its messages
    /// come under `<session>:<tab>` from then on (see [`scoped_session`]).
    /// `opener` is the number of the recorded tab that opened it, if one did.
    TabOpen {
        session: String,
        t: Millis,
        tab: u32,
        #[serde(default, deserialize_with = "null_as_default")]
        url: String,
        #[serde(default, deserialize_with = "null_as_default")]
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        opener: Option<u32>,
        /// Network events (requests and their answers) of before it joined
        /// that the extension left out, past what it holds for a tab
        /// (MAX_EARLY_EVENTS in extension/src/recorder.js); left out when none.
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        missed: u32,
    },
    /// A followed tab left the recording at `t` (it closed, its debugging
    /// banner was cancelled), while the recording goes on in its other tabs.
    /// Nothing more comes under its name.
    TabClose {
        session: String,
        t: Millis,
        tab: u32,
        #[serde(default, deserialize_with = "null_as_default")]
        reason: String,
        /// Its last title, which a tab that joined on its way to its first
        /// page did not have yet; empty when unknown.
        #[serde(
            default,
            deserialize_with = "null_as_default",
            skip_serializing_if = "String::is_empty"
        )]
        title: String,
    },
    /// A tab the recording's tabs opened, to go to `url`, was not recorded,
    /// for `reason`: the recording follows [`crate::host::store::MAX_TABS`]
    /// tabs at most, or the tab closed (a sign-in popup that closes at once)
    /// or could not be recorded before it joined.
    TabSkipped {
        session: String,
        t: Millis,
        #[serde(default, deserialize_with = "null_as_default")]
        url: String,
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
    // Also read by `direct::VideoChunk` (see `FromExtension::from_json`): a change to
    // these fields or their serde attributes must be made there too.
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

impl FromExtension {
    /// Parses one message, as [`crate::json::from_slice`] does. The messages
    /// that make up most of a recording (`cdp`, `replay`, `video-chunk`,
    /// `shot`) are read straight into their variant when their `type` comes
    /// first, as the extension sends it: serde reads an internally tagged
    /// enum by buffering the whole message first, which for a CDP event or a
    /// replay batch costs as much again as parsing it. Any other message, or
    /// one whose `type` is elsewhere, goes through the enum as before.
    pub fn from_json(bytes: &[u8]) -> serde_json::Result<Self> {
        use crate::json::from_slice;
        match crate::json::leading_type(bytes) {
            Some("cdp") => from_slice::<direct::Cdp>(bytes).map(Into::into),
            Some("replay") => from_slice::<direct::Replay>(bytes).map(Into::into),
            Some("video-chunk") => from_slice::<direct::VideoChunk>(bytes).map(Into::into),
            Some("shot") => from_slice::<direct::Shot>(bytes).map(Into::into),
            _ => from_slice(bytes),
        }
    }
}

impl Record {
    /// Parses one line of `events.jsonl`, as [`crate::json::from_slice`]
    /// does, reading CDP events, nearly every line, straight into their
    /// variant (see [`FromExtension::from_json`]).
    pub fn from_json(bytes: &[u8]) -> serde_json::Result<Self> {
        match crate::json::leading_type(bytes) {
            Some("cdp") => crate::json::from_slice::<direct::CdpRecord>(bytes).map(Into::into),
            _ => crate::json::from_slice(bytes),
        }
    }
}

/// The variants [`FromExtension::from_json`] and [`Record::from_json`] read
/// directly, field for field as the enums declare them. Each has a `type`
/// field of its own, so a message with two `type`s is refused as the enum
/// refuses it; its value was read by [`crate::json::leading_type`].
mod direct {
    use super::*;
    use serde::de::IgnoredAny;

    #[derive(Deserialize)]
    pub struct Cdp {
        #[serde(rename = "type")]
        _type: IgnoredAny,
        session: String,
        t: Millis,
        method: String,
        params: Value,
    }

    impl From<Cdp> for FromExtension {
        fn from(m: Cdp) -> Self {
            Self::Cdp {
                session: m.session,
                t: m.t,
                method: m.method,
                params: m.params,
            }
        }
    }

    #[derive(Deserialize)]
    pub struct Replay {
        #[serde(rename = "type")]
        _type: IgnoredAny,
        session: String,
        segment: String,
        seq: u64,
        events: Vec<Value>,
    }

    impl From<Replay> for FromExtension {
        fn from(m: Replay) -> Self {
            Self::Replay {
                session: m.session,
                segment: m.segment,
                seq: m.seq,
                events: m.events,
            }
        }
    }

    #[derive(Deserialize)]
    pub struct VideoChunk {
        #[serde(rename = "type")]
        _type: IgnoredAny,
        session: String,
        t: Millis,
        seq: u64,
        data: String,
    }

    impl From<VideoChunk> for FromExtension {
        fn from(m: VideoChunk) -> Self {
            Self::VideoChunk {
                session: m.session,
                t: m.t,
                seq: m.seq,
                data: m.data,
            }
        }
    }

    #[derive(Deserialize)]
    pub struct Shot {
        #[serde(rename = "type")]
        _type: IgnoredAny,
        session: String,
        t: Millis,
        label: String,
        data: String,
        #[serde(default)]
        unchanged: bool,
        #[serde(default)]
        wait: Option<ShotWait>,
    }

    impl From<Shot> for FromExtension {
        fn from(m: Shot) -> Self {
            Self::Shot {
                session: m.session,
                t: m.t,
                label: m.label,
                data: m.data,
                unchanged: m.unchanged,
                wait: m.wait,
            }
        }
    }

    #[derive(Deserialize)]
    pub struct CdpRecord {
        #[serde(rename = "type")]
        _type: IgnoredAny,
        t: Millis,
        method: String,
        params: Value,
    }

    impl From<CdpRecord> for Record {
        fn from(r: CdpRecord) -> Self {
            Self::Cdp {
                t: r.t,
                method: r.method,
                params: r.params,
            }
        }
    }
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
    /// `video` asks for a video of the tab too. `redact: false` asks for a
    /// recording with redaction off: the extension masks no typed value
    /// and covers no field in the screenshots, and says so in its
    /// `session-start`. Left out, it is on. `follow` follows the tabs it opens.
    Start {
        #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
        url_match: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<RequestId>,
        #[serde(default, skip_serializing_if = "is_false")]
        video: bool,
        #[serde(default = "yes", skip_serializing_if = "is_true")]
        redact: bool,
        /// Follows the tabs the recorded tab opens (popups, links opened in
        /// a new tab) into the same recording; left out, it records the one
        /// tab, as before the field.
        #[serde(default, skip_serializing_if = "is_false")]
        follow: bool,
    },
    /// Stop recording every tab. A `title` or a `description` (from
    /// `stepcast stop`) goes into each session's [`FromExtension::Details`];
    /// both are left out when empty.
    Stop {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        title: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        description: String,
    },
    Mark {
        text: String,
    },
    /// The answer to a [`FromExtension::Classify`]: for each of its values,
    /// in order, whether the host would mask it. A session the host does not
    /// record, or a value past [`MAX_CLASSIFY_VALUES`] or longer than
    /// [`MAX_CLASSIFY_CHARS`], is masked.
    Classified {
        request: u64,
        masked: Vec<bool>,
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
    /// The tab went to another page, or another address in its page, by no
    /// click, input or submit of the person's: an address typed, back or
    /// forward, a reload, a page the app moved to by itself (see
    /// extension/src/navigation.js).
    Navigate,
    /// The person brought another of the recording's tabs to the front.
    /// It belongs to the tab switched to; its `url` is that tab's address,
    /// and its element's `name` the tab's title.
    Switch,
}

impl ToExtension {
    /// A `stop` with no title and no description.
    pub const fn stop() -> Self {
        Self::Stop {
            title: String::new(),
            description: String::new(),
        }
    }
}

/// How a `navigate` step got to its page, from `chrome.webNavigation`'s
/// transition type and qualifiers (extension/src/navigation.js): an address
/// typed (or picked) in the address bar, a link, a form, a bookmark, a
/// redirect the page made, a reload, back or forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum NavigationSource {
    Typed,
    Link,
    Form,
    Bookmark,
    Redirect,
    Reload,
    BackForward,
}

/// What a `navigate` step did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Navigation {
    /// A new page or address: typed, opened by the app, a link from elsewhere.
    Open,
    Back,
    Forward,
    Reload,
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
    /// The attribute [`Self::testid`] came from, `data-testid` or
    /// `data-test`; empty (read as `data-testid`) from an extension older
    /// than protocol 9.
    #[serde(deserialize_with = "null_as_default")]
    pub testid_attr: String,
    #[serde(deserialize_with = "null_as_default")]
    pub id: String,
    #[serde(deserialize_with = "null_as_default")]
    pub input_type: String,
    #[serde(deserialize_with = "null_as_default")]
    pub placeholder: String,
    /// Which element of which document this was, 0 when not said: only
    /// compared, so identical steps fold only when they acted on one element.
    #[serde(skip_serializing_if = "is_zero")]
    pub ordinal: u64,
}

/// One line of a session's `events.jsonl`, written after redaction.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Record {
    /// `redacted: false` for a session recorded with redaction off, whose
    /// records are saved as the tab sent them; left out when true.
    SessionStart {
        t: Millis,
        url: String,
        title: String,
        #[serde(default = "yes", skip_serializing_if = "is_true")]
        redacted: bool,
    },
    // Also read by `direct::CdpRecord` (see `Record::from_json`): a change to
    // these fields or their serde attributes must be made there too.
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
        /// What a `navigate` step did; `None` for other steps.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        navigation: Option<Navigation>,
        /// How a `navigate` step got to its page, when Chrome said.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<NavigationSource>,
    },
    Mark {
        t: Millis,
        text: String,
    },
    /// The title and description given at the stop, redacted; see
    /// [`FromExtension::Details`]. Each is left out when empty.
    Details {
        t: Millis,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        title: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        description: String,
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
    /// The records after it, up to the next one, are of `tab`: written only
    /// where the tab changes, so a session of one tab has none, and the
    /// records before the first are of [`FIRST_TAB`]. A session's start,
    /// end, video and details are of its first tab.
    InTab {
        tab: u32,
    },
    /// A tab joined the recording, redacted; see [`FromExtension::TabOpen`].
    TabOpen {
        t: Millis,
        tab: u32,
        url: String,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        opener: Option<u32>,
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        missed: u32,
    },
    /// A followed tab left the recording; see [`FromExtension::TabClose`].
    TabClose {
        t: Millis,
        tab: u32,
        reason: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        title: String,
    },
    /// A tab the recording's tabs opened was not recorded, redacted; see
    /// [`FromExtension::TabSkipped`].
    TabSkipped {
        t: Millis,
        url: String,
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
    /// Record a tab; `video` films it too; `redact: false` records it with
    /// redaction off (left out, it is on); `follow` follows the tabs it
    /// opens into the same recording.
    Start {
        #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
        url_match: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        video: bool,
        #[serde(default = "yes", skip_serializing_if = "is_true")]
        redact: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        follow: bool,
    },
    Mark {
        text: String,
    },
    /// Stop recording; the reply comes once the reports are built. A
    /// `title` or a `description` is saved in every session it stops
    /// (see [`ToExtension::Stop`]); both are left out when empty.
    Stop {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        title: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        description: String,
    },
}

impl ControlRequest {
    /// A `stop` with no title and no description.
    pub const fn stop() -> Self {
        Self::Stop {
            title: String::new(),
            description: String::new(),
        }
    }
}

/// The native host's one-line reply to a [`ControlRequest`].
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ControlResponse {
    /// The request was done. The answer to a `start` lists in `limits`
    /// what the recording will lack (see [`FromExtension::SessionStart`]),
    /// for the CLI and the MCP tool to pass on; it is left out when empty,
    /// so the reply reads as it did before the field existed, and a CLI from
    /// before it still reads one with `limits` as done.
    Ok {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        limits: Vec<String>,
        /// `false` when the session started with redaction off; left out
        /// otherwise. A host from before the field never says it, so a CLI
        /// that asked for redaction off learns that it was not.
        #[serde(default = "yes", skip_serializing_if = "is_true")]
        redacted: bool,
    },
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
        /// `true` when the stop's title or description was passed on to the
        /// extension; left out otherwise. A host from before the field never
        /// says it, so a CLI that gave one learns that it was dropped.
        #[serde(default, skip_serializing_if = "is_false")]
        details: bool,
    },
    /// The request failed: nothing is being recorded, the extension did not
    /// answer in time, or it disconnected.
    Error { message: String },
}

impl ControlResponse {
    /// Done, with nothing more to say.
    pub const fn ok() -> Self {
        Self::Ok {
            limits: Vec::new(),
            redacted: true,
        }
    }
}

/// How the reason of a [`FailedSession`] that has not ended begins, after the
/// session's name (see [`FailedSession::is_still_recording`]).
pub const STILL_RECORDING: &str = "is still recording";

impl FailedSession {
    /// Whether the tab is still being recorded: a `stop` gave up waiting for it.
    pub fn is_still_recording(&self) -> bool {
        self.reason
            .starts_with(&format!("session {} {STILL_RECORDING}", self.session))
    }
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
    /// - "session X is still recording: ..." or "session X was saved in DIR,
    ///   but its report was not ready in time; ...", when a `stop` gave up;
    /// - "session X: the host hit an internal error while saving it ...".
    pub reason: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Messages and records read directly and through the enum: the same
    /// value, or both refused.
    #[test]
    fn direct_reads_agree_with_the_enum() {
        let fixture: Value =
            serde_json::from_str(include_str!("../tests/fixtures/extension-protocol.json")).unwrap();
        let mut messages: Vec<String> = fixture["fromExtension"]
            .as_array()
            .unwrap()
            .iter()
            .map(Value::to_string)
            .collect();
        messages.extend(
            [
                r#"{"type":"cdp","session":"s","t":1,"method":"Network.requestWillBeSent","params":{"a":[1,2.5,-3,"x",null,true,{"b":{}}]}}"#,
                r#"{"type":"cdp","session":"s","t":1.5,"method":"m","params":null}"#,
                r#"{"type":"cdp","session":"s","t":1,"method":"m"}"#,
                r#"{"type":"cdp","session":null,"t":1,"method":"m","params":{}}"#,
                r#"{"type":"cdp","session":"s","t":"1","method":"m","params":{}}"#,
                r#"{"type":"cdp","type":"cdp","session":"s","t":1,"method":"m","params":{}}"#,
                r#"{"type":"cdp","session":"s","t":1,"method":"m","params":{},"extra":[1]}"#,
                r#"{"type":"cdp","session":"s","session":"s","t":1,"method":"m","params":{}}"#,
                r#"{"session":"s","type":"cdp","t":1,"method":"m","params":{}}"#,
                r#"{"type":"replay","session":"s","segment":"g","seq":0,"events":[{"type":2,"data":{}}]}"#,
                r#"{"type":"replay","session":"s","segment":"g","seq":-1,"events":[]}"#,
                r#"{"type":"replay","session":"s","segment":"g","seq":1.0,"events":[]}"#,
                r#"{"type":"replay","session":"s","segment":"g","seq":3,"events":{}}"#,
                r#"{"type":"video-chunk","session":"s","t":2,"seq":4,"data":"AAAA"}"#,
                r#"{"type":"video-chunk","session":"s","t":2,"seq":4}"#,
                r#"{"type":"shot","session":"s","t":3,"label":"l","data":"AAAA"}"#,
                r#"{"type":"shot","session":"s","t":3,"label":"l","data":"","unchanged":true,"wait":{"step":1,"ms":2,"outcome":"settled","busy":["dom"]}}"#,
                r#"{"type":"shot","session":"s","t":3,"label":"l","data":"","unchanged":null}"#,
                r#"{"type":"shot","session":"s","t":3,"label":"l","data":"","wait":null}"#,
                r#"{"type":"shot","session":"s","t":3,"label":null,"data":""}"#,
                r#"{"type":"nope","session":"s"}"#,
                r#"{"type":"cdp","session":"s","t":1,"method":"m","params":{}} trailing"#,
                r#"{"type":"cdp""#,
            ]
            .map(str::to_string),
        );
        for message in &messages {
            let direct = FromExtension::from_json(message.as_bytes());
            let through_enum = crate::json::from_slice::<FromExtension>(message.as_bytes());
            match (&direct, &through_enum) {
                (Ok(a), Ok(b)) => assert_eq!(a, b, "{message}"),
                (Err(_), Err(_)) => {}
                _ => panic!("{message}: {direct:?} but {through_enum:?}"),
            }
        }
        for record in [
            r#"{"type":"cdp","t":1,"method":"Network.loadingFinished","params":{"requestId":"1","n":[1,-2,3.25]}}"#,
            r#"{"type":"cdp","t":1,"method":"m"}"#,
            r#"{"type":"cdp","type":"cdp","t":1,"method":"m","params":{}}"#,
            r#"{"type":"cdp","t":1,"method":"m","params":{},"session":"x"}"#,
            r#"{"type":"mark","t":1,"text":"a"}"#,
        ] {
            let direct = Record::from_json(record.as_bytes());
            let through_enum = crate::json::from_slice::<Record>(record.as_bytes());
            match (&direct, &through_enum) {
                (Ok(a), Ok(b)) => assert_eq!(a, b, "{record}"),
                (Err(_), Err(_)) => {}
                _ => panic!("{record}: {direct:?} but {through_enum:?}"),
            }
        }
        // Each directly read variant, written by serde with and without its
        // optional fields, reads back the same both ways: a serde attribute
        // changed on the enum but not in `direct` shows up here.
        let wait = ShotWait {
            step: 1.0,
            ms: 2,
            outcome: WaitOutcome::NextStep,
            busy: vec![Busy::Network],
        };
        let written = [
            FromExtension::Cdp {
                session: "s".into(),
                t: 1.0,
                method: "m".into(),
                params: json!({"a": [1]}),
            },
            FromExtension::Replay {
                session: "s".into(),
                segment: "g".into(),
                seq: 3,
                events: vec![json!({"type": 4})],
            },
            FromExtension::VideoChunk {
                session: "s".into(),
                t: 2.0,
                seq: 0,
                data: "AAAA".into(),
            },
            FromExtension::Shot {
                session: "s".into(),
                t: 3.0,
                label: "l".into(),
                data: "AAAA".into(),
                unchanged: false,
                wait: None,
            },
            FromExtension::Shot {
                session: "s".into(),
                t: 3.0,
                label: "l".into(),
                data: String::new(),
                unchanged: true,
                wait: Some(wait),
            },
        ];
        for message in written {
            let bytes = serde_json::to_vec(&message).unwrap();
            assert!(crate::json::leading_type(&bytes).is_some());
            assert_eq!(FromExtension::from_json(&bytes).unwrap(), message);
            assert_eq!(crate::json::from_slice::<FromExtension>(&bytes).unwrap(), message);
        }
        // What the host writes comes back the same.
        let written = Record::Cdp {
            t: 1.5,
            method: "Runtime.consoleAPICalled".into(),
            params: json!({"args": [{"type": "string", "value": "x"}], "n": 1e300}),
        };
        let line = serde_json::to_vec(&written).unwrap();
        assert_eq!(Record::from_json(&line).unwrap(), written);
    }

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
            redact: true,
            follow: false,
        })
        .unwrap();
        assert_eq!(json, json!({"type": "start", "match": "smartui"}));
        let json = serde_json::to_value(ToExtension::Start {
            url_match: None,
            request: Some(7),
            video: true,
            redact: true,
            follow: false,
        })
        .unwrap();
        assert_eq!(json, json!({"type": "start", "request": 7, "video": true}));
        let json = serde_json::to_value(ToExtension::Start {
            url_match: None,
            request: Some(8),
            video: false,
            redact: false,
            follow: false,
        })
        .unwrap();
        assert_eq!(json, json!({"type": "start", "request": 8, "redact": false}));
        let json = serde_json::to_value(ToExtension::stop()).unwrap();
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
            details: false,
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
                details: false,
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
                video: false,
                redact: true,
                follow: false,
            }
        );
        let with_video = ControlRequest::Start {
            url_match: None,
            video: true,
            redact: true,
            follow: false,
        };
        let json = serde_json::to_value(&with_video).unwrap();
        assert_eq!(json, json!({"type": "start", "video": true}));
        assert_eq!(
            serde_json::from_value::<ControlRequest>(json).unwrap(),
            with_video
        );
    }

    #[test]
    fn redaction_is_on_unless_turned_off() {
        let old: ControlRequest = serde_json::from_value(json!({"type": "start"})).unwrap();
        assert!(matches!(old, ControlRequest::Start { redact: true, .. }));
        let off = ControlRequest::Start {
            url_match: None,
            video: false,
            redact: false,
            follow: false,
        };
        let json = serde_json::to_value(&off).unwrap();
        assert_eq!(json, json!({"type": "start", "redact": false}));
        assert_eq!(serde_json::from_value::<ControlRequest>(json).unwrap(), off);

        let start = |extra: Value| {
            let mut msg = json!({"type": "session-start", "session": "s", "t": 1, "url": "https://a.test"});
            msg.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value::<FromExtension>(msg).unwrap()
        };
        assert!(matches!(
            start(json!({})),
            FromExtension::SessionStart { redact: true, .. }
        ));
        assert!(matches!(
            start(json!({"redact": true})),
            FromExtension::SessionStart { redact: true, .. }
        ));
        let off = start(json!({"redact": false}));
        assert!(matches!(off, FromExtension::SessionStart { redact: false, .. }));
        assert_eq!(serde_json::to_value(&off).unwrap()["redact"], json!(false));
        // A session recorded as usual reads as it did before the field.
        assert!(
            serde_json::to_value(start(json!({})))
                .unwrap()
                .get("redact")
                .is_none()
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
