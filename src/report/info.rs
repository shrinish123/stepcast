//! The report's Info pane: where and how a session was recorded, as rows of
//! text. The browser, the platform, the page's viewport and the rest come
//! from the extension's `environment` records; the times, the capture modes,
//! the video and the replay from the rest of the recording. Sessions
//! recorded before the extension read its environment show what the
//! recording itself tells, and say the rest is unknown.

use super::model::{Environments, Recording, ViewChange};
use super::view::{civil_from_days, relative};
use crate::protocol::{Connection, Environment, Millis, Size, Software};

/// Shown for a value that was not recorded.
const UNKNOWN: &str = "not recorded";

/// A group of rows under a heading.
pub struct InfoGroup {
    pub title: &'static str,
    /// The heading's element id, for a group the page links to.
    pub id: Option<&'static str>,
    pub rows: Vec<InfoRow>,
}

pub struct InfoRow {
    pub label: &'static str,
    pub value: String,
    /// A second line, smaller: a change during the session, an address.
    pub detail: Option<String>,
    /// The value is machine text (an id, a command), shown as code.
    pub code: bool,
}

impl InfoRow {
    fn new(label: &'static str, value: impl Into<String>) -> Self {
        Self {
            label,
            value: value.into(),
            detail: None,
            code: false,
        }
    }

    fn code(mut self) -> Self {
        self.code = true;
        self
    }

    fn detail(mut self, detail: Option<String>) -> Self {
        self.detail = detail.filter(|d| !d.is_empty());
        self
    }
}

/// The Info pane's rows for `rec`.
pub fn groups(rec: &Recording) -> Vec<InfoGroup> {
    let env = &rec.environment;
    let any = env.any();
    vec![
        InfoGroup {
            title: "Environment",
            id: None,
            rows: browser_rows(rec, env, any),
        },
        InfoGroup {
            title: "Page",
            id: None,
            rows: page_rows(rec, env),
        },
        InfoGroup {
            title: "Recording",
            id: None,
            rows: recording_rows(rec, env, any),
        },
        InfoGroup {
            title: "Redaction",
            id: Some(REDACTION_ID),
            rows: redaction_rows(rec),
        },
    ]
}

/// How an agent reads the session `session`: by its id, with stepcast's
/// MCP server.
pub fn agent_group(session: &str) -> InfoGroup {
    InfoGroup {
        title: "Agent",
        id: None,
        rows: vec![
            InfoRow::new("Session id", session).code(),
            InfoRow::new("MCP server", "claude mcp add stepcast -- stepcast mcp")
                .code()
                .detail(Some(
                    "Adds it to Claude Code. Other agents run stepcast mcp as a local MCP server.".into(),
                )),
        ],
    }
}

/// The id of the Info pane's Redaction heading, which the footer links to.
pub const REDACTION_ID: &str = "info-redaction";

/// What was redacted before anything was saved, in more detail than the
/// footer's sentence (which says what is not). The replay's masking is said
/// on its own row, under Recording.
fn redaction_rows(rec: &Recording) -> Vec<InfoRow> {
    if rec.unredacted {
        return vec![InfoRow::new(
            "Redaction",
            "Off for this recording: every value is as the page had it",
        )];
    }
    vec![
        InfoRow::new(
            "Values redacted",
            rec.redactions.map_or_else(|| UNKNOWN.into(), super::text::count),
        ),
        InfoRow::new(
            "Redacted",
            "Secrets in headers, URLs, request and response bodies and console text, before anything was saved",
        ),
        InfoRow::new(
            "Before sharing",
            "Look the report over: redaction finds known kinds of secrets, not every one",
        ),
    ]
}

fn browser_rows(rec: &Recording, env: &Environments, any: Option<&Environment>) -> Vec<InfoRow> {
    let get = |pick: fn(&Environment) -> Option<String>| any.and_then(pick).unwrap_or_else(|| UNKNOWN.into());
    let start = rec.started_at;
    vec![
        InfoRow::new("Browser", get(|e| e.browser.as_ref().map(software))),
        InfoRow::new("Operating system", get(|e| e.os.as_ref().map(operating_system))),
        InfoRow::new("Viewport", get(|e| e.viewport.map(size))).detail(changes_of(
            env,
            start,
            |c| c.viewport,
            size,
        )),
        InfoRow::new("Screen", get(|e| e.screen.map(size))),
        InfoRow::new("Device pixel ratio", get(|e| e.device_pixel_ratio.map(number))).detail(changes_of(
            env,
            start,
            |c| c.device_pixel_ratio,
            number,
        )),
        InfoRow::new("Zoom", get(|e| e.zoom.map(percent))).detail(changes_of(
            env,
            start,
            |c| c.zoom,
            percent,
        )),
        InfoRow::new("Language", get(|e| e.language.clone())),
        InfoRow::new(
            "Time zone",
            get(|e| {
                let offset = e.utc_offset_minutes.map(utc_offset);
                match (&e.timezone, offset) {
                    (Some(zone), Some(offset)) => Some(format!("{zone} ({offset})")),
                    (Some(zone), None) => Some(zone.clone()),
                    (None, offset) => offset,
                }
            }),
        ),
        InfoRow::new("Connection", get(|e| e.connection.as_ref().and_then(connection))),
    ]
}

/// How the part of the view `pick` reads changed after the first reading:
/// "Then 800 × 600 at 0:12.4, …"; `None` when it never did.
fn changes_of<T: PartialEq + Copy>(
    env: &Environments,
    start: Millis,
    pick: impl Fn(&ViewChange) -> Option<T>,
    show: impl Fn(T) -> String,
) -> Option<String> {
    let first = env.first.as_ref().map(|(at, e)| ViewChange {
        at: *at,
        viewport: e.viewport,
        zoom: e.zoom,
        device_pixel_ratio: e.device_pixel_ratio,
    });
    let mut last = first.as_ref().map(&pick);
    let mut seen = Vec::new();
    for change in &env.changes {
        let now = pick(change);
        if last != Some(now) {
            if let Some(value) = now {
                seen.push(format!("{} at {}", show(value), relative(change.at, start)));
            }
            last = Some(now);
        }
    }
    if seen.is_empty() {
        return None;
    }
    if env.changes_omitted > 0 {
        seen.push(format!("{} later changes not kept", env.changes_omitted));
    }
    Some(format!("Then {}", seen.join(", ")))
}

fn page_rows(rec: &Recording, env: &Environments) -> Vec<InfoRow> {
    let start_title = env
        .first
        .as_ref()
        .and_then(|(_, e)| e.title.clone())
        .unwrap_or_else(|| rec.title.clone());
    let start_url = env
        .first
        .as_ref()
        .and_then(|(_, e)| e.url.clone())
        .unwrap_or_else(|| rec.url.clone());
    let last = env
        .last
        .as_ref()
        .filter(|(_, phase, _)| *phase != crate::protocol::EnvironmentPhase::Start);
    let end_url = last
        .and_then(|(_, _, e)| e.url.clone())
        .or_else(|| rec.final_url.clone())
        .unwrap_or_else(|| start_url.clone());
    let end_title = last.and_then(|(_, _, e)| e.title.clone());
    let page = |title: String, url: String| {
        if title.is_empty() {
            InfoRow::new("", if url.is_empty() { UNKNOWN.into() } else { url })
        } else {
            InfoRow::new("", title).detail(Some(url))
        }
    };
    let mut start = page(start_title, start_url);
    start.label = "At the start";
    let mut end = page(end_title.unwrap_or_default(), end_url);
    end.label = "At the end";
    vec![start, end]
}

fn recording_rows(rec: &Recording, env: &Environments, any: Option<&Environment>) -> Vec<InfoRow> {
    // The recorder's own offset from UTC, so the times read as they did there.
    let offset = any.and_then(|e| e.utc_offset_minutes);
    let mut rows = vec![
        InfoRow::new("Started", local_time(rec.started_at, offset)),
        InfoRow::new("Ended", ended_time(rec.started_at, rec.ended_at, offset)),
        InfoRow::new("Duration", relative(rec.ended_at, rec.started_at)),
    ];
    rows.push(InfoRow::new("Captured", capture(rec)).detail(capture_detail(rec)));
    rows.push(video_row(rec));
    rows.push(replay_row(rec));
    if let Some(reason) = rec
        .end_reason
        .as_deref()
        .filter(|r| !r.is_empty() && *r != "stopped")
    {
        rows.push(InfoRow::new("Ended because", reason.to_string()));
    }
    let extension = any.and_then(|e| e.extension_version.clone());
    let versions = match (&env.host, extension) {
        (Some(host), Some(extension)) => format!("app {host}, extension {extension}"),
        (Some(host), None) => format!("app {host}"),
        (None, Some(extension)) => format!("extension {extension}"),
        (None, None) => UNKNOWN.into(),
    };
    rows.push(InfoRow::new("stepcast", versions));
    rows
}

/// How the session was captured, in a few words.
fn capture(rec: &Recording) -> String {
    match rec.debugger_free.as_slice() {
        [] => "With the debugger throughout".into(),
        [only] if only.from - rec.started_at < 1000.0 && only.to.is_none() => {
            "Without the debugger throughout".into()
        }
        stretches => format!(
            "Partly without the debugger ({} {})",
            stretches.len(),
            if stretches.len() == 1 {
                "stretch"
            } else {
                "stretches"
            }
        ),
    }
}

/// Each stretch, from the start: with or without the debugger, and why.
fn capture_detail(rec: &Recording) -> Option<String> {
    if rec.debugger_free.is_empty() {
        return None;
    }
    let start = rec.started_at;
    let mut parts = Vec::new();
    let mut at = start;
    for stretch in &rec.debugger_free {
        if stretch.from - at >= 50.0 {
            parts.push(format!(
                "{}–{} with the debugger",
                relative(at, start),
                relative(stretch.from, start)
            ));
        }
        let to = stretch.to.unwrap_or(rec.ended_at);
        parts.push(format!(
            "{}–{} without it ({})",
            relative(stretch.from, start),
            relative(to, start),
            stretch.reason
        ));
        at = to;
    }
    if rec.ended_at - at >= 50.0 {
        parts.push(format!(
            "{}–{} with the debugger",
            relative(at, start),
            relative(rec.ended_at, start)
        ));
    }
    Some(parts.join("; "))
}

fn video_row(rec: &Recording) -> InfoRow {
    match (&rec.video, &rec.video_failed) {
        (Some(video), _) => {
            let end = video.ended_at.unwrap_or(rec.ended_at);
            let row = InfoRow::new(
                "Video",
                format!(
                    "Recorded, {} by {}",
                    relative(end, video.started_at),
                    video.source.label()
                ),
            );
            let stopped = video
                .end_reason
                .as_deref()
                .filter(|reason| !reason.is_empty() && end < rec.ended_at - 2000.0)
                .map(|reason| format!("Stopped at {}: {reason}", relative(end, rec.started_at)));
            let late = rec.video_late_start().map(|(at, waited)| {
                let at = relative(at, rec.started_at);
                if waited {
                    format!("Started at {at}, once Chrome let stepcast debug the tab")
                } else {
                    format!("Started at {at}")
                }
            });
            let detail = [late, stopped]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(". ");
            row.detail(Some(detail))
        }
        (None, Some(reason)) => {
            InfoRow::new("Video", "Asked for, but it did not record").detail(Some(reason.clone()))
        }
        (None, None) => InfoRow::new("Video", "Not asked for"),
    }
}

fn replay_row(rec: &Recording) -> InfoRow {
    let Some(replay) = &rec.replay else {
        return InfoRow::new("Replay", "Not recorded");
    };
    let mut notes = Vec::new();
    if let Some(at) = replay.stopped_at {
        notes.push(format!(
            "it reached its size limit at {} and stops there",
            relative(at, rec.started_at)
        ));
    }
    if replay.broken_segments > 0 {
        notes.push(format!(
            "{} {} lost events",
            replay.broken_segments,
            if replay.broken_segments == 1 {
                "page"
            } else {
                "pages"
            }
        ));
    }
    // stepcast makes no request the page did not, so the replay has a copy
    // only of what the page loaded while it was recorded with the debugger.
    if !rec.unredacted {
        notes.push(
            "what was typed into secret fields (passwords, card numbers, one-time codes) is masked, as in \
             the steps, and its text is redacted as best it can"
                .to_string(),
        );
    }
    notes.push(
        "images, fonts and stylesheets the page loaded before recording started, or without \
         Chrome's debugger, show as empty boxes"
            .to_string(),
    );
    let value = format!("Recorded, {} events", super::text::count(replay.events));
    let mut row = InfoRow::new("Replay", value);
    if !notes.is_empty() {
        let mut detail = notes.join("; ");
        if let Some(first) = detail.get_mut(0..1) {
            first.make_ascii_uppercase();
        }
        row = row.detail(Some(detail));
    }
    row
}

pub(super) fn software(s: &Software) -> String {
    format!("{} {}", s.name, s.version).trim().to_string()
}

/// The platform as people name it: Chrome reports Windows 11 as Windows 13
/// and up, and Windows 10 as 1 to 10.
pub(super) fn operating_system(os: &Software) -> String {
    let major = os.version.split('.').next().and_then(|m| m.parse::<u32>().ok());
    if os.name.eq_ignore_ascii_case("windows") {
        let name = match major {
            Some(13..) => "Windows 11",
            Some(1..=12) => "Windows 10",
            _ => "Windows",
        };
        return if os.version.is_empty() {
            name.into()
        } else {
            format!("{name} ({})", os.version)
        };
    }
    software(os)
}

fn size(s: Size) -> String {
    format!("{} × {}", s.width, s.height)
}

/// A ratio without trailing zeros: `2`, `1.25`.
fn number(n: f64) -> String {
    let text = format!("{n:.2}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn percent(zoom: f64) -> String {
    format!("{} %", number(zoom * 100.0))
}

fn utc_offset(minutes: i32) -> String {
    let sign = if minutes < 0 { '−' } else { '+' };
    let minutes = minutes.unsigned_abs();
    format!("UTC{sign}{:02}:{:02}", minutes / 60, minutes % 60)
}

fn connection(c: &Connection) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(kind) = &c.effective_type {
        parts.push(format!("{kind} (the browser's estimate)"));
    }
    if let Some(down) = c.downlink {
        parts.push(format!("{} Mbit/s down", number(down)));
    }
    if let Some(rtt) = c.rtt {
        parts.push(format!("{rtt:.0} ms round trip"));
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// When the recording ended, without the date when it is the day it
/// started: `10:01:40 (UTC+05:30)`. The Started row has the date.
fn ended_time(start: Millis, end: Millis, offset_minutes: Option<i32>) -> String {
    let started = local_time(start, offset_minutes);
    let ended = local_time(end, offset_minutes);
    match (started.split_once(' '), ended.split_once(' ')) {
        (Some((day, _)), Some((same, time))) if day == same && started != UNKNOWN => time.to_string(),
        _ => ended,
    }
}

/// `2026-12-25 14:03:21 (UTC+05:30)`: the time where it was recorded, or in
/// UTC when the offset is not known.
pub fn local_time(ms: Millis, offset_minutes: Option<i32>) -> String {
    if !ms.is_finite() || ms <= 0.0 {
        return UNKNOWN.into();
    }
    let offset = offset_minutes.unwrap_or(0);
    let secs = (ms / 1000.0) as i64 + i64::from(offset) * 60;
    let (days, of_day) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (year, month, day) = civil_from_days(days);
    let (hour, minute, second) = (of_day / 3600, of_day % 3600 / 60, of_day % 60);
    let zone = match offset_minutes {
        Some(m) => utc_offset(m),
        None => "UTC".into(),
    };
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} ({zone})")
}
