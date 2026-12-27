//! Turns a [`Recording`] into the rows the HTML template shows. All text
//! decisions (wording, time format, truncation) live here, not in the template.
//! The model has already cut long values to what the report keeps; this cuts
//! them further where a row only has room for a line.

use super::embed::{Image, Webm};
use super::model::{self, Entry, Recording, Request};
use super::panels;
use super::replay::{self, Packed, Replay};
use super::text::{count, truncate};
use crate::host::video::{SESSION_ENDED, VIDEO_FILE};
use crate::protocol::{Busy, Element, Millis, Navigation, ShotWait, StepKind, WaitOutcome};
use askama::Template;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

/// Characters of a URL shown on one line; the details show all that was kept.
const MAX_URL: usize = 160;
/// Characters of the page title and address shown at the top.
const MAX_TITLE: usize = 120;
const MAX_HEADER_URL: usize = 300;
const MAX_TIMELINE_TEXT: usize = 300;
/// Characters of an element name or typed value in a step description.
const MAX_STEP_NAME: usize = 80;
/// The heading of a session that has neither a page title nor an address.
const UNTITLED: &str = "Untitled session";

/// What email and GitHub take as an attachment.
const ATTACHMENT_LIMIT: u64 = 25_000_000;
/// About what a report takes besides its data: its styles and markup, on top
/// of the fonts and scripts counted as they are.
const PAGE_OVERHEAD: u64 = 50_000;

/// Screenshot bytes embedded in one report. Past this, screenshots spread
/// evenly over the session are left out until the rest fit, so a long
/// session's report still opens. 12 MiB keeps every screenshot of some 200
/// (a busy screen's WebP is about 60 KB); embedded as base64 it is about
/// 17 MB of the page, so a report without an embedded video or a large
/// replay stays under the 25 MB attachment limit of email and GitHub.
pub const MAX_SCREENSHOT_BYTES: u64 = 12 << 20;

/// The largest video embedded in a report by default. A busy tab costs
/// about 2.5 MB a minute (and at most 7.5), so this holds the video of a
/// session of ten minutes or more; a longer one is played from
/// `video.webm` beside the report, unless [`VideoMode::Embed`] asks for one
/// file whatever its size. Embedded, it grows by a third, as base64.
pub const EMBED_VIDEO_BYTES: u64 = 32 << 20;

/// How long before the end of the recording a video may stop and still be
/// taken to have run to the end: the last piece takes a moment to arrive.
const VIDEO_END_SLACK_MS: Millis = 2000.0;

/// The page's script, written into it as is.
const SCRIPT: &str = include_str!("../../templates/report.js");
/// Run in the page's head, before it is drawn: puts back the theme the
/// reader chose in an earlier report, so the page does not flash the other.
const THEME_SCRIPT: &str = include_str!("../../templates/theme.js");
/// Manrope and the icons, subset (see `templates/vendor/fonts/README.md`),
/// embedded so the report looks the same offline and loads nothing.
const MANROPE: &[u8] = include_bytes!("../../templates/vendor/fonts/manrope.woff2");
const ICONS: &[u8] = include_bytes!("../../templates/vendor/fonts/icons.woff2");

/// The `@font-face` rules for the two fonts, as `data:` URLs.
static FONT_FACES: LazyLock<String> = LazyLock::new(|| {
    let face = |family: &str, weight: &str, font: &[u8]| {
        format!(
            "@font-face{{font-family:\"{family}\";font-style:normal;font-weight:{weight};font-display:block;\
             src:url(data:font/woff2;base64,{}) format(\"woff2\")}}",
            STANDARD.encode(font)
        )
    };
    [
        "/* Manrope: SIL Open Font License 1.1. Material Symbols Outlined: Apache License 2.0. */"
            .to_string(),
        face("Manrope", "400 600", MANROPE),
        face("Material Symbols Outlined", "200", ICONS),
    ]
    .join("\n")
});
/// rrweb's replayer and its styles (see `extension/scripts/vendor-rrweb.js`),
/// and the player that drives it, in a report that has a replay.
const RRWEB_REPLAY: &str = include_str!("../../templates/vendor/rrweb/replay.min.js");
const RRWEB_STYLE: &str = include_str!("../../templates/vendor/rrweb/replay.min.css");
const PLAYER_SCRIPT: &str = include_str!("../../templates/replay.js");
/// The network and console panels' script and styles.
const PANELS_SCRIPT: &str = include_str!("../../templates/panels.js");
const PANELS_STYLE: &str = include_str!("../../templates/panels.css");

/// `'sha256-…'` for a script, as a Content-Security-Policy names it.
fn script_hash(script: &str) -> String {
    format!("'sha256-{}'", STANDARD.encode(Sha256::digest(script.as_bytes())))
}

/// The scripts the report runs: its own, and with a replay, rrweb's
/// replayer and the player that drives it, by their hashes for the policy.
static SCRIPT_HASHES: LazyLock<String> =
    LazyLock::new(|| [THEME_SCRIPT, PANELS_SCRIPT, SCRIPT].map(script_hash).join(" "));
static SCRIPT_HASHES_WITH_REPLAY: LazyLock<String> = LazyLock::new(|| {
    [THEME_SCRIPT, PANELS_SCRIPT, SCRIPT, RRWEB_REPLAY, PLAYER_SCRIPT]
        .map(script_hash)
        .join(" ")
});

/// What a report does with the session's video.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VideoMode {
    /// Embedded when it takes at most [`EMBED_VIDEO_BYTES`], so the report
    /// stays one file; otherwise played from `video.webm` beside it.
    #[default]
    Auto,
    /// Embedded whatever its size, for one file to share.
    Embed,
    /// Left out, for sharing a report without it.
    Omit,
}

/// The video beside the steps.
pub struct VideoView {
    pub src: VideoSrc,
    /// When the video's first frame was recorded, in milliseconds after the
    /// recording started: a step at `at` is at `at - offset` in the video.
    pub offset: i64,
}

impl VideoView {
    /// Whether the video is inside the page, not in a file beside it.
    pub fn embedded(&self) -> bool {
        matches!(self.src, VideoSrc::Embedded(_))
    }
}

/// Where the page plays the video from.
pub enum VideoSrc {
    /// A `data:` URL, written out while the page renders.
    Embedded(Webm),
    /// A file beside the report, by its name.
    Beside(&'static str),
}

impl std::fmt::Display for VideoSrc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Embedded(webm) => webm.fmt(f),
            Self::Beside(file) => f.write_str(file),
        }
    }
}

/// A `data:` URL or a plain file name, neither of which HTML escapes.
impl askama::filters::HtmlSafe for VideoSrc {}

#[derive(Template)]
#[template(path = "report.html", whitespace = "minimize")]
pub struct ReportPage<'a> {
    /// The page's title, or its address, or [`UNTITLED`]: never empty.
    pub title: String,
    pub url: String,
    /// Why the session ended, when it was not stopped the normal way.
    pub ended: Option<String>,
    /// Reasons the report may not show everything that happened.
    pub notices: Vec<String>,
    pub timeline: Vec<TimelineRow>,
    /// The network panel's data, packed; see [`panels::network_packed`].
    pub network: String,
    /// The console panel's data, packed; see [`panels::console_packed`].
    pub console: String,
    /// Failed requests and console errors listed, for the header's links,
    /// the tabs and the panes' filters alike: one number on every surface.
    pub failed_requests: usize,
    pub console_problems: usize,
    /// Requests and console messages listed.
    pub request_count: usize,
    pub console_count: usize,
    rec: std::marker::PhantomData<&'a Recording>,
    /// When recording started, in whole milliseconds since the Unix epoch:
    /// the replay's events are timed that way, the rows from the start.
    pub start_ms: i64,
    /// Where the replay and the video open, in milliseconds after the
    /// recording started; see [`opening_moment`]. `None` opens them at 0.
    pub open_at: Option<i64>,
    /// The page replay, packed, when the report has one.
    pub replay: Option<Packed>,
    /// Shown beside the steps; see [`ReportPage::with_video`].
    pub video: Option<VideoView>,
    /// The Info pane: where and how the session was recorded.
    pub info: Vec<super::info::InfoGroup>,
    /// Recorded with redaction off: the footer says nothing was redacted.
    pub unredacted: bool,
}

pub struct TimelineRow {
    /// When it happened, in whole milliseconds after the recording started,
    /// for seeking the replay and the video.
    pub at: i64,
    /// Element `id`, for a screenshot that later unchanged ones link to.
    pub id: Option<String>,
    /// The `id` of the network or console row with the details, for a
    /// problem; of the screenshot it repeats, for an unchanged one.
    pub target: Option<String>,
    /// What the details link leads to, for screen readers: "request 3", or
    /// the time of the screenshot an unchanged one repeats.
    pub target_label: String,
    pub time: String,
    /// The step number, or a symbol for navigations and problems.
    pub marker: String,
    /// The marker is a step number, read out as "Step 3".
    pub numbered: bool,
    /// CSS class: step, note, nav, shot or problem.
    pub class: &'static str,
    pub title: String,
    /// Empty when there is nothing more to say.
    pub detail: String,
    /// More about the row, for its tooltip: how long a screenshot waited
    /// for the page to settle. Empty for none.
    pub hint: String,
    /// Written out as a `data:` URL while the page renders.
    pub image: Option<Image>,
    /// A note's screenshot, which the budget does not thin out.
    pub pinned: bool,
}

impl<'a> ReportPage<'a> {
    /// `image` finds the screenshot a record names; `None` when it is missing.
    pub fn new(rec: &'a Recording, image: &dyn Fn(&str) -> Option<Image>) -> Self {
        let title = [rec.title.as_str(), rec.url.as_str(), UNTITLED]
            .into_iter()
            .find(|text| !text.is_empty())
            .unwrap_or(UNTITLED);
        let mut timeline = timeline(rec, image);
        let mut notices = notices(rec);
        notices.extend(limit_screenshots(&mut timeline, MAX_SCREENSHOT_BYTES));
        unlink_pictureless(&mut timeline);
        Self {
            title: truncate(title, MAX_TITLE),
            url: truncate(&rec.url, MAX_HEADER_URL),
            ended: rec
                .end_reason
                .as_deref()
                .filter(|reason| !reason.is_empty() && *reason != NORMAL_END)
                .map(end_reason),
            notices,
            timeline,
            network: panels::network_packed(rec),
            console: panels::console_packed(rec),
            failed_requests: rec.requests.iter().filter(|r| r.failed()).count(),
            console_problems: rec.console.iter().filter(|m| m.is_problem()).count(),
            request_count: rec.requests.len(),
            console_count: rec.console.len(),
            rec: std::marker::PhantomData,
            unredacted: rec.unredacted,
            start_ms: rec.started_at.round() as i64,
            open_at: opening_at(rec, None),
            replay: None,
            video: None,
            info: super::info::groups(rec),
        }
    }

    /// Adds the session's replay, as [`replay::load`] read it, and says what
    /// it leaves out.
    pub fn with_replay(mut self, rec: &Recording, replay: Replay) -> Self {
        match replay {
            Replay::None => {}
            Replay::Packed(packed) => {
                self.notices.extend(replay_notices(rec, &packed));
                self.open_at = opening_at(rec, Some(&packed.changes));
                self.replay = Some(packed);
            }
            Replay::TooLarge { compressed } => self.notices.push(format!(
                "The page replay is too large to include in this report ({} MB compressed, more than {} MB). \
                 It is in the session folder's replay.jsonl.",
                count(compressed >> 20),
                count(replay::MAX_EMBEDDED_BYTES >> 20)
            )),
            Replay::Unreadable(why) => self
                .notices
                .push(format!("The page replay is not included: {why}.")),
        }
        self
    }

    /// Adds the session's video, `found` in its folder, as `mode` says, and
    /// the notices that explain a video left out, missing or cut short.
    pub fn with_video(mut self, rec: &Recording, found: Option<Webm>, mode: VideoMode) -> Self {
        if let Some(reason) = &rec.video_failed {
            self.notices
                .push(format!("A video was asked for, but it did not record: {reason}."));
        }
        let Some(video) = &rec.video else {
            return self;
        };
        let src = match (found, mode) {
            (_, VideoMode::Omit) => {
                self.notices
                    .push("This copy was made without the video of the recording.".into());
                return self;
            }
            (None, _) => {
                self.notices.push(format!(
                    "A video was recorded, but {VIDEO_FILE} in the session folder is missing, empty or unreadable."
                ));
                return self;
            }
            (Some(webm), VideoMode::Embed) => VideoSrc::Embedded(webm),
            (Some(webm), VideoMode::Auto) if webm.size() <= EMBED_VIDEO_BYTES => VideoSrc::Embedded(webm),
            (Some(webm), VideoMode::Auto) => VideoSrc::Beside(webm.file_name()),
        };
        let start = rec.started_at;
        let end = video.ended_at.unwrap_or(rec.ended_at);
        let stopped_early = end < rec.ended_at - VIDEO_END_SLACK_MS;
        let stop_reason = video
            .end_reason
            .as_deref()
            .filter(|reason| stopped_early && !reason.is_empty() && *reason != SESSION_ENDED);
        if let Some(reason) = stop_reason {
            self.notices.push(format!(
                "The video stops at {}, before the recording ended: {reason}.",
                relative(end, start)
            ));
        }
        self.video = Some(VideoView {
            src,
            offset: (video.started_at - start).round() as i64,
        });
        self
    }

    /// Says so when the report is more than can be attached, and, of the
    /// session called `session`, how to make a copy that can be when leaving
    /// the video out does that. Call it once everything is in the report. The
    /// sizes are estimates: the data as it is embedded, and what the page
    /// takes around it.
    pub fn with_size_notice(mut self, session: &str) -> Self {
        // Base64 makes four bytes of every three.
        let base64 = |bytes: u64| bytes.div_ceil(3) * 4;
        let shots: u64 = self
            .timeline
            .iter()
            .filter_map(|row| row.image.as_ref())
            .map(|image| base64(image.size()))
            .sum();
        let mut data = self.network.len() + self.console.len() + FONT_FACES.len();
        data += SCRIPT.len() + THEME_SCRIPT.len() + PANELS_SCRIPT.len() + PANELS_STYLE.len();
        if let Some(replay) = &self.replay {
            data += replay.embedded_len() + RRWEB_REPLAY.len() + RRWEB_STYLE.len() + PLAYER_SCRIPT.len();
        }
        let without = PAGE_OVERHEAD + shots + data as u64;
        let video = match &self.video {
            Some(VideoView {
                src: VideoSrc::Embedded(webm),
                ..
            }) => Some(base64(webm.size())),
            _ => None,
        };
        let with = without + video.unwrap_or(0);
        if with <= ATTACHMENT_LIMIT {
            return self;
        }
        let limit = ATTACHMENT_LIMIT / 1_000_000;
        let inside = if video.is_some() {
            "With its video inside, this"
        } else {
            "This"
        };
        let mut notice = format!(
            "{inside} report is about {} MB, more than the {limit} MB that email and GitHub take as an \
             attachment.",
            megabytes(with)
        );
        if video.is_some() {
            let copy = megabytes(without);
            if without <= ATTACHMENT_LIMIT {
                // Last, with nothing after it to be copied along.
                notice.push_str(&format!(
                    " To share it, make a copy without the video (about {copy} MB): \
                     stepcast report --no-video {session}"
                ));
            } else {
                notice.push_str(&format!(" Without the video it would still be about {copy} MB."));
            }
        }
        self.notices.push(notice);
        self
    }
}

/// What a replay in the report leaves out.
fn replay_notices(rec: &Recording, packed: &Packed) -> Vec<String> {
    // What every replay leaves out (what the page loaded before recording
    // started) is said in the Info pane: a reader can do nothing about it.
    let mut notices = Vec::new();
    let meta = rec.replay.as_ref();
    if let Some(stopped) = meta.and_then(|meta| meta.stopped_at) {
        notices.push(format!(
            "The replay stops at {}: it reached its size limit. The steps, screenshots, requests and \
             console messages go on to the end.",
            relative(stopped, rec.started_at)
        ));
    }
    if let Some(broken) = meta.map(|meta| meta.broken_segments).filter(|n| *n > 0) {
        notices.push(format!(
            "Some changes to the page did not reach stepcast, so the replay of {} has gaps.",
            plural(broken, "page", "pages")
        ));
    }
    if packed.skipped > 0 {
        notices.push(format!(
            "{} of replay.jsonl could not be read and {} left out, so the replay may look wrong after {}.",
            plural(packed.skipped, "line", "lines"),
            if packed.skipped == 1 { "is" } else { "are" },
            if packed.skipped == 1 { "it" } else { "them" },
        ));
    }
    notices
}

impl ReportPage<'_> {
    /// How much of a long value the report keeps: `4,000`.
    pub fn kept_chars(&self) -> String {
        count(model::MAX_TEXT)
    }

    fn script(&self) -> &'static str {
        SCRIPT
    }

    fn panels_script(&self) -> &'static str {
        PANELS_SCRIPT
    }

    fn panels_style(&self) -> &'static str {
        PANELS_STYLE
    }

    /// The page's address beside its title, unless the title is the address.
    fn shows_url(&self) -> bool {
        !self.url.is_empty() && self.url != self.title
    }

    /// The header's link to the failed requests: "4 failed requests".
    fn failed_label(&self) -> String {
        plural(self.failed_requests, "failed request", "failed requests")
    }

    /// The header's link to the console errors: "1 console error".
    fn errors_label(&self) -> String {
        plural(self.console_problems, "console error", "console errors")
    }

    /// Where the footer's "About redaction" goes: the Info pane's Redaction group.
    fn redaction_id(&self) -> &'static str {
        super::info::REDACTION_ID
    }

    /// Console rows marked as problems, for the dot on the Console tab.
    fn console_problems(&self) -> usize {
        self.console_problems
    }

    /// Failed requests, for the dot on the Network tab.
    fn network_problems(&self) -> usize {
        self.failed_requests
    }

    /// The icon class of a timeline row that has no step number.
    fn marker_icon(&self, class: &str) -> &'static str {
        match class {
            "nav" => "i-arrow-forward",
            "shot" => "i-camera",
            "note" => "i-edit-note",
            "problem" => "i-error",
            _ => "i-info",
        }
    }

    fn theme_script(&self) -> &'static str {
        THEME_SCRIPT
    }

    fn font_faces(&self) -> &'static str {
        &FONT_FACES
    }

    /// Whether the steps have a replay or a video beside them to seek.
    fn has_media(&self) -> bool {
        self.replay.is_some() || self.video.is_some()
    }

    /// What is beside the steps, for its heading and the section link.
    fn media_title(&self) -> &'static str {
        match (self.replay.is_some(), self.video.is_some()) {
            (true, true) => "Replay and video",
            (true, false) => "Replay",
            _ => "Video",
        }
    }

    /// What a step's time shows: "Show the replay at 1.5s".
    fn media_name(&self) -> &'static str {
        match (self.replay.is_some(), self.video.is_some()) {
            (true, true) => "the replay and the video",
            (true, false) => "the replay",
            _ => "the video",
        }
    }

    fn replay_scripts(&self) -> [&'static str; 2] {
        [RRWEB_REPLAY, PLAYER_SCRIPT]
    }

    fn replay_style(&self) -> &'static str {
        RRWEB_STYLE
    }

    /// The report loads nothing and runs only its own scripts, so text from a
    /// recorded page that slipped past escaping still could not run or send
    /// anything anywhere. The replay's page runs in a frame the replayer
    /// makes, which keeps this policy: nothing in it loads from the network
    /// either. Media may come only from the page itself or, for a video
    /// played from beside it, from its folder.
    fn content_security_policy(&self) -> String {
        let media = match &self.video {
            Some(video) if video.embedded() => " media-src data:;",
            // 'self' is the report's folder; some browsers give a file://
            // page no origin to match, so file: is allowed too. Nothing else
            // may load, so a page cannot send any file anywhere.
            Some(_) => " media-src 'self' file:;",
            None => "",
        };
        let scripts: &str = if self.replay.is_some() {
            &SCRIPT_HASHES_WITH_REPLAY
        } else {
            &SCRIPT_HASHES
        };
        // The page's own fonts are embedded. The replay's images and fonts
        // are too, and the player shows each from a blob: URL it makes once;
        // it empties every other URL in the replay, so nothing is fetched
        // from anywhere.
        let local = if self.replay.is_some() {
            "data: blob:"
        } else {
            "data:"
        };
        format!(
            "default-src 'none'; img-src {local}; font-src {local};{media} style-src 'unsafe-inline'; script-src {scripts}; \
             base-uri 'none'; form-action 'none'"
        )
    }
}

/// The end reason of a session stopped by `stepcast stop` or the popup.
const NORMAL_END: &str = "stopped";

/// Chrome's reasons for detaching the debugger, and the host's for saving
/// the sessions still open when it stopped, said plainly. Other reasons are
/// already sentences from stepcast and are shown as they are.
fn end_reason(reason: &str) -> String {
    match reason {
        "target_closed" => "the tab was closed".into(),
        "canceled_by_user" => "recording was canceled from Chrome's debugging banner".into(),
        "replaced_with_devtools" => "DevTools was opened on the tab".into(),
        "the browser closed the connection" => "Chrome closed its connection to the stepcast app".into(),
        _ if reason.starts_with("the host received SIG") => {
            "the stepcast app on this computer was stopped".into()
        }
        _ if reason.starts_with("the extension disconnected") => "the stepcast extension disconnected".into(),
        // The host could no longer read what Chrome sent (see `host::framing`).
        _ if reason.starts_with("reading message") || reason.starts_with("incoming message") => {
            "the connection between Chrome and stepcast broke".into()
        }
        _ => truncate(reason, model::MAX_NAME),
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{} {}", count(n), if n == 1 { one } else { many })
}

/// The notice of a report of a session recorded with redaction off.
pub const SECRETS_SHOWN: &str = "Secrets are not hidden in this report.";
/// The notice of a report the host redacted although the extension recorded
/// with redaction off (its version does not match the app's).
pub const SHOTS_UNCOVERED: &str = "The extension recorded with redaction off, so the screenshots may show what was typed in every field. The rest of the report is redacted.";

fn notices(rec: &Recording) -> Vec<String> {
    let mut notices = Vec::new();
    // First: whoever the report is passed on to must see it before anything else.
    if rec.unredacted {
        notices.push(SECRETS_SHOWN.to_string());
    } else if rec.shots_uncovered {
        notices.push(SHOTS_UNCOVERED.to_string());
    }
    if rec.dropped > 0 {
        let events = if rec.dropped == 1 {
            "event was"
        } else {
            "events were"
        };
        notices.push(format!(
            "The session reached its size limit: {} later {events} not saved, so the report ends early.",
            count(rec.dropped)
        ));
    }
    if rec.child_events_dropped > 0 {
        notices.push(format!(
            "The events of the page's frames on other sites and workers reached their share of the session: {} later \
             ones were not saved.",
            count(rec.child_events_dropped)
        ));
    }
    if let Some(skipped) = &rec.skipped_lines {
        let one = skipped.count == 1;
        notices.push(format!(
            "{} of events.jsonl could not be read and {} left out, so something that happened may be missing \
             (line {} {}). A newer stepcast may have written {}.",
            plural(skipped.count, "line", "lines"),
            if one { "is" } else { "are" },
            count(skipped.first_line),
            skipped.first_problem,
            if one { "it" } else { "them" },
        ));
    }
    if rec.end_reason.is_none() && rec.started_at > 0.0 {
        notices
            .push("The recording did not finish normally, so the end of the session may be missing.".into());
    }
    if let Some(problem) = &rec.meta_problem {
        notices.push(format!(
            "meta.json in the session folder {problem}, so the number of redacted values and of events not saved is unknown."
        ));
    }
    notices.extend(
        rec.debugger_free
            .iter()
            .map(|stretch| debugger_free_notice(rec, stretch)),
    );
    notices.extend(not_recorded_notice(rec));
    notices.extend(rec.skipped_shots.iter().map(|skipped| {
        format!(
            "{} not taken: {}.",
            plural(skipped.count, "screenshot was", "screenshots were"),
            skipped.reason
        )
    }));
    if rec.totals.console_from_extensions > 0 {
        notices.push(format!(
            "{} from other browser extensions' scripts {} left out of the console.",
            plural(
                rec.totals.console_from_extensions,
                "console message",
                "console messages"
            ),
            if rec.totals.console_from_extensions == 1 {
                "is"
            } else {
                "are"
            }
        ));
    }
    let mut cut = Vec::new();
    let omitted = rec.requests_omitted();
    if omitted > 0 {
        cut.push(format!(
            "the network table lists {} of {}: failed ones up to {}, unfinished ones up to {}, and the first {} others",
            count(rec.requests.len()),
            plural(rec.totals.requests, "request", "requests"),
            count(model::LISTED_REQUESTS),
            count(model::LISTED_PENDING),
            count(model::LISTED_REQUESTS)
        ));
    }
    if rec.totals.requests_closed_early > 0 {
        cut.push(format!(
            "more than {} requests were in flight at once, so the {} oldest are counted as unfinished, even if they finished later",
            count(model::MAX_OPEN),
            count(rec.totals.requests_closed_early)
        ));
    }
    if rec.totals.requests_without_detail > 0 {
        cut.push(format!(
            "{} show their URL and status but not their headers or body",
            plural(
                rec.totals.requests_without_detail,
                "listed request",
                "listed requests"
            )
        ));
    }
    if rec.console_omitted() > 0 {
        cut.push(format!(
            "the console table lists {} of {}: errors up to {}, and the first {} others",
            count(rec.console.len()),
            plural(rec.totals.console, "message", "messages"),
            count(model::LISTED_CONSOLE),
            count(model::LISTED_CONSOLE)
        ));
    }
    if rec.totals.timeline_omitted > 0 {
        cut.push(format!(
            "the steps list stops after {} steps and notes, leaving out {} more",
            count(model::LISTED_STEPS),
            count(rec.totals.timeline_omitted)
        ));
    }
    if rec.totals.navigations_omitted > 0 {
        cut.push(format!(
            "page changes stop being listed after {} rows, leaving out {} more",
            count(model::LISTED_NAVIGATIONS),
            count(rec.totals.navigations_omitted)
        ));
    }
    if !cut.is_empty() {
        notices.push(format!(
            "This session is too large to show in full: {}. The session folder's events.jsonl has everything.",
            cut.join("; ")
        ));
    }
    notices
}

/// Which frames on other sites and workers the recording could not
/// follow, whose requests and console messages are so missing.
fn not_recorded_notice(rec: &Recording) -> Option<String> {
    if rec.not_recorded.is_empty() {
        return None;
    }
    let mut said: Vec<String> = rec
        .not_recorded
        .iter()
        .map(|missing| {
            let what = match &missing.target {
                Some(target) => format!("a {}", target.describe()),
                None => "frames on other sites and workers".to_string(),
            };
            let times = if missing.count > 1 {
                format!(" ({} times)", count(missing.count))
            } else {
                String::new()
            };
            match missing.reason.trim_end_matches('.') {
                "" => format!("{what}{times}"),
                reason => format!("{what}{times}: {reason}"),
            }
        })
        .collect();
    if rec.not_recorded_omitted > 0 {
        said.push(format!("{} more", count(rec.not_recorded_omitted)));
    }
    Some(format!(
        "The requests and console messages of some frames and workers were not recorded: {}.",
        said.join("; ")
    ))
}

/// Within this much of the start, a stretch without the debugger is taken
/// to cover the session from its start.
const FROM_THE_START_MS: Millis = 1000.0;

/// What a stretch recorded without the debugger is missing, and why it was.
fn debugger_free_notice(rec: &Recording, stretch: &model::DebuggerFree) -> String {
    let start = rec.started_at;
    let when = match (stretch.from - start < FROM_THE_START_MS, stretch.to) {
        (true, None) => "This session was recorded".to_string(),
        (true, Some(to)) => format!("Until {}, this session was recorded", relative(to, start)),
        (false, None) => format!(
            "From {} on, this session was recorded",
            relative(stretch.from, start)
        ),
        (false, Some(to)) => format!(
            "From {} to {}, this session was recorded",
            relative(stretch.from, start),
            relative(to, start)
        ),
    };
    format!(
        "{when} without Chrome's debugger: {}. Meanwhile network requests show no response bodies, cookies, sizes \
         or timing breakdown; \
         console messages come from a script in the page (the browser's own messages are missing), \
         service and shared workers' requests and every worker's console messages were not recorded, \
         screenshots were taken only while the tab was the one showing in its window, \
         and the replay saved none of the page's images and web fonts.",
        stretch.reason
    )
}

fn request_id(index: usize) -> String {
    format!("request-{}", index + 1)
}

fn console_id(index: usize) -> String {
    format!("console-{}", index + 1)
}

/// The id of the `number`th screenshot shown, from 1.
fn shot_id(number: usize) -> String {
    format!("shot-{number}")
}

fn timeline(rec: &Recording, image: &dyn Fn(&str) -> Option<Image>) -> Vec<TimelineRow> {
    let start = rec.started_at;
    let mut number = 0;
    // A step shows its page only when it is not the one already shown.
    let mut page = rec.url.as_str();
    // The row id and time of each screenshot shown, by file, for the
    // unchanged ones that repeat it.
    let mut shown: HashMap<&str, (String, String)> = HashMap::new();
    let mut shots = 0;
    let mut rows = Vec::with_capacity(rec.timeline.len());
    for entry in &rec.timeline {
        let time = relative(entry.at(), start);
        let plain = |marker: &str, class, title: String, detail: String| TimelineRow {
            at: (entry.at() - start).round() as i64,
            id: None,
            target: None,
            target_label: String::new(),
            time: time.clone(),
            marker: marker.to_string(),
            numbered: false,
            class,
            title,
            detail,
            hint: String::new(),
            image: None,
            pinned: false,
        };
        let row = match entry {
            Entry::Step {
                kind,
                element,
                value,
                url,
                navigation,
                via,
                ..
            } => {
                number += 1;
                let title = match navigation {
                    Some(navigation) => describe_navigation(*navigation, url, page),
                    None => describe_step(*kind, element, value.as_deref(), rec.unredacted),
                };
                let mut detail = if url.is_empty() || url == page {
                    String::new()
                } else {
                    page = url;
                    truncate(url, MAX_URL)
                };
                if !via.is_empty() {
                    let passed: Vec<String> = via
                        .iter()
                        .map(|address| truncate(&page_name(address, url), MAX_STEP_NAME))
                        .collect();
                    let line = format!("via {}", passed.join(", "));
                    detail = if detail.is_empty() {
                        line
                    } else {
                        format!("{detail}\n{line}")
                    };
                }
                TimelineRow {
                    numbered: true,
                    ..plain(&number.to_string(), "step", title, detail)
                }
            }
            // Not numbered: a note is not a step.
            // The dashed marker says it is a note; screen readers hear "Note".
            Entry::Note { text, .. } => plain("", "note", truncate(text, MAX_TIMELINE_TEXT), String::new()),
            Entry::Navigation {
                url, count, first, ..
            } => {
                page = url;
                match first {
                    Some(first) if *count > 1 => plain(
                        "→",
                        "nav",
                        format!("Opened {} pages", self::count(*count)),
                        format!("From {}\nto {}", truncate(first, MAX_URL), truncate(url, MAX_URL)),
                    ),
                    _ => plain("→", "nav", "Opened page".into(), truncate(url, MAX_URL)),
                }
            }
            Entry::Screenshot {
                label,
                file,
                unchanged,
                wait,
                ..
            } => {
                let detail = if label.is_empty() {
                    format!("At {time}")
                } else {
                    shot_label(label)
                };
                let hint = wait.as_ref().map(describe_wait).unwrap_or_default();
                // Not embedded again: the row links to the one it repeats.
                if *unchanged {
                    match shown.get(file.as_str()) {
                        Some((id, at)) => TimelineRow {
                            target: Some(id.clone()),
                            target_label: at.clone(),
                            hint,
                            ..plain("", "shot", format!("Screenshot unchanged since {at}"), detail)
                        },
                        None => TimelineRow {
                            hint,
                            ..plain("", "shot", "Screenshot unchanged".into(), detail)
                        },
                    }
                } else {
                    let image = image(file);
                    let title = if image.is_some() {
                        "Screenshot"
                    } else {
                        "Screenshot missing"
                    };
                    shots += 1;
                    let id = shot_id(shots);
                    shown.insert(file, (id.clone(), time.clone()));
                    TimelineRow {
                        id: Some(id),
                        image,
                        pinned: label == NOTE_LABEL,
                        hint,
                        ..plain("", "shot", title.into(), detail)
                    }
                }
            }
            Entry::ConsoleError { index, .. } => TimelineRow {
                target: Some(console_id(*index)),
                target_label: format!("console message {}", index + 1),
                ..plain(
                    "!",
                    "problem",
                    "Console error".into(),
                    truncate(&rec.console[*index].text, MAX_TIMELINE_TEXT),
                )
            },
            Entry::FailedRequest { index, .. } => {
                let request = &rec.requests[*index];
                TimelineRow {
                    target: Some(request_id(*index)),
                    target_label: format!("request {}", index + 1),
                    ..plain(
                        "!",
                        "problem",
                        format!("Request failed: {}", status_label(request)),
                        format!("{} {}", request.method, truncate(&request.url, MAX_URL)),
                    )
                }
            }
        };
        rows.push(row);
    }
    rows
}

/// How long no request must be in flight for the page to have settled, as
/// a step's screenshot waits (NETWORK_QUIET_MS in extension/src/settle.js).
const QUIET_MS: Millis = 500.0;
/// A request open longer than this (a long poll, a stream, a server that
/// never answers) holds the page up no longer, as a step's screenshot waits
/// no longer (SETTLE_CAP_MS).
const LONG_REQUEST_MS: Millis = 3000.0;
/// A page still busy this long after the recording began is busy by nature
/// (it polls): its first quiet moment says nothing of its first load.
const OPENING_CAP_MS: Millis = 10_000.0;
/// Requests that may stay open as long as the page, or that it does not
/// wait for (IGNORED_REQUEST_TYPES in extension/src/settle.js).
const UNAWAITED: [&str; 6] = [
    "WebSocket",
    "EventSource",
    "Media",
    "Ping",
    "CSPViolationReport",
    "Prefetch",
];

/// [`opening_moment`] in whole milliseconds after the recording started.
fn opening_at(rec: &Recording, changes: Option<&[replay::Change]>) -> Option<i64> {
    opening_moment(rec, changes).map(|at| (at - rec.started_at).round() as i64)
}

/// Nodes a burst of changes adds and removes, at least, to be the page
/// coming in rather than a toast or a badge.
const MIN_CHANGED_NODES: u32 = 5;

/// Where the replay and the video open: the first meaningful moment, not
/// the first frame, which shows what was on screen when recording began,
/// often a page still loading (a spinner).
///
/// With a replay, that is once the page first came in and rested: the end
/// of the first burst of changes to its elements (bursts are [`QUIET_MS`]
/// apart, and add or remove [`MIN_CHANGED_NODES`] at least) that began
/// within [`OPENING_CAP_MS`] of the start, and that the page then left
/// alone for [`RESTED_MS`], or until the first step or note; [`QUIET_MS`]
/// after it. A spinner turns into the page then, even when the request it
/// waited for began before the recording, which the network does not show;
/// a page that keeps changing (a carousel, a feed) opens after its first
/// change that rested, not its last. Without a replay, the network says it:
/// once the requests in flight at the start were quiet for [`QUIET_MS`], if
/// that came within [`OPENING_CAP_MS`]. Either way never after the first
/// step or note, if that came within [`OPENING_CAP_MS`]: the page as the
/// person acted on it.
///
/// `None` when nothing came in after the start: the players open at 0.
/// Either way the reader can go back to 0.
pub fn opening_moment(rec: &Recording, changes: Option<&[replay::Change]>) -> Option<Millis> {
    let start = rec.started_at;
    let first_step = rec
        .timeline
        .iter()
        .find(|entry| matches!(entry, Entry::Step { .. } | Entry::Note { .. }))
        .map(Entry::at);
    let came_in = match changes {
        Some(changes) => first_rested_burst(changes, start, first_step),
        None => network_quiet(rec, start),
    };
    // Never after the first step. A page whose network never rested in
    // time opens at the first step only if that came within the cap.
    let at = match (came_in?, first_step) {
        (came_in, Some(step)) if came_in.is_finite() || step <= start + OPENING_CAP_MS => came_in.min(step),
        (came_in, _) => came_in,
    };
    (at > start + QUIET_MS && at < rec.ended_at).then_some(at)
}

/// How long the page must be left alone after a burst of changes for it to
/// have come in, rather than be changing all along.
const RESTED_MS: Millis = 1500.0;

/// The bursts of changes to the page's elements after `start` and before
/// `until`: changes less than [`QUIET_MS`] apart are one. Each is (first
/// change, last change, nodes changed).
fn bursts(changes: &[replay::Change], start: Millis, until: Millis) -> Vec<(Millis, Millis, u32)> {
    let mut bursts: Vec<(Millis, Millis, u32)> = Vec::new();
    for change in changes.iter().filter(|c| c.at > start && c.at < until) {
        match bursts.last_mut() {
            Some((_, to, nodes)) if change.at - *to < QUIET_MS => {
                *to = change.at;
                *nodes = nodes.saturating_add(change.nodes);
            }
            _ => bursts.push((change.at, change.at, change.nodes)),
        }
    }
    bursts
}

/// [`QUIET_MS`] after the first burst of changes to the page's elements
/// that began after `start`, within [`OPENING_CAP_MS`] and before `step`,
/// changed [`MIN_CHANGED_NODES`] at least, and was followed by
/// [`RESTED_MS`] without a change, or by `step` sooner, or ran into the cap
/// still changing.
fn first_rested_burst(changes: &[replay::Change], start: Millis, step: Option<Millis>) -> Option<Millis> {
    // Only what came before the cap and the first step: a page still
    // changing then opens at the end of what was seen, never later.
    let cap = (start + OPENING_CAP_MS).min(step.unwrap_or(Millis::INFINITY));
    let bursts = bursts(changes, start, cap);
    // Every change's time, in order, for the change after a burst, before
    // the cap or past it.
    let mut times: Vec<Millis> = changes.iter().map(|c| c.at).collect();
    times.sort_by(Millis::total_cmp);
    for &(_, to, nodes) in &bursts {
        if nodes < MIN_CHANGED_NODES {
            continue;
        }
        let next = times
            .get(times.partition_point(|at| *at <= to))
            .copied()
            .unwrap_or(Millis::INFINITY);
        // A burst still going on at the cap is taken as it was by then; one
        // the page changed again soon after, cap or not, did not rest.
        let runs_into_cap = next >= cap && next - to < QUIET_MS;
        let rested = runs_into_cap || next - to >= RESTED_MS || step.is_some_and(|step| step <= next);
        if rested {
            return Some(to + QUIET_MS);
        }
    }
    None
}

/// When the requests in flight from `start` on were first quiet for
/// [`QUIET_MS`]; never (infinity) when not within [`OPENING_CAP_MS`];
/// `None` when they were quiet from the start.
fn network_quiet(rec: &Recording, start: Millis) -> Option<Millis> {
    let mut busy: Vec<(Millis, Millis)> = rec
        .requests
        .iter()
        .filter(|r| !UNAWAITED.contains(&r.resource_type.as_str()))
        .map(|r| {
            let end = r.finished_at.unwrap_or(Millis::INFINITY);
            (r.started_at.max(start), end.min(r.started_at + LONG_REQUEST_MS))
        })
        .filter(|(from, to)| to > from)
        .collect();
    busy.sort_by(|a, b| a.0.total_cmp(&b.0));
    // The end of the first stretch of requests that one at least QUIET_MS
    // long follows.
    let mut until = start;
    for (from, to) in busy {
        if from - until >= QUIET_MS {
            break;
        }
        until = until.max(to);
    }
    let settled = until + QUIET_MS;
    match until > start {
        false => None,
        true if settled <= start + OPENING_CAP_MS => Some(settled),
        true => Some(Millis::INFINITY),
    }
}

/// A screenshot's label as the recorder wrote it ("start", "after click"),
/// said in the reader's words: "Recording started", "After click".
fn shot_label(label: &str) -> String {
    match label {
        "start" => "Recording started".into(),
        "end" => "Recording stopped".into(),
        NOTE_LABEL => "For the note".into(),
        "after navigate" => "After page load".into(),
        "after input" => "After typing".into(),
        _ => {
            let mut chars = label.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        }
    }
}

/// How a step's screenshot waited for the page, for its row's tooltip:
/// `Settled after 1.2s`, `Page still busy after 3.0s (network)`.
fn describe_wait(wait: &ShotWait) -> String {
    let after = seconds(wait.ms as Millis);
    let busy = || {
        let reasons: Vec<&str> = wait
            .busy
            .iter()
            .map(|busy| match busy {
                Busy::Navigation => "new page loading",
                Busy::Network => "network",
                Busy::Dom => "page changing",
                Busy::Animation => "animations",
            })
            .collect();
        if reasons.is_empty() {
            String::new()
        } else {
            format!(" ({})", reasons.join(", "))
        }
    };
    match wait.outcome {
        WaitOutcome::Settled => format!("Settled after {after}"),
        WaitOutcome::Timeout => format!("Page still busy after {after}{}", busy()),
        WaitOutcome::NextStep => format!("Taken at the next step, after {after}{}", busy()),
    }
}

/// The label of the screenshot taken for a note (see `Recorder.mark` in
/// extension/src/recorder.js).
const NOTE_LABEL: &str = "note";

/// Leaves screenshots out until those left take at most `budget` bytes, and
/// says so. The first, the last and the notes' screenshots are kept, and the
/// others that fit are spread evenly over the session. Notes too many for the
/// budget are thinned in the same way; the first and last never are. Every
/// screenshot stays in the session folder.
fn limit_screenshots(rows: &mut [TimelineRow], budget: u64) -> Option<String> {
    let shots: Vec<(usize, u64, bool)> = rows
        .iter()
        .enumerate()
        .filter_map(|(i, row)| row.image.as_ref().map(|image| (i, image.size(), row.pinned)))
        .collect();
    let total: u64 = shots.iter().map(|(_, size, _)| size).sum();
    if total <= budget {
        return None;
    }
    let mut keep = vec![false; shots.len()];
    let ends = [Some(0), shots.len().checked_sub(1).filter(|last| *last > 0)];
    let mut room = budget;
    for n in ends.into_iter().flatten() {
        keep[n] = true;
        room = room.saturating_sub(shots[n].1);
    }
    for pinned in [true, false] {
        let group: Vec<(usize, u64)> = shots
            .iter()
            .enumerate()
            .filter(|(n, shot)| !keep[*n] && shot.2 == pinned)
            .map(|(n, shot)| (n, shot.1))
            .collect();
        for n in spread(&group, room) {
            keep[n] = true;
            room -= shots[n].1;
        }
    }
    let mut kept = 0;
    for ((i, ..), keep) in shots.iter().zip(keep) {
        if keep {
            kept += 1;
            continue;
        }
        let row = &mut rows[*i];
        row.image = None;
        row.title = "Screenshot not included".into();
    }
    Some(format!(
        "The screenshots take {} MB, more than a report holds: {} of {} are shown, the first, the last and \
         those of notes before others, which are spread evenly over the session. \
         All of them are in the session folder's shots folder.",
        megabytes(total),
        count(kept),
        count(shots.len())
    ))
}

/// The most of `group`, pictures as `(key, bytes)` in order, that fit in
/// `room` bytes when taken evenly from it: their keys. One too large to fit
/// on its own is passed over.
fn spread(group: &[(usize, u64)], room: u64) -> Vec<usize> {
    let group: Vec<(usize, u64)> = group.iter().copied().filter(|(_, size)| *size <= room).collect();
    let group = group.as_slice();
    // `k` of the pictures, each from the middle of its `k`th of the group.
    let pick = |k: usize| (0..k).map(move |i| group[(2 * i + 1) * group.len() / (2 * k)]);
    let fits = |k: usize| pick(k).map(|(_, size)| size).sum::<u64>() <= room;
    let (mut most, mut limit) = (0, group.len());
    while most < limit {
        let k = (most + limit).div_ceil(2);
        if fits(k) {
            most = k;
        } else {
            limit = k - 1;
        }
    }
    pick(most).map(|(key, _)| key).collect()
}

/// `12.4`: bytes as megabytes (10⁶ bytes, as attachment limits count them)
/// to one decimal, rounded up so a size over a limit never reads as under it.
fn megabytes(bytes: u64) -> String {
    let tenths = bytes.div_ceil(100_000);
    let whole = usize::try_from(tenths / 10).unwrap_or(usize::MAX);
    format!("{}.{}", count(whole), tenths % 10)
}

/// Takes the link off unchanged screenshots whose earlier screenshot has no
/// picture in the report (left out, or missing), so none leads to a row
/// without one; they still say when the page last looked that way.
fn unlink_pictureless(rows: &mut [TimelineRow]) {
    let pictureless: HashSet<String> = rows
        .iter()
        .filter(|row| row.image.is_none())
        .filter_map(|row| row.id.clone())
        .collect();
    for row in rows {
        if row.class == "shot" && row.target.as_ref().is_some_and(|id| pictureless.contains(id)) {
            row.target = None;
        }
    }
}

/// "Clicked button “Create project”", "Entered “sam” in textbox “Email”".
/// A password's value shows only in a session recorded with redaction off
/// (`unredacted`).
pub fn describe_step(kind: StepKind, element: &Element, value: Option<&str>, unredacted: bool) -> String {
    let what = if !element.role.is_empty() {
        element.role.as_str()
    } else if !element.tag.is_empty() {
        element.tag.as_str()
    } else {
        "element"
    };
    let target = if element.name.is_empty() {
        what.to_string()
    } else {
        format!("{what} “{}”", truncate(&element.name, MAX_STEP_NAME))
    };
    // The extension never sends password values; if one slips through, it
    // still does not reach a report people share, unless redaction was off.
    let secret = !unredacted && element.input_type.eq_ignore_ascii_case("password");
    match (kind, value) {
        (StepKind::Click, _) => format!("Clicked {target}"),
        (StepKind::Input, Some(_)) if secret => format!("Entered a password in {target}"),
        (StepKind::Input, Some(value)) => {
            format!("Entered “{}” in {target}", truncate(value, MAX_STEP_NAME))
        }
        (StepKind::Input, None) => format!("Changed {target}"),
        (StepKind::Submit, _) => format!("Submitted {target}"),
        // Named by describe_navigation, which knows the page it left.
        (StepKind::Navigate, _) => "Opened a page".into(),
    }
}

/// "Opened /projects/123", "Went back to /projects", "Reloaded /projects":
/// a page-change step to `url`, from the page `from`. A page on the same
/// site is named by its path, query and #hash; one elsewhere by its host too.
pub fn describe_navigation(navigation: Navigation, url: &str, from: &str) -> String {
    let page = truncate(&page_name(url, from), MAX_STEP_NAME);
    match navigation {
        Navigation::Open => format!("Opened {page}"),
        Navigation::Back => format!("Went back to {page}"),
        Navigation::Forward => format!("Went forward to {page}"),
        Navigation::Reload => format!("Reloaded {page}"),
    }
}

/// `url` as short as it reads unmistakably after `from`: its path, query
/// and #hash on the same site (`/projects/123?tab=runs`), with its host on
/// another (`docs.example.com/start`), or whole when it has no host
/// (`about:blank`). An empty address is "a page".
fn page_name(url: &str, from: &str) -> String {
    let Some(site) = model::origin(url) else {
        return if url.is_empty() {
            "a page".into()
        } else {
            url.into()
        };
    };
    let rest = &url[site.len()..];
    let path = if rest.starts_with('/') {
        rest.to_string()
    } else {
        format!("/{rest}")
    };
    if model::origin(from).is_some_and(|other| other.eq_ignore_ascii_case(site)) {
        return path;
    }
    let host = &site[site.find("://").map_or(0, |i| i + 3)..];
    if path == "/" {
        host.into()
    } else {
        format!("{host}{path}")
    }
}

fn status_label(r: &Request) -> String {
    match (&r.failure, r.status) {
        // The server's answer says more than the page giving up on it afterwards.
        (_, Some(status)) if r.error_status() => status.to_string(),
        _ if r.canceled => "canceled".into(),
        (Some(error), _) => error.clone(),
        (None, Some(status)) => status.to_string(),
        (None, None) => "pending".into(),
    }
}

pub(super) fn relative(at: Millis, start: Millis) -> String {
    seconds(at - start)
}

/// `4.2s` under a minute, then `1:05.3` and `1:02:05.3`.
fn seconds(ms: Millis) -> String {
    let tenths = (ms.max(0.0) / 100.0).round() as u64;
    let (minutes, tenths) = (tenths / 600, tenths % 600);
    let secs = format!("{}.{}", tenths / 10, tenths % 10);
    match (minutes / 60, minutes % 60) {
        (0, 0) => format!("{secs}s"),
        (0, m) => format!("{m}:{secs:0>4}"),
        (h, m) => format!("{h}:{m:02}:{secs:0>4}"),
    }
}

/// The Gregorian date `days` after 1970-01-01, by Howard Hinnant's
/// `civil_from_days` (<https://howardhinnant.github.io/date_algorithms.html>).
pub(super) fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::store::SessionMeta;
    use crate::protocol::{CaptureMode, Record};
    use crate::report::model::tests::cdp;
    use serde_json::json;

    /// A panel's data as a value.
    fn data(packed: &str) -> serde_json::Value {
        panels::unpack(packed)
    }

    fn element(role: &str, name: &str) -> Element {
        Element {
            role: role.into(),
            name: name.into(),
            ..Element::default()
        }
    }

    fn page(records: &[Record], meta: Option<&SessionMeta>) -> (Recording, String) {
        let rec = Recording::from_records(records, meta);
        let html = ReportPage::new(&rec, &|_| None).render().unwrap();
        (rec, html)
    }

    #[test]
    fn step_descriptions() {
        assert_eq!(
            describe_step(StepKind::Click, &element("button", "Create project"), None, false),
            "Clicked button “Create project”"
        );
        assert_eq!(
            describe_step(
                StepKind::Input,
                &element("textbox", "Email"),
                Some("sam@x.test"),
                false
            ),
            "Entered “sam@x.test” in textbox “Email”"
        );
        assert_eq!(
            describe_step(StepKind::Submit, &Element::default(), None, false),
            "Submitted element"
        );
    }

    #[test]
    fn password_values_are_never_shown() {
        let field = Element {
            input_type: "password".into(),
            ..element("textbox", "Password")
        };
        assert_eq!(
            describe_step(StepKind::Input, &field, Some("hunter2"), false),
            "Entered a password in textbox “Password”"
        );
        // Recorded with redaction off: the value is what the person asked to see.
        assert_eq!(
            describe_step(StepKind::Input, &field, Some("hunter2"), true),
            "Entered “hunter2” in textbox “Password”"
        );
    }

    #[test]
    fn times_are_relative_seconds() {
        assert_eq!(relative(2500.0, 1000.0), "1.5s");
        assert_eq!(relative(500.0, 1000.0), "0.0s");
        assert_eq!(seconds(59_960.0), "1:00.0", "rounding carries into minutes");
        assert_eq!(seconds(65_300.0), "1:05.3");
        assert_eq!(seconds(3_725_300.0), "1:02:05.3");
    }

    #[test]
    fn the_info_pane_says_where_and_how_it_was_recorded() {
        use crate::protocol::{EnvironmentPhase, Software};
        let reading = |viewport: (u32, u32), url: &str| crate::protocol::Environment {
            browser: Some(Software {
                name: "Google Chrome".into(),
                version: "143.0.7499.40".into(),
            }),
            os: Some(Software {
                name: "Windows".into(),
                version: "15.0.0".into(),
            }),
            viewport: Some(crate::protocol::Size {
                width: viewport.0,
                height: viewport.1,
            }),
            zoom: Some(1.25),
            timezone: Some("Asia/Kolkata".into()),
            utc_offset_minutes: Some(330),
            url: Some(url.into()),
            extension_version: Some("0.1.2".into()),
            ..Default::default()
        };
        let environment = |t: Millis, phase, viewport, url: &str| Record::Environment {
            t,
            phase,
            info: reading(viewport, url),
            host: "0.1.0".into(),
        };
        let start = 1_766_570_400_000.0;
        let (_, html) = page(
            &[
                session_start(),
                environment(
                    start + 5.0,
                    EnvironmentPhase::Start,
                    (1280, 720),
                    "https://a.test/",
                ),
                Record::CaptureMode {
                    t: start + 400.0,
                    mode: CaptureMode::NoDebugger,
                    reason: "Chrome refused the debugger".into(),
                },
                environment(
                    start + 600.0,
                    EnvironmentPhase::Change,
                    (800, 600),
                    "https://a.test/b",
                ),
                environment(
                    start + 990.0,
                    EnvironmentPhase::End,
                    (800, 600),
                    "https://a.test/done",
                ),
                end("stopped"),
            ],
            None,
        );
        let info = &html[html.find("id=\"info\"").unwrap()..];
        for text in [
            "Google Chrome 143.0.7499.40",
            "Windows 11 (15.0.0)",
            "1280 × 720",
            "Then 800 × 600 at 0.6s",
            "125 %",
            "Asia/Kolkata (UTC+05:30)",
            "2025-12-24 15:30:00 (UTC+05:30)",
            "https://a.test/done",
            "0.0s–0.4s with the debugger; 0.4s–1.0s without it (Chrome refused the debugger)",
            "app 0.1.0, extension 0.1.2",
            "Not asked for",
            "Not recorded",
        ] {
            assert!(info.contains(text), "{text} is not in the Info pane: {info}");
        }
    }

    #[test]
    fn a_session_from_before_the_environment_says_what_it_can() {
        let (_, html) = page(&[session_start(), end("stopped")], None);
        let info = &html[html.find("id=\"info\"").unwrap()..];
        assert!(info.contains("not recorded"), "{info}");
        assert!(info.contains("2025-12-24 10:00:00 (UTC)"), "{info}");
        assert!(info.contains("With the debugger throughout"), "{info}");
        // The day is said once, on Started; Ended the same day says only the time.
        assert!(info.contains("<dt>Ended</dt><dd>10:00:01 (UTC)</dd>"), "{info}");
        assert_eq!(html.matches("2025-12-24").count(), 1, "{html}");
    }

    fn session_start() -> Record {
        Record::SessionStart {
            t: 1_766_570_400_000.0,
            url: "https://a.test/".into(),
            title: String::new(),
            redacted: true,
        }
    }

    fn end(reason: &str) -> Record {
        Record::SessionEnd {
            t: 1_766_570_401_000.0,
            reason: reason.into(),
        }
    }

    #[test]
    fn a_report_recorded_with_redaction_off_says_so_first() {
        let rec = Recording::from_records(&[session_start(), end("stopped")], Some(&SessionMeta::default()));
        assert!(ReportPage::new(&rec, &|_| None).notices.is_empty());
        let meta = SessionMeta {
            redacted: false,
            dropped: 1,
            ..SessionMeta::default()
        };
        let rec = Recording::from_records(&[session_start(), end("stopped")], Some(&meta));
        let page = ReportPage::new(&rec, &|_| None);
        assert_eq!(page.notices.len(), 2);
        assert_eq!(page.notices[0], SECRETS_SHOWN);
        let html = page.render().unwrap();
        assert!(html.contains("Nothing in this report was redacted."));
        assert!(!html.contains("Known secrets in text were redacted."));
        let redaction = page
            .info
            .iter()
            .flat_map(|group| &group.rows)
            .find(|row| row.label == "Redaction")
            .expect("redaction row");
        assert!(redaction.value.starts_with("Off for this recording"));
    }

    #[test]
    fn a_report_redacted_against_what_the_extension_said_warns_about_its_screenshots() {
        let meta = SessionMeta {
            shots_uncovered: true,
            ..SessionMeta::default()
        };
        let rec = Recording::from_records(&[session_start(), end("stopped")], Some(&meta));
        assert_eq!(ReportPage::new(&rec, &|_| None).notices, [SHOTS_UNCOVERED]);
    }

    #[test]
    fn events_of_frames_and_workers_past_their_share_are_noted() {
        let meta = SessionMeta {
            child_events_dropped: 1200,
            ..SessionMeta::default()
        };
        let rec = Recording::from_records(&[session_start(), end("stopped")], Some(&meta));
        assert_eq!(
            ReportPage::new(&rec, &|_| None).notices,
            [
                "The events of the page's frames on other sites and workers reached their share of the session: 1,200 \
              later ones were not saved."
            ]
        );
    }

    #[test]
    fn incomplete_sessions_say_so() {
        let meta = SessionMeta {
            dropped: 3,
            ..SessionMeta::default()
        };

        let rec = Recording::from_records(&[session_start(), end("stopped")], Some(&meta));
        let page = ReportPage::new(&rec, &|_| None);
        assert_eq!(
            page.notices,
            ["The session reached its size limit: 3 later events were not saved, so the report ends early."]
        );
        assert_eq!(page.ended, None);
        assert!(page.render().unwrap().contains("3 later events were not saved"));

        let rec = Recording::from_records(&[session_start()], None);
        let page = ReportPage::new(&rec, &|_| None);
        assert_eq!(page.notices.len(), 1);
        assert!(page.notices[0].starts_with("The recording did not finish normally"));

        let mut rec = Recording::from_records(&[session_start(), end("stopped")], None);
        rec.meta_problem = Some("is not valid JSON (column 3)".into());
        let page = ReportPage::new(&rec, &|_| None);
        assert!(
            page.notices[0].starts_with("meta.json in the session folder is not valid JSON (column 3), so"),
            "{:?}",
            page.notices
        );
    }

    #[test]
    fn stretches_without_the_debugger_and_skipped_screenshots_are_noted() {
        let start = session_start();
        let at = |ms: f64| 1_766_570_400_000.0 + ms;
        let mode = |ms: f64, mode: CaptureMode, reason: &str| Record::CaptureMode {
            t: at(ms),
            mode,
            reason: reason.into(),
        };
        let skipped = |ms: f64| Record::ShotSkipped {
            t: at(ms),
            label: "after click".into(),
            reason: "the tab was not the one showing in its window".into(),
        };
        let records = [
            start.clone(),
            mode(
                2_000.0,
                CaptureMode::NoDebugger,
                "Chrome cut off the debugger while the tab stayed open",
            ),
            skipped(3_000.0),
            skipped(4_000.0),
            mode(
                5_000.0,
                CaptureMode::Debugger,
                "Chrome let stepcast debug the tab again",
            ),
            mode(7_000.0, CaptureMode::NoDebugger, "DevTools was opened on the tab"),
            end("stopped"),
        ];
        let rec = Recording::from_records(&records, None);
        let notices = ReportPage::new(&rec, &|_| None).notices;
        assert!(
            notices.iter().any(|n| n.starts_with(
                "From 2.0s to 5.0s, this session was recorded without Chrome's debugger: Chrome cut off the debugger while the tab stayed open. Meanwhile network requests show no response bodies"
            )),
            "{notices:?}"
        );
        assert!(
            notices.iter().any(|n| n.contains(
                "service and shared workers' requests and every worker's console messages were not recorded"
            )),
            "{notices:?}"
        );
        assert!(
            notices.iter().any(|n| n
                .starts_with("From 7.0s on, this session was recorded without Chrome's debugger: DevTools")),
            "{notices:?}"
        );
        assert!(
            notices.contains(
                &"2 screenshots were not taken: the tab was not the one showing in its window.".to_string()
            ),
            "{notices:?}"
        );

        let from_the_start = [
            start,
            mode(5.0, CaptureMode::NoDebugger, "Chrome refused the debugger"),
            end("stopped"),
        ];
        let rec = Recording::from_records(&from_the_start, None);
        let notices = ReportPage::new(&rec, &|_| None).notices;
        assert!(
            notices[0].starts_with(
                "This session was recorded without Chrome's debugger: Chrome refused the debugger."
            ),
            "{notices:?}"
        );
        // Not the tab closing: the session still ends as it did.
        assert_eq!(ReportPage::new(&rec, &|_| None).ended, None);
    }

    #[test]
    fn frames_and_workers_not_recorded_are_noted() {
        let missing = |params: serde_json::Value| Record::Cdp {
            t: 1_766_570_400_500.0,
            method: "Target.notRecorded".into(),
            params,
        };
        let records = [
            session_start(),
            missing(serde_json::json!({"reason": "Chrome 124 cannot debug them."})),
            missing(
                serde_json::json!({"reason": "it closed before it could be followed",
                "stepcastTarget": {"type": "service_worker", "origin": "https://a.test"}}),
            ),
            missing(
                serde_json::json!({"reason": "it closed before it could be followed",
                "stepcastTarget": {"type": "service_worker", "origin": "https://a.test"}}),
            ),
            end("stopped"),
        ];
        let rec = Recording::from_records(&records, None);
        let notices = ReportPage::new(&rec, &|_| None).notices;
        assert!(
            notices.contains(
                &"The requests and console messages of some frames and workers were not recorded: frames on \
                  other sites and workers: Chrome 124 cannot debug them; a service worker on https://a.test \
                  (2 times): it closed before it could be followed."
                    .to_string()
            ),
            "{notices:?}"
        );
        let rec = Recording::from_records(&[session_start(), end("stopped")], None);
        assert!(ReportPage::new(&rec, &|_| None).notices.is_empty());
    }

    #[test]
    fn end_reasons_are_plain_sentences() {
        let ended = |reason: &str| {
            let rec = Recording::from_records(&[session_start(), end(reason)], None);
            ReportPage::new(&rec, &|_| None).ended
        };
        assert_eq!(ended("target_closed").as_deref(), Some("the tab was closed"));
        assert_eq!(
            ended("canceled_by_user").as_deref(),
            Some("recording was canceled from Chrome's debugging banner")
        );
        // The host's reasons, from `host::run` and its signal handler.
        assert_eq!(
            ended("the browser closed the connection").as_deref(),
            Some("Chrome closed its connection to the stepcast app")
        );
        assert_eq!(
            ended("the host received SIGTERM").as_deref(),
            Some("the stepcast app on this computer was stopped")
        );
        assert_eq!(
            ended("reading message body: failed to fill whole buffer").as_deref(),
            Some("the connection between Chrome and stepcast broke")
        );
        assert_eq!(
            ended("could not start: no debugger").as_deref(),
            Some("could not start: no debugger"),
            "stepcast's own sentences are shown as they are"
        );
        assert_eq!(ended("stopped"), None);
        assert_eq!(ended(""), None);
        let (_, html) = page(&[session_start(), end("target_closed")], None);
        assert!(html.contains("Ended early: the tab was closed"), "{html}");
    }

    #[test]
    fn problems_link_to_their_details() {
        let records = [
            cdp(
                1.0,
                "Network.requestWillBeSent",
                json!({"requestId": "1", "type": "Script", "request": {"method": "GET", "url": "https://a.test/a.js",
                    "headers": {"Cookie": "x".repeat(model::MAX_HEADER_VALUE + 10), "Accept": "*/*"}}}),
            ),
            cdp(
                2.0,
                "Network.responseReceived",
                json!({"requestId": "1", "response": {"status": 404, "fromDiskCache": true}}),
            ),
            cdp(
                3.0,
                "Runtime.exceptionThrown",
                json!({"exceptionDetails": {"text": "Uncaught boom"}}),
            ),
        ];
        let rec = Recording::from_records(&records, None);
        let page = ReportPage::new(&rec, &|_| None);
        let targets: Vec<_> = page.timeline.iter().map(|r| r.target.as_deref()).collect();
        assert_eq!(targets, [Some("request-1"), Some("console-1")]);
        assert_eq!(data(&page.network)["rows"][0]["id"], "request-1");
        assert_eq!(data(&page.console)["rows"][0]["id"], "console-1");
        assert_eq!(data(&page.network)["rows"][0]["from"], "disk cache");
        let entry = &data(&page.network)["har"]["log"]["entries"][0];
        let headers = entry["request"]["headers"].as_array().unwrap();
        assert_eq!(headers[0]["name"], "Cookie");
        assert_eq!(
            headers[0]["value"].as_str().unwrap().chars().count(),
            model::MAX_HEADER_VALUE + 1,
            "cut, with an ellipsis"
        );
        assert_eq!(headers[1]["value"], "*/*");

        let html = page.render().unwrap();
        assert!(html.contains(r##"href="#request-1""##));
        assert!(html.contains(r#"aria-label="Show details of request 1""#));
        assert!(html.contains(r#"aria-label="Show details of console message 1""#));
        assert!(html.contains(r#"id="network-data""#));
        assert!(html.contains(r#"id="console-data""#));
    }

    #[test]
    fn unknown_values_show_a_dash() {
        let records = [cdp(
            1.0,
            "Network.requestWillBeSent",
            json!({"requestId": "1", "request": {"method": "GET", "url": "https://a.test/"}}),
        )];
        let rec = Recording::from_records(&records, None);
        let page = ReportPage::new(&rec, &|_| None);
        let redacted = page
            .info
            .iter()
            .flat_map(|group| &group.rows)
            .find(|row| row.label == "Values redacted")
            .unwrap();
        assert_eq!(redacted.value, "not recorded");
        assert_eq!(data(&page.network)["rows"][0]["state"], "pending");
        assert!(data(&page.network)["rows"][0]["end"].is_null());
    }

    #[test]
    fn cancelled_requests_are_marked_but_not_failed() {
        let records = [
            cdp(
                1.0,
                "Network.requestWillBeSent",
                json!({"requestId": "1", "request": {"method": "GET", "url": "https://a.test/"}}),
            ),
            cdp(
                2.0,
                "Network.loadingFailed",
                json!({"requestId": "1", "errorText": "net::ERR_ABORTED", "canceled": true}),
            ),
        ];
        let rec = Recording::from_records(&records, Some(&SessionMeta::default()));
        let page = ReportPage::new(&rec, &|_| None);
        assert_eq!(data(&page.network)["rows"][0]["state"], "canceled");
        assert_eq!(data(&page.network)["rows"][0]["bad"], false);
        assert!(page.timeline.is_empty());
    }

    #[test]
    fn missing_screenshots_say_so() {
        let records = [
            Record::Shot {
                t: 1.0,
                label: "after save".into(),
                file: "shots/0001.jpg".into(),
                unchanged: false,
                wait: None,
            },
            Record::Shot {
                t: 1500.0,
                label: String::new(),
                file: "shots/0002.jpg".into(),
                unchanged: false,
                wait: None,
            },
        ];
        let (rec, html) = page(&records, None);
        let page = ReportPage::new(&rec, &|_| None);
        assert_eq!(page.timeline[0].title, "Screenshot missing");
        assert_eq!(page.timeline[0].detail, "After save");
        assert_eq!(page.timeline[1].detail, "At 1.5s", "never empty");
        assert!(html.contains("Screenshot missing"));
        assert!(!html.contains("<img"));
    }

    #[test]
    fn step_screenshots_say_how_long_they_waited_for_the_page() {
        let shot = |t: f64, label: &str, wait: Option<ShotWait>| Record::Shot {
            t,
            label: label.into(),
            file: "shots/0001.webp".into(),
            unchanged: false,
            wait,
        };
        let wait = |ms: u64, outcome: WaitOutcome, busy: Vec<Busy>| {
            Some(ShotWait {
                step: 0.0,
                ms,
                outcome,
                busy,
            })
        };
        let records = [
            shot(0.0, "start", None),
            shot(1.0, "after click", wait(1234, WaitOutcome::Settled, vec![])),
            shot(
                2.0,
                "after submit",
                wait(3000, WaitOutcome::Timeout, vec![Busy::Network, Busy::Dom]),
            ),
            shot(
                3.0,
                "after click",
                wait(
                    10000,
                    WaitOutcome::Timeout,
                    vec![Busy::Navigation, Busy::Animation],
                ),
            ),
            shot(
                4.0,
                "after input",
                wait(80, WaitOutcome::NextStep, vec![Busy::Network]),
            ),
        ];
        let (rec, html) = page(&records, None);
        let page = ReportPage::new(&rec, &|_| None);
        // The caption is the label in the reader's words; how long the
        // screenshot waited is the row's tooltip, never joined to it by a dot.
        let rows: Vec<(&str, &str)> = page
            .timeline
            .iter()
            .map(|row| (row.detail.as_str(), row.hint.as_str()))
            .collect();
        assert_eq!(
            rows,
            [
                ("Recording started", ""),
                ("After click", "Settled after 1.2s"),
                (
                    "After submit",
                    "Page still busy after 3.0s (network, page changing)"
                ),
                (
                    "After click",
                    "Page still busy after 10.0s (new page loading, animations)"
                ),
                ("After typing", "Taken at the next step, after 0.1s (network)"),
            ]
        );
        assert!(html.contains(r#"title="Settled after 1.2s""#));
        assert!(!html.contains(" · "), "no words joined by a dot");
    }

    #[test]
    fn unchanged_screenshots_link_to_the_one_they_repeat() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("shots")).unwrap();
        std::fs::write(tmp.path().join("shots/0001.webp"), b"RIFF\x04\0\0\0WEBP").unwrap();
        std::fs::write(tmp.path().join("shots/0002.jpg"), [0xff, 0xd8, 0xff]).unwrap();
        let shot = |t: f64, label: &str, file: &str, unchanged| Record::Shot {
            t,
            label: label.into(),
            file: file.into(),
            unchanged,
            wait: None,
        };
        let records = [
            shot(1000.0, "start", "shots/0001.webp", false),
            shot(2000.0, "after click", "shots/0001.webp", true),
            shot(3000.0, "after input", "shots/0002.jpg", false),
            shot(4000.0, "after submit", "shots/0002.jpg", true),
            // Names a screenshot no row shows (an edited events file).
            shot(5000.0, "after click", "shots/0009.webp", true),
        ];
        let rec = Recording::from_records(&records, None);
        let shots = crate::report::embed::Screenshots::new(tmp.path());
        let page = ReportPage::new(&rec, &|file| shots.get(file));
        let rows: Vec<_> = page
            .timeline
            .iter()
            .map(|r| {
                (
                    r.id.as_deref(),
                    r.title.as_str(),
                    r.target.as_deref(),
                    r.image.is_some(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                (Some("shot-1"), "Screenshot", None, true),
                (None, "Screenshot unchanged since 0.0s", Some("shot-1"), false),
                (Some("shot-2"), "Screenshot", None, true),
                (None, "Screenshot unchanged since 2.0s", Some("shot-2"), false),
                (None, "Screenshot unchanged", None, false),
            ]
        );
        assert_eq!(page.timeline[1].detail, "After click");

        let html = page.render().unwrap();
        assert_eq!(html.matches("<img").count(), 2, "each picture is embedded once");
        assert!(html.contains("data:image/webp;base64,"));
        assert!(html.contains("data:image/jpeg;base64,"));
        assert!(html.contains(r#"<li class="shot" id="shot-1">"#));
        assert!(html.contains(
            r##"<a class="jump" href="#shot-1" aria-label="Show the screenshot from 0.0s">Show screenshot</a>"##
        ));
        assert!(html.contains("Screenshot unchanged since 2.0s"));
    }

    #[test]
    fn unchanged_screenshots_do_not_link_to_a_row_without_a_picture() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("shots")).unwrap();
        std::fs::write(tmp.path().join("shots/0002.webp"), vec![0; 100]).unwrap();
        let shot = |t: f64, file: &str, unchanged| Record::Shot {
            t,
            label: "after click".into(),
            file: file.into(),
            unchanged,
            wait: None,
        };
        let records = [
            // Missing from the folder.
            shot(1000.0, "shots/0001.webp", false),
            shot(2000.0, "shots/0001.webp", true),
            shot(3000.0, "shots/0002.webp", false),
            shot(4000.0, "shots/0002.webp", true),
            // The same file twice (an edited events file) gets two ids.
            shot(5000.0, "shots/0002.webp", false),
        ];
        let rec = Recording::from_records(&records, None);
        let shots = crate::report::embed::Screenshots::new(tmp.path());
        let page = ReportPage::new(&rec, &|file| shots.get(file));
        let ids: Vec<_> = page.timeline.iter().map(|r| r.id.as_deref()).collect();
        assert_eq!(ids, [Some("shot-1"), None, Some("shot-2"), None, Some("shot-3")]);
        let targets: Vec<_> = page.timeline.iter().map(|r| r.target.as_deref()).collect();
        assert_eq!(targets, [None, None, None, Some("shot-2"), None]);
        assert_eq!(page.timeline[1].title, "Screenshot unchanged since 0.0s");

        // Left out by the budget: no link either.
        let mut rows = timeline(&rec, &|file| shots.get(file));
        limit_screenshots(&mut rows, 0).unwrap();
        assert!(rows.iter().any(|r| r.image.is_some()), "the first is kept");
        // The one linked to was the last, which is kept: leave it out too.
        for row in &mut rows {
            row.image = None;
        }
        unlink_pictureless(&mut rows);
        assert!(rows.iter().all(|r| r.target.is_none()));
    }

    #[test]
    fn unchanged_screenshots_take_nothing_from_the_budget() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("shots")).unwrap();
        std::fs::write(tmp.path().join("shots/0001.webp"), vec![0; 100]).unwrap();
        let records: Vec<_> = (0..10)
            .map(|i| Record::Shot {
                t: f64::from(i),
                label: format!("shot {i}"),
                file: "shots/0001.webp".into(),
                unchanged: i > 0,
                wait: None,
            })
            .collect();
        let rec = Recording::from_records(&records, None);
        let shots = crate::report::embed::Screenshots::new(tmp.path());
        let mut rows = timeline(&rec, &|file| shots.get(file));
        assert_eq!(limit_screenshots(&mut rows, 100), None, "one picture, shown once");
    }

    #[test]
    fn empty_sessions_render() {
        let (_, html) = page(&[], None);
        assert!(html.contains("Nothing was recorded."));
        // Panes with nothing in them are left out, not shown empty.
        assert!(!html.contains("No requests."));
        assert!(!html.contains("No console messages."));
    }

    #[test]
    fn a_step_shows_its_page_only_when_it_changes() {
        let step = |t, url: &str| Record::Step {
            t,
            kind: StepKind::Click,
            element: element("button", "Go"),
            url: url.into(),
            value: None,
            navigation: None,
        };
        let records = [
            session_start(),
            step(1.0, "https://a.test/"),
            step(2.0, "https://a.test/b"),
            step(3.0, "https://a.test/b"),
            cdp(
                4.0,
                "Page.frameNavigated",
                json!({"frame": {"id": "top", "url": "https://a.test/c"}}),
            ),
            step(5.0, "https://a.test/c"),
        ];
        let rec = Recording::from_records(&records, None);
        let page = ReportPage::new(&rec, &|_| None);
        let details: Vec<_> = page.timeline.iter().map(|r| r.detail.as_str()).collect();
        assert_eq!(details, ["", "https://a.test/b", "", "https://a.test/c", ""]);
    }

    #[test]
    fn large_sessions_say_what_is_left_out() {
        let mut records = vec![session_start()];
        for i in 0..model::LISTED_REQUESTS + 2 {
            let id = i.to_string();
            records.push(cdp(
                2.0,
                "Network.requestWillBeSent",
                json!({"requestId": id, "request": {"method": "GET", "url": "https://a.test/"}}),
            ));
            records.push(cdp(3.0, "Network.loadingFinished", json!({"requestId": id})));
        }
        records.push(end("stopped"));
        let (rec, _) = page(&records, Some(&SessionMeta::default()));
        assert_eq!(rec.requests.len(), model::LISTED_REQUESTS);
        let notice = "This session is too large to show in full: the network table lists 5,000 of 5,002 \
            requests: failed ones up to 5,000, unfinished ones up to 1,000, and the first 5,000 others; 3,000 listed requests show \
            their URL and status but not their headers or body. The session folder's events.jsonl has \
            everything.";
        assert_eq!(ReportPage::new(&rec, &|_| None).notices, [notice]);
        let page = ReportPage::new(&rec, &|_| None);
        let detailed = data(&page.network)["rows"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["detail"] == true)
            .count();
        assert_eq!(detailed, model::DETAILED_REQUESTS);
    }

    #[test]
    fn the_header_links_to_the_problems_it_counts() {
        let records = [
            session_start(),
            cdp(
                1_766_570_400_100.0,
                "Network.requestWillBeSent",
                json!({"requestId": "1", "request": {"method": "GET", "url": "https://a.test/api"}}),
            ),
            cdp(
                1_766_570_400_200.0,
                "Network.loadingFailed",
                json!({"requestId": "1", "errorText": "net::ERR_FAILED"}),
            ),
            cdp(
                1_766_570_400_300.0,
                "Runtime.consoleAPICalled",
                json!({"type": "error", "args": [{"type": "string", "value": "boom"}]}),
            ),
            cdp(
                1_766_570_400_400.0,
                "Runtime.consoleAPICalled",
                json!({"type": "error", "args": [{"type": "string", "value": "bang"}]}),
            ),
        ];
        let (_, html) = page(&records, None);
        assert!(
            html.contains(r##"<a class="problem-link" href="#network">1 failed request</a>"##),
            "{html}"
        );
        assert!(html.contains(r##"<a class="problem-link" href="#console">2 console errors</a>"##));
        // The tabs show the same numbers.
        assert!(html.contains(r#"data-problems title="Failed">1</span>"#));
        assert!(html.contains(r#"data-problems title="Errors">2</span>"#));
        // No summary tiles, and no date: Info has it.
        assert!(!html.contains("class=\"stats\""));
        assert!(!html.contains("Recorded <time"));

        // Nothing failed: no links at all.
        let (_, html) = page(&[session_start()], None);
        assert!(!html.contains("problem-link\""));
        assert!(!html.contains("class=\"problem-links\""));
    }

    #[test]
    fn the_title_row_shows_the_address_only_when_the_title_is_not_it() {
        let (_, html) = page(&[session_start()], None);
        assert!(html.contains("<h1>https://a.test/</h1>"), "{html}");
        assert!(!html.contains(r#"class="page-url"#));
    }

    #[test]
    fn panes_with_no_rows_are_left_out() {
        let (_, html) = page(&[session_start()], None);
        for absent in [
            r#"id="console""#,
            r#"id="network""#,
            r#"id="devtools-tab-console""#,
            r#"id="devtools-tab-network""#,
            "No console messages",
            "No requests",
            r##"href="#network""##,
            r##"href="#console""##,
        ] {
            assert!(!html.contains(absent), "{absent}");
        }
        assert!(html.contains(r#"id="devtools-tab-steps""#));
        assert!(html.contains(r#"id="devtools-tab-info""#));
    }

    #[test]
    fn tabs_count_only_problems() {
        let records = [
            session_start(),
            cdp(
                1_766_570_400_100.0,
                "Network.requestWillBeSent",
                json!({"requestId": "1", "request": {"method": "GET", "url": "https://a.test/"}}),
            ),
            cdp(
                1_766_570_400_200.0,
                "Network.loadingFailed",
                json!({"requestId": "1", "errorText": "net::ERR_FAILED"}),
            ),
        ];
        let (_, html) = page(&records, None);
        assert!(!html.contains("data-count"), "no totals on the tabs");
        assert!(html.contains(r#"<span class="chip count bad" data-problems title="Failed">1</span>"#));
    }

    #[test]
    fn long_urls_stay_searchable_and_marked_as_cut() {
        let long = format!("https://a.test/{}", "p".repeat(model::MAX_TEXT));
        let records = [cdp(
            1.0,
            "Network.requestWillBeSent",
            json!({"requestId": "1", "request": {"method": "GET", "url": long}}),
        )];
        let (rec, html) = page(&records, None);
        let page = ReportPage::new(&rec, &|_| None);
        let entry = &data(&page.network)["har"]["log"]["entries"][0];
        assert_eq!(
            entry["request"]["url"].as_str(),
            Some(rec.requests[0].url.as_str())
        );
        assert_eq!(data(&page.network)["rows"][0]["urlCut"], true);
        assert!(html.contains("network-data"));
    }

    #[test]
    fn page_changes_in_a_row_show_the_first_and_last() {
        let records = [
            session_start(),
            cdp(
                1.0,
                "Page.frameNavigated",
                json!({"frame": {"id": "top", "url": "https://a.test/"}}),
            ),
            cdp(
                2.0,
                "Page.navigatedWithinDocument",
                json!({"frameId": "top", "url": "https://a.test/#/a"}),
            ),
            cdp(
                3.0,
                "Page.navigatedWithinDocument",
                json!({"frameId": "top", "url": "https://a.test/#/b"}),
            ),
        ];
        let rec = Recording::from_records(&records, None);
        let page = ReportPage::new(&rec, &|_| None);
        assert_eq!(page.timeline.len(), 1);
        assert_eq!(page.timeline[0].title, "Opened 3 pages");
        assert_eq!(
            page.timeline[0].detail,
            "From https://a.test/\nto https://a.test/#/b"
        );
    }

    #[test]
    fn an_error_status_shows_even_if_cancelled_later() {
        let records = [
            cdp(
                1.0,
                "Network.requestWillBeSent",
                json!({"requestId": "1", "request": {"method": "GET", "url": "https://a.test/"}}),
            ),
            cdp(
                2.0,
                "Network.responseReceived",
                json!({"requestId": "1", "response": {"status": 404}}),
            ),
            cdp(
                3.0,
                "Network.loadingFailed",
                json!({"requestId": "1", "errorText": "net::ERR_ABORTED", "canceled": true}),
            ),
        ];
        let rec = Recording::from_records(&records, None);
        let page = ReportPage::new(&rec, &|_| None);
        assert_eq!(data(&page.network)["rows"][0]["state"], "error");
        assert_eq!(data(&page.network)["rows"][0]["bad"], true);
        assert_eq!(page.timeline[0].title, "Request failed: 404");
    }

    #[test]
    fn the_script_is_the_only_one_allowed_to_run() {
        let html = page(&[session_start()], None).1;
        let policy = html
            .split_once(r#"<meta http-equiv="Content-Security-Policy" content=""#)
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(policy, _)| policy)
            .expect("the page has a policy");
        assert!(policy.starts_with(
            "default-src 'none'; img-src data:; font-src data:; style-src 'unsafe-inline'; script-src 'sha256-"
        ));
        assert!(!policy.contains("blob:"), "no replay, no blob: URLs: {policy}");
        // The policy must name the hash of each script exactly as the page
        // has it: the theme's in the head, the panels' and the page's own;
        // the panels' JSON is data, which never runs.
        let mut scripts = 0;
        for chunk in html.split("<script").skip(1) {
            let (attributes, rest) = chunk.split_once('>').unwrap();
            let (script, _) = rest.split_once("</script>").unwrap();
            let hash = STANDARD.encode(Sha256::digest(script.as_bytes()));
            if attributes.is_empty() {
                scripts += 1;
                assert!(policy.contains(&format!("'sha256-{hash}'")), "{policy}");
            } else {
                assert!(
                    attributes.starts_with(r#" type="application/octet-stream""#),
                    "{attributes}"
                );
                assert!(!policy.contains(&hash));
            }
        }
        assert_eq!(scripts, 3, "the theme's, the panels' and the report's");
        let head = html.split_once("<style>").unwrap().0;
        assert!(head.contains("Content-Security-Policy"), "the policy comes first");
    }

    #[test]
    fn the_fonts_are_inside_the_page() {
        let html = page(&[session_start()], None).1;
        assert_eq!(html.matches("src:url(data:font/woff2;base64,").count(), 2);
        assert!(html.contains(r#"font-family:"Manrope""#));
        assert!(html.contains(r#"font-family:"Material Symbols Outlined""#));
        assert!(!html.contains("fonts.googleapis.com") && !html.contains("fonts.gstatic.com"));
    }

    /// The replay of a folder holding these `replay.jsonl` lines, as the report reads it.
    fn replay_of(lines: &str) -> Replay {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(crate::host::replay::REPLAY_FILE), lines).unwrap();
        replay::load(tmp.path())
    }

    const REPLAY_LINES: &str = "{\"type\":4,\"data\":{\"href\":\"https://a.test/\",\"width\":800,\"height\":600},\"timestamp\":1766570400000}\n";

    fn step_at(t: Millis) -> Record {
        Record::Step {
            t,
            kind: StepKind::Click,
            element: element("button", "Save"),
            url: "https://a.test/".into(),
            value: None,
            navigation: None,
        }
    }

    #[test]
    fn a_replay_is_embedded_and_every_script_it_runs_is_allowed() {
        let rec = Recording::from_records(&[session_start(), step_at(1_766_570_400_500.0)], None);
        let html = ReportPage::new(&rec, &|_| None)
            .with_replay(&rec, replay_of(REPLAY_LINES))
            .render()
            .unwrap();
        let policy = html
            .split_once(r#"<meta http-equiv="Content-Security-Policy" content=""#)
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(policy, _)| policy)
            .unwrap();
        // Each script that runs is named by its hash; the packed events are data.
        let mut scripts = 0;
        for chunk in html.split("<script").skip(1) {
            let (attributes, rest) = chunk.split_once('>').unwrap();
            let (body, _) = rest.split_once("</script>").unwrap();
            if attributes.is_empty() {
                scripts += 1;
                assert!(
                    policy.contains(&script_hash(body)),
                    "a script runs that the policy does not name"
                );
            } else {
                assert!(
                    [
                        r#" type="application/octet-stream" id="replay-events""#,
                        r#" type="application/octet-stream" id="network-data""#,
                        r#" type="application/octet-stream" id="console-data""#,
                    ]
                    .contains(&attributes),
                    "{attributes}"
                );
                assert!(!policy.contains(&script_hash(body)));
            }
        }
        assert_eq!(
            scripts, 5,
            "the theme's, the panels', the report's, rrweb's replayer and the player"
        );
        assert!(html.contains(r#"<section class="media" id="media" aria-label="Replay">"#));
        // The devtools panel is beside it, with a tab for each pane that has
        // rows: this session has no requests or console messages.
        for pane in ["steps", "info"] {
            assert!(html.contains(&format!(r#"aria-controls="{pane}""#)), "{pane}");
        }
        for pane in ["console", "network"] {
            assert!(!html.contains(&format!(r#"aria-controls="{pane}""#)), "{pane}");
        }
        // Rows are timed from the recording's start, which the replay is told.
        assert!(html.contains(r#"data-at="500""#));
        assert!(html.contains(r#"data-start="1766570400000""#));
        assert!(html.contains(r#"<button type="button" class="seek" aria-label="Show the replay at 0.5s">"#));
        // Without a video, nothing to switch between, and no media allowed.
        assert!(!html.contains(r#"class="media-switch""#));
        assert!(!policy.contains("media-src"), "{policy}");
        assert!(html.contains(".replayer-mouse"), "rrweb's styles");
        // The replay's embedded fonts may load, as data: URLs only; nothing
        // else may load from anywhere.
        assert!(
            policy.starts_with(
                "default-src 'none'; img-src data: blob:; font-src data: blob:; style-src 'unsafe-inline'; script-src 'sha256-"
            ),
            "{policy}"
        );
        assert!(!policy.contains("http") && !policy.contains('*'), "{policy}");
    }

    #[test]
    fn a_report_without_a_replay_has_none_of_it() {
        let rec = Recording::from_records(&[session_start(), step_at(1_766_570_400_500.0)], None);
        let html = ReportPage::new(&rec, &|_| None)
            .with_replay(&rec, Replay::None)
            .render()
            .unwrap();
        for absent in [
            r#"id="replay""#,
            r#"id="media""#,
            "replay-events",
            r##"href="#media""##,
            "data-at=",
            "data-start=",
            r#"class="seek""#,
            r#"class="has-media""#,
            ".replayer-mouse",
        ] {
            assert!(!html.contains(absent), "{absent}");
        }
        // The theme's, the panels' and the page's own.
        assert_eq!(html.matches("<script>").count(), 3);
    }

    #[test]
    fn what_a_replay_leaves_out_is_said() {
        let meta = SessionMeta {
            replay: Some(crate::host::replay::ReplayMeta {
                events: 1,
                bytes: 10,
                stopped_at: Some(1_766_570_465_300.0),
                broken_segments: 2,
            }),
            ..SessionMeta::default()
        };
        let rec = Recording::from_records(&[session_start(), end("stopped")], Some(&meta));
        let page = ReportPage::new(&rec, &|_| None).with_replay(
            &rec,
            replay_of(&format!("{REPLAY_LINES}not json\n{REPLAY_LINES}")),
        );
        assert_eq!(
            page.notices,
            [
                "The replay stops at 1:05.3: it reached its size limit. The steps, screenshots, requests and \
                 console messages go on to the end.",
                "Some changes to the page did not reach stepcast, so the replay of 2 pages has gaps.",
                "1 line of replay.jsonl could not be read and is left out, so the replay may look wrong after it.",
            ]
        );
        // What every replay leaves out is no notice (the reader can do nothing
        // about it): the Info pane says it.
        let replay_row = page
            .info
            .iter()
            .flat_map(|group| &group.rows)
            .find(|row| row.label == "Replay")
            .unwrap();
        assert!(
            replay_row
                .detail
                .as_deref()
                .is_some_and(|detail| detail.ends_with("show as empty boxes")),
            "{:?}",
            replay_row.detail
        );
        let page =
            ReportPage::new(&rec, &|_| None).with_replay(&rec, Replay::TooLarge { compressed: 40 << 20 });
        assert!(page.replay.is_none());
        assert_eq!(
            page.notices,
            [
                "The page replay is too large to include in this report (40 MB compressed, more than 32 MB). \
              It is in the session folder's replay.jsonl."
            ]
        );
        let page = ReportPage::new(&rec, &|_| None).with_replay(
            &rec,
            Replay::Unreadable("replay.jsonl could not be read (permission denied)".into()),
        );
        assert_eq!(
            page.notices,
            ["The page replay is not included: replay.jsonl could not be read (permission denied)."]
        );
    }

    #[test]
    fn rrweb_s_files_can_be_written_into_the_page_as_they_are() {
        // Text that would end the element or start a comment early in the HTML parser.
        for (name, text, closing) in [
            ("replay.min.js", RRWEB_REPLAY, "</script"),
            ("replay.js", PLAYER_SCRIPT, "</script"),
            ("replay.min.css", RRWEB_STYLE, "</style"),
        ] {
            let lower = text.to_ascii_lowercase();
            assert!(!lower.contains(closing), "{name} holds {closing}");
            assert!(!lower.contains("<!--"), "{name} holds <!--");
        }
    }

    /// A session of `shots` screenshots of 100 bytes each, labelled by `label`.
    fn shot_session(shots: usize, label: impl Fn(usize) -> String) -> (tempfile::TempDir, Recording) {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("shots")).unwrap();
        let mut records = Vec::new();
        for i in 0..shots {
            let file = format!("shots/{i:04}.jpg");
            std::fs::write(tmp.path().join(&file), vec![0xff; 100]).unwrap();
            records.push(Record::Shot {
                t: i as f64,
                label: label(i),
                file,
                unchanged: false,
                wait: None,
            });
        }
        (tmp, Recording::from_records(&records, None))
    }

    /// Which screenshots a budget leaves in, and what it says.
    fn limited(tmp: &tempfile::TempDir, rec: &Recording, budget: u64) -> (Vec<usize>, Option<String>) {
        let shots = crate::report::embed::Screenshots::new(tmp.path());
        let mut rows = timeline(rec, &|file| shots.get(file));
        let notice = limit_screenshots(&mut rows, budget);
        let kept = (0..rows.len()).filter(|&i| rows[i].image.is_some()).collect();
        (kept, notice)
    }

    #[test]
    fn too_many_screenshot_bytes_are_spread_out() {
        let (tmp, rec) = shot_session(10, |i| format!("shot {i}"));
        let (kept, notice) = limited(&tmp, &rec, 1000);
        assert_eq!((kept.len(), notice), (10, None), "all fit");
        let (kept, notice) = limited(&tmp, &rec, 450);
        assert_eq!(kept, [0, 3, 7, 9], "the ends, and two evenly between them");
        let notice = notice.expect("too many bytes");
        assert!(notice.contains(": 4 of 10 are shown"), "{notice}");
        assert!(notice.starts_with("The screenshots take 0.1 MB"), "{notice}");

        let shots = crate::report::embed::Screenshots::new(tmp.path());
        let mut rows = timeline(&rec, &|file| shots.get(file));
        limit_screenshots(&mut rows, 450);
        assert_eq!(rows[1].title, "Screenshot not included");
        assert_eq!(rows[1].detail, "Shot 1");
        assert_eq!(
            limited(&tmp, &rec, 50).0,
            [0, 9],
            "the first and last stay whatever they take"
        );
    }

    #[test]
    fn notes_screenshots_are_kept_when_others_are_thinned() {
        let notes = [1, 2, 8];
        let (tmp, rec) = shot_session(12, |i| {
            if notes.contains(&i) {
                "note".into()
            } else {
                "click".into()
            }
        });
        assert_eq!(limited(&tmp, &rec, 700).0, [0, 1, 2, 4, 8, 9, 11]);
        assert_eq!(limited(&tmp, &rec, 500).0, [0, 1, 2, 8, 11], "no room for others");
        // More notes than the budget holds: the notes are thinned.
        assert_eq!(limited(&tmp, &rec, 300).0, [0, 2, 11]);
    }

    #[test]
    fn sizes_are_megabytes_rounded_up_to_a_tenth() {
        assert_eq!(megabytes(12 << 20), "12.6");
        assert_eq!(megabytes(25_000_000), "25.0");
        assert_eq!(megabytes(25_000_001), "25.1");
        assert_eq!(megabytes(1_234_500_000), "1,234.5");
    }

    #[test]
    fn a_video_that_makes_the_report_too_large_to_attach_is_said() {
        let tmp = tempfile::tempdir().unwrap();
        let records = [
            Record::SessionStart {
                t: 0.0,
                url: "https://app.test/".into(),
                title: "App".into(),
                redacted: true,
            },
            Record::Video {
                t: 0.0,
                file: VIDEO_FILE.into(),
                source: crate::protocol::VideoSource::Tab,
                mime: "video/webm".into(),
            },
        ];
        let rec = Recording::from_records(&records, None);
        let notices = |bytes: u64, mode| {
            std::fs::File::create(tmp.path().join(VIDEO_FILE))
                .unwrap()
                .set_len(bytes)
                .unwrap();
            let found = crate::report::embed::video(tmp.path(), VIDEO_FILE);
            ReportPage::new(&rec, &|_| None)
                .with_video(&rec, found, mode)
                .with_size_notice("2026-12-27T10-00-00-000-t1")
                .notices
                .into_iter()
                .filter(|notice| notice.contains("attachment"))
                .collect::<Vec<_>>()
        };
        assert!(notices(10_000_000, VideoMode::Auto).is_empty());
        let large = notices(20_000_000, VideoMode::Auto);
        assert!(
            // About 26.9 or 27.0 MB: the page's own scripts count too.
            large[0].starts_with("With its video inside, this report is about 2")
                && large[0].contains(" MB, more than the 25 MB"),
            "{large:?}"
        );
        assert!(
            large[0].ends_with(": stepcast report --no-video 2026-12-27T10-00-00-000-t1"),
            "{large:?}"
        );
        assert!(!large[0].contains('`'), "{large:?}");
        assert_eq!(notices(40_000_000, VideoMode::Embed).len(), 1);
        // Beside the report, the video is not part of it.
        assert!(notices(40_000_000, VideoMode::Auto).is_empty());
        assert!(notices(40_000_000, VideoMode::Omit).is_empty());
    }

    #[test]
    fn a_report_too_large_without_an_embedded_video_is_said_too() {
        let (tmp, rec) = shot_session(2, |i| format!("shot {i}"));
        // The first and last are kept whatever they take.
        for i in 0..2 {
            std::fs::File::create(tmp.path().join(format!("shots/{i:04}.jpg")))
                .unwrap()
                .set_len(10_000_000)
                .unwrap();
        }
        let shots = crate::report::embed::Screenshots::new(tmp.path());
        let page = ReportPage::new(&rec, &|file| shots.get(file)).with_size_notice("s1");
        let notice = page.notices.last().unwrap();
        assert!(
            notice.starts_with("This report is about 2") && notice.contains(" MB, more than the 25 MB"),
            "{notice}"
        );
        assert!(!notice.contains("--no-video"), "{notice}");

        // With a video inside, a copy without it would not be small enough.
        let mut records = vec![Record::Video {
            t: 0.0,
            file: VIDEO_FILE.into(),
            source: crate::protocol::VideoSource::Tab,
            mime: "video/webm".into(),
        }];
        for i in 0..2 {
            records.push(Record::Shot {
                t: f64::from(i),
                label: "click".into(),
                file: format!("shots/{i:04}.jpg"),
                unchanged: false,
                wait: None,
            });
        }
        let rec = Recording::from_records(&records, None);
        std::fs::write(tmp.path().join(VIDEO_FILE), [0x1a]).unwrap();
        let page = ReportPage::new(&rec, &|file| shots.get(file))
            .with_video(
                &rec,
                crate::report::embed::video(tmp.path(), VIDEO_FILE),
                VideoMode::Auto,
            )
            .with_size_notice("s1");
        let notice = page.notices.last().unwrap();
        assert!(
            notice.contains("Without the video it would still be about 2"),
            "{notice}"
        );
        assert!(!notice.contains("--no-video"), "{notice}");
    }

    #[test]
    fn a_picture_too_large_to_fit_does_not_keep_out_those_that_do() {
        assert_eq!(spread(&[(1, 100), (2, 10_000)], 500), [1]);
        assert_eq!(spread(&[(1, 10_000), (2, 100)], 500), [2]);
        assert!(spread(&[(1, 10_000)], 500).is_empty());
    }

    #[test]
    fn a_session_with_no_title_or_address_has_a_heading() {
        let (_, html) = page(&[], None);
        assert!(
            html.contains("<title>stepcast: Untitled session</title>"),
            "{html}"
        );
        assert!(html.contains("<h1>Untitled session</h1>"));
        assert!(!html.contains("i-link\" aria-hidden"), "no empty address");
    }

    fn navigate_at(t: Millis, url: &str, navigation: Navigation) -> Record {
        Record::Step {
            t,
            kind: StepKind::Navigate,
            element: Element::default(),
            url: url.into(),
            value: None,
            navigation: Some(navigation),
        }
    }

    #[test]
    fn page_change_steps_name_the_page_they_went_to() {
        let from = "https://app.test/projects";
        let open = |url| describe_navigation(Navigation::Open, url, from);
        assert_eq!(open("https://app.test/projects/123"), "Opened /projects/123");
        assert_eq!(
            open("https://app.test/projects/123?tab=runs#log"),
            "Opened /projects/123?tab=runs#log"
        );
        assert_eq!(open("https://APP.test?x=1"), "Opened /?x=1");
        assert_eq!(
            open("https://docs.example.com/start"),
            "Opened docs.example.com/start"
        );
        assert_eq!(open("https://docs.example.com"), "Opened docs.example.com");
        assert_eq!(open("about:blank"), "Opened about:blank");
        assert_eq!(open(""), "Opened a page");
        assert_eq!(
            describe_navigation(
                Navigation::Back,
                "https://app.test/projects",
                "https://app.test/projects/123"
            ),
            "Went back to /projects"
        );
        assert_eq!(
            describe_navigation(Navigation::Forward, from, from),
            "Went forward to /projects"
        );
        assert_eq!(
            describe_navigation(Navigation::Reload, from, from),
            "Reloaded /projects"
        );
        let long = format!("https://app.test/{}", "a".repeat(500));
        assert!(open(&long).chars().count() <= "Opened ".len() + MAX_STEP_NAME + 1);
    }

    #[test]
    fn a_page_change_step_says_what_it_passed_on_its_way() {
        let t = 1_766_570_400_300.0;
        let records = [
            session_start(),
            navigate_at(t, "https://a.test/app/dashboard", Navigation::Open),
            cdp(
                t + 100.0,
                "Page.navigatedWithinDocument",
                json!({"frameId": "top", "url": "https://a.test/callback"}),
            ),
            cdp(
                t + 200.0,
                "Page.navigatedWithinDocument",
                json!({"frameId": "top", "url": "https://a.test/app/dashboard"}),
            ),
        ];
        let rec = Recording::from_records(&records, None);
        let page = ReportPage::new(&rec, &|_| None);
        let rows: Vec<_> = page
            .timeline
            .iter()
            .map(|r| (r.title.as_str(), r.detail.as_str()))
            .collect();
        assert_eq!(
            rows,
            [(
                "Opened /app/dashboard",
                "https://a.test/app/dashboard\nvia /callback"
            )]
        );
    }

    #[test]
    fn page_change_steps_are_numbered_steps_with_the_address_they_reached() {
        let records = [
            session_start(),
            step_at(1_766_570_400_100.0),
            navigate_at(1_766_570_400_300.0, "https://a.test/projects/7", Navigation::Open),
            navigate_at(
                1_766_570_400_600.0,
                "https://a.test/projects/7",
                Navigation::Reload,
            ),
            navigate_at(1_766_570_400_800.0, "https://a.test/", Navigation::Back),
        ];
        let rec = Recording::from_records(&records, None);
        let page = ReportPage::new(&rec, &|_| None);
        let rows: Vec<_> = page
            .timeline
            .iter()
            .map(|r| (r.marker.as_str(), r.class, r.title.as_str(), r.detail.as_str()))
            .collect();
        assert_eq!(
            rows,
            [
                ("1", "step", "Clicked button “Save”", ""),
                ("2", "step", "Opened /projects/7", "https://a.test/projects/7"),
                ("3", "step", "Reloaded /projects/7", ""),
                ("4", "step", "Went back to /", "https://a.test/"),
            ]
        );
        assert_eq!(rec.action_steps(), 4);
    }

    #[test]
    fn notes_are_counted_apart_from_steps_and_not_numbered() {
        let mark = Record::Mark {
            t: 1_766_570_400_200.0,
            text: "checked the total".into(),
        };
        let records = [
            session_start(),
            step_at(1_766_570_400_100.0),
            mark,
            step_at(1_766_570_400_300.0),
        ];
        let (rec, html) = page(&records, None);
        let page = ReportPage::new(&rec, &|_| None);
        let markers: Vec<_> = page
            .timeline
            .iter()
            .map(|r| (r.class, r.marker.as_str(), r.numbered))
            .collect();
        assert_eq!(
            markers,
            [("step", "1", true), ("note", "", false), ("step", "2", true)]
        );
        assert_eq!(rec.action_steps(), 2);
        assert_eq!(rec.totals.notes, 1);
        // The dashed marker says it is a note: no "Note" under it on screen.
        assert_eq!(page.timeline[1].detail, "");
        assert!(html.contains(r#"<span class="visually-hidden">Note: </span>"#));
        assert!(html.contains(r#"<span class="marker icon i-edit-note" aria-hidden="true">"#));
    }

    /// A request of `kind` from `from` to `to` ms after the recording started, unfinished without `to`.
    fn request(id: &str, kind: &str, from: f64, to: Option<f64>) -> Vec<Record> {
        let start = 1_766_570_400_000.0;
        let mut records = vec![cdp(
            start + from,
            "Network.requestWillBeSent",
            json!({"requestId": id, "type": kind, "request": {"method": "GET", "url": format!("https://a.test/{id}")}}),
        )];
        if let Some(to) = to {
            records.push(cdp(
                start + to,
                "Network.loadingFinished",
                json!({"requestId": id}),
            ));
        }
        records
    }

    /// The end of a recording `ms` after it started.
    fn end_at(ms: f64) -> Record {
        Record::SessionEnd {
            t: 1_766_570_400_000.0 + ms,
            reason: "stopped".into(),
        }
    }

    fn opening(records: &[Vec<Record>]) -> Option<i64> {
        let mut all = vec![session_start()];
        all.extend(records.iter().flatten().cloned());
        all.push(end_at(60_000.0));
        let rec = Recording::from_records(&all, None);
        ReportPage::new(&rec, &|_| None).open_at
    }

    #[test]
    fn the_players_open_once_the_page_first_settled_or_at_the_first_step() {
        let start = 1_766_570_400_000.0;
        // A page loading as recording began: its document, then its API calls.
        let loading = [
            request("doc", "Document", 0.0, Some(150.0)),
            request("app.js", "Script", 100.0, Some(300.0)),
            request("api", "Fetch", 450.0, Some(700.0)),
        ];
        assert_eq!(opening(&loading), Some(700 + 500));
        // A step before then opens there: the page as the person acted on it.
        let mut with_step = loading.to_vec();
        with_step.push(vec![step_at(start + 600.0)]);
        assert_eq!(opening(&with_step), Some(600));
        // Quiet from the start, or nothing at all: at 0.
        assert_eq!(opening(&[request("late", "Fetch", 800.0, Some(900.0))]), None);
        assert_eq!(opening(&[]), None);
        // A socket, a request that never ends, and one that lasts: the page
        // does not wait for the first two, nor past a step's cap for the last.
        let open_ended = [
            request("ws", "WebSocket", 0.0, None),
            request("poll", "XHR", 0.0, None),
            request("slow", "Fetch", 100.0, Some(900.0)),
        ];
        assert_eq!(opening(&open_ended), Some(3000 + 500));
    }

    #[test]
    fn a_page_busy_past_the_cap_opens_at_its_first_step() {
        let start = 1_766_570_400_000.0;
        let mut polling: Vec<Vec<Record>> = (0..60)
            .map(|i| {
                let from = f64::from(i) * 300.0;
                request(&format!("p{i}"), "Fetch", from, Some(from + 250.0))
            })
            .collect();
        assert_eq!(opening(&polling), None, "no step, and never quiet in time");
        polling.push(vec![step_at(start + 950.0)]);
        assert_eq!(opening(&polling), Some(950));
    }

    fn change(after: f64, nodes: u32) -> replay::Change {
        replay::Change {
            at: 1_766_570_400_000.0 + after,
            nodes,
        }
    }

    fn opening_with(changes: &[replay::Change], step: Option<f64>) -> Option<i64> {
        let mut records = vec![session_start()];
        records.extend(step.map(|after| step_at(1_766_570_400_000.0 + after)));
        records.push(end_at(60_000.0));
        let rec = Recording::from_records(&records, None);
        opening_at(&rec, Some(changes))
    }

    #[test]
    fn with_a_replay_the_players_open_once_the_page_first_came_in_and_rested() {
        // A spinner waiting on a request from before the recording, then
        // the app: what the replay shows, though the network does not.
        let spinner = [change(150.0, 2), change(1800.0, 40), change(1900.0, 12)];
        assert_eq!(opening_with(&spinner, Some(4000.0)), Some(1900 + 500));
        assert_eq!(opening_with(&spinner, None), Some(1900 + 500));
        // The person acted while it came in.
        assert_eq!(opening_with(&spinner, Some(1850.0)), Some(1850));
        // A badge or a toast is not the page coming in, nor is a change after the first step.
        assert_eq!(
            opening_with(&[change(150.0, 2), change(2000.0, 3)], Some(4000.0)),
            None
        );
        assert_eq!(opening_with(&[change(5000.0, 40)], Some(4000.0)), None);
        // Nor one past the cap: the page had come in long before.
        assert_eq!(opening_with(&[change(OPENING_CAP_MS + 1.0, 40)], None), None);
        assert_eq!(opening_with(&[], Some(4000.0)), None);
        // A carousel opens after its first slide that rested, not its last.
        let carousel: Vec<_> = (0..7)
            .map(|i| change(1500.0 + f64::from(i) * 2000.0, 30))
            .collect();
        assert_eq!(opening_with(&carousel, None), Some(1500 + 500));
        // A change the page did not rest after is not the page come in.
        let restless = [
            change(800.0, 40),
            change(1500.0, 40),
            change(2200.0, 40),
            change(5000.0, 40),
        ];
        assert_eq!(opening_with(&restless, None), Some(2200 + 500));
        // A page that never stops changing opens by the cap, never after
        // the first step, however late that came.
        let storm: Vec<_> = (0..100).map(|i| change(f64::from(i) * 200.0, 6)).collect();
        assert!(opening_with(&storm, Some(14_000.0)).is_some_and(|at| at <= 10_500));
        assert_eq!(opening_with(&storm, Some(6_000.0)), Some(6_000));
        // A ticker that changes every second never rests: it opens at 0,
        // though its last change before the cap has none after it within it.
        let ticker: Vec<_> = (0..20)
            .map(|i| change(f64::from(i) * 1000.0 + 100.0, 12))
            .collect();
        assert_eq!(opening_with(&ticker, Some(16_000.0)), None);
        assert_eq!(opening_with(&ticker, None), None);
        // A page that keeps changing until the first step opens there.
        let busy: Vec<_> = (0..40).map(|i| change(f64::from(i) * 200.0, 6)).collect();
        assert_eq!(opening_with(&busy, Some(3000.0)), Some(3000));
    }

    #[test]
    fn the_media_say_where_they_open() {
        let start = 1_766_570_400_000.0;
        let rec = Recording::from_records(
            &[session_start(), step_at(start + 4000.0), end_at(60_000.0)],
            None,
        );
        let lines = format!(
            "{REPLAY_LINES}{{\"type\":2,\"timestamp\":{},\"data\":{{}}}}\n{{\"type\":3,\"timestamp\":{},\"data\":{{\"source\":0,\"adds\":[{{}},{{}},{{}},{{}},{{}},{{}}],\"removes\":[]}}}}\n",
            start + 100.0,
            start + 1800.0
        );
        let html = ReportPage::new(&rec, &|_| None)
            .with_replay(&rec, replay_of(&lines))
            .render()
            .unwrap();
        assert!(
            html.contains(r#"id="media" aria-label="Replay" data-open-at="2300">"#),
            "{html}"
        );
        let html = ReportPage::new(&rec, &|_| None)
            .with_replay(&rec, replay_of(REPLAY_LINES))
            .render()
            .unwrap();
        assert!(!html.contains("data-open-at"), "nothing came in");
    }
}
