//! A recorded session as the report sees it: built from the stored records,
//! with network events joined into requests and the timeline in order.
//!
//! A session can hold up to 1 GiB of events, far more than a report can show
//! or a browser can open. So the builder keeps only what the report shows:
//! long text is cut as it is added, and past the limits below, requests,
//! console messages, steps and page changes are counted instead of kept, and
//! requests still in flight are capped at [`MAX_OPEN`]. The full record stays
//! in `events.jsonl`.

use super::console;
pub use super::detail::Frame as StackFrame;
use super::detail::{self, Initiator, Timing};
use super::text::{clip, cut, truncate};
use crate::host::replay::ReplayMeta;
use crate::host::store::SessionMeta;
pub use crate::protocol::FIRST_TAB;
use crate::protocol::{
    CaptureMode, Element, Environment, EnvironmentPhase, Millis, Navigation, NavigationSource, Record,
    ShotWait, Size, StepKind, VideoSource,
};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};

mod socket;
pub use socket::{LeftOut, MAX_MESSAGES, MAX_MESSAGES_KEPT, Message, MessageKind, Socket, socket_note};

/// Page changes this close together, with nothing between them, share a
/// row: a redirect chain, a router that replaces the address it just set.
/// Further apart, each is a page the tab showed for a while.
pub const JOIN_PAGE_CHANGES_MS: Millis = 1000.0;

/// Characters kept of a URL, note or console message.
pub const MAX_TEXT: usize = 4000;
/// Characters kept of one request or response body.
pub const MAX_BODY: usize = 256 * 1024;
/// Characters of bodies one report keeps in all; past this, response bodies
/// are left out and the report says so. Request bodies count toward it, but
/// only [`MAX_BODY`] each limits them.
pub const MAX_BODIES: usize = 24 * 1024 * 1024;
/// Characters kept of a header value.
pub const MAX_HEADER_VALUE: usize = 2000;
/// Headers kept of one request or response.
pub const MAX_HEADERS: usize = 100;
/// Characters kept of a title, an element's attributes, a typed value, a
/// screenshot label and other short text.
pub const MAX_NAME: usize = 200;
/// Failed requests listed, and finished requests listed; the rest are counted.
pub const LISTED_REQUESTS: usize = 5_000;
/// Of the listed failed requests, and of the listed finished ones, how many
/// keep their headers and body.
pub const DETAILED_REQUESTS: usize = 2_000;
/// Requests that never finished listed, apart from the others: they are often
/// the ones a report is about (a call that hung), so a flood of finished
/// requests does not push them out, nor they the others.
pub const LISTED_PENDING: usize = 1_000;
/// Of the listed requests that never finished, how many keep their headers.
pub const DETAILED_PENDING: usize = 500;
/// Console errors listed, and other console messages listed.
pub const LISTED_CONSOLE: usize = 2_000;
/// Steps and notes listed in the timeline. Screenshots are always listed.
pub const LISTED_STEPS: usize = 5_000;
/// The page's own named events listed in the timeline; the extension keeps
/// no more of one recording (MAX_CUSTOM in extension/src/custom-log.js).
pub const LISTED_EVENTS: usize = 1_000;
/// Characters shown of the name or message of a page's own entry, cut after
/// it was redacted.
const MAX_CUSTOM_NAME: usize = 500;
/// Identical steps further apart than this are not folded together.
const REPEAT_GAP_MS: f64 = 10_000.0;
/// Rows of page changes listed in the timeline, apart from steps, so a page
/// that changes its address all the time cannot push the steps out. Page
/// changes in a row, with nothing between them, share one row.
pub const LISTED_NAVIGATIONS: usize = 2_000;
/// Requests in flight kept at once. Requests that never finish (beacons,
/// streams, long polls) would otherwise pile up without end: past this, the
/// oldest is listed as it is, unfinished, to make room.
pub const MAX_OPEN: usize = 20_000;
/// Requests in flight that keep their headers and their whole URL. Past this,
/// new ones start with neither, so the requests in flight take at most about
/// `MAX_OPEN_DETAILED * MAX_TEXT + MAX_OPEN * MAX_NAME` characters of URL.
const MAX_OPEN_DETAILED: usize = 5_000;
/// Wire headers kept for requests not seen yet.
const MAX_EARLY_WIRE: usize = 1_000;
/// Stretches recorded without the debugger kept; the extension makes a few
/// at most, so more are not expected.
pub const MAX_DEBUGGER_FREE: usize = 100;
/// Changes of the viewport, zoom or pixel ratio kept; the rest are counted.
pub const MAX_ENVIRONMENT_CHANGES: usize = 50;
/// Reasons kept for screenshots that were not taken; past this, a skipped
/// screenshot with a new reason is counted under the last one kept.
pub const MAX_SKIP_REASONS: usize = 20;
/// Frames and workers listed as not recorded, each with its reason; past
/// this, they are counted.
pub const MAX_NOT_RECORDED: usize = 50;

/// One recorded session, ready to render.
#[derive(Debug, Default)]
pub struct Recording {
    pub title: String,
    /// The title given at the stop (the popup's, or `stepcast stop
    /// --title`), which the report shows in place of the page's; empty
    /// when none was.
    pub given_title: String,
    /// The description given at the stop; empty when none was.
    pub description: String,
    pub url: String,
    pub started_at: Millis,
    pub ended_at: Millis,
    pub timeline: Vec<Entry>,
    /// The listed requests, in the order they started.
    pub requests: Vec<Request>,
    /// The listed console messages, in time order.
    pub console: Vec<ConsoleMessage>,
    /// Counts over the whole session, listed or not.
    pub totals: Totals,
    /// `None` when the session has no readable `meta.json`, so the count is unknown.
    pub redactions: Option<usize>,
    /// The session was recorded with redaction off (its start record or
    /// `meta.json` says so): nothing in it was masked.
    pub unredacted: bool,
    /// The host redacted the session against what the extension said, so
    /// its screenshots may show every field (`meta.json`).
    pub shots_uncovered: bool,
    /// Events and screenshots not saved because the session reached its size
    /// limit: the recording stops short of what happened.
    pub dropped: usize,
    /// Events of the tab's frames on other sites and workers not saved,
    /// past their share of the session (see
    /// [`crate::host::store::MAX_CHILD_EVENT_BYTES`]).
    pub child_events_dropped: usize,
    /// Why `meta.json` is there but could not be used (`is not valid JSON
    /// (column 17)`), without quoting it.
    pub meta_problem: Option<String>,
    /// Lines of the events file that could not be read and are left out.
    pub skipped_lines: Option<SkippedLines>,
    /// Why the session ended (`stopped`, `target_closed`, ...); `None` when it
    /// has no end record because the host or browser stopped first.
    pub end_reason: Option<String>,
    /// What `meta.json` says of the page replay; `None` when none was
    /// recorded, or the session has no readable `meta.json`.
    pub replay: Option<ReplayMeta>,
    /// The tab's video, when one was recorded.
    pub video: Option<Video>,
    /// Why a video that was asked for did not start.
    pub video_failed: Option<String>,
    /// The stretches of the session recorded without the debugger, in order.
    pub debugger_free: Vec<DebuggerFree>,
    /// Screenshots that were not taken, by reason, in the order the reasons came.
    pub skipped_shots: Vec<SkippedShots>,
    /// Frames on other sites and workers whose requests and console
    /// messages could not be recorded, as the extension said, in the order
    /// it did; one said again is counted under the first.
    pub not_recorded: Vec<NotRecorded>,
    /// Those past [`MAX_NOT_RECORDED`].
    pub not_recorded_omitted: usize,
    /// The extension sent response bodies: a session recorded before it did
    /// has none, which the report says differently from a body left out.
    pub bodies_recorded: bool,
    /// Where the session was recorded, as the extension read it.
    pub environment: Environments,
    /// The tab's address at the end, as far as the records tell: the last
    /// page its top frame opened.
    pub final_url: Option<String>,
    /// The tabs of a session that followed tabs, in the order they joined,
    /// the first tab first; empty for a session of one tab (see
    /// [`merge_tabs`]).
    pub tabs: Vec<Tab>,
    /// The tab of each [`Self::timeline`] entry, by index, for a session of
    /// several tabs; empty for one of one tab, whose entries are all of
    /// [`FIRST_TAB`] (see [`Self::entry_tab`]).
    pub entry_tabs: Vec<u32>,
    /// Tabs the recording's tabs opened that it did not record, by reason,
    /// in the order the reasons came (see [`Record::TabSkipped`]).
    pub tabs_skipped: Vec<SkippedTabs>,
}

/// Tabs not recorded for one reason: how many, and the address the first went to.
#[derive(Debug, Clone, PartialEq)]
pub struct SkippedTabs {
    pub reason: String,
    pub url: String,
    pub count: usize,
}

/// A tab of a session that followed tabs.
#[derive(Debug, Clone, PartialEq)]
pub struct Tab {
    /// [`FIRST_TAB`] for the tab the session started in, then 2, 3, ...
    pub number: u32,
    pub url: String,
    pub title: String,
    /// The recorded tab that opened it (a popup, a link opened in a new
    /// tab), if one did.
    pub opener: Option<u32>,
    pub opened_at: Millis,
    /// When it left the session, and why; `None` while it was recorded to the end.
    pub closed_at: Option<Millis>,
    pub close_reason: Option<String>,
    /// Its last address, as far as its records tell.
    pub final_url: Option<String>,
    /// What `meta.json` says of its page replay, when it has one.
    pub replay: Option<ReplayMeta>,
    /// Network events of before it joined that the extension left out.
    pub missed: u32,
}

impl Tab {
    /// How the report names it: `Tab 2` and its title, or its address.
    pub fn label(&self) -> String {
        let name = if self.title.is_empty() {
            self.final_url.as_deref().unwrap_or(&self.url)
        } else {
            &self.title
        };
        if name.is_empty() {
            format!("Tab {}", self.number)
        } else {
            format!("Tab {}: {}", self.number, truncate(name, 60))
        }
    }
}

/// What the extension read of the browser and the page during a session.
/// Sessions recorded before it did have none.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Environments {
    /// The first reading, at the start.
    pub first: Option<(Millis, Environment)>,
    /// The last reading: the end's, or the last change before the host stopped.
    pub last: Option<(Millis, EnvironmentPhase, Environment)>,
    /// Each reading whose viewport, zoom or pixel ratio differs from the one
    /// before, after the first, up to [`MAX_ENVIRONMENT_CHANGES`].
    pub changes: Vec<ViewChange>,
    /// Changes past [`MAX_ENVIRONMENT_CHANGES`].
    pub changes_omitted: usize,
    /// The version of the stepcast host that saved it.
    pub host: Option<String>,
}

/// The viewport, zoom and pixel ratio from `at` on.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewChange {
    pub at: Millis,
    pub viewport: Option<Size>,
    pub zoom: Option<f64>,
    pub device_pixel_ratio: Option<f64>,
}

impl Environments {
    /// What the first reading says, else the last: the parts that do not
    /// change during a session (browser, platform, language).
    pub fn any(&self) -> Option<&Environment> {
        self.first
            .as_ref()
            .map(|(_, e)| e)
            .or(self.last.as_ref().map(|(_, _, e)| e))
    }

    fn add(&mut self, t: Millis, phase: EnvironmentPhase, info: &Environment, host: &str) {
        if self.host.is_none() && !host.is_empty() {
            self.host = Some(truncate(host, MAX_NAME));
        }
        let info = clip_environment(info);
        let view = |e: &Environment| (e.viewport, e.zoom, e.device_pixel_ratio);
        let before = self
            .last
            .as_ref()
            .map(|(_, _, e)| view(e))
            .or(self.first.as_ref().map(|(_, e)| view(e)));
        if let Some(before) = before
            && before != view(&info)
        {
            if self.changes.len() < MAX_ENVIRONMENT_CHANGES {
                self.changes.push(ViewChange {
                    at: t,
                    viewport: info.viewport,
                    zoom: info.zoom,
                    device_pixel_ratio: info.device_pixel_ratio,
                });
            } else {
                self.changes_omitted += 1;
            }
        }
        if self.first.is_none() && phase == EnvironmentPhase::Start {
            self.first = Some((t, info.clone()));
        }
        self.last = Some((t, phase, info));
    }
}

/// An environment with its text cut to what the report keeps.
fn clip_environment(info: &Environment) -> Environment {
    let short = |v: &Option<String>| v.as_deref().map(|v| truncate(v, MAX_NAME));
    let mut info = info.clone();
    info.url = info.url.as_deref().map(|v| truncate(v, MAX_TEXT));
    info.title = short(&info.title);
    info.language = short(&info.language);
    info.timezone = short(&info.timezone);
    info.extension_version = short(&info.extension_version);
    for software in [&mut info.browser, &mut info.os].into_iter().flatten() {
        software.name = truncate(&software.name, MAX_NAME);
        software.version = truncate(&software.version, MAX_NAME);
    }
    if let Some(connection) = &mut info.connection {
        connection.effective_type = short(&connection.effective_type);
    }
    info
}

/// A stretch of a session recorded without Chrome's debugger: network
/// requests without bodies, console messages from a script in the page,
/// screenshots only of the tab its window showed.
#[derive(Debug, Clone, PartialEq)]
pub struct DebuggerFree {
    pub from: Millis,
    /// When the debugger was back; `None` when it never was.
    pub to: Option<Millis>,
    /// Why the debugger could not be used.
    pub reason: String,
}

/// Where a request or console message came from when it was not the tab's
/// own document: a frame on another site or a worker, which Chrome's
/// debugger reaches through a session of its own. The extension says so in
/// the event's `stepcastTarget` (see src/redact/cdp.rs); events of the top
/// frame, and of frames on its origin, which share its session, have none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Chrome's kind of target: `iframe`, `worker`, `service_worker`,
    /// `shared_worker`, ...
    pub kind: String,
    /// The origin of its document or script; empty when it has none (a
    /// sandboxed frame, a `blob:` worker Chrome did not say the origin of).
    pub origin: String,
}

impl Target {
    /// The target an event's params name, if any.
    pub fn of(params: &Value) -> Option<Self> {
        let target = params.get("stepcastTarget")?.as_object()?;
        let kind = target.get("type").and_then(Value::as_str).unwrap_or_default();
        let origin = target.get("origin").and_then(Value::as_str).unwrap_or_default();
        Some(Self {
            kind: truncate(if kind.is_empty() { "other" } else { kind }, 50),
            origin: truncate(origin, MAX_NAME),
        })
    }

    /// The kind, said for people: `frame`, `service worker`, ...
    pub fn label(&self) -> String {
        match self.kind.as_str() {
            "iframe" => "frame".into(),
            "worker" => "worker".into(),
            kind => kind.replace('_', " "),
        }
    }

    /// The kind and the origin, for a title or a list: `service worker on
    /// https://a.test`.
    pub fn describe(&self) -> String {
        if self.origin.is_empty() {
            self.label()
        } else {
            format!("{} on {}", self.label(), self.origin)
        }
    }
}

/// A frame or worker whose requests and console messages were not recorded;
/// `target` is `None` when the extension said so of frames on other sites
/// and workers as a whole (a Chrome too old to reach them).
#[derive(Debug, Clone, PartialEq)]
pub struct NotRecorded {
    pub at: Millis,
    pub target: Option<Target>,
    pub reason: String,
    /// Times it was said, at least 1.
    pub count: usize,
}

/// Lines of the events file that are no record this stepcast knows.
#[derive(Debug, Clone, PartialEq)]
pub struct SkippedLines {
    pub count: usize,
    /// The number of the first one, from 1.
    pub first_line: usize,
    /// What is wrong with it, without quoting it.
    pub first_problem: String,
}

/// Screenshots that were not taken for the same reason.
#[derive(Debug, Clone, PartialEq)]
pub struct SkippedShots {
    pub reason: String,
    pub count: usize,
}

/// The video of the tab, saved next to the events file.
#[derive(Debug, Clone, PartialEq)]
pub struct Video {
    /// The file's name in the session folder, as its record gives it.
    pub file: String,
    pub source: VideoSource,
    pub mime: String,
    /// When its first frame was recorded: the moment its time 0 shows.
    pub started_at: Millis,
    /// When it stopped; `None` when the host stopped before it could say.
    pub ended_at: Option<Millis>,
    /// Why it stopped (see [`crate::host::video`]).
    pub end_reason: Option<String>,
    /// Bytes saved, once it has stopped.
    pub bytes: Option<u64>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Totals {
    pub requests: usize,
    pub failed_requests: usize,
    /// Requests that never finished (and did not fail), listed or not.
    pub pending_requests: usize,
    /// Requests listed as unfinished to make room under [`MAX_OPEN`]; some
    /// may have finished later.
    pub requests_closed_early: usize,
    /// Listed requests whose headers and body were not kept.
    pub requests_without_detail: usize,
    pub console: usize,
    /// Console messages that are problems; see [`ConsoleMessage::is_problem`].
    pub console_errors: usize,
    /// Console messages other extensions' scripts logged, left out.
    pub console_from_extensions: usize,
    /// Steps and notes.
    pub steps: usize,
    /// The notes among [`Self::steps`].
    pub notes: usize,
    /// Steps and notes past [`LISTED_STEPS`].
    pub timeline_omitted: usize,
    /// The notes among [`Self::timeline_omitted`].
    pub notes_omitted: usize,
    /// Changes of the tab's address, listed or not.
    pub navigations: usize,
    /// Page changes past [`LISTED_NAVIGATIONS`] rows.
    pub navigations_omitted: usize,
}

/// Something that happened, in time order. Errors and failed requests point
/// into [`Recording::console`] and [`Recording::requests`].
#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    Step {
        at: Millis,
        kind: StepKind,
        element: Element,
        value: Option<String>,
        /// The page the step was taken on; for a page-change step, the page
        /// it went to.
        url: String,
        /// What a page-change step did; `None` for the other kinds.
        navigation: Option<Navigation>,
        /// How a page-change step got to its page, when Chrome said.
        source: Option<NavigationSource>,
        /// The addresses a page-change step passed on its way to `url`
        /// (redirects while its screenshot waited), oldest first.
        via: Vec<String>,
    },
    Note {
        at: Millis,
        text: String,
    },
    /// A named event the page added itself (`stepcast:event`), also listed
    /// in the console. `data` is its JSON, empty without one.
    Event {
        at: Millis,
        name: String,
        data: String,
        /// The frame inside the page that sent it; `None` for the page.
        target: Option<Target>,
    },
    /// One page change, or several in a row with nothing between them.
    Navigation {
        /// When the first of them happened.
        at: Millis,
        /// The last page opened.
        url: String,
        /// How many page changes the row stands for, at least 1.
        count: usize,
        /// The first page opened, when the row stands for more than one.
        first: Option<String>,
    },
    Screenshot {
        at: Millis,
        label: String,
        file: String,
        /// It looked the same as the screenshot before it, whose `file` it names.
        unchanged: bool,
        /// How a step's screenshot waited for the page; `None` for the
        /// others, and in sessions recorded before it was kept.
        wait: Option<ShotWait>,
    },
    ConsoleError {
        at: Millis,
        index: usize,
    },
    /// Placed when the failure became known: the error status arrived or the
    /// load failed.
    FailedRequest {
        at: Millis,
        index: usize,
    },
}

impl Entry {
    pub fn at(&self) -> Millis {
        match self {
            Entry::Step { at, .. }
            | Entry::Note { at, .. }
            | Entry::Event { at, .. }
            | Entry::Navigation { at, .. }
            | Entry::Screenshot { at, .. }
            | Entry::ConsoleError { at, .. }
            | Entry::FailedRequest { at, .. } => *at,
        }
    }
}

/// For each entry of `timeline`, how many identical steps in a row it starts:
/// 0 for a step that repeats the one before it, 1 for any other entry. Steps
/// are identical when they did the same to the same element on the same page,
/// within [`REPEAT_GAP_MS`] of one another. A note or a page's own event ends
/// a run; screenshots, problems and page change rows, which every act brings,
/// do not.
pub fn repeat_counts(timeline: &[Entry]) -> Vec<usize> {
    repeat_counts_by_tab(timeline, |_| FIRST_TAB)
}

/// [`repeat_counts`], with steps in different tabs (`tab_of` an entry's
/// index) never folded together: see [`Recording::repeat_counts`].
pub fn repeat_counts_by_tab(timeline: &[Entry], tab_of: impl Fn(usize) -> u32) -> Vec<usize> {
    let mut counts = vec![1; timeline.len()];
    let mut head: Option<usize> = None;
    let mut last = 0.0;
    for (i, entry) in timeline.iter().enumerate() {
        match entry {
            Entry::Step { at, .. } => {
                match head {
                    Some(first)
                        if *at - last <= REPEAT_GAP_MS
                            && tab_of(first) == tab_of(i)
                            && repeats(&timeline[first], entry) =>
                    {
                        counts[first] += 1;
                        counts[i] = 0;
                    }
                    _ => head = Some(i),
                }
                last = *at;
            }
            Entry::Note { .. } | Entry::Event { .. } => head = None,
            _ => {}
        }
    }
    counts
}

/// Whether two steps are the same act, their times apart. Only what is known
/// to be the same is: the element must be said to be the one, a tick box or a
/// radio button changes with each click, and a value that was masked or cut,
/// or only counts the files picked, may stand for different ones.
fn repeats(first: &Entry, next: &Entry) -> bool {
    let Entry::Step {
        kind, element, value, ..
    } = next
    else {
        return false;
    };
    if *kind != StepKind::Navigate && element.ordinal == 0 {
        return false;
    }
    let toggles = ["checkbox", "radio", "switch", "menuitemcheckbox", "menuitemradio"];
    if toggles.contains(&element.role.as_str()) || toggles.contains(&element.input_type.as_str()) {
        return false;
    }
    if *kind == StepKind::Input
        && value
            .as_deref()
            .is_some_and(|v| v.contains("[redacted") || v.ends_with('…') || v.ends_with(" file(s)"))
    {
        return false;
    }
    let mut next = next.clone();
    if let Entry::Step { at, .. } = &mut next {
        *at = first.at();
    }
    next == *first
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Request {
    pub method: String,
    pub url: String,
    /// `url` was cut at [`MAX_TEXT`] characters.
    pub url_cut: bool,
    pub resource_type: String,
    pub started_at: Millis,
    /// When the response headers arrived.
    pub responded_at: Option<Millis>,
    pub finished_at: Option<Millis>,
    pub status: Option<u16>,
    pub mime_type: String,
    /// Chrome's error text when the request never completed (`net::ERR_FAILED`),
    /// with the blocked or CORS reason when Chrome gives one.
    pub failure: Option<String>,
    /// Cancelled by the page or the browser (navigating away, an aborted
    /// fetch). Not a failure of the site.
    pub canceled: bool,
    /// Answered without the network: `service worker`, `disk cache`, ...
    pub served_from: Option<&'static str>,
    /// Headers and body; `None` when they were not kept, to keep the report small.
    pub detail: Option<RequestDetail>,
    /// `Not Found` of a 404.
    pub status_text: String,
    /// `http/1.1`, `h2`, `h3`.
    pub protocol: String,
    /// `93.184.216.34:443`, `[::1]:8080`.
    pub remote_address: String,
    /// `High`, `Low`, ...
    pub priority: String,
    pub initiator: Option<Initiator>,
    pub timing: Timing,
    /// Bytes on the wire, headers included (`encodedDataLength`).
    pub transfer_size: Option<u64>,
    /// Bytes of the body once decoded.
    pub resource_size: Option<u64>,
    /// Bytes of the body as it came, before decoding (`encodedBodyLength`).
    pub encoded_body_size: Option<u64>,
    /// Recorded from chrome.webRequest, without the debugger: no timing,
    /// sizes or bodies.
    pub debugger_free: bool,
    /// The frame on another site or the worker that made it; `None` for
    /// the tab's own document (and frames on its origin).
    pub target: Option<Target>,
    /// Chrome's ID of the request, which its response body names.
    pub id: String,
    /// The tab that made it: [`FIRST_TAB`] unless the session followed tabs.
    pub tab: u32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RequestDetail {
    pub request_headers: Headers,
    pub response_headers: Headers,
    pub body: Option<String>,
    /// `body` was cut at [`MAX_BODY`] characters.
    pub body_cut: bool,
    /// What the extension sent of the response body; `None` when it sent
    /// nothing (see [`Recording::bodies_recorded`]).
    pub response_body: Option<ResponseBody>,
    /// The request headers as Chrome sent them on the wire, cookies
    /// included (`Network.requestWillBeSentExtraInfo`), when recorded.
    pub wire_request_headers: Option<Headers>,
    /// The response headers as they came, `Set-Cookie` included.
    pub wire_response_headers: Option<Headers>,
    /// A WebSocket's messages; `None` for other requests.
    pub socket: Option<Box<Socket>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ResponseBody {
    Kept {
        /// The body, or for an image its bytes as base64.
        text: String,
        base64: bool,
        mime: String,
        /// `text` was cut at [`MAX_BODY`] characters.
        cut: bool,
        /// Bytes of the whole body, decoded.
        size: Option<u64>,
    },
    /// Why it was not kept: `larger than 1 MiB`, `binary body`, Chrome's error.
    Omitted(String),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Headers {
    /// (name, value) in recorded order, values cut at [`MAX_HEADER_VALUE`].
    pub list: Vec<(String, String)>,
    /// Headers past [`MAX_HEADERS`], not kept.
    pub omitted: usize,
}

impl Headers {
    pub fn is_empty(&self) -> bool {
        self.list.is_empty() && self.omitted == 0
    }
}

impl Request {
    /// An HTTP status of 400 or more, even if the page then cancelled the
    /// request, or a network error that was not a cancellation.
    pub fn failed(&self) -> bool {
        self.error_status() || (!self.canceled && self.failure.is_some())
    }

    /// The server answered with a status of 400 or more.
    pub fn error_status(&self) -> bool {
        self.status.is_some_and(|s| s >= 400)
    }

    /// From Chrome's own clock when it gave both ends, which is closer than
    /// when the events reached the host.
    pub fn duration(&self) -> Option<Millis> {
        let end = self.finished_at?;
        Some(match (self.timing.sent, self.timing.finished) {
            (Some(sent), Some(finished)) if finished >= sent => (finished - sent) * 1000.0,
            _ => (end - self.started_at).max(0.0),
        })
    }

    /// When the failure became known; see [`Entry::FailedRequest`].
    fn failed_at(&self) -> Millis {
        let at = if self.error_status() {
            self.responded_at
        } else {
            self.finished_at
        };
        at.unwrap_or(self.started_at)
    }

    /// Chrome sends a second `requestWillBeSent` for some requests (service
    /// workers, prefetch) before anything else happened to the first.
    fn is_unanswered(&self) -> bool {
        self.responded_at.is_none() && self.finished_at.is_none() && self.status.is_none()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleLevel {
    Debug,
    Log,
    Info,
    Warning,
    Error,
}

impl ConsoleLevel {
    /// `Runtime.consoleAPICalled` types and `Log.entryAdded` levels.
    fn parse(level: &str) -> Self {
        match level {
            "debug" | "verbose" => Self::Debug,
            "info" => Self::Info,
            "warning" => Self::Warning,
            "error" | "assert" => Self::Error,
            _ => Self::Log,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Log => "log",
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

/// Where a console message came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleSource {
    /// The page called `console.*`.
    Page,
    /// An uncaught exception.
    Exception,
    /// The page added it for stepcast (`stepcast:log`, `stepcast:event`).
    Custom,
    /// The browser logged it (`Log.entryAdded`): security, intervention, ...
    Browser,
    /// The browser logged a failed load. The request itself is already in
    /// the network list, so this is not counted again as a problem.
    Network,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConsoleMessage {
    pub at: Millis,
    pub level: ConsoleLevel,
    pub source: ConsoleSource,
    pub text: String,
    /// `text` was cut at [`MAX_TEXT`] characters.
    pub cut: bool,
    /// The console method (`log`, `table`, `trace`, `startGroup`, `assert`,
    /// ...), `exception`, or the browser's source (`network`, `violation`).
    pub kind: String,
    /// The arguments, cut down by [`detail::remote_object`], for the report
    /// to show objects to expand; the thrown value of an exception.
    pub args: Vec<Value>,
    pub stack: Vec<StackFrame>,
    /// Where it was logged or thrown: `(url, line, column)`, 0-based.
    pub location: Option<(String, u64, u64)>,
    /// How many `console.group`s it is inside.
    pub depth: usize,
    /// Chrome's ID of the request a failed-load message is about.
    pub request: Option<String>,
    /// The frame on another site or the worker that logged it; `None`
    /// for the tab's own document.
    pub target: Option<Target>,
    /// The tab that logged it: [`FIRST_TAB`] unless the session followed tabs.
    pub tab: u32,
}

impl ConsoleMessage {
    /// An error worth showing in the timeline and counting.
    pub fn is_problem(&self) -> bool {
        is_problem(self.level, self.source)
    }
}

fn is_problem(level: ConsoleLevel, source: ConsoleSource) -> bool {
    level == ConsoleLevel::Error && source != ConsoleSource::Network
}

impl Recording {
    /// `meta` is `None` when the session has no readable `meta.json`.
    pub fn from_records(records: &[Record], meta: Option<&SessionMeta>) -> Self {
        let mut builder = RecordingBuilder::default();
        for record in records {
            builder.add(record);
        }
        builder.finish(meta)
    }

    pub fn duration(&self) -> Millis {
        (self.ended_at - self.started_at).max(0.0)
    }

    pub fn steps(&self) -> usize {
        self.totals.steps
    }

    /// The steps that are not notes, listed or not.
    pub fn action_steps(&self) -> usize {
        self.totals.steps - self.totals.notes
    }

    pub fn failed_requests(&self) -> usize {
        self.totals.failed_requests
    }

    pub fn console_errors(&self) -> usize {
        self.totals.console_errors
    }

    /// Requests counted but not listed.
    pub fn requests_omitted(&self) -> usize {
        self.totals.requests - self.requests.len()
    }

    /// Console messages counted but not listed.
    /// The tab of timeline entry `index` (see [`Self::entry_tabs`]).
    pub fn entry_tab(&self, index: usize) -> u32 {
        self.entry_tabs.get(index).copied().unwrap_or(FIRST_TAB)
    }

    /// How many identical steps each timeline entry stands for (see
    /// [`repeat_counts`]); steps in different tabs are never one.
    pub fn repeat_counts(&self) -> Vec<usize> {
        repeat_counts_by_tab(&self.timeline, |index| self.entry_tab(index))
    }

    /// Whether the session followed more than one tab.
    pub fn has_tabs(&self) -> bool {
        self.tabs.len() > 1
    }

    /// The tab numbered `number`, when the session followed tabs.
    pub fn tab(&self, number: u32) -> Option<&Tab> {
        self.tabs.iter().find(|tab| tab.number == number)
    }

    pub fn console_omitted(&self) -> usize {
        self.totals.console - self.console.len()
    }
}

/// How soon after a click a submit is that click's (its form's submit
/// button), not a second act.
pub const SUBMIT_AFTER_CLICK_MS: Millis = 50.0;

/// Tabs a session lists at most; the host lets no more join
/// ([`crate::host::store::MAX_TABS`]).
pub const MAX_TABS: usize = 16;

/// Submits dropped as their click's act that a later screenshot may name.
const DROPPED_SUBMITS_KEPT: usize = 8;

/// Joins stored records into a [`Recording`] one at a time, so a large
/// session never has to be held in memory as records.
#[derive(Default)]
pub struct RecordingBuilder {
    recording: Recording,
    /// When the last step was a click: the submit it sets off is the same act.
    last_click: Option<Millis>,
    /// Recent submits dropped that way, as (submit t, click t): a screenshot
    /// that waited for the submit waited for the click's step.
    dropped_submits: Vec<(Millis, Millis)>,
    /// Requests in flight, by Chrome request ID, with the order they started
    /// in. One moves to the list, or is only counted, once it finishes, fails
    /// or is redirected, or once [`MAX_OPEN`] newer ones are in flight.
    open: HashMap<String, (u64, Request)>,
    /// Request IDs in flight by the order they started in.
    open_order: BTreeMap<u64, String>,
    started_requests: u64,
    listed: Listed,
    /// Listed requests that kept their detail, by Chrome request ID, for a
    /// response body that comes after the request finished.
    listed_ids: HashMap<String, usize>,
    /// Bytes of bodies kept so far, WebSocket messages' included; see [`MAX_BODIES`].
    body_chars: usize,
    /// WebSocket messages kept so far, of every socket; see [`MAX_MESSAGES_KEPT`].
    messages_kept: usize,
    /// The response bodies kept so far, by hash: one kept again costs nothing.
    body_hashes: std::collections::HashSet<u64>,
    /// Open `console.group`s.
    group_depth: usize,
    /// When each group opened or closed, and the depth from then on, for the
    /// page's own entries, which arrive after.
    group_changes: Vec<(Millis, usize)>,
    /// Wire headers that came before their request, by request ID.
    early_wire: HashMap<String, (Option<Headers>, Option<Headers>)>,
    /// The tab's top frame, once a top-frame navigation names it.
    main_frame: Option<String>,
    /// Page changes listed before the top frame was known, as their timeline
    /// index and frame: those of other frames are taken out once it is.
    guessed: Vec<(usize, Option<String>)>,
    /// The timeline index and frame of the last page-change row, which the
    /// next page change of that frame joins if nothing came between, within
    /// [`JOIN_PAGE_CHANGES_MS`] of the last change it stands for.
    last_navigation: Option<(usize, Option<String>)>,
    /// When the last page change was reported.
    last_page_change: Option<Millis>,
    /// The tab's own address as far as the records tell: where recording
    /// started, then each page the top frame opened.
    page_url: Option<String>,
    started: Option<Millis>,
    ended: Option<Millis>,
    first_seen: Option<Millis>,
    last_seen: Option<Millis>,
}

/// How much of each kind is listed so far.
#[derive(Default)]
struct Listed {
    failed_requests: Kept,
    other_requests: Kept,
    pending_requests: Kept,
    console_errors: usize,
    other_console: usize,
    steps: usize,
    events: usize,
    navigations: usize,
}

impl Listed {
    /// No more listed request can keep its headers and body.
    fn details_full(&self) -> bool {
        self.failed_requests.detailed >= DETAILED_REQUESTS
            && self.other_requests.detailed >= DETAILED_REQUESTS
            && self.pending_requests.detailed >= DETAILED_PENDING
    }
}

#[derive(Default)]
struct Kept {
    listed: usize,
    detailed: usize,
}

impl RecordingBuilder {
    pub fn add(&mut self, record: &Record) {
        self.seen(record_time(record));
        match record {
            Record::SessionStart {
                t,
                url,
                title,
                redacted,
            } => {
                self.started = Some(*t);
                let rec = &mut self.recording;
                rec.unredacted |= !redacted;
                rec.url = truncate(url, MAX_TEXT);
                rec.title = truncate(title, MAX_NAME);
                if !url.is_empty() {
                    self.page_url = Some(rec.url.clone());
                }
            }
            Record::SessionEnd { t, reason } => {
                self.ended = Some(*t);
                self.recording.end_reason = Some(truncate(reason, MAX_NAME));
            }
            Record::Step {
                t,
                kind,
                element,
                url,
                value,
                navigation,
                source,
            } => {
                // A click on a form's submit button reports the click and the
                // submit at once: one act, one step, in the report and in MCP.
                let same_act = *kind == StepKind::Submit
                    && self
                        .last_click
                        .is_some_and(|clicked| *t - clicked <= SUBMIT_AFTER_CLICK_MS);
                let clicked = self.last_click;
                self.last_click = (*kind == StepKind::Click).then_some(*t);
                if same_act {
                    if let Some(click) = clicked {
                        if self.dropped_submits.len() == DROPPED_SUBMITS_KEPT {
                            self.dropped_submits.remove(0);
                        }
                        self.dropped_submits.push((*t, click));
                    }
                    return;
                }
                self.recording.totals.steps += 1;
                self.list_step(Entry::Step {
                    at: *t,
                    kind: *kind,
                    element: clip_element(element),
                    value: value.as_deref().map(|v| truncate(v, MAX_NAME)),
                    url: truncate(url, MAX_TEXT),
                    navigation: match kind {
                        StepKind::Navigate => Some(navigation.unwrap_or(Navigation::Open)),
                        _ => None,
                    },
                    source: source.filter(|_| *kind == StepKind::Navigate),
                    via: Vec::new(),
                });
            }
            Record::Details {
                title, description, ..
            } => {
                // A later one (there is only ever one) says the last word.
                self.recording.given_title = truncate(title, MAX_NAME);
                self.recording.description = truncate(description, MAX_TEXT);
            }
            Record::Mark { t, text } => {
                self.recording.totals.steps += 1;
                self.recording.totals.notes += 1;
                self.list_step(Entry::Note {
                    at: *t,
                    text: truncate(text, MAX_TEXT),
                });
            }
            Record::Shot {
                t,
                label,
                file,
                unchanged,
                wait,
            } => self.recording.timeline.push(Entry::Screenshot {
                at: *t,
                label: truncate(label, MAX_NAME),
                file: file.clone(),
                unchanged: *unchanged,
                wait: wait.clone().map(|mut wait| {
                    // Waited for a submit that is its click's act: the click's step.
                    if let Some(&(submit, click)) = self
                        .dropped_submits
                        .iter()
                        .find(|(submit, _)| (*submit - wait.step).abs() < 0.5)
                    {
                        wait.ms += (submit - click).max(0.0).round() as u64;
                        wait.step = click;
                    }
                    wait
                }),
            }),
            Record::Cdp { t, method, params } => self.add_cdp(*t, method, params),
            Record::Video {
                t,
                file,
                source,
                mime,
            } => {
                // A session has one video; the host never writes a second.
                if self.recording.video.is_none() {
                    self.recording.video = Some(Video {
                        file: truncate(file, MAX_NAME),
                        source: *source,
                        mime: truncate(mime, MAX_NAME),
                        started_at: *t,
                        ended_at: None,
                        end_reason: None,
                        bytes: None,
                    });
                }
            }
            Record::VideoEnd { t, reason, bytes } => match &mut self.recording.video {
                Some(video) if video.ended_at.is_none() => {
                    video.ended_at = Some(*t);
                    video.end_reason = Some(truncate(reason, MAX_NAME));
                    video.bytes = Some(*bytes);
                }
                Some(_) => {}
                None => self.recording.video_failed = Some(truncate(reason, MAX_NAME)),
            },
            Record::CaptureMode { t, mode, reason } => self.capture_mode(*t, *mode, reason),
            Record::ShotSkipped { reason, .. } => self.shot_skipped(reason),
            Record::Environment { t, phase, info, host } => {
                self.recording.environment.add(*t, *phase, info, host)
            }
            Record::TabOpen {
                t,
                tab,
                url,
                title,
                opener,
                missed,
            } => {
                // The first tab is listed once another joins.
                if self.recording.tabs.is_empty() {
                    self.recording.tabs.push(Tab {
                        number: FIRST_TAB,
                        url: self.recording.url.clone(),
                        title: self.recording.title.clone(),
                        opener: None,
                        opened_at: self.started.unwrap_or(*t),
                        closed_at: None,
                        close_reason: None,
                        final_url: None,
                        replay: None,
                        missed: 0,
                    });
                }
                if !self.recording.tabs.iter().any(|known| known.number == *tab)
                    && self.recording.tabs.len() < MAX_TABS
                {
                    self.recording.tabs.push(Tab {
                        number: *tab,
                        url: truncate(url, MAX_TEXT),
                        title: truncate(title, MAX_NAME),
                        opener: *opener,
                        opened_at: *t,
                        closed_at: None,
                        close_reason: None,
                        final_url: None,
                        replay: None,
                        missed: *missed,
                    });
                }
            }
            Record::TabClose {
                t,
                tab,
                reason,
                title,
            } => {
                if let Some(known) = self.recording.tabs.iter_mut().find(|known| known.number == *tab) {
                    // Its title by then, for a tab that joined before it had one.
                    if !title.is_empty() {
                        known.title = truncate(title, MAX_NAME);
                    }
                    known.closed_at.get_or_insert(*t);
                    known
                        .close_reason
                        .get_or_insert_with(|| truncate(reason, MAX_NAME));
                }
            }
            Record::TabSkipped { url, reason, .. } => {
                let reason = truncate(reason, MAX_NAME);
                let skipped = &mut self.recording.tabs_skipped;
                if let Some(known) = skipped.iter_mut().find(|known| known.reason == reason) {
                    known.count += 1;
                } else if skipped.len() < MAX_SKIP_REASONS {
                    skipped.push(SkippedTabs {
                        reason,
                        url: truncate(url, MAX_TEXT),
                        count: 1,
                    });
                }
            }
            // Read by `report::read_recording`, which hands each tab's records to a builder of its own.
            Record::InTab { .. } => {}
        }
    }

    /// Opens a stretch without the debugger, or closes the open one.
    fn capture_mode(&mut self, t: Millis, mode: CaptureMode, reason: &str) {
        let stretches = &mut self.recording.debugger_free;
        let open = stretches.last().is_some_and(|stretch| stretch.to.is_none());
        match mode {
            CaptureMode::Debugger if open => {
                if let Some(stretch) = stretches.last_mut() {
                    stretch.to = Some(t);
                }
            }
            CaptureMode::NoDebugger if !open && stretches.len() < MAX_DEBUGGER_FREE => {
                stretches.push(DebuggerFree {
                    from: t,
                    to: None,
                    reason: truncate(reason, MAX_NAME),
                });
            }
            // Already in that mode, or past the limit.
            _ => {}
        }
    }

    /// A frame or worker, or all of them, the extension could not record.
    fn not_recorded(&mut self, t: Millis, params: &Value) {
        let target = Target::of(params);
        let reason = truncate(params["reason"].as_str().unwrap_or_default(), MAX_NAME);
        let rec = &mut self.recording;
        if let Some(known) = rec
            .not_recorded
            .iter_mut()
            .find(|known| known.target == target && known.reason == reason)
        {
            known.count += 1;
        } else if rec.not_recorded.len() < MAX_NOT_RECORDED {
            rec.not_recorded.push(NotRecorded {
                at: t,
                target,
                reason,
                count: 1,
            });
        } else {
            rec.not_recorded_omitted += 1;
        }
    }

    fn shot_skipped(&mut self, reason: &str) {
        let reason = truncate(reason, MAX_NAME);
        let skipped = &mut self.recording.skipped_shots;
        if let Some(known) = skipped.iter_mut().find(|known| known.reason == reason) {
            known.count += 1;
        } else if skipped.len() < MAX_SKIP_REASONS {
            skipped.push(SkippedShots { reason, count: 1 });
        } else if let Some(last) = skipped.last_mut() {
            last.count += 1;
        }
    }

    fn seen(&mut self, t: Millis) {
        if !t.is_finite() {
            return;
        }
        self.first_seen = Some(self.first_seen.map_or(t, |first| first.min(t)));
        self.last_seen = Some(self.last_seen.map_or(t, |last| last.max(t)));
    }

    /// Lists a step or note, or only counts it past [`LISTED_STEPS`].
    fn list_step(&mut self, entry: Entry) {
        if self.listed.steps < LISTED_STEPS {
            self.listed.steps += 1;
            self.recording.timeline.push(entry);
        } else {
            self.recording.totals.timeline_omitted += 1;
            if matches!(entry, Entry::Note { .. }) {
                self.recording.totals.notes_omitted += 1;
            }
        }
    }

    fn add_cdp(&mut self, t: Millis, method: &str, params: &Value) {
        // A frame on another site loads its document through the page's
        // session (requestWillBeSent comes from there) and the rest through
        // its own: the request is the frame's from the first event that says.
        if method.starts_with("Network.")
            && method != "Network.requestWillBeSent"
            && let Some(target) = Target::of(params)
            && let Some(request) = self.open_request(params)
        {
            request.target.get_or_insert(target);
        }
        match method {
            "Target.notRecorded" => self.not_recorded(t, params),
            m if m.starts_with("Network.webSocket") => self.socket_event(t, m, params),
            "Network.requestWillBeSent" => self.request_started(t, params),
            "Network.responseReceived" => {
                if let Some(request) = self.open_request(params) {
                    let response = &params["response"];
                    request.responded_at = Some(t);
                    respond(request, response);
                    if request.error_status() {
                        self.break_navigation();
                    }
                }
            }
            "Network.requestServedFromCache" => {
                if let Some(request) = self.open_request(params) {
                    request.served_from = Some(MEMORY_CACHE);
                }
            }
            "Network.loadingFinished" => {
                if let Some(mut request) = self.take_open_request(params) {
                    request.finished_at = Some(t);
                    request.timing.finished = params["timestamp"].as_f64();
                    request.transfer_size = params["encodedDataLength"]
                        .as_f64()
                        .filter(|n| *n >= 0.0)
                        .map(|n| n as u64)
                        .or(request.transfer_size);
                    request.encoded_body_size = params["encodedBodyLength"].as_u64();
                    if let Some(size) = params["decodedBodyLength"].as_u64() {
                        request.resource_size = Some(size);
                    }
                    self.settle(request);
                }
            }
            "Network.responseBody" => self.response_body(params),
            "Network.requestWillBeSentExtraInfo" | "Network.responseReceivedExtraInfo" => {
                let request = method == "Network.requestWillBeSentExtraInfo";
                let wire = headers(&params["headers"]);
                if wire.is_empty() {
                    return;
                }
                match self.open_request(params) {
                    Some(open) => {
                        if let Some(detail) = &mut open.detail {
                            wire_headers(detail, request, wire);
                        }
                    }
                    // Chrome may send it before the request it is about.
                    None => {
                        let Some(id) = params["requestId"].as_str() else {
                            return;
                        };
                        if self.early_wire.len() < MAX_EARLY_WIRE {
                            let entry = self.early_wire.entry(id.to_string()).or_default();
                            if request {
                                entry.0 = Some(wire);
                            } else {
                                entry.1 = Some(wire);
                            }
                        }
                    }
                }
            }
            "Network.loadingFailed" => {
                if let Some(mut request) = self.take_open_request(params) {
                    request.finished_at = Some(t);
                    request.timing.finished = params["timestamp"].as_f64();
                    request.canceled = params["canceled"].as_bool().unwrap_or(false);
                    request.failure = Some(truncate(&failure_text(params), MAX_NAME));
                    // An error status broke the row when it came.
                    if !request.canceled && !request.error_status() {
                        self.break_navigation();
                    }
                    self.settle(request);
                }
            }
            "Runtime.consoleAPICalled" if params["stepcast"]["custom"].is_string() => {
                self.custom(t, params);
            }
            "Runtime.consoleAPICalled" => {
                let kind = params["type"].as_str().unwrap_or("log");
                let args = params["args"].as_array().map_or(&[][..], Vec::as_slice);
                let text = match kind {
                    // Closing a group has nothing to show, nor has a profile without a name.
                    "endGroup" => {
                        self.group_depth = self.group_depth.saturating_sub(1);
                        self.group_changed(t);
                        return;
                    }
                    "profile" | "profileEnd" if args.is_empty() => return,
                    "clear" => "Console was cleared".to_string(),
                    // What DevTools shows for `console.assert(false)`.
                    "assert" if args.is_empty() => "Assertion failed: console.assert".to_string(),
                    "assert" => format!("Assertion failed: {}", console::format_args(args)),
                    _ => console::format_args(args),
                };
                let stack = detail::stack(&params["stackTrace"]);
                let extra = Extra {
                    kind: truncate(kind, 50),
                    args: args
                        .iter()
                        .take(detail::MAX_ARGS)
                        .map(detail::remote_object)
                        .collect(),
                    location: detail::page_frame(&stack).map(|f| (f.url.clone(), f.line, f.column)),
                    stack,
                    target: Target::of(params),
                    ..Extra::default()
                };
                self.console(t, ConsoleLevel::parse(kind), ConsoleSource::Page, text, extra);
                if kind == "startGroup" || kind == "startGroupCollapsed" {
                    // A flood of groups never closed nests no deeper than this.
                    self.group_depth = (self.group_depth + 1).min(32);
                    self.group_changed(t);
                }
            }
            "Runtime.exceptionThrown" => {
                let details = &params["exceptionDetails"];
                let text = console::exception_text(details);
                let stack = detail::stack(&details["stackTrace"]);
                let location = match details["url"].as_str().filter(|u| !u.is_empty()) {
                    Some(url) => Some((
                        truncate(url, MAX_TEXT),
                        details["lineNumber"].as_u64().unwrap_or(0),
                        details["columnNumber"].as_u64().unwrap_or(0),
                    )),
                    None => detail::page_frame(&stack).map(|f| (f.url.clone(), f.line, f.column)),
                };
                let extra = Extra {
                    kind: "exception".into(),
                    args: details
                        .get("exception")
                        .filter(|e| e.is_object())
                        .map(detail::remote_object)
                        .into_iter()
                        .collect(),
                    stack,
                    location,
                    target: Target::of(params),
                    ..Extra::default()
                };
                self.console(t, ConsoleLevel::Error, ConsoleSource::Exception, text, extra);
            }
            "Log.entryAdded" => {
                let entry = &params["entry"];
                let level = ConsoleLevel::parse(entry["level"].as_str().unwrap_or("info"));
                let source = match entry["source"].as_str() {
                    Some("network") => ConsoleSource::Network,
                    _ => ConsoleSource::Browser,
                };
                let message = match entry["url"].as_str() {
                    Some(url) if !url.is_empty() => format!("{} ({url})", text(&entry["text"])),
                    _ => text(&entry["text"]),
                };
                let stack = detail::stack(&entry["stackTrace"]);
                // A failed load names the request, not a line of a script.
                let location = match entry["url"]
                    .as_str()
                    .filter(|u| !u.is_empty() && source != ConsoleSource::Network)
                {
                    Some(url) => Some((
                        truncate(url, MAX_TEXT),
                        entry["lineNumber"].as_u64().unwrap_or(0),
                        0,
                    )),
                    None => detail::page_frame(&stack).map(|f| (f.url.clone(), f.line, f.column)),
                };
                let extra = Extra {
                    kind: truncate(entry["source"].as_str().unwrap_or("other"), 50),
                    args: entry["args"]
                        .as_array()
                        .map(|args| {
                            args.iter()
                                .take(detail::MAX_ARGS)
                                .map(detail::remote_object)
                                .collect()
                        })
                        .unwrap_or_default(),
                    stack,
                    location,
                    request: entry["networkRequestId"]
                        .as_str()
                        .map(|id| truncate(id, MAX_NAME)),
                    target: Target::of(params),
                };
                self.console(t, level, source, message, extra);
            }
            "Page.frameNavigated" if params["frame"]["parentId"].is_null() => {
                let frame = &params["frame"];
                let id = frame["id"].as_str();
                if let Some(id) = id {
                    self.top_frame_known(id);
                }
                let url = truncate(frame["url"].as_str().unwrap_or_default(), MAX_TEXT);
                self.navigation(t, url, id, false);
            }
            "Page.navigatedWithinDocument" => {
                let id = params["frameId"].as_str();
                let url = truncate(params["url"].as_str().unwrap_or_default(), MAX_TEXT);
                match self.frame_kind(id, &url) {
                    Frame::Top => self.navigation(t, url, id, false),
                    Frame::MaybeTop => self.navigation(t, url, id, true),
                    Frame::Other => {}
                }
            }
            _ => {}
        }
    }

    /// Frames inside the page change their URL too (embedded players,
    /// payment forms); only the tab's own address is a navigation. Before a
    /// top-frame navigation names the top frame (recording started mid-page),
    /// a change that stays on the origin of the tab's page may be the tab's
    /// own: it is listed, but not trusted to name the top frame, since a
    /// frame of the same site would then hide every real page change.
    fn frame_kind(&self, frame_id: Option<&str>, url: &str) -> Frame {
        if let (Some(main), Some(id)) = (&self.main_frame, frame_id) {
            return if main == id { Frame::Top } else { Frame::Other };
        }
        let page_origin = self.page_url.as_deref().and_then(origin);
        let same_origin =
            matches!((page_origin, origin(url)), (Some(page), Some(new)) if page.eq_ignore_ascii_case(new));
        match (same_origin, &self.main_frame) {
            (false, _) => Frame::Other,
            // A known top frame, and a change that names no frame.
            (true, Some(_)) => Frame::Top,
            (true, None) => Frame::MaybeTop,
        }
    }

    /// A top-frame navigation named the top frame. The first time, the page
    /// changes guessed so far that were in other frames are taken back out.
    fn top_frame_known(&mut self, id: &str) {
        if self.main_frame.is_none() && !self.guessed.is_empty() {
            let wrong: Vec<usize> = self
                .guessed
                .drain(..)
                .filter(|(_, frame)| frame.as_deref().is_some_and(|frame| frame != id))
                .map(|(index, _)| index)
                .collect();
            let rec = &mut self.recording;
            let mut index = 0;
            rec.timeline.retain(|entry| {
                index += 1;
                if wrong.binary_search(&(index - 1)).is_err() {
                    return true;
                }
                if let Entry::Navigation { count, .. } = entry {
                    rec.totals.navigations -= count;
                }
                false
            });
            self.listed.navigations -= wrong.len();
            // Of the rows left, the last one, if a page change, is of the top frame.
            self.last_navigation = match rec.timeline.last() {
                Some(Entry::Navigation { .. }) => Some((rec.timeline.len() - 1, Some(id.to_string()))),
                _ => None,
            };
        }
        self.main_frame = Some(id.to_string());
    }

    /// Keeps the next page change out of the row before: a failed request
    /// is listed where it happened, between the two, not after a row that
    /// covers both sides of it.
    fn break_navigation(&mut self) {
        self.last_navigation = None;
    }

    /// Lists a page change of the tab: joins it to the row before when that
    /// is a page change of the same frame, or starts a row, or past
    /// [`LISTED_NAVIGATIONS`] rows, only counts it.
    fn navigation(&mut self, at: Millis, url: String, frame: Option<&str>, guessed: bool) {
        self.page_url = Some(url.clone());
        let rec = &mut self.recording;
        rec.totals.navigations += 1;
        let last = rec.timeline.len().checked_sub(1);
        let soon = self
            .last_page_change
            .replace(at)
            .is_some_and(|before| at - before <= JOIN_PAGE_CHANGES_MS);
        if let Some((index, last_frame)) = &self.last_navigation
            && soon
            && Some(*index) == last
            && last_frame.as_deref() == frame
            && let Some(Entry::Navigation {
                url: last_url,
                count,
                first,
                ..
            }) = rec.timeline.last_mut()
        {
            let previous = std::mem::replace(last_url, url);
            first.get_or_insert(previous);
            *count += 1;
            return;
        }
        if self.listed.navigations == LISTED_NAVIGATIONS {
            rec.totals.navigations_omitted += 1;
            return;
        }
        self.listed.navigations += 1;
        let index = rec.timeline.len();
        rec.timeline.push(Entry::Navigation {
            at,
            url,
            count: 1,
            first: None,
        });
        let frame = frame.map(str::to_string);
        if guessed {
            self.guessed.push((index, frame.clone()));
        }
        self.last_navigation = Some((index, frame));
    }

    fn request_started(&mut self, t: Millis, params: &Value) {
        let id = text(&params["requestId"]);
        let redirect = params.get("redirectResponse").filter(|r| r.is_object());
        if let Some(mut previous) = self.remove_open(&id) {
            match redirect {
                // A redirect reuses the request ID: the previous hop ends with the redirect status.
                Some(redirect) => {
                    previous.responded_at = Some(t);
                    previous.finished_at = Some(t);
                    respond(&mut previous, redirect);
                    previous.timing.finished = params["timestamp"].as_f64();
                    self.settle(previous);
                }
                // The same request announced again: update it rather than list it twice.
                None if previous.is_unanswered() => {
                    let mut again = self.new_request(t, params);
                    again.started_at = previous.started_at;
                    again.target = again.target.or(previous.target);
                    self.insert_open(id, again);
                    return;
                }
                None => self.settle(previous),
            }
        }
        let mut request = self.new_request(t, params);
        if let (Some((sent, received)), Some(detail)) = (self.early_wire.remove(&id), &mut request.detail) {
            if let Some(sent) = sent {
                wire_headers(detail, true, sent);
            }
            if let Some(received) = received {
                wire_headers(detail, false, received);
            }
        }
        self.insert_open(id, request);
    }

    /// Keeps a request in flight; past [`MAX_OPEN`], the oldest one in flight
    /// is listed as it is, unfinished, to make room.
    fn insert_open(&mut self, id: String, request: Request) {
        while self.open.len() >= MAX_OPEN {
            let Some((_, oldest)) = self.open_order.pop_first() else {
                break;
            };
            if let Some((_, request)) = self.open.remove(&oldest) {
                self.recording.totals.requests_closed_early += 1;
                self.settle(request);
            }
        }
        let order = self.started_requests;
        self.started_requests += 1;
        self.open_order.insert(order, id.clone());
        self.open.insert(id, (order, request));
    }

    fn remove_open(&mut self, id: &str) -> Option<Request> {
        let (order, request) = self.open.remove(id)?;
        self.open_order.remove(&order);
        Some(request)
    }

    fn new_request(&self, t: Millis, params: &Value) -> Request {
        let request = &params["request"];
        // With many requests in flight, new ones keep only the start of
        // their URL, and no headers: requests that never finish must not
        // add up to more memory than the report needs.
        let crowded = self.open.len() >= MAX_OPEN_DETAILED;
        let max_url = if crowded { MAX_NAME } else { MAX_TEXT };
        let (url, url_cut) = clipped(request["url"].as_str().unwrap_or_default(), max_url);
        let detail = (!crowded && !self.listed.details_full()).then(|| {
            let body = request["postData"].as_str().map(|b| clipped(b, MAX_BODY));
            RequestDetail {
                request_headers: headers(&request["headers"]),
                body_cut: body.as_ref().is_some_and(|(_, cut)| *cut),
                body: body.map(|(body, _)| body),
                ..RequestDetail::default()
            }
        });
        let id = params["requestId"].as_str().unwrap_or_default();
        Request {
            method: short_text(&request["method"]),
            url,
            url_cut,
            resource_type: short_text(&params["type"]),
            started_at: t,
            detail,
            priority: short_text(&request["initialPriority"]),
            initiator: if crowded {
                None
            } else {
                detail::initiator(&params["initiator"])
            },
            timing: Timing {
                sent: params["timestamp"].as_f64(),
                ..Timing::default()
            },
            debugger_free: id.starts_with("webrequest-"),
            target: Target::of(params),
            id: truncate(id, MAX_NAME),
            tab: FIRST_TAB,
            ..Request::default()
        }
    }

    fn open_request(&mut self, params: &Value) -> Option<&mut Request> {
        let (_, request) = self.open.get_mut(params["requestId"].as_str()?)?;
        Some(request)
    }

    fn take_open_request(&mut self, params: &Value) -> Option<Request> {
        self.remove_open(params["requestId"].as_str()?)
    }

    /// A request is done, or will never be: list it, with or without its
    /// headers, or only count it once enough like it are listed. Failed,
    /// unfinished and other requests each have a budget of their own.
    fn settle(&mut self, mut request: Request) {
        let totals = &mut self.recording.totals;
        totals.requests += 1;
        let failed = request.failed();
        // A socket still open is answered, not waiting.
        let pending = !failed && request.finished_at.is_none() && !request.is_open_socket();
        totals.failed_requests += usize::from(failed);
        totals.pending_requests += usize::from(pending);
        let (kept, listed, detailed) = if failed {
            (
                &mut self.listed.failed_requests,
                LISTED_REQUESTS,
                DETAILED_REQUESTS,
            )
        } else if pending {
            (
                &mut self.listed.pending_requests,
                LISTED_PENDING,
                DETAILED_PENDING,
            )
        } else {
            (
                &mut self.listed.other_requests,
                LISTED_REQUESTS,
                DETAILED_REQUESTS,
            )
        };
        if kept.listed == listed {
            return;
        }
        kept.listed += 1;
        if request.detail.is_some() && kept.detailed < detailed {
            kept.detailed += 1;
            let body = request
                .detail
                .as_ref()
                .and_then(|d| d.body.as_ref())
                .map_or(0, String::len);
            self.body_chars += body;
            self.listed_ids
                .insert(request.id.clone(), self.recording.requests.len());
        } else {
            request.detail = None;
            totals.requests_without_detail += 1;
        }
        self.recording.requests.push(request);
    }

    /// The body of a finished request, which the extension sends after it.
    fn response_body(&mut self, params: &Value) {
        self.recording.bodies_recorded = true;
        let Some(id) = params["requestId"].as_str() else {
            return;
        };
        let room = MAX_BODIES.saturating_sub(self.body_chars);
        let body = match (params["body"].as_str(), params["omitted"].as_str()) {
            (Some(text), _) => {
                let base64 = params["base64Encoded"].as_bool().unwrap_or(false);
                // A cut image is no image.
                if base64 && text.len() > MAX_BODY {
                    return self
                        .set_response_body(id, ResponseBody::Omitted("image too large to show".into()));
                }
                let (text, cut) = clipped(text, MAX_BODY);
                // The extension sends only the first part of a long body.
                let cut = cut || params["truncated"].as_bool().unwrap_or(false);
                // What the report keeps counts, and a body it has already
                // kept is written once (see har::BodyTable).
                if text.len() > room && !self.body_hashes.contains(&body_hash(&text)) {
                    ResponseBody::Omitted(format!(
                        "the report keeps {} MiB of bodies in all, and this one came after they were used up",
                        MAX_BODIES >> 20
                    ))
                } else {
                    ResponseBody::Kept {
                        text,
                        base64,
                        mime: short_text(&params["mimeType"]),
                        cut,
                        size: params["size"].as_u64(),
                    }
                }
            }
            (None, Some(reason)) => ResponseBody::Omitted(truncate(reason, MAX_NAME)),
            (None, None) => ResponseBody::Omitted("not sent".into()),
        };
        self.set_response_body(id, body);
    }

    fn set_response_body(&mut self, id: &str, body: ResponseBody) {
        let size = match &body {
            ResponseBody::Kept { text, size, .. } => {
                if self.body_hashes.insert(body_hash(text)) {
                    self.body_chars += text.len();
                }
                *size
            }
            ResponseBody::Omitted(_) => None,
        };
        let request = match self.open.get_mut(id) {
            Some((_, request)) => Some(request),
            None => self
                .listed_ids
                .get(id)
                .and_then(|&index| self.recording.requests.get_mut(index)),
        };
        let Some(request) = request else {
            return;
        };
        if request.resource_size.is_none() {
            request.resource_size = size;
        }
        if let Some(detail) = &mut request.detail {
            detail.response_body = Some(body);
        }
    }

    /// A log or event the page added itself: the message or name, then its
    /// data as JSON, as they were redacted. No format specifiers are read.
    fn custom(&mut self, at: Millis, params: &Value) {
        let text = params["args"][0]["value"].as_str().unwrap_or_default();
        let text = &truncate(text, MAX_CUSTOM_NAME);
        let data = params["args"][1]["value"].as_str().unwrap_or_default();
        if params["stepcast"]["custom"] == "event" && self.listed.events < LISTED_EVENTS {
            self.listed.events += 1;
            self.recording.timeline.push(Entry::Event {
                at,
                name: text.clone(),
                data: truncate(data, MAX_TEXT),
                target: Target::of(params),
            });
        }
        let message = [text.as_str(), data]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let extra = Extra {
            // Shown as the row's tag in the console.
            kind: "Custom".into(),
            target: Target::of(params),
            ..Extra::default()
        };
        self.console(at, ConsoleLevel::Log, ConsoleSource::Custom, message, extra);
    }

    fn group_changed(&mut self, at: Millis) {
        // As many as there are messages listed; past that the depth stays.
        if self.group_changes.len() < 2 * LISTED_CONSOLE {
            self.group_changes.push((at, self.group_depth));
        }
    }

    fn console(
        &mut self,
        at: Millis,
        level: ConsoleLevel,
        source: ConsoleSource,
        mut text: String,
        extra: Extra,
    ) {
        let rec = &mut self.recording;
        // Another extension's script logged it into the page (a password
        // manager, an assistant): not the page's, as their requests are not.
        let from_extension = |url: &str| {
            url.get(..19)
                .is_some_and(|s| s.eq_ignore_ascii_case("chrome-extension://"))
        };
        if extra
            .location
            .as_ref()
            .is_some_and(|(url, ..)| from_extension(url))
            || extra
                .stack
                .first()
                .is_some_and(|frame| from_extension(&frame.url))
        {
            rec.totals.console_from_extensions += 1;
            return;
        }
        let problem = is_problem(level, source);
        rec.totals.console += 1;
        rec.totals.console_errors += usize::from(problem);
        let listed = if problem {
            &mut self.listed.console_errors
        } else {
            &mut self.listed.other_console
        };
        if *listed == LISTED_CONSOLE {
            return;
        }
        *listed += 1;
        if problem {
            rec.timeline.push(Entry::ConsoleError {
                at,
                index: rec.console.len(),
            });
        }
        let cut = cut(&mut text, MAX_TEXT);
        rec.console.push(ConsoleMessage {
            at,
            level,
            source,
            text,
            cut,
            kind: extra.kind,
            args: extra.args,
            stack: extra.stack,
            location: extra.location,
            depth: self.group_depth,
            request: extra.request,
            target: extra.target,
            tab: FIRST_TAB,
        });
    }

    /// `meta` is `None` when the session has no readable `meta.json`.
    pub fn finish(mut self, meta: Option<&SessionMeta>) -> Recording {
        // Requests that never finished are listed as they were, in the order they started.
        let mut open = std::mem::take(&mut self.open);
        for (_, id) in std::mem::take(&mut self.open_order) {
            if let Some((_, request)) = open.remove(&id) {
                self.settle(request);
            }
        }
        let rec = &mut self.recording;
        rec.requests.sort_by(|a, b| a.started_at.total_cmp(&b.started_at));
        rec.redactions = meta.map(|m| m.redactions);
        rec.unredacted |= meta.is_some_and(|m| !m.redacted);
        rec.shots_uncovered = meta.is_some_and(|m| m.shots_uncovered);
        rec.dropped = meta.map_or(0, |m| m.dropped);
        rec.child_events_dropped = meta.map_or(0, |m| m.child_events_dropped);
        rec.replay = meta.and_then(|m| m.replay.clone());
        for (index, request) in rec.requests.iter().enumerate() {
            if request.failed() {
                rec.timeline.push(Entry::FailedRequest {
                    at: request.failed_at(),
                    index,
                });
            }
        }
        order_custom_messages(rec, &mut self.group_changes);
        // Stable sort keeps screenshots after the step they follow when times tie.
        rec.timeline.sort_by(|a, b| a.at().total_cmp(&b.at()));
        fold_page_changes(&mut rec.timeline);
        place_late_screenshots(&mut rec.timeline);
        // A session cut short has no start or end record: use the events it has.
        rec.started_at = self.started.or(self.first_seen).unwrap_or_default();
        rec.ended_at = self.ended.or(self.last_seen).unwrap_or(rec.started_at);
        rec.final_url = self.page_url.take();
        self.recording
    }
}

/// Joins the recordings of the tabs a session followed into the first
/// tab's, `lead`: each tab's records were read by a builder of its own (see
/// `report::read_recording`), as a session of its own, so its page changes,
/// requests and screenshots are told apart as they would be in a session of
/// one tab. Its timeline entries, requests and console messages are merged
/// in time order with the first tab's, each keeping its own order, and
/// marked with their tab; its counts are added up. A session of one tab is
/// returned as it is.
pub fn merge_tabs(mut lead: Recording, tabs: Vec<(u32, Recording)>) -> Recording {
    if tabs.is_empty() {
        return lead;
    }
    let mut timeline: Vec<(u32, Entry)> = std::mem::take(&mut lead.timeline)
        .into_iter()
        .map(|entry| (FIRST_TAB, entry))
        .collect();
    let mut requests = std::mem::take(&mut lead.requests);
    let mut console = std::mem::take(&mut lead.console);
    for (number, mut rec) in tabs {
        // A tab joins on its way to its first page, before it has a title:
        // the title its switch steps saw names it, the last one.
        let seen_title = rec.timeline.iter().rev().find_map(|entry| match entry {
            Entry::Step {
                kind: StepKind::Switch,
                element,
                ..
            } if !element.name.is_empty() => Some(element.name.clone()),
            _ => None,
        });
        if let (Some(title), Some(tab)) = (seen_title, lead.tabs.iter_mut().find(|tab| tab.number == number))
            && tab.title.is_empty()
        {
            tab.title = title;
        }
        for request in &mut rec.requests {
            request.tab = number;
        }
        for message in &mut rec.console {
            message.tab = number;
        }
        // Each list is in order: merged, the indices the timeline holds move.
        let (merged_requests, request_at) = merge_by(requests, rec.requests, |r| r.started_at);
        let (merged_console, console_at) = merge_by(console, rec.console, |m| m.at);
        requests = merged_requests;
        console = merged_console;
        let renumber = |(tab, entry): (u32, Entry), theirs: bool| {
            let moved =
                |index: usize, at: &[usize], own: &[usize]| if theirs { at[index] } else { own[index] };
            let entry = match entry {
                Entry::ConsoleError { at, index } => Entry::ConsoleError {
                    at,
                    index: moved(index, &console_at.1, &console_at.0),
                },
                Entry::FailedRequest { at, index } => Entry::FailedRequest {
                    at,
                    index: moved(index, &request_at.1, &request_at.0),
                },
                other => other,
            };
            (tab, entry)
        };
        let ours: Vec<(u32, Entry)> = timeline.into_iter().map(|e| renumber(e, false)).collect();
        let theirs: Vec<(u32, Entry)> = rec
            .timeline
            .into_iter()
            .map(|e| renumber((number, e), true))
            .collect();
        timeline = merge_by(ours, theirs, |(_, entry)| entry.at()).0;
        let totals = &mut lead.totals;
        let more = rec.totals;
        totals.requests += more.requests;
        totals.failed_requests += more.failed_requests;
        totals.pending_requests += more.pending_requests;
        totals.requests_closed_early += more.requests_closed_early;
        totals.requests_without_detail += more.requests_without_detail;
        totals.console += more.console;
        totals.console_errors += more.console_errors;
        totals.console_from_extensions += more.console_from_extensions;
        totals.steps += more.steps;
        totals.notes += more.notes;
        totals.timeline_omitted += more.timeline_omitted;
        totals.navigations += more.navigations;
        totals.navigations_omitted += more.navigations_omitted;
        lead.ended_at = lead.ended_at.max(rec.ended_at);
        lead.bodies_recorded |= rec.bodies_recorded;
        lead.debugger_free.extend(rec.debugger_free);
        for skipped in rec.skipped_shots {
            match lead
                .skipped_shots
                .iter_mut()
                .find(|known| known.reason == skipped.reason)
            {
                Some(known) => known.count += skipped.count,
                None => lead.skipped_shots.push(skipped),
            }
        }
        lead.not_recorded.extend(rec.not_recorded);
        lead.not_recorded_omitted += rec.not_recorded_omitted;
        if let Some(tab) = lead.tabs.iter_mut().find(|tab| tab.number == number) {
            tab.final_url = rec.final_url;
            tab.replay = rec.replay;
            // A tab closed without a record of it (the host stopped first) ends where its records do.
            if tab.closed_at.is_none() && rec.end_reason.is_some() {
                tab.closed_at = Some(rec.ended_at);
            }
        }
    }
    lead.debugger_free.sort_by(|a, b| a.from.total_cmp(&b.from));
    lead.not_recorded.sort_by(|a, b| a.at.total_cmp(&b.at));
    if let Some(first) = lead.tabs.first_mut() {
        first.final_url.clone_from(&lead.final_url);
        first.replay.clone_from(&lead.replay);
    }
    lead.requests = requests;
    lead.console = console;
    (lead.entry_tabs, lead.timeline) = timeline.into_iter().unzip();
    lead
}

/// `a` and `b`, each in order of `at`, merged in that order, `a`'s first
/// where times tie; with where each of `a`'s and of `b`'s items went.
fn merge_by<T>(a: Vec<T>, b: Vec<T>, at: impl Fn(&T) -> Millis) -> (Vec<T>, (Vec<usize>, Vec<usize>)) {
    let mut merged = Vec::with_capacity(a.len() + b.len());
    let (mut to_a, mut to_b) = (Vec::with_capacity(a.len()), Vec::with_capacity(b.len()));
    let mut a = a.into_iter().peekable();
    let mut b = b.into_iter().peekable();
    loop {
        let take_a = match (a.peek(), b.peek()) {
            (Some(x), Some(y)) => at(x).total_cmp(&at(y)).is_le(),
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        if take_a {
            to_a.push(merged.len());
            merged.extend(a.next());
        } else {
            to_b.push(merged.len());
            merged.extend(b.next());
        }
    }
    (merged, (to_a, to_b))
}

fn wire_headers(detail: &mut RequestDetail, request: bool, wire: Headers) {
    if request {
        detail.wire_request_headers = Some(wire);
    } else {
        detail.wire_response_headers = Some(wire);
    }
}

fn body_hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// What a console message has beside its text.
#[derive(Default)]
struct Extra {
    kind: String,
    args: Vec<Value>,
    stack: Vec<StackFrame>,
    location: Option<(String, u64, u64)>,
    /// The request a browser message is about (a failed load).
    request: Option<String>,
    target: Option<Target>,
}

/// What a response (or a redirect) says of a request.
fn respond(request: &mut Request, response: &Value) {
    request.status = status(response);
    request.status_text = short_text(&response["statusText"]);
    request.mime_type = short_text(&response["mimeType"]);
    // A memory cache answer is told by an event of its own, not the response.
    request.served_from = served_from(response).or(request.served_from);
    request.protocol = short_text(&response["protocol"]);
    if let Some(ip) = response["remoteIPAddress"].as_str().filter(|ip| !ip.is_empty()) {
        let ip = if ip.contains(':') && !ip.starts_with('[') {
            format!("[{ip}]")
        } else {
            ip.to_string()
        };
        request.remote_address = match response["remotePort"].as_u64() {
            Some(port) => truncate(&format!("{ip}:{port}"), MAX_NAME),
            None => truncate(&ip, MAX_NAME),
        };
    }
    if let Some(timing) = detail::ResponseTiming::read(&response["timing"]) {
        request.timing.response = Some(timing);
    }
    if let Some(size) = response["encodedDataLength"].as_f64().filter(|n| *n >= 0.0) {
        request.transfer_size = Some(size as u64);
    }
    if let Some(detail) = &mut request.detail {
        detail.response_headers = headers(&response["headers"]);
        // Chrome's request headers as sent on the wire, when it gives them:
        // fuller than the ones the page asked for.
        let sent = headers(&response["requestHeaders"]);
        if !sent.is_empty() && sent.list.len() >= detail.request_headers.list.len() {
            detail.request_headers = sent;
        }
    }
}

/// What [`Request::served_from`] says of `Network.requestServedFromCache`,
/// which Chrome sends for its memory cache only.
const MEMORY_CACHE: &str = "memory cache";

/// How long before a page-change step the page change it stands for may
/// have been reported: a page back from the back/forward cache is shown,
/// and so timed, a moment after Chrome reports it.
const PAGE_CHANGE_SLACK_MS: Millis = 1000.0;

/// Addresses a page-change step keeps of the pages it passed on its way.
pub const MAX_VIA: usize = 10;

/// Puts the page's own entries among the console messages where they were
/// posted: they are read about a second later (extension/content/custom-log.js),
/// so they arrive after what was logged meanwhile. The other messages keep
/// their order, and the timeline's indexes follow. Each entry is nested as deep
/// as the groups open when it was posted (`group_changes`), also as the first
/// or last thing in a group.
fn order_custom_messages(rec: &mut Recording, group_changes: &mut [(Millis, usize)]) {
    if !rec.console.iter().any(|m| m.source == ConsoleSource::Custom) {
        return;
    }
    let (mut custom, others): (Vec<_>, Vec<_>) = std::mem::take(&mut rec.console)
        .into_iter()
        .enumerate()
        .partition(|(_, m)| m.source == ConsoleSource::Custom);
    custom.sort_by(|a, b| a.1.at.total_cmp(&b.1.at));
    let mut custom = custom.into_iter().peekable();
    let mut moved_to = vec![0; custom.len() + others.len()];
    for (was, message) in others {
        while let Some((custom_was, earlier)) = custom.next_if(|(_, c)| c.at < message.at) {
            moved_to[custom_was] = rec.console.len();
            rec.console.push(earlier);
        }
        moved_to[was] = rec.console.len();
        rec.console.push(message);
    }
    for (was, message) in custom {
        moved_to[was] = rec.console.len();
        rec.console.push(message);
    }
    for entry in &mut rec.timeline {
        if let Entry::ConsoleError { index, .. } = entry {
            *index = moved_to[*index];
        }
    }
    group_changes.sort_by(|a, b| a.0.total_cmp(&b.0));
    for message in &mut rec.console {
        if message.source == ConsoleSource::Custom {
            let before = group_changes.partition_point(|(at, _)| *at <= message.at);
            message.depth = before.checked_sub(1).map_or(0, |i| group_changes[i].1);
        }
    }
}

/// Takes out the page-change rows a page-change step stands for, and keeps
/// the addresses they passed on the step (`via`): the rows reported from
/// the step until its screenshot was taken (redirects while it waited,
/// which the step names the end of), or, without a screenshot, until the
/// next step or note; and a row that ended at the step's own address
/// reported just before it (a page back from the back/forward cache, or a
/// redirect chain, is reported by Chrome a moment before the page says so). A step or note in between
/// ends its reach either way. `timeline` is in time order.
fn fold_page_changes(timeline: &mut Vec<Entry>) {
    let is_step = |entry: &Entry| matches!(entry, Entry::Step { .. } | Entry::Note { .. });
    let mut folded = vec![false; timeline.len()];
    let mut passed: Vec<(usize, Vec<String>)> = Vec::new();
    for (i, entry) in timeline.iter().enumerate() {
        let Entry::Step {
            at,
            kind: StepKind::Navigate,
            url: step_url,
            ..
        } = entry
        else {
            continue;
        };
        // Chrome names a new document without its #hash; the page with it.
        let own = |url: &str| url == step_url || url == without_hash(step_url);
        let mut via: Vec<String> = Vec::new();
        for j in (0..i).rev() {
            let before = &timeline[j];
            if is_step(before) || before.at() < at - PAGE_CHANGE_SLACK_MS {
                break;
            }
            if let Entry::Navigation { url, first, .. } = before
                && own(url)
            {
                folded[j] = true;
                // A redirect chain that ended here: the pages it passed come first.
                via.splice(0..0, first.iter().cloned());
            }
        }
        for (j, after) in timeline.iter().enumerate().skip(i + 1) {
            match after {
                _ if is_step(after) => break,
                Entry::Screenshot { wait: Some(wait), .. } if wait.step == *at => break,
                Entry::Navigation { url, first, .. } => {
                    folded[j] = true;
                    via.extend(first.iter().cloned());
                    via.push(url.clone());
                }
                _ => {}
            }
        }
        via.dedup();
        via.retain(|url| !own(url));
        via.truncate(MAX_VIA);
        if !via.is_empty() {
            passed.push((i, via));
        }
    }
    for (i, addresses) in passed {
        if let Entry::Step { via, .. } = &mut timeline[i] {
            *via = addresses;
        }
    }
    let mut index = 0;
    timeline.retain(|_| {
        index += 1;
        !folded[index - 1]
    });
}

/// `url` without its #hash.
fn without_hash(url: &str) -> &str {
    url.split_once('#').map_or(url, |(before, _)| before)
}

/// Moves each step's screenshot that was taken after a later step back to
/// just before that step, so it follows the step whose result it shows. The
/// later step coming first is what made the extension take it then (a
/// `next-step` wait), but by time it would sort after that step, and read as
/// that step's. `timeline` is in time order; a screenshot keeps its time.
fn place_late_screenshots(timeline: &mut [Entry]) {
    for i in 0..timeline.len() {
        let Entry::Screenshot { wait: Some(wait), .. } = &timeline[i] else {
            continue;
        };
        // The first step after the screenshot's own, among the entries
        // between the two; a step at the same time is not a later one.
        let mut later_step = None;
        for j in (0..i).rev() {
            let entry = &timeline[j];
            if entry.at() <= wait.step {
                break;
            }
            if matches!(entry, Entry::Step { .. }) {
                later_step = Some(j);
            }
        }
        if let Some(j) = later_step {
            timeline[j..=i].rotate_right(1);
        }
    }
}

/// Whether a page change is the tab's own.
enum Frame {
    Top,
    /// Before the top frame is known: a change on the page's own origin.
    MaybeTop,
    Other,
}

fn record_time(record: &Record) -> Millis {
    match record {
        Record::SessionStart { t, .. }
        | Record::Cdp { t, .. }
        | Record::Step { t, .. }
        | Record::Mark { t, .. }
        | Record::Details { t, .. }
        | Record::Shot { t, .. }
        | Record::SessionEnd { t, .. }
        | Record::Video { t, .. }
        | Record::VideoEnd { t, .. }
        | Record::CaptureMode { t, .. }
        | Record::ShotSkipped { t, .. }
        | Record::Environment { t, .. }
        | Record::TabOpen { t, .. }
        | Record::TabClose { t, .. }
        | Record::TabSkipped { t, .. } => *t,
        // Not a moment of its own.
        Record::InTab { .. } => Millis::NAN,
    }
}

fn clip_element(element: &Element) -> Element {
    let clip = |text: &str| truncate(text, MAX_NAME);
    Element {
        tag: clip(&element.tag),
        role: clip(&element.role),
        name: clip(&element.name),
        testid: clip(&element.testid),
        testid_attr: clip(&element.testid_attr),
        id: clip(&element.id),
        input_type: clip(&element.input_type),
        placeholder: clip(&element.placeholder),
        ordinal: element.ordinal,
    }
}

/// `https://a.test:8080` of `https://a.test:8080/x?y`; `None` for an address
/// without a host, such as `about:blank` or `data:`.
pub(super) fn origin(url: &str) -> Option<&str> {
    let (scheme, rest) = url.split_once("://")?;
    let host = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    (!scheme.is_empty() && host > 0).then(|| &url[..scheme.len() + 3 + host])
}

fn served_from(response: &Value) -> Option<&'static str> {
    let flag = |name: &str| response[name].as_bool().unwrap_or(false);
    if flag("fromServiceWorker") {
        Some("service worker")
    } else if flag("fromPrefetchCache") {
        Some("prefetch cache")
    } else if flag("fromDiskCache") {
        Some("disk cache")
    } else if flag("fromEarlyHints") {
        Some("early hints")
    } else {
        None
    }
}

fn status(response: &Value) -> Option<u16> {
    response["status"].as_u64().and_then(|s| u16::try_from(s).ok())
}

/// `net::ERR_BLOCKED_BY_CLIENT (inspector)`, `net::ERR_FAILED (CORS: MissingAllowOriginHeader)`.
fn failure_text(params: &Value) -> String {
    let error = params["errorText"]
        .as_str()
        .filter(|e| !e.is_empty())
        .unwrap_or("failed");
    let reason = params["blockedReason"].as_str().map(str::to_string).or_else(|| {
        params["corsErrorStatus"]["corsError"]
            .as_str()
            .map(|cors| format!("CORS: {cors}"))
    });
    match reason {
        Some(reason) => format!("{error} ({reason})"),
        None => error.to_string(),
    }
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

/// The first `max` characters of `text` as a new string, and whether it was
/// cut: copies only what is kept.
fn clipped(text: &str, max: usize) -> (String, bool) {
    match clip(text, max) {
        Cow::Borrowed(whole) => (whole.to_string(), false),
        Cow::Owned(start) => (start, true),
    }
}

fn short_text(value: &Value) -> String {
    truncate(value.as_str().unwrap_or_default(), MAX_NAME)
}

/// A header map as a list of (name, value) in recorded order, cut to the limits.
fn headers(headers: &Value) -> Headers {
    let Some(map) = headers.as_object() else {
        return Headers::default();
    };
    // Chrome joins a header sent more than once (Set-Cookie) with newlines:
    // each is listed on its own, as it was sent.
    let mut list = Vec::new();
    let mut omitted = 0;
    for (name, value) in map {
        let text = match value.as_str() {
            Some(text) => Cow::Borrowed(text),
            None => Cow::Owned(value.to_string()),
        };
        for line in text.split('\n') {
            if list.len() == MAX_HEADERS {
                omitted += 1;
                continue;
            }
            list.push((truncate(name, MAX_NAME), truncate(line, MAX_HEADER_VALUE)));
        }
    }
    Headers { list, omitted }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    pub(crate) fn cdp(t: Millis, method: &str, params: Value) -> Record {
        Record::Cdp {
            t,
            method: method.into(),
            params,
        }
    }

    fn sent(t: Millis, id: &str, url: &str) -> Record {
        cdp(
            t,
            "Network.requestWillBeSent",
            json!({"requestId": id, "type": "Fetch", "request": {"method": "GET", "url": url}}),
        )
    }

    fn start(url: &str) -> Record {
        Record::SessionStart {
            t: 0.0,
            url: url.into(),
            title: String::new(),
            redacted: true,
        }
    }

    fn build(records: &[Record]) -> Recording {
        Recording::from_records(records, Some(&SessionMeta::default()))
    }

    #[test]
    fn requests_and_console_messages_say_which_frame_or_worker_they_came_from() {
        let worker = json!({"type": "worker", "origin": "http://127.0.0.1:4100"});
        let frame = json!({"type": "iframe", "origin": "http://127.0.0.1:4200"});
        let records = [
            start("http://127.0.0.1:4100/"),
            sent(1.0, "top", "http://127.0.0.1:4100/api"),
            cdp(
                2.0,
                "Network.requestWillBeSent",
                json!({"requestId": "w.1", "type": "Fetch",
                "request": {"method": "GET", "url": "http://127.0.0.1:4100/from-worker"},
                "stepcastTarget": worker}),
            ),
            // A frame on another site: its document is asked for through
            // the page's session, and answered through the frame's own.
            cdp(
                3.0,
                "Network.requestWillBeSent",
                json!({"requestId": "doc", "type": "Document",
                "request": {"method": "GET", "url": "http://127.0.0.1:4200/frame.html"}}),
            ),
            cdp(
                4.0,
                "Network.responseReceived",
                json!({"requestId": "doc", "type": "Document",
                "response": {"status": 200, "headers": {}}, "stepcastTarget": frame}),
            ),
            cdp(
                5.0,
                "Network.loadingFinished",
                json!({"requestId": "doc", "stepcastTarget": frame}),
            ),
            cdp(
                5.0,
                "Network.loadingFinished",
                json!({"requestId": "w.1", "stepcastTarget": worker}),
            ),
            cdp(5.0, "Network.loadingFinished", json!({"requestId": "top"})),
            cdp(
                6.0,
                "Runtime.consoleAPICalled",
                json!({"type": "log",
                "args": [{"type": "string", "value": "from the frame"}], "stepcastTarget": frame}),
            ),
            cdp(
                7.0,
                "Runtime.exceptionThrown",
                json!({"exceptionDetails": {"text": "Uncaught boom"},
                "stepcastTarget": {"type": "service_worker", "origin": "http://127.0.0.1:4100"}}),
            ),
            cdp(
                8.0,
                "Log.entryAdded",
                json!({"entry": {"source": "javascript", "level": "warning",
                "text": "odd"}, "stepcastTarget": {"type": "shared_worker"}}),
            ),
            cdp(
                9.0,
                "Runtime.consoleAPICalled",
                json!({"type": "log",
                "args": [{"type": "string", "value": "from the page"}]}),
            ),
        ];
        let rec = build(&records);
        let by_url = |url: &str| rec.requests.iter().find(|r| r.url.ends_with(url)).unwrap();
        assert_eq!(by_url("/api").target, None);
        let target = |kind: &str, origin: &str| {
            Some(Target {
                kind: kind.into(),
                origin: origin.into(),
            })
        };
        assert_eq!(
            by_url("/from-worker").target,
            target("worker", "http://127.0.0.1:4100")
        );
        assert_eq!(
            by_url("/frame.html").target,
            target("iframe", "http://127.0.0.1:4200")
        );
        let targets: Vec<_> = rec.console.iter().map(|m| m.target.clone()).collect();
        assert_eq!(
            targets,
            [
                target("iframe", "http://127.0.0.1:4200"),
                target("service_worker", "http://127.0.0.1:4100"),
                target("shared_worker", ""),
                None,
            ]
        );
        let described: Vec<_> = targets.iter().flatten().map(Target::describe).collect();
        assert_eq!(
            described,
            [
                "frame on http://127.0.0.1:4200",
                "service worker on http://127.0.0.1:4100",
                "shared worker",
            ]
        );
    }

    #[test]
    fn frames_and_workers_not_recorded_are_listed_once_each() {
        let missing = |t: Millis, origin: &str| {
            cdp(
                t,
                "Target.notRecorded",
                json!({"reason": "Chrome did not let the debugger in",
                "stepcastTarget": {"type": "iframe", "origin": origin}}),
            )
        };
        let mut records = vec![
            start("https://a.test/"),
            cdp(
                1.0,
                "Target.notRecorded",
                json!({"reason": "this Chrome cannot debug them"}),
            ),
            missing(2.0, "https://pay.test"),
            missing(3.0, "https://pay.test"),
        ];
        for n in 0..MAX_NOT_RECORDED + 3 {
            records.push(missing(4.0 + n as f64, &format!("https://ad{n}.test")));
        }
        let rec = build(&records);
        assert_eq!(rec.not_recorded.len(), MAX_NOT_RECORDED);
        assert_eq!(rec.not_recorded_omitted, 5);
        assert_eq!(
            rec.not_recorded[0],
            NotRecorded {
                at: 1.0,
                target: None,
                reason: "this Chrome cannot debug them".into(),
                count: 1
            }
        );
        assert_eq!(rec.not_recorded[1].count, 2);
        assert_eq!(
            rec.not_recorded[1].target.as_ref().unwrap().describe(),
            "frame on https://pay.test"
        );
    }

    fn sample() -> Vec<Record> {
        vec![
            Record::SessionStart {
                t: 1000.0,
                url: "https://app.test/".into(),
                title: "App".into(),
                redacted: true,
            },
            cdp(
                1100.0,
                "Network.requestWillBeSent",
                json!({"requestId": "1", "type": "Fetch", "request": {"method": "POST", "url": "https://app.test/login", "headers": {"Accept": "*/*"}}}),
            ),
            cdp(
                1150.0,
                "Network.responseReceived",
                json!({"requestId": "1", "response": {"status": 500, "mimeType": "application/json", "headers": {}}}),
            ),
            cdp(1160.0, "Network.loadingFinished", json!({"requestId": "1"})),
            Record::Step {
                t: 1200.0,
                kind: StepKind::Click,
                element: Element::default(),
                url: "https://app.test/".into(),
                value: None,
                navigation: None,
                source: None,
            },
            cdp(
                1250.0,
                "Runtime.consoleAPICalled",
                json!({"type": "error", "args": [{"type": "string", "value": "boom"}, {"type": "number", "value": 2}]}),
            ),
            Record::SessionEnd {
                t: 3000.0,
                reason: "stopped".into(),
            },
        ]
    }

    fn kinds(rec: &Recording) -> Vec<&'static str> {
        rec.timeline.iter().map(kind_of).collect()
    }

    fn navigation_urls(rec: &Recording) -> Vec<&str> {
        rec.timeline
            .iter()
            .filter_map(|e| match e {
                Entry::Navigation { url, .. } => Some(url.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn joins_network_events_into_requests() {
        let rec = build(&sample());
        assert_eq!(rec.requests.len(), 1);
        let req = &rec.requests[0];
        assert_eq!(req.status, Some(500));
        assert_eq!(req.duration(), Some(60.0));
        assert!(req.failed());
        assert_eq!(rec.failed_requests(), 1);
        let detail = req.detail.as_ref().expect("headers are kept");
        assert_eq!(detail.request_headers.list, [("Accept".into(), "*/*".into())]);
    }

    #[test]
    fn timeline_is_ordered_and_includes_problems() {
        let rec = build(&sample());
        assert_eq!(kinds(&rec), ["failed", "step", "error"]);
        assert_eq!(
            rec.timeline[0].at(),
            1150.0,
            "placed when the error status arrived"
        );
        assert_eq!(rec.console[0].text, "boom 2");
        assert_eq!(rec.duration(), 2000.0);
        assert_eq!(rec.steps(), 1);
        assert_eq!(rec.console_errors(), 1);
    }

    #[test]
    fn failures_are_placed_when_they_happen() {
        let records = vec![
            sent(1.0, "1", "https://a.test/slow"),
            Record::Step {
                t: 5.0,
                kind: StepKind::Click,
                element: Element::default(),
                url: String::new(),
                value: None,
                navigation: None,
                source: None,
            },
            cdp(
                9.0,
                "Network.loadingFailed",
                json!({"requestId": "1", "errorText": "net::ERR_TIMED_OUT"}),
            ),
        ];
        let rec = build(&records);
        assert_eq!(kinds(&rec), ["step", "failed"]);
        assert_eq!(rec.timeline[1].at(), 9.0);
    }

    #[test]
    fn redirects_become_separate_hops() {
        let records = vec![
            sent(1.0, "7", "https://a.test/old"),
            cdp(
                2.0,
                "Network.requestWillBeSent",
                json!({"requestId": "7", "request": {"method": "GET", "url": "https://a.test/new"},
                    "redirectResponse": {"status": 301, "headers": {"Location": "/new"}}}),
            ),
            cdp(
                3.0,
                "Network.responseReceived",
                json!({"requestId": "7", "response": {"status": 404, "headers": {}}}),
            ),
        ];
        let rec = build(&records);
        assert_eq!(rec.requests.len(), 2);
        assert_eq!(rec.requests[0].status, Some(301));
        assert_eq!(rec.requests[0].finished_at, Some(2.0));
        let location = &rec.requests[0].detail.as_ref().unwrap().response_headers.list;
        assert_eq!(location, &[("Location".to_string(), "/new".to_string())]);
        assert!(!rec.requests[0].failed());
        assert_eq!(rec.requests[1].url, "https://a.test/new");
        assert_eq!(rec.requests[1].status, Some(404));
        assert_eq!(rec.failed_requests(), 1);
    }

    #[test]
    fn a_request_announced_twice_is_listed_once() {
        let records = vec![
            sent(1.0, "3", "https://a.test/doc"),
            sent(2.0, "3", "https://a.test/doc"),
            cdp(
                3.0,
                "Network.responseReceived",
                json!({"requestId": "3", "response": {"status": 200}}),
            ),
        ];
        let rec = build(&records);
        assert_eq!(rec.requests.len(), 1);
        assert_eq!(rec.requests[0].started_at, 1.0);
        assert_eq!(rec.requests[0].status, Some(200));
    }

    #[test]
    fn requests_are_listed_in_the_order_they_started() {
        let records = vec![
            sent(1.0, "slow", "https://a.test/slow"),
            sent(2.0, "fast", "https://a.test/fast"),
            cdp(3.0, "Network.loadingFinished", json!({"requestId": "fast"})),
            cdp(4.0, "Network.loadingFinished", json!({"requestId": "slow"})),
            sent(5.0, "never", "https://a.test/never"),
        ];
        let urls: Vec<_> = build(&records).requests.into_iter().map(|r| r.url).collect();
        assert_eq!(
            urls,
            [
                "https://a.test/slow",
                "https://a.test/fast",
                "https://a.test/never"
            ]
        );
    }

    #[test]
    fn cancelled_requests_are_not_failures() {
        let records = vec![
            sent(1.0, "1", "https://a.test/img.png"),
            cdp(
                2.0,
                "Network.loadingFailed",
                json!({"requestId": "1", "errorText": "net::ERR_ABORTED", "canceled": true}),
            ),
        ];
        let rec = build(&records);
        assert!(rec.requests[0].canceled);
        assert!(!rec.requests[0].failed());
        assert!(rec.timeline.is_empty());
    }

    #[test]
    fn failure_text_includes_the_reason() {
        let records = vec![
            sent(1.0, "1", "https://ads.test/"),
            cdp(
                2.0,
                "Network.loadingFailed",
                json!({"requestId": "1", "errorText": "net::ERR_BLOCKED_BY_CLIENT", "blockedReason": "inspector"}),
            ),
            sent(3.0, "2", "https://api.test/"),
            cdp(
                4.0,
                "Network.loadingFailed",
                json!({"requestId": "2", "errorText": "net::ERR_FAILED",
                    "corsErrorStatus": {"corsError": "MissingAllowOriginHeader", "failedParameter": ""}}),
            ),
        ];
        let rec = build(&records);
        assert_eq!(
            rec.requests[0].failure.as_deref(),
            Some("net::ERR_BLOCKED_BY_CLIENT (inspector)")
        );
        assert_eq!(
            rec.requests[1].failure.as_deref(),
            Some("net::ERR_FAILED (CORS: MissingAllowOriginHeader)")
        );
    }

    #[test]
    fn events_for_unknown_requests_are_ignored() {
        let records = vec![
            cdp(1.0, "Network.loadingFinished", json!({"requestId": "nope"})),
            cdp(2.0, "Network.responseReceived", json!({"requestId": 5})),
        ];
        assert!(build(&records).requests.is_empty());
    }

    #[test]
    fn network_log_entries_are_not_counted_twice() {
        let records = vec![
            cdp(
                1.0,
                "Log.entryAdded",
                json!({"entry": {"source": "network", "level": "error", "url": "https://a.test/x",
                    "text": "Failed to load resource: the server responded with a status of 404 ()"}}),
            ),
            cdp(
                2.0,
                "Log.entryAdded",
                json!({"entry": {"source": "security", "level": "error", "text": "Mixed content"}}),
            ),
        ];
        let rec = build(&records);
        assert_eq!(rec.console.len(), 2);
        assert_eq!(rec.console[0].source, ConsoleSource::Network);
        assert!(rec.console[0].text.ends_with("(https://a.test/x)"));
        assert_eq!(rec.console_errors(), 1);
        assert_eq!(kinds(&rec), ["error"]);
        assert!(matches!(rec.timeline[0], Entry::ConsoleError { index: 1, .. }));
    }

    fn within(t: Millis, frame: &str, url: &str) -> Record {
        cdp(
            t,
            "Page.navigatedWithinDocument",
            json!({"frameId": frame, "url": url}),
        )
    }

    fn top(t: Millis, frame: &str, url: &str) -> Record {
        cdp(
            t,
            "Page.frameNavigated",
            json!({"frame": {"id": frame, "url": url}}),
        )
    }

    fn note(t: Millis) -> Record {
        Record::Mark { t, text: "n".into() }
    }

    /// Each page-change row as (first page, last page, how many).
    fn navigation_rows(rec: &Recording) -> Vec<(&str, &str, usize)> {
        rec.timeline
            .iter()
            .filter_map(|e| match e {
                Entry::Navigation {
                    url, count, first, ..
                } => Some((first.as_deref().unwrap_or(url), url.as_str(), *count)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn only_main_frame_navigations_are_shown() {
        let records = vec![
            top(1.0, "1", "https://a.test/"),
            cdp(
                2.0,
                "Page.frameNavigated",
                json!({"frame": {"id": "2", "parentId": "1", "url": "https://ads.test/"}}),
            ),
            note(2.5),
            within(3.0, "1", "https://a.test/#/b"),
        ];
        assert_eq!(
            navigation_urls(&build(&records)),
            ["https://a.test/", "https://a.test/#/b"]
        );
    }

    #[test]
    fn page_changes_in_a_row_share_one_row() {
        let records = vec![
            top(1.0, "top", "https://a.test/"),
            within(2.0, "top", "https://a.test/#/a"),
            within(3.0, "top", "https://a.test/#/b"),
            note(4.0),
            within(5.0, "top", "https://a.test/#/c"),
        ];
        let rec = build(&records);
        assert_eq!(
            navigation_rows(&rec),
            [
                ("https://a.test/", "https://a.test/#/b", 3),
                ("https://a.test/#/c", "https://a.test/#/c", 1)
            ]
        );
        assert_eq!(rec.timeline[0].at(), 1.0, "placed at the first of them");
        assert_eq!(rec.totals.navigations, 4);
    }

    #[test]
    fn a_flood_of_page_changes_leaves_the_steps_alone() {
        // A scroll spy changes the address on every scroll, then the steps
        // that matter happen (the reviewer's s-navflood session).
        let mut records = vec![
            start("https://docs.test/guide"),
            top(1.0, "TOP", "https://docs.test/guide"),
        ];
        for i in 0..6_000 {
            records.push(within(
                2.0 + f64::from(i),
                "TOP",
                &format!("https://docs.test/guide#s{}", i % 40),
            ));
        }
        for i in 0..5 {
            records.push(Record::Step {
                t: 10_000.0 + f64::from(i),
                kind: StepKind::Click,
                element: Element::default(),
                url: "https://docs.test/guide".into(),
                value: None,
                navigation: None,
                source: None,
            });
        }
        records.push(note(20_000.0));
        let rec = build(&records);
        assert_eq!(
            kinds(&rec),
            ["nav", "step", "step", "step", "step", "step", "note"]
        );
        assert_eq!(
            navigation_rows(&rec),
            [("https://docs.test/guide", "https://docs.test/guide#s39", 6_001)]
        );
        assert_eq!(rec.totals.timeline_omitted, 0);
        assert_eq!(rec.totals.navigations_omitted, 0);
    }

    #[test]
    fn page_changes_have_a_budget_of_their_own() {
        // Every page change apart from the next: each takes a row.
        let mut builder = RecordingBuilder::default();
        builder.add(&top(0.0, "top", "https://a.test/"));
        let extra = 3;
        for i in 0..LISTED_NAVIGATIONS + extra {
            let t = 1.0 + i as f64;
            builder.add(&note(t));
            builder.add(&within(t, "top", &format!("https://a.test/#{i}")));
        }
        let rec = builder.finish(None);
        let k = kinds(&rec);
        assert_eq!(
            k.iter().filter(|k| **k == "note").count(),
            LISTED_NAVIGATIONS + extra,
            "every note is listed"
        );
        assert_eq!(k.iter().filter(|k| **k == "nav").count(), LISTED_NAVIGATIONS);
        assert_eq!(rec.totals.navigations_omitted, extra + 1);
        assert_eq!(rec.totals.timeline_omitted, 0);
    }

    #[test]
    fn route_changes_inside_frames_are_not_navigations() {
        let records = vec![
            start("https://a.test/"),
            // Recording started mid-page: the top frame is not known yet.
            within(1.0, "top", "https://a.test/#/a"),
            top(2.0, "top", "https://a.test/"),
            within(3.0, "player", "https://video.test/#t=10"),
            within(4.0, "top", "https://a.test/#/b"),
        ];
        assert_eq!(
            navigation_rows(&build(&records)),
            [("https://a.test/#/a", "https://a.test/#/b", 3)]
        );
    }

    #[test]
    fn a_same_origin_frame_does_not_hide_the_tabs_page_changes() {
        // Recording started mid-page, and a frame of the same site changed
        // its address first (the reviewer's s-iframe session).
        let mut records = vec![
            start("https://docs.test/guide"),
            within(10.0, "IFRAME", "https://docs.test/help#/topic1"),
        ];
        for i in 0..3 {
            let t = 1000.0 * f64::from(i + 1);
            records.push(within(t, "TOP", &format!("https://docs.test/app/route{i}")));
            records.push(note(t + 5.0));
        }
        let guesses = navigation_urls(&build(&records)).len();
        assert_eq!(
            navigation_urls(&build(&records)),
            [
                "https://docs.test/help#/topic1",
                "https://docs.test/app/route0",
                "https://docs.test/app/route1",
                "https://docs.test/app/route2"
            ],
            "without a top-frame navigation, the frame cannot be told apart"
        );

        // Once a top-frame navigation names the top frame, the guess about
        // the other frame is taken back.
        records.push(top(5000.0, "TOP", "https://docs.test/app/route3"));
        records.push(within(6000.0, "IFRAME", "https://docs.test/help#/topic2"));
        let rec = build(&records);
        assert_eq!(
            navigation_urls(&rec),
            [
                "https://docs.test/app/route0",
                "https://docs.test/app/route1",
                "https://docs.test/app/route2",
                "https://docs.test/app/route3"
            ]
        );
        // One guess taken back, one top-frame navigation added.
        assert_eq!(rec.totals.navigations, guesses);
        assert_eq!(kinds(&rec).iter().filter(|k| **k == "note").count(), 3);
    }

    #[test]
    fn frames_of_a_page_recorded_mid_way_are_not_navigations() {
        // A single-page app recorded after it loaded: no top-frame navigation
        // ever names the top frame.
        let records = vec![
            start("https://App.test/inbox"),
            within(1.0, "player", "https://video.test/embed#t=10"),
            within(2.0, "top", "https://app.test/inbox/2"),
            note(2.5),
            within(4.0, "top", "https://app.test/inbox/3"),
            within(5.0, "blank", "about:blank#x"),
        ];
        assert_eq!(
            navigation_urls(&build(&records)),
            ["https://app.test/inbox/2", "https://app.test/inbox/3"]
        );
        assert!(
            navigation_urls(&build(&records[1..])).is_empty(),
            "no page to compare with"
        );
    }

    #[test]
    fn origins() {
        assert_eq!(origin("https://a.test:8080/x?y"), Some("https://a.test:8080"));
        assert_eq!(origin("https://a.test?y"), Some("https://a.test"));
        assert_eq!(origin("https://a.test"), Some("https://a.test"));
        assert_eq!(origin("about:blank"), None);
        assert_eq!(origin("file:///tmp/x"), None);
        assert_eq!(origin("://x"), None);
    }

    #[test]
    fn the_pages_own_entries_are_custom_and_named_events_are_listed() {
        let custom = |t: f64, custom: &str, args: Value| {
            cdp(
                t,
                "Runtime.consoleAPICalled",
                json!({"type": "log", "args": args, "stepcast": {"custom": custom}}),
            )
        };
        let string = |value: &str| json!({"type": "string", "value": value});
        let rec = build(&[
            custom(1.0, "log", json!([string("%s loaded"), string("{\"a\":1}")])),
            custom(2.0, "event", json!([string("checkout")])),
        ]);
        let messages: Vec<_> = rec
            .console
            .iter()
            .map(|m| (m.source, m.kind.as_str(), m.text.as_str()))
            .collect();
        // No format specifiers are read.
        assert_eq!(
            messages,
            [
                (ConsoleSource::Custom, "Custom", "%s loaded {\"a\":1}"),
                (ConsoleSource::Custom, "Custom", "checkout"),
            ]
        );
        let events: Vec<_> = rec
            .timeline
            .iter()
            .filter(|entry| matches!(entry, Entry::Event { .. }))
            .collect();
        assert_eq!(
            events,
            [&Entry::Event {
                at: 2.0,
                name: "checkout".into(),
                data: String::new(),
                target: None
            }]
        );
    }

    #[test]
    fn identical_steps_in_a_row_are_counted_on_the_first() {
        let on = |at: f64, kind: StepKind, ordinal: u64, input_type: &str, value: Option<&str>| Entry::Step {
            at,
            kind,
            element: Element {
                name: "Add".into(),
                input_type: input_type.into(),
                ordinal,
                ..Element::default()
            },
            value: value.map(Into::into),
            url: "https://a.test/".into(),
            navigation: None,
            source: None,
            via: Vec::new(),
        };
        let click = |at| on(at, StepKind::Click, 1, "", None);
        let note = |at| Entry::Note { at, text: "n".into() };
        let timeline = [
            click(1.0),
            Entry::ConsoleError { at: 2.0, index: 0 },
            click(3.0),
            click(4.0),
            note(5.0),
            click(6.0),
            // Too long after: a run of its own.
            click(20_000.0),
            click(29_000.0),
            click(38_000.0),
        ];
        assert_eq!(repeat_counts(&timeline), [3, 1, 0, 0, 1, 1, 3, 0, 0]);
        let twice = |kind, ordinal, input_type: &str, value: Option<&str>| {
            repeat_counts(&[
                on(1.0, kind, ordinal, input_type, value),
                on(2.0, kind, ordinal, input_type, value),
            ])
        };
        assert_eq!(twice(StepKind::Input, 1, "text", Some("mug")), [2, 0]);
        for value in ["[redacted]", "a long note…", "1 file(s)"] {
            assert_eq!(twice(StepKind::Input, 1, "text", Some(value)), [1, 1], "{value}");
        }
        assert_eq!(twice(StepKind::Click, 1, "checkbox", None), [1, 1]);
        assert_eq!(twice(StepKind::Click, 1, "radio", None), [1, 1]);
        // Not said which element it was.
        assert_eq!(twice(StepKind::Click, 0, "", None), [1, 1]);
        // Two elements that read the same.
        let rows = [click(1.0), on(2.0, StepKind::Click, 2, "", None)];
        assert_eq!(repeat_counts(&rows), [1, 1]);
    }

    #[test]
    fn the_pages_entries_read_late_are_listed_where_they_were_posted() {
        let log = |t: f64, kind: &str, text: &str| {
            cdp(
                t,
                "Runtime.consoleAPICalled",
                json!({"type": kind, "args": [{"type": "string", "value": text}]}),
            )
        };
        let custom = |t: f64, text: &str| {
            cdp(
                t,
                "Runtime.consoleAPICalled",
                json!({"type": "log", "stepcast": {"custom": "log"}, "args": [{"type": "string", "value": text}]}),
            )
        };
        let rec = build(&[
            log(10.0, "log", "a"),
            log(30.0, "error", "boom"),
            custom(20.0, "posted between"),
            custom(5.0, "posted first"),
            custom(90.0, "posted last"),
        ]);
        let texts: Vec<_> = rec.console.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(
            texts,
            ["posted first", "a", "posted between", "boom", "posted last"]
        );
        // The error's place in the timeline still names it.
        assert!(
            rec.timeline
                .iter()
                .any(|e| matches!(e, Entry::ConsoleError { index: 3, .. })),
            "{:?}",
            rec.timeline
        );
    }

    #[test]
    fn an_entry_read_late_stays_inside_the_console_group_it_was_posted_in() {
        let log = |t: f64, kind: &str, text: &str| {
            cdp(
                t,
                "Runtime.consoleAPICalled",
                json!({"type": kind, "args": [{"type": "string", "value": text}]}),
            )
        };
        let custom = |t: f64, text: &str| {
            cdp(
                t,
                "Runtime.consoleAPICalled",
                json!({"type": "log", "stepcast": {"custom": "log"}, "args": [{"type": "string", "value": text}]}),
            )
        };
        let rec = build(&[
            log(10.0, "startGroupCollapsed", "group"),
            log(20.0, "log", "a"),
            log(40.0, "log", "b"),
            log(50.0, "endGroup", ""),
            log(60.0, "log", "after"),
            // Read a second after they were posted, when the group had closed.
            custom(30.0, "inside"),
            custom(55.0, "outside"),
        ]);
        let nesting: Vec<_> = rec.console.iter().map(|m| (m.text.as_str(), m.depth)).collect();
        assert_eq!(
            nesting,
            [
                ("group", 0),
                ("a", 1),
                ("inside", 1),
                ("b", 1),
                ("outside", 0),
                ("after", 0),
            ]
        );
    }

    #[test]
    fn an_entry_that_is_last_or_alone_in_a_console_group_stays_inside_it() {
        let log = |t: f64, kind: &str, text: &str| {
            cdp(
                t,
                "Runtime.consoleAPICalled",
                json!({"type": kind, "args": [{"type": "string", "value": text}]}),
            )
        };
        let custom = |t: f64, text: &str| {
            cdp(
                t,
                "Runtime.consoleAPICalled",
                json!({"type": "log", "stepcast": {"custom": "log"}, "args": [{"type": "string", "value": text}]}),
            )
        };
        let rec = build(&[
            log(10.0, "startGroupCollapsed", "first"),
            log(20.0, "log", "a"),
            log(40.0, "endGroup", ""),
            log(50.0, "startGroupCollapsed", "second"),
            log(70.0, "endGroup", ""),
            log(80.0, "log", "after"),
            custom(30.0, "last of the first"),
            custom(60.0, "all of the second"),
        ]);
        let nesting: Vec<_> = rec.console.iter().map(|m| (m.text.as_str(), m.depth)).collect();
        assert_eq!(
            nesting,
            [
                ("first", 0),
                ("a", 1),
                ("last of the first", 1),
                ("second", 0),
                ("all of the second", 1),
                ("after", 0),
            ]
        );
    }

    #[test]
    fn headers_sent_twice_are_listed_twice() {
        let rec = build(&[
            sent(1.0, "1", "https://a.test/"),
            cdp(
                2.0,
                "Network.responseReceived",
                json!({"requestId": "1", "response": {"status": 200,
                "headers": {"Set-Cookie": "a=1; Path=/\nb=2; Path=/", "Content-Type": "text/html"}}}),
            ),
            cdp(
                3.0,
                "Network.loadingFinished",
                json!({"requestId": "1", "encodedBodyLength": 120}),
            ),
        ]);
        let request = &rec.requests[0];
        let headers = &request.detail.as_ref().unwrap().response_headers.list;
        assert_eq!(
            headers
                .iter()
                .map(|(n, v)| format!("{n}: {v}"))
                .collect::<Vec<_>>(),
            [
                "Set-Cookie: a=1; Path=/",
                "Set-Cookie: b=2; Path=/",
                "Content-Type: text/html"
            ]
        );
        assert_eq!(request.encoded_body_size, Some(120));
    }

    #[test]
    fn failed_loads_name_their_request_not_a_script_line() {
        let rec = build(&[cdp(
            1.0,
            "Log.entryAdded",
            json!({"entry": {"source": "network", "level": "error",
            "text": "Failed to load resource", "url": "https://a.test/missing", "networkRequestId": "7"}}),
        )]);
        assert_eq!(rec.console[0].location, None);
        assert_eq!(rec.console[0].request.as_deref(), Some("7"));
    }

    #[test]
    fn responses_say_where_they_came_from() {
        let records = vec![
            sent(1.0, "1", "https://a.test/app.js"),
            cdp(
                2.0,
                "Network.responseReceived",
                json!({"requestId": "1", "response": {"status": 200, "fromServiceWorker": true, "fromDiskCache": false}}),
            ),
            sent(3.0, "2", "https://a.test/logo.png"),
            cdp(
                4.0,
                "Network.responseReceived",
                json!({"requestId": "2", "response": {"status": 200, "fromDiskCache": true}}),
            ),
            sent(5.0, "3", "https://a.test/api"),
            cdp(
                6.0,
                "Network.responseReceived",
                json!({"requestId": "3", "response": {"status": 200}}),
            ),
        ];
        let served: Vec<_> = build(&records).requests.iter().map(|r| r.served_from).collect();
        assert_eq!(served, [Some("service worker"), Some("disk cache"), None]);
    }

    #[test]
    fn console_calls_without_text_of_their_own() {
        let call = |t, kind: &str, args: Value| {
            cdp(t, "Runtime.consoleAPICalled", json!({"type": kind, "args": args}))
        };
        let records = vec![
            call(1.0, "startGroup", json!([{"type": "string", "value": "load"}])),
            call(2.0, "endGroup", json!([])),
            call(3.0, "assert", json!([{"type": "string", "value": "x > 0"}])),
            call(4.0, "clear", json!([])),
            call(5.0, "profile", json!([])),
            call(6.0, "profileEnd", json!([])),
            call(7.0, "assert", json!([])),
        ];
        let rec = build(&records);
        let texts: Vec<_> = rec.console.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "load",
                "Assertion failed: x > 0",
                "Console was cleared",
                "Assertion failed: console.assert"
            ]
        );
        assert_eq!(rec.console_errors(), 2);
    }

    #[test]
    fn meta_and_end_record_say_how_complete_it_is() {
        let meta = SessionMeta {
            dropped: 12,
            ..SessionMeta::default()
        };
        let rec = Recording::from_records(&sample(), Some(&meta));
        assert_eq!(rec.dropped, 12);
        assert_eq!(rec.end_reason.as_deref(), Some("stopped"));

        let cut_short = Recording::from_records(&sample()[..2], None);
        assert_eq!(cut_short.dropped, 0);
        assert_eq!(cut_short.end_reason, None);
    }

    #[test]
    fn page_changes_recorded_without_the_debugger_keep_the_top_frame_known() {
        // Made up from chrome.tabs.onUpdated with the debugger's own top
        // frame ID, then the debugger's own events once it is back.
        let rec = build(&[
            start("https://a.test/login"),
            cdp(
                1.0,
                "Page.frameNavigated",
                json!({"frame": {"id": "F", "url": "https://a.test/home"}}),
            ),
            cdp(
                2.0,
                "Page.navigatedWithinDocument",
                json!({"frameId": "F", "url": "https://a.test/home?tab=2"}),
            ),
            cdp(
                3.0,
                "Page.navigatedWithinDocument",
                json!({"frameId": "AD", "url": "https://a.test/ad"}),
            ),
        ]);
        assert_eq!(navigation_urls(&rec), ["https://a.test/home?tab=2"]);
        assert_eq!(rec.totals.navigations, 2);
        // Without an ID (unknown), a made-up page change names no frame and
        // takes back none of the guesses before it.
        let rec = build(&[
            start("https://a.test/"),
            cdp(
                1.0,
                "Page.navigatedWithinDocument",
                json!({"frameId": "F", "url": "https://a.test/#a"}),
            ),
            cdp(
                2.0,
                "Page.frameNavigated",
                json!({"frame": {"url": "https://a.test/next"}}),
            ),
        ]);
        assert_eq!(rec.totals.navigations, 2);
    }

    #[test]
    fn stretches_without_the_debugger_open_and_close() {
        let mode = |t: Millis, mode: CaptureMode| Record::CaptureMode {
            t,
            mode,
            reason: format!("at {t}"),
        };
        let rec = build(&[
            start("https://a.test/"),
            // A session starts with the debugger: this changes nothing.
            mode(1.0, CaptureMode::Debugger),
            mode(2.0, CaptureMode::NoDebugger),
            // Already without it: the first reason stands.
            mode(3.0, CaptureMode::NoDebugger),
            mode(4.0, CaptureMode::Debugger),
            mode(6.0, CaptureMode::NoDebugger),
        ]);
        assert_eq!(
            rec.debugger_free,
            [
                DebuggerFree {
                    from: 2.0,
                    to: Some(4.0),
                    reason: "at 2".into()
                },
                DebuggerFree {
                    from: 6.0,
                    to: None,
                    reason: "at 6".into()
                },
            ]
        );
        let many: Vec<Record> = (0..MAX_DEBUGGER_FREE * 2 + 10)
            .map(|i| {
                let off = if i % 2 == 0 {
                    CaptureMode::NoDebugger
                } else {
                    CaptureMode::Debugger
                };
                mode(i as Millis, off)
            })
            .collect();
        assert_eq!(build(&many).debugger_free.len(), MAX_DEBUGGER_FREE);
    }

    #[test]
    fn skipped_screenshots_are_counted_by_reason() {
        let skipped = |reason: &str| Record::ShotSkipped {
            t: 1.0,
            label: "note".into(),
            reason: reason.into(),
        };
        let mut records: Vec<Record> = vec![skipped("hidden"), skipped("closed"), skipped("hidden")];
        records.extend((0..MAX_SKIP_REASONS + 5).map(|i| skipped(&format!("reason {i}"))));
        let rec = build(&records);
        assert_eq!(rec.skipped_shots.len(), MAX_SKIP_REASONS);
        assert_eq!(
            rec.skipped_shots[0],
            SkippedShots {
                reason: "hidden".into(),
                count: 2
            }
        );
        let total: usize = rec.skipped_shots.iter().map(|s| s.count).sum();
        assert_eq!(total, records.len(), "past the limit they are still counted");
    }

    #[test]
    fn missing_end_uses_last_event() {
        let mut records = sample();
        records.pop();
        let rec = build(&records);
        assert_eq!(rec.ended_at, 1250.0);
    }

    #[test]
    fn missing_start_uses_first_event() {
        let records = &sample()[1..];
        let rec = build(records);
        assert_eq!(rec.started_at, 1100.0);
        assert_eq!(rec.duration(), 1900.0);
    }

    #[test]
    fn a_session_recorded_with_redaction_off_says_so() {
        assert!(!build(&sample()).unredacted);
        let mut records = sample();
        records[0] = Record::SessionStart {
            t: 1000.0,
            url: "https://app.test/".into(),
            title: "App".into(),
            redacted: false,
        };
        assert!(build(&records).unredacted, "from the start record");
        let meta = SessionMeta {
            redacted: false,
            ..SessionMeta::default()
        };
        assert!(
            Recording::from_records(&sample(), Some(&meta)).unredacted,
            "from meta.json"
        );
    }

    #[test]
    fn redactions_are_unknown_without_meta() {
        assert_eq!(Recording::from_records(&sample(), None).redactions, None);
        let meta = SessionMeta {
            redactions: 4,
            ..SessionMeta::default()
        };
        assert_eq!(
            Recording::from_records(&sample(), Some(&meta)).redactions,
            Some(4)
        );
    }

    #[test]
    fn long_text_is_cut_as_it_is_added() {
        let huge = "x".repeat(MAX_TEXT * 3);
        let many_headers: serde_json::Map<String, Value> = (0..MAX_HEADERS + 5)
            .map(|i| (format!("X-{i}"), Value::from("v".repeat(MAX_HEADER_VALUE + 1))))
            .collect();
        let records = vec![
            cdp(
                1.0,
                "Network.requestWillBeSent",
                json!({"requestId": "1", "request": {"method": "POST", "url": format!("https://a.test/?q={huge}"),
                    "headers": many_headers, "postData": "y".repeat(MAX_BODY + 10)}}),
            ),
            cdp(
                2.0,
                "Runtime.consoleAPICalled",
                json!({"type": "log", "args": [{"type": "string", "value": huge}]}),
            ),
            cdp(
                3.0,
                "Runtime.consoleAPICalled",
                json!({"type": "log", "args": [{"type": "string", "value": "short"}]}),
            ),
        ];
        let rec = build(&records);
        let request = &rec.requests[0];
        assert!(request.url_cut);
        assert_eq!(request.url.chars().count(), MAX_TEXT + 1);
        let detail = request.detail.as_ref().unwrap();
        assert!(detail.body_cut);
        assert_eq!(detail.body.as_ref().unwrap().chars().count(), MAX_BODY + 1);
        assert_eq!(detail.request_headers.list.len(), MAX_HEADERS);
        assert_eq!(detail.request_headers.omitted, 5);
        assert_eq!(
            detail.request_headers.list[0].1.chars().count(),
            MAX_HEADER_VALUE + 1
        );
        assert!(rec.console[0].cut);
        assert_eq!(rec.console[0].text.chars().count(), MAX_TEXT + 1);
        assert!(!rec.console[1].cut);
    }

    fn finished(t: Millis, id: &str, status: u16) -> [Record; 3] {
        [
            sent(t, id, &format!("https://a.test/{id}")),
            cdp(
                t,
                "Network.responseReceived",
                json!({"requestId": id, "response": {"status": status, "headers": {"A": "b"}}}),
            ),
            cdp(t, "Network.loadingFinished", json!({"requestId": id})),
        ]
    }

    #[test]
    fn past_the_limits_requests_are_counted_not_kept() {
        let extra = 7;
        let mut builder = RecordingBuilder::default();
        for i in 0..LISTED_REQUESTS + extra {
            for record in finished(i as f64, &format!("ok{i}"), 200) {
                builder.add(&record);
            }
            if i % 2 == 0 {
                for record in finished(i as f64, &format!("bad{i}"), 500) {
                    builder.add(&record);
                }
            }
        }
        let rec = builder.finish(None);
        let failed = (LISTED_REQUESTS + extra).div_ceil(2);
        assert_eq!(rec.totals.requests, LISTED_REQUESTS + extra + failed);
        assert_eq!(rec.failed_requests(), failed);
        assert_eq!(rec.requests.len(), LISTED_REQUESTS + failed);
        assert_eq!(rec.requests_omitted(), extra);
        let detailed = rec.requests.iter().filter(|r| r.detail.is_some()).count();
        assert_eq!(detailed, 2 * DETAILED_REQUESTS);
        assert_eq!(rec.totals.requests_without_detail, rec.requests.len() - detailed);
        // Every failed request is listed and in the timeline.
        assert_eq!(rec.requests.iter().filter(|r| r.failed()).count(), failed);
        assert_eq!(kinds(&rec).len(), failed);
        // The failed ones keep their headers first come, first served.
        let first_failed = rec.requests.iter().find(|r| r.failed()).unwrap();
        assert!(first_failed.detail.is_some());
    }

    #[test]
    fn a_screenshot_taken_late_because_the_next_step_came_first_follows_its_own_step() {
        use crate::protocol::WaitOutcome;
        let step = |t: Millis| Record::Step {
            t,
            kind: StepKind::Click,
            element: Element::default(),
            url: String::new(),
            value: None,
            navigation: None,
            source: None,
        };
        let shot = |t: Millis, label: &str, wait: Option<(Millis, WaitOutcome)>| Record::Shot {
            t,
            label: label.into(),
            file: "shots/0001.webp".into(),
            unchanged: false,
            wait: wait.map(|(step, outcome)| ShotWait {
                step,
                ms: 0,
                outcome,
                busy: vec![],
            }),
        };
        let error = cdp(
            1205.0,
            "Runtime.consoleAPICalled",
            json!({"type": "error", "args": [{"type": "string", "value": "boom"}]}),
        );
        // As the extension sends them: the second step before the first
        // step's screenshot, taken as the second step came in.
        let records = [
            step(1000.0),
            step(1200.0),
            error,
            shot(1210.0, "a", Some((1000.0, WaitOutcome::NextStep))),
            shot(1800.0, "b", Some((1200.0, WaitOutcome::Settled))),
            // Same time as its step: not a later one.
            step(2000.0),
            shot(2000.0, "c", Some((2000.0, WaitOutcome::Settled))),
            // Without a wait (an older session), it stays where its time puts it.
            step(2500.0),
            step(2600.0),
            shot(2610.0, "d", None),
        ];
        let rec = Recording::from_records(&records, None);
        let order: Vec<String> = rec
            .timeline
            .iter()
            .map(|entry| match entry {
                Entry::Screenshot { label, at, .. } => format!("shot {label} at {at}"),
                other => format!("{} at {}", kind_of(other), other.at()),
            })
            .collect();
        assert_eq!(
            order,
            [
                "step at 1000",
                "shot a at 1210",
                "step at 1200",
                "error at 1205",
                "shot b at 1800",
                "step at 2000",
                "shot c at 2000",
                "step at 2500",
                "step at 2600",
                "shot d at 2610",
            ]
        );
    }

    fn kind_of(entry: &Entry) -> &'static str {
        match entry {
            Entry::FailedRequest { .. } => "failed",
            Entry::Step { .. } => "step",
            Entry::ConsoleError { .. } => "error",
            Entry::Navigation { .. } => "nav",
            Entry::Screenshot { .. } => "shot",
            Entry::Note { .. } => "note",
            Entry::Event { .. } => "event",
        }
    }

    #[test]
    fn past_the_limits_console_messages_and_steps_are_counted_not_kept() {
        let mut builder = RecordingBuilder::default();
        let log = |t, kind: &str| {
            cdp(
                t,
                "Runtime.consoleAPICalled",
                json!({"type": kind, "args": [{"type": "string", "value": "m"}]}),
            )
        };
        for i in 0..LISTED_CONSOLE + 3 {
            builder.add(&log(i as f64, "log"));
            builder.add(&log(i as f64, "error"));
        }
        for i in 0..LISTED_STEPS + 2 {
            builder.add(&Record::Mark {
                t: i as f64,
                text: "n".into(),
            });
        }
        builder.add(&Record::Shot {
            t: 1e9,
            label: "always".into(),
            file: "shots/1.jpg".into(),
            unchanged: false,
            wait: None,
        });
        let rec = builder.finish(None);
        assert_eq!(rec.totals.console, 2 * (LISTED_CONSOLE + 3));
        assert_eq!(rec.console.len(), 2 * LISTED_CONSOLE);
        assert_eq!(rec.console_omitted(), 6);
        assert_eq!(rec.console_errors(), LISTED_CONSOLE + 3);
        assert_eq!(rec.steps(), LISTED_STEPS + 2);
        assert_eq!(rec.totals.notes, LISTED_STEPS + 2);
        assert_eq!(rec.action_steps(), 0);
        assert_eq!(rec.totals.timeline_omitted, 2);
        assert_eq!(rec.totals.notes_omitted, 2);
        let k = kinds(&rec);
        assert_eq!(k.iter().filter(|k| **k == "note").count(), LISTED_STEPS);
        assert_eq!(k.iter().filter(|k| **k == "error").count(), LISTED_CONSOLE);
        assert_eq!(k.last(), Some(&"shot"));
    }

    #[test]
    fn requests_in_flight_are_capped() {
        // Beacons that never finish, with long URLs (the reviewer's
        // s-openforever session, smaller).
        let extra = 5;
        let long = "d".repeat(MAX_TEXT);
        let mut builder = RecordingBuilder::default();
        builder.add(&sent(0.0, "first", "https://t.test/first"));
        for i in 0..MAX_OPEN + extra {
            builder.add(&sent(
                1.0 + i as f64,
                &i.to_string(),
                &format!("https://t.test/b?{long}{i}"),
            ));
            assert!(builder.open.len() <= MAX_OPEN);
        }
        assert_eq!(builder.open_order.len(), builder.open.len());
        // Requests started while many were in flight keep only the start of their URL.
        let short = builder
            .open
            .values()
            .filter(|(_, r)| r.url.chars().count() <= MAX_NAME + 1 && r.url_cut && r.detail.is_none())
            .count();
        // Those started with fewer in flight, less the oldest that made room.
        assert_eq!(short, MAX_OPEN - (MAX_OPEN_DETAILED - extra - 1));
        // A request that finishes after making room was listed already.
        builder.add(&cdp(
            1e9,
            "Network.loadingFinished",
            json!({"requestId": "first"}),
        ));
        let rec = builder.finish(None);
        assert_eq!(rec.totals.requests, MAX_OPEN + extra + 1);
        assert_eq!(rec.totals.requests_closed_early, extra + 1);
        assert_eq!(rec.totals.pending_requests, MAX_OPEN + extra + 1);
        assert_eq!(rec.requests.len(), LISTED_PENDING);
        assert_eq!(rec.requests[0].url, "https://t.test/first", "the oldest first");
        assert_eq!(rec.requests[0].finished_at, None);
    }

    #[test]
    fn unfinished_requests_are_not_pushed_out_by_finished_ones() {
        let mut builder = RecordingBuilder::default();
        builder.add(&sent(0.0, "hung", "https://a.test/hung"));
        for i in 0..LISTED_REQUESTS + 10 {
            for record in finished(1.0 + i as f64, &format!("ok{i}"), 200) {
                builder.add(&record);
            }
        }
        let rec = builder.finish(None);
        assert_eq!(rec.requests.len(), LISTED_REQUESTS + 1);
        let hung = &rec.requests[0];
        assert_eq!(hung.url, "https://a.test/hung");
        assert!(hung.detail.is_some(), "it keeps its headers too");
        assert_eq!(rec.totals.pending_requests, 1);
        assert_eq!(rec.requests_omitted(), 10);
    }

    #[test]
    fn an_error_status_is_a_failure_even_if_cancelled_later() {
        let records = vec![
            sent(1.0, "1", "https://a.test/api"),
            cdp(
                2.0,
                "Network.responseReceived",
                json!({"requestId": "1", "response": {"status": 503}}),
            ),
            cdp(
                3.0,
                "Network.loadingFailed",
                json!({"requestId": "1", "errorText": "net::ERR_ABORTED", "canceled": true}),
            ),
        ];
        let rec = build(&records);
        assert!(rec.requests[0].failed());
        assert_eq!(rec.failed_requests(), 1);
        assert_eq!(kinds(&rec), ["failed"]);
        assert_eq!(rec.timeline[0].at(), 2.0, "placed when the status arrived");
    }

    #[test]
    fn details_are_not_read_once_none_can_be_kept() {
        let mut builder = RecordingBuilder::default();
        builder.listed.failed_requests.detailed = DETAILED_REQUESTS;
        builder.listed.other_requests.detailed = DETAILED_REQUESTS;
        assert!(
            !builder.listed.details_full(),
            "unfinished ones can still keep theirs"
        );
        builder.listed.pending_requests.detailed = DETAILED_PENDING;
        builder.add(&cdp(
            1.0,
            "Network.requestWillBeSent",
            json!({"requestId": "1", "request": {"method": "GET", "url": "https://a.test/", "headers": {"A": "b"}}}),
        ));
        assert!(builder.open["1"].1.detail.is_none());
    }

    fn navigate(t: Millis, url: &str, navigation: Navigation) -> Record {
        Record::Step {
            t,
            kind: StepKind::Navigate,
            element: Element::default(),
            url: url.into(),
            value: None,
            navigation: Some(navigation),
            source: None,
        }
    }

    fn top_frame(t: Millis, url: &str) -> Record {
        cdp(
            t,
            "Page.frameNavigated",
            json!({"frame": {"id": "top", "url": url}}),
        )
    }

    fn within_document(t: Millis, url: &str) -> Record {
        cdp(
            t,
            "Page.navigatedWithinDocument",
            json!({"frameId": "top", "url": url}),
        )
    }

    fn step_shot(t: Millis, step: Millis) -> Record {
        Record::Shot {
            t,
            label: "after navigate".into(),
            file: "shots/0001.webp".into(),
            unchanged: false,
            wait: Some(ShotWait {
                step,
                ms: (t - step) as u64,
                outcome: crate::protocol::WaitOutcome::Settled,
                busy: vec![],
            }),
        }
    }

    #[test]
    fn a_page_change_step_stands_for_the_page_changes_it_waited_through() {
        let rec = build(&[
            start("https://app.test/"),
            // Sent once its screenshot was taken, after the page changes it stands for.
            top_frame(1300.0, "https://app.test/"),
            within_document(1400.0, "https://app.test/dashboard"),
            step_shot(1900.0, 1000.0),
            navigate(1000.0, "https://app.test/dashboard", Navigation::Open),
            // Later, and not a step: a replaced address.
            within_document(5000.0, "https://app.test/dashboard?tab=2"),
        ]);
        assert_eq!(kinds(&rec), ["step", "shot", "nav"]);
        assert_eq!(navigation_urls(&rec), ["https://app.test/dashboard?tab=2"]);
        assert!(matches!(
            &rec.timeline[0],
            Entry::Step { navigation: Some(Navigation::Open), url, via, .. }
                if url == "https://app.test/dashboard" && via == &["https://app.test/".to_string()]
        ));
        assert_eq!(rec.totals.navigations, 3, "every page change is still counted");
    }

    #[test]
    fn a_page_change_a_click_caused_stays_a_row_of_its_own() {
        let click = Record::Step {
            t: 1000.0,
            kind: StepKind::Click,
            element: Element::default(),
            url: "https://app.test/".into(),
            value: None,
            navigation: None,
            source: None,
        };
        let rec = build(&[
            start("https://app.test/"),
            click,
            top_frame(1200.0, "https://app.test/next"),
            step_shot(1800.0, 1000.0),
            // Back from the back/forward cache: Chrome said so a moment before the page did.
            top_frame(4950.0, "https://app.test/"),
            navigate(5000.0, "https://app.test/", Navigation::Back),
        ]);
        assert_eq!(kinds(&rec), ["step", "nav", "shot", "step"]);
        assert_eq!(navigation_urls(&rec), ["https://app.test/next"]);
        assert!(matches!(
            &rec.timeline[3],
            Entry::Step {
                navigation: Some(Navigation::Back),
                ..
            }
        ));
    }

    #[test]
    fn a_failed_request_ends_a_row_of_page_changes() {
        let sent = |t, id: &str| {
            cdp(
                t,
                "Network.requestWillBeSent",
                json!({"requestId": id, "type": "Fetch", "request": {"method": "GET", "url": "https://app.test/api"}}),
            )
        };
        let status = |t, id: &str, status: u16| {
            cdp(
                t,
                "Network.responseReceived",
                json!({"requestId": id, "response": {"status": status}}),
            )
        };
        let failed = |t, id: &str, canceled: bool| {
            cdp(
                t,
                "Network.loadingFailed",
                json!({"requestId": id, "errorText": "net::ERR_FAILED", "canceled": canceled}),
            )
        };
        for failure in [status(1300.0, "1", 500), failed(1300.0, "1", false)] {
            let rec = build(&[
                start("https://app.test/"),
                sent(900.0, "1"),
                within_document(1000.0, "https://app.test/a"),
                within_document(1200.0, "https://app.test/b"),
                failure,
                within_document(1400.0, "https://app.test/c"),
            ]);
            let order: Vec<_> = rec
                .timeline
                .iter()
                .map(|entry| match entry {
                    Entry::Navigation { count, .. } => *count,
                    Entry::FailedRequest { .. } => 0,
                    other => panic!("{other:?}"),
                })
                .collect();
            assert_eq!(order, [2, 0, 1], "two pages, the failure, one page");
        }
        // Neither a success nor a request the page gave up on ends the row.
        let rec = build(&[
            start("https://app.test/"),
            sent(900.0, "1"),
            sent(900.0, "2"),
            within_document(1000.0, "https://app.test/a"),
            status(1100.0, "1", 200),
            failed(1100.0, "2", true),
            within_document(1200.0, "https://app.test/b"),
        ]);
        assert_eq!(
            navigation_rows(&rec),
            [("https://app.test/a", "https://app.test/b", 2)]
        );
    }

    #[test]
    fn a_memory_cache_answer_says_so() {
        let rec = build(&[
            cdp(
                1.0,
                "Network.requestWillBeSent",
                json!({"requestId": "1", "type": "Image", "request": {"method": "GET", "url": "https://app.test/a.png"}}),
            ),
            cdp(2.0, "Network.requestServedFromCache", json!({"requestId": "1"})),
            cdp(
                3.0,
                "Network.responseReceived",
                json!({"requestId": "1", "response": {"status": 200}}),
            ),
            cdp(4.0, "Network.loadingFinished", json!({"requestId": "1"})),
        ]);
        assert_eq!(rec.requests[0].served_from, Some("memory cache"));
    }

    #[test]
    fn two_page_change_steps_in_a_row_keep_their_own_pages() {
        let rec = build(&[
            start("https://app.test/"),
            navigate(1000.0, "https://app.test/poll", Navigation::Open),
            top_frame(1020.0, "https://app.test/poll"),
            navigate(2500.0, "https://app.test/next", Navigation::Open),
            top_frame(2520.0, "https://app.test/next"),
            // The first one's screenshot, taken when the second came.
            step_shot(2600.0, 1000.0),
            step_shot(3100.0, 2500.0),
        ]);
        assert_eq!(kinds(&rec), ["step", "shot", "step", "shot"]);
        let urls: Vec<_> = rec
            .timeline
            .iter()
            .filter_map(|e| match e {
                Entry::Step { url, via, .. } => Some((url.as_str(), via.len())),
                _ => None,
            })
            .collect();
        assert_eq!(urls, [("https://app.test/poll", 0), ("https://app.test/next", 0)]);
    }

    #[test]
    fn a_redirect_chain_that_ended_at_the_step_is_its_via() {
        let rec = build(&[
            start("https://app.test/"),
            // An OAuth bounce Chrome reported as one row, before the page said so.
            top_frame(1000.0, "https://app.test/login-auto"),
            top_frame(1400.0, "https://partner.test/authorize"),
            top_frame(1800.0, "https://app.test/callback?code=[redacted]"),
            top_frame(2200.0, "https://app.test/app/home"),
            navigate(1500.0, "https://app.test/app/home#welcome", Navigation::Open),
            step_shot(2700.0, 1500.0),
        ]);
        assert_eq!(kinds(&rec), ["step", "shot"], "no row left beside the step");
        assert!(matches!(
            &rec.timeline[0],
            Entry::Step { via, .. } if via == &["https://app.test/login-auto".to_string()]
        ));
    }

    #[test]
    fn a_page_change_step_takes_back_only_a_row_of_its_own_address() {
        let click = Record::Step {
            t: 1000.0,
            kind: StepKind::Click,
            element: Element::default(),
            url: "https://app.test/".into(),
            value: None,
            navigation: None,
            source: None,
        };
        let rec = build(&[
            start("https://app.test/"),
            click,
            within_document(1100.0, "https://app.test/a"),
            step_shot(1600.0, 1000.0),
            // The app pushes another address of its own, a moment later.
            within_document(1700.0, "https://app.test/b"),
            navigate(1750.0, "https://app.test/b", Navigation::Open),
        ]);
        assert_eq!(navigation_urls(&rec), ["https://app.test/a"]);
    }

    #[test]
    fn page_changes_far_apart_are_rows_of_their_own() {
        let rec = build(&[
            start("https://app.test/"),
            within_document(1000.0, "https://app.test/a"),
            within_document(1000.0 + JOIN_PAGE_CHANGES_MS, "https://app.test/b"),
            within_document(2500.0 + JOIN_PAGE_CHANGES_MS, "https://app.test/c"),
        ]);
        assert_eq!(
            navigation_rows(&rec),
            [
                ("https://app.test/a", "https://app.test/b", 2),
                ("https://app.test/c", "https://app.test/c", 1)
            ]
        );
    }

    #[test]
    fn only_page_change_steps_say_what_they_did() {
        let rec = build(&[Record::Step {
            t: 1.0,
            kind: StepKind::Navigate,
            element: Element::default(),
            url: "https://app.test/".into(),
            value: None,
            navigation: None,
            source: None,
        }]);
        assert!(matches!(
            &rec.timeline[0],
            Entry::Step {
                navigation: Some(Navigation::Open),
                ..
            }
        ));
    }
}
