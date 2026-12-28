//! The brief the report's "Copy for agent" button puts on the clipboard: a
//! short markdown summary of the session for a coding agent. The page, the
//! browser, the numbered steps, the console errors with their first stack
//! frame, the failed requests with the start of their answer, and the notes;
//! then where the agent reads the rest, with stepcast's MCP server.
//!
//! It is written from the same [`Recording`] the report shows, which was
//! redacted before anything was saved, so it says nothing the report does
//! not. Lists are capped: the brief points at the problems, the MCP server
//! has everything.

use super::detail;
use super::model::{ConsoleMessage, Entry, Recording, Request, ResponseBody, StackFrame, repeat_counts};
use super::text::{count, truncate};
use super::view::{
    MAX_STEP_NAME, UNTITLED, describe_navigation, describe_step_named, element_selector, relative,
    status_label,
};
use std::fmt::Write;

/// Steps, console errors and failed requests listed; past these the brief
/// says how many more the report has.
const MAX_STEPS: usize = 50;
const MAX_ERRORS: usize = 20;
const MAX_REQUESTS: usize = 20;
const MAX_EVENTS: usize = 20;
/// Characters of a message, a note or an address, on one line.
const MAX_LINE: usize = 300;
/// Characters of the start of a failed request's response body.
const MAX_BODY_START: usize = 200;

/// The session's brief in markdown. `session` is the session's id, as
/// `stepcast mcp` and `stepcast report` name it; `None` leaves out the lines
/// that need it.
pub fn brief(rec: &Recording, session: Option<&str>) -> String {
    let mut out = String::new();
    let title = [
        rec.given_title.as_str(),
        rec.title.as_str(),
        rec.url.as_str(),
        UNTITLED,
    ]
    .into_iter()
    .find(|text| !text.trim().is_empty())
    .unwrap_or(UNTITLED);
    let _ = writeln!(out, "# {}\n", one_line(title, MAX_LINE));
    // The description given at the stop, quoted line by line, so its own
    // markdown stays inside the quote.
    if !rec.description.trim().is_empty() {
        for line in rec.description.lines() {
            let _ = writeln!(out, "> {}", line.trim_end());
        }
        out.push('\n');
    }
    if !rec.url.is_empty() {
        let _ = writeln!(out, "- Page: {}", one_line(&rec.url, MAX_LINE));
    }
    if let Some(browser) = browser(rec) {
        let _ = writeln!(out, "- Browser: {browser}");
    }
    if let Some(session) = session {
        let _ = writeln!(out, "- Session id: {}", code(session));
    }

    steps(&mut out, rec);
    errors(&mut out, rec);
    requests(&mut out, rec);
    events(&mut out, rec);
    notes(&mut out, rec);

    if let Some(session) = session {
        let _ = write!(
            out,
            "\nAn agent can read the full session (requests with headers and bodies, console, screenshots) \
             with stepcast's MCP server: {}, session id {}.\n",
            code("stepcast mcp"),
            code(session)
        );
    }
    out
}

/// "Chromium 160.0.8195.19 on macOS 26.6.1", or what of it was recorded.
fn browser(rec: &Recording) -> Option<String> {
    let env = rec.environment.any()?;
    let browser = env.browser.as_ref().map(super::info::software);
    let os = env.os.as_ref().map(super::info::operating_system);
    match (browser, os) {
        (Some(browser), Some(os)) => Some(format!("{browser} on {os}")),
        (one, other) => one.or(other),
    }
    .map(|text| one_line(&text, MAX_LINE))
}

fn steps(out: &mut String, rec: &Recording) {
    let mut page = rec.url.as_str();
    // Each line with its step's number, as the report numbers them, and the
    // identical steps it stands for.
    let mut number = 0;
    let mut lines = Vec::new();
    for (entry, repeats) in rec.timeline.iter().zip(repeat_counts(&rec.timeline)) {
        match entry {
            Entry::Step {
                kind,
                element,
                value,
                url,
                navigation,
                source,
                ..
            } => {
                let text = match navigation {
                    Some(navigation) => describe_navigation(*navigation, *source, url, page),
                    None => {
                        let text = describe_step_named(
                            *kind,
                            element,
                            value.as_deref(),
                            MAX_STEP_NAME,
                            rec.unredacted,
                        );
                        match element_selector(element) {
                            selector if selector.is_empty() => text,
                            selector => format!("{text} ({})", code(&selector)),
                        }
                    }
                };
                if !url.is_empty() {
                    page = url;
                }
                number += 1;
                if repeats > 0 {
                    lines.push((number, one_line(&text, MAX_LINE), repeats));
                }
            }
            Entry::Navigation { url, .. } => page = url,
            _ => {}
        }
    }
    if lines.is_empty() {
        return;
    }
    let _ = writeln!(out, "\n## Steps\n");
    for (number, line, repeats) in lines.iter().take(MAX_STEPS) {
        let _ = if *repeats > 1 {
            let last = number + repeats - 1;
            writeln!(out, "{number}–{last}. {line} ({} times)", count(*repeats))
        } else {
            writeln!(out, "{number}. {line}")
        };
    }
    let hidden: usize = lines.iter().skip(MAX_STEPS).map(|(.., repeats)| *repeats).sum();
    more(out, hidden + rec.totals.timeline_omitted, "step", "steps");
}

/// The page's own named events.
fn events(out: &mut String, rec: &Recording) {
    let events = || {
        rec.timeline.iter().filter_map(|entry| match entry {
            Entry::Event {
                at,
                name,
                data,
                target,
            } => Some((*at, name, data, target)),
            _ => None,
        })
    };
    if events().next().is_none() {
        return;
    }
    let _ = writeln!(out, "\n## Page events\n");
    for (at, name, data, target) in events().take(MAX_EVENTS) {
        let mut line = format!("{name} {data}");
        if let Some(target) = target {
            line = format!("(from {} {}) {line}", target.label(), target.origin);
        }
        let _ = writeln!(
            out,
            "- {} {}",
            relative(at, rec.started_at),
            one_line(line.trim_end(), MAX_LINE)
        );
    }
    more(
        out,
        events().count().saturating_sub(MAX_EVENTS),
        "event",
        "events",
    );
}

/// Console errors and uncaught exceptions, each different one once, with
/// how many times it came.
fn errors(out: &mut String, rec: &Recording) {
    let mut seen: Vec<(&ConsoleMessage, Option<&StackFrame>, usize)> = Vec::new();
    for message in rec.console.iter().filter(|m| m.is_problem()) {
        let frame = first_frame(message);
        match seen
            .iter_mut()
            .find(|(m, f, _)| m.text == message.text && *f == frame)
        {
            Some((_, _, times)) => *times += 1,
            None => seen.push((message, frame, 1)),
        }
    }
    if seen.is_empty() {
        return;
    }
    let _ = writeln!(out, "\n## Console errors\n");
    for (message, frame, times) in seen.iter().take(MAX_ERRORS) {
        let repeat = if *times > 1 {
            format!(" ({} times)", count(*times))
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "- {} {}{repeat}",
            relative(message.at, rec.started_at),
            one_line(&message.text, MAX_LINE)
        );
        if let Some(frame) = frame {
            let function = if frame.function.is_empty() {
                "(anonymous)"
            } else {
                &frame.function
            };
            let place = format!(
                "{}:{}:{}",
                truncate(&frame.url, MAX_LINE),
                frame.line + 1,
                frame.column + 1
            );
            let _ = writeln!(
                out,
                "  at {} ({})",
                one_line(function, MAX_LINE),
                one_line(&place, MAX_LINE + 40)
            );
        }
    }
    let listed = rec.console.iter().filter(|m| m.is_problem()).count();
    let hidden = seen.len().saturating_sub(MAX_ERRORS);
    let omitted = rec.totals.console_errors.saturating_sub(listed);
    if hidden > 0 {
        more(out, hidden, "different error", "different errors");
    }
    more(out, omitted, "error not kept", "errors not kept");
}

/// The frame a reader looks at first: the page's own, past other
/// extensions' wrappers; for a message without a stack, where it was logged.
fn first_frame(message: &ConsoleMessage) -> Option<&StackFrame> {
    detail::page_frame(&message.stack)
}

fn requests(out: &mut String, rec: &Recording) {
    let failed: Vec<&Request> = rec.requests.iter().filter(|r| r.failed()).collect();
    if failed.is_empty() {
        return;
    }
    let _ = writeln!(out, "\n## Failed requests\n");
    for r in failed.iter().take(MAX_REQUESTS) {
        let _ = writeln!(
            out,
            "- {} {} {} {}",
            relative(r.started_at, rec.started_at),
            one_line(&r.method, 20),
            one_line(&status_label(r), 80),
            one_line(&r.url, MAX_LINE)
        );
        if let Some(body) = body_start(r) {
            let _ = writeln!(out, "  Response: {body}");
        }
    }
    more(
        out,
        failed.len().saturating_sub(MAX_REQUESTS),
        "failed request",
        "failed requests",
    );
    let omitted = rec.failed_requests().saturating_sub(failed.len());
    more(
        out,
        omitted,
        "failed request not kept",
        "failed requests not kept",
    );
}

/// The start of a response's text body, on one line; `None` for an image,
/// an empty body or one that was not kept.
fn body_start(r: &Request) -> Option<String> {
    match r.detail.as_ref()?.response_body.as_ref()? {
        ResponseBody::Kept {
            text, base64: false, ..
        } if !text.trim().is_empty() => Some(one_line(text, MAX_BODY_START)),
        _ => None,
    }
}

fn notes(out: &mut String, rec: &Recording) {
    let notes: Vec<String> = rec
        .timeline
        .iter()
        .filter_map(|entry| match entry {
            Entry::Note { at, text } => Some(format!(
                "- {} {}",
                relative(*at, rec.started_at),
                one_line(text, MAX_LINE)
            )),
            _ => None,
        })
        .collect();
    if notes.is_empty() {
        return;
    }
    let _ = writeln!(out, "\n## Notes\n");
    for note in notes {
        let _ = writeln!(out, "{note}");
    }
}

/// "- 3 more steps in the report", when there are any.
fn more(out: &mut String, n: usize, one: &str, many: &str) {
    if n > 0 {
        let _ = writeln!(
            out,
            "- …and {} more {} in the report",
            count(n),
            if n == 1 { one } else { many }
        );
    }
}

/// `text` on one line: every run of spaces, tabs and newlines one space,
/// cut at `max` characters, so recorded text cannot start a heading or a
/// list item of its own.
fn one_line(text: &str, max: usize) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate(&joined, max)
}

/// `text` as inline code, with a fence longer than any run of backticks in
/// it, so the code span ends where it should.
fn code(text: &str) -> String {
    let text = one_line(text, MAX_LINE);
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat(longest + 1);
    let pad = if longest > 0 { " " } else { "" };
    format!("{fence}{pad}{text}{pad}{fence}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Element, Record, StepKind};
    use serde_json::json;

    const T0: f64 = 1_766_570_400_000.0;

    fn rec(records: &[Record]) -> Recording {
        Recording::from_records(records, None)
    }

    fn start() -> Record {
        serde_json::from_value(json!({
            "type": "session-start", "t": T0, "url": "https://shop.test/cart", "title": "Cart"
        }))
        .unwrap()
    }

    fn cdp(t: f64, method: &str, params: serde_json::Value) -> Record {
        serde_json::from_value(json!({"type": "cdp", "t": T0 + t, "method": method, "params": params}))
            .unwrap()
    }

    fn step(t: f64, kind: StepKind, element: Element, value: Option<&str>) -> Record {
        Record::Step {
            t: T0 + t,
            kind,
            element,
            url: "https://shop.test/cart".into(),
            value: value.map(Into::into),
            navigation: None,
            source: None,
        }
    }

    fn failed_request(id: &str, t: f64, status: u16, body: &str) -> Vec<Record> {
        vec![
            cdp(
                t,
                "Network.requestWillBeSent",
                json!({"requestId": id, "request": {"url": format!("https://shop.test/api/{id}"), "method": "POST", "headers": {}}, "type": "Fetch"}),
            ),
            cdp(
                t + 10.0,
                "Network.responseReceived",
                json!({"requestId": id, "type": "Fetch", "response": {"url": format!("https://shop.test/api/{id}"), "status": status, "statusText": "", "headers": {}, "mimeType": "application/json"}}),
            ),
            cdp(
                t + 20.0,
                "Network.loadingFinished",
                json!({"requestId": id, "encodedDataLength": 10}),
            ),
            cdp(
                t + 21.0,
                "Network.responseBody",
                json!({"requestId": id, "body": body, "base64Encoded": false}),
            ),
        ]
    }

    #[test]
    fn a_brief_has_the_page_steps_errors_failed_requests_and_notes() {
        let mut records = vec![
            start(),
            step(
                100.0,
                StepKind::Input,
                Element {
                    tag: "input".into(),
                    role: "textbox".into(),
                    name: "Search products".into(),
                    id: "q".into(),
                    ..Element::default()
                },
                Some("blue mug"),
            ),
            step(
                200.0,
                StepKind::Click,
                Element {
                    tag: "button".into(),
                    role: "button".into(),
                    name: "Pay".into(),
                    testid: "pay".into(),
                    ..Element::default()
                },
                None,
            ),
            cdp(
                300.0,
                "Runtime.exceptionThrown",
                json!({"exceptionDetails": {"text": "Uncaught", "exception": {"type": "object", "subtype": "error", "description": "TypeError: total is undefined\n    at pay (https://shop.test/app.js:12:5)"},
                    "stackTrace": {"callFrames": [{"functionName": "pay", "url": "https://shop.test/app.js", "lineNumber": 11, "columnNumber": 4}]}}}),
            ),
            serde_json::from_value(json!({"type": "mark", "t": T0 + 400.0, "text": "Pay does\nnothing"}))
                .unwrap(),
        ];
        records.extend(failed_request("cart", 250.0, 500, "{\"error\":\"boom\"}"));
        let brief = brief(&rec(&records), Some("2026-12-27T20-41-10-193-t1"));
        assert!(
            brief.starts_with("# Cart\n\n- Page: https://shop.test/cart\n"),
            "{brief}"
        );
        assert!(
            brief.contains("- Session id: `2026-12-27T20-41-10-193-t1`\n"),
            "{brief}"
        );
        assert!(
            brief.contains(
                "## Steps\n\n1. Entered “blue mug” in textbox “Search products” (`input#q`)\n\
                 2. Clicked button “Pay” (`[data-testid=pay]`)\n"
            ),
            "{brief}"
        );
        assert!(brief.contains("## Console errors\n\n- 0.3s "), "{brief}");
        assert!(brief.contains("TypeError: total is undefined"), "{brief}");
        assert!(
            brief.contains("  at pay (https://shop.test/app.js:12:5)\n"),
            "{brief}"
        );
        assert!(
            brief.contains("## Failed requests\n\n- 0.3s POST 500 https://shop.test/api/cart\n  Response: {\"error\":\"boom\"}\n"),
            "{brief}"
        );
        assert!(brief.contains("## Notes\n\n- 0.4s Pay does nothing\n"), "{brief}");
        assert!(
            brief.ends_with(
                "with stepcast's MCP server: `stepcast mcp`, session id `2026-12-27T20-41-10-193-t1`.\n"
            ),
            "{brief}"
        );
    }

    #[test]
    fn without_a_session_id_the_brief_leaves_out_the_lines_that_need_it() {
        let brief = brief(&rec(&[start()]), None);
        assert_eq!(brief, "# Cart\n\n- Page: https://shop.test/cart\n");
    }

    #[test]
    fn a_title_and_description_given_at_the_stop_lead_the_brief() {
        let details = Record::Details {
            t: T0 + 500.0,
            title: "Checkout   fails".into(),
            description: "Pay does nothing.\n# not a heading".into(),
        };
        let mut navigate = step(300.0, StepKind::Navigate, Element::default(), None);
        if let Record::Step {
            navigation, source, ..
        } = &mut navigate
        {
            *navigation = Some(crate::protocol::Navigation::Open);
            *source = Some(crate::protocol::NavigationSource::Typed);
        }
        let brief = brief(&rec(&[start(), navigate, details]), None);
        assert!(
            brief.starts_with(
                "# Checkout fails\n\n> Pay does nothing.\n> # not a heading\n\n- Page: https://shop.test/cart\n"
            ),
            "{brief}"
        );
        assert!(brief.contains("via typing in the address bar"), "{brief}");
    }

    #[test]
    fn a_brief_says_only_what_the_report_shows() {
        // A password typed in is never in the brief, and a value redaction
        // masked stays masked: the recording is what was saved, redacted.
        let password = Element {
            role: "textbox".into(),
            name: "Password".into(),
            input_type: "password".into(),
            ..Element::default()
        };
        let records = [
            start(),
            step(100.0, StepKind::Input, password, Some("hunter2")),
            step(
                200.0,
                StepKind::Input,
                Element {
                    role: "textbox".into(),
                    name: "Card".into(),
                    ..Element::default()
                },
                Some("[redacted]"),
            ),
        ];
        let brief = brief(&rec(&records), Some("s"));
        assert!(!brief.contains("hunter2"), "{brief}");
        assert!(
            brief.contains("1. Entered a password in textbox “Password”\n"),
            "{brief}"
        );
        assert!(
            brief.contains("2. Entered “[redacted]” in textbox “Card”\n"),
            "{brief}"
        );
    }

    #[test]
    fn repeated_errors_are_listed_once_with_how_many_times() {
        let log = |t: f64| {
            cdp(
                t,
                "Runtime.consoleAPICalled",
                json!({"type": "error", "args": [{"type": "string", "value": "boom"}], "stackTrace": {"callFrames": []}}),
            )
        };
        let brief = brief(&rec(&[start(), log(1.0), log(2.0), log(3.0)]), None);
        assert!(
            brief.contains("## Console errors\n\n- 0.0s boom (3 times)\n"),
            "{brief}"
        );
    }

    #[test]
    fn recorded_text_cannot_break_the_markdown() {
        let records = [
            start(),
            serde_json::from_value(
                json!({"type": "mark", "t": T0 + 1.0, "text": "a\n\n## Not a heading\n- nor an item"}),
            )
            .unwrap(),
        ];
        let brief = brief(&rec(&records), Some("x`y"));
        assert!(
            brief.contains("- 0.0s a ## Not a heading - nor an item\n"),
            "{brief}"
        );
        assert!(brief.contains("session id `` x`y ``"), "{brief}");
        assert_eq!(code("a``b"), "``` a``b ```");
    }

    #[test]
    fn long_lists_are_capped_and_say_how_many_more() {
        let mut records = vec![start()];
        for i in 0..(MAX_REQUESTS + 3) {
            records.extend(failed_request(&format!("r{i}"), 10.0 * i as f64, 502, ""));
        }
        let brief = brief(&rec(&records), None);
        assert_eq!(brief.matches(" POST 502 ").count(), MAX_REQUESTS, "{brief}");
        assert!(
            brief.contains("- …and 3 more failed requests in the report\n"),
            "{brief}"
        );
        assert!(
            !brief.contains("Response:"),
            "an empty body says nothing: {brief}"
        );
    }

    #[test]
    fn repeated_steps_are_one_line_and_page_events_are_listed() {
        let click = |t: f64, ordinal| {
            let element = Element {
                ordinal,
                ..Element::default()
            };
            step(t, StepKind::Click, element, None)
        };
        let mut records: Vec<Record> = (1..=5).map(|i| click(f64::from(i), 1)).collect();
        records.push(click(5.5, 2));
        records.push(cdp(
            6.0,
            "Runtime.consoleAPICalled",
            json!({"type": "log", "stepcast": {"custom": "event"},
                "args": [{"type": "string", "value": "checkout"}, {"type": "string", "value": "{}"}]}),
        ));
        records.insert(0, start());
        let text = brief(&rec(&records), None);
        // The report's own step numbers.
        assert!(text.contains("\n1–5. Clicked"), "{text}");
        assert!(text.contains(" (5 times)\n6. Clicked"), "{text}");
        assert!(
            text.contains("## Page events") && text.contains(" checkout {}"),
            "{text}"
        );
    }
}
