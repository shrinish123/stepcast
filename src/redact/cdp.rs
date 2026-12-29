//! Redaction for Chrome DevTools Protocol events. This is the single list of
//! event types stepcast may store: each one names the fields where it keeps
//! secrets, and any event not listed here is dropped.
//!
//! Events from a frame on another site or a worker (a child session of the
//! tab's debugger) are the same events, with one field more in their params,
//! `stepcastTarget` (`{type, origin}`), which the extension adds to say
//! where they came from. No rule names it: the general pass scans it as it
//! scans every field the rules leave, and the rules redact the rest of the
//! event as they do the top frame's.

use super::memory::Recall;
use super::rules::{self, KeyContext, ProseRule};
use super::{MASK, Redactor, Verdict};
use base64::Engine;
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::ops::Range;

/// The event types stepcast stores: [`apply_rules`] has the rules of each,
/// and drops every other type, as a redactor that masks nothing does too
/// ([`is_known`]).
const KNOWN: [&str; 16] = [
    "Network.requestWillBeSent",
    "Network.requestWillBeSentExtraInfo",
    "Network.responseReceived",
    "Network.responseReceivedExtraInfo",
    "Network.loadingFinished",
    "Network.loadingFailed",
    "Network.requestServedFromCache",
    "Page.loadEventFired",
    "Page.domContentEventFired",
    "Page.frameNavigated",
    "Page.navigatedWithinDocument",
    "Runtime.consoleAPICalled",
    "Log.entryAdded",
    "Runtime.exceptionThrown",
    "Network.responseBody",
    "Target.notRecorded",
];

/// Whether stepcast stores events of type `method`.
pub(super) fn is_known(method: &str) -> bool {
    KNOWN.contains(&method)
}

pub(super) fn redact(r: &mut Redactor, method: &str, params: &mut Value) -> Verdict {
    let Some(fields) = params.as_object_mut() else {
        return Verdict::Drop;
    };
    let Some(handled) = apply_rules(r, method, fields) else {
        return Verdict::Drop;
    };
    general_pass(r, params, handled);
    Verdict::Keep
}

/// Redacts the fields an event is known to keep secrets in. Returns the JSON
/// pointers of the fields it redacted, or `None` for an unknown event.
fn apply_rules(
    r: &mut Redactor,
    method: &str,
    params: &mut Map<String, Value>,
) -> Option<&'static [&'static str]> {
    if !is_known(method) {
        return None;
    }
    let handled: &[&str] = match method {
        "Network.requestWillBeSent" => {
            if let Some(request) = object(params, "request") {
                request_fields(r, request);
            }
            if let Some(response) = object(params, "redirectResponse") {
                response_fields(r, response);
            }
            url_field(r, params, "documentURL");
            if let Some(initiator) = params.get_mut("initiator") {
                // Initiator URLs and stack frames point at the page that made the request.
                r.redact_value(initiator);
            }
            &[
                "/request/url",
                "/request/urlFragment",
                "/request/headers",
                "/request/postData",
                "/redirectResponse/url",
                "/redirectResponse/headers",
                "/redirectResponse/requestHeaders",
                "/documentURL",
                "/initiator",
            ]
        }
        "Network.requestWillBeSentExtraInfo" => {
            if let Some(headers) = params.get_mut("headers") {
                r.headers_redacted(headers);
            }
            cookie_list(r, params, "associatedCookies");
            // Older Chrome sends the cookies it did not attach here, values included.
            cookie_list(r, params, "blockedCookies");
            &["/headers", "/associatedCookies", "/blockedCookies"]
        }
        "Network.responseReceived" => {
            if let Some(response) = object(params, "response") {
                response_fields(r, response);
            }
            &["/response/url", "/response/headers", "/response/requestHeaders"]
        }
        "Network.responseReceivedExtraInfo" => {
            if let Some(headers) = params.get_mut("headers") {
                r.headers_redacted(headers);
            }
            for key in ["blockedCookies", "exemptedCookies"] {
                if let Some(Value::Array(entries)) = params.get_mut(key) {
                    for entry in entries.iter_mut().filter_map(Value::as_object_mut) {
                        if let Some(Value::String(line)) = entry.get_mut("cookieLine") {
                            *line = r.redact_cookies("set-cookie", line);
                        }
                        if let Some(cookie) = object(entry, "cookie") {
                            cookie_value(r, cookie);
                        }
                    }
                }
            }
            params.remove("headersText");
            // Set aside too: a `cookieLine` read again as text would lose its
            // `Path=/` and `Domain=` attributes to the cookie-pairs pass.
            &["/headers", "/blockedCookies", "/exemptedCookies"]
        }
        "Network.loadingFinished"
        | "Network.loadingFailed"
        | "Network.requestServedFromCache"
        | "Page.loadEventFired"
        | "Page.domContentEventFired" => {
            // Timing and error codes only.
            &[]
        }
        "Page.frameNavigated" => {
            if let Some(frame) = object(params, "frame") {
                url_field(r, frame, "url");
                url_field(r, frame, "unreachableUrl");
                fragment_field(r, frame, "urlFragment");
            }
            &["/frame/url", "/frame/unreachableUrl", "/frame/urlFragment"]
        }
        "Page.navigatedWithinDocument" => {
            url_field(r, params, "url");
            &["/url"]
        }
        // Console arguments, exception details and log entries are free-form;
        // the general pass covers them, after arguments that follow a secret's
        // name (`console.log("password", pw)`) are masked.
        "Runtime.consoleAPICalled" => {
            if let Some(Value::Array(args)) = params.get_mut("args") {
                console_args(r, args);
            }
            &[]
        }
        "Log.entryAdded" => {
            if let Some(Value::Array(args)) = params.get_mut("entry").and_then(|entry| entry.get_mut("args"))
            {
                console_args(r, args);
            }
            // A worker's console text is read again after the general pass
            // ([`worker_console_entry`]).
            &[]
        }
        "Runtime.exceptionThrown" => &[],
        // Not a DevTools event: the extension sends it after a request
        // finished, with the body Network.getResponseBody gave.
        "Network.responseBody" => {
            response_body(r, params);
            &["/body"]
        }
        // Not a DevTools event either: the extension says a frame or worker
        // (`stepcastTarget`, its kind and origin) or, without one, frames and
        // workers in general, could not be recorded, and why. Its own text;
        // the general pass covers it all the same.
        "Target.notRecorded" => &[],
        _ => return None,
    };
    Some(handled)
}

/// A pass over every field the rules did not handle, so fields they don't
/// name (new Chrome fields, `frame.name`, ...) are still scanned. Handled
/// fields are set aside first: scanning them again would count their masks
/// twice and could undo a field-specific rule, such as the header rules that
/// keep `WWW-Authenticate` and `Access-Control-Allow-Credentials`.
fn general_pass(r: &mut Redactor, params: &mut Value, handled: &[&str]) {
    let set_aside: Vec<(&str, Value)> = handled
        .iter()
        .filter_map(|pointer| Some((*pointer, params.pointer_mut(pointer)?.take())))
        .collect();
    r.redact_value(params);
    for (pointer, value) in set_aside {
        if let Some(slot) = params.pointer_mut(pointer) {
            *slot = value;
        }
    }
}

/// Masks console arguments that are the values of secrets named in the
/// arguments before them, as `console.log` prints them in order:
/// `("password", pw)`, `("Password:", pw)`, `("otp", 482913)`, `("upi pin",
/// 1234)`, and format strings, `("password: %s", pw)`, whose placeholders
/// take the following arguments in turn.
fn console_args(r: &mut Redactor, args: &mut [Value]) {
    let mut next = 0;
    // A format string: each placeholder takes the next argument, and the
    // text before it names that argument.
    if let Some(format) = args.first().and_then(string_arg).map(str::to_string) {
        next = 1;
        let mut text_start = 0;
        for (at, placeholder) in placeholders(&format) {
            if next >= args.len() {
                break;
            }
            if placeholder != "%%" {
                if let Some(name) = secret_named_at_end(&format[text_start..at]) {
                    mask_console_value(r, &mut args[next], &name);
                }
                next += 1;
            }
            text_start = at + placeholder.len();
        }
        if text_start == 0 {
            // No placeholders: the first argument is an ordinary one.
            next = 0;
        } else if let (Some(name), Some(arg)) =
            (secret_named_at_end(&format[text_start..]), args.get_mut(next))
        {
            mask_console_value(r, arg, &name);
            next += 1;
        }
    }
    // The other arguments are printed one after another.
    let mut pending: Option<String> = None;
    for arg in args.iter_mut().skip(next) {
        if let Some(name) = pending.take() {
            mask_console_value(r, arg, &name);
            continue;
        }
        pending = string_arg(arg).and_then(secret_named_at_end);
    }
}

/// What [`late_console_entry`] masks in a console call, read before any
/// pass changed it ([`console_plan`]).
pub(super) struct ConsolePlan {
    args: Vec<ArgPlan>,
}

/// What [`late_console_entry`] masks in one argument.
#[derive(Default)]
struct ArgPlan {
    /// The string as it was read, and the spans of it to mask.
    read: Option<String>,
    spans: Vec<Range<usize>>,
    /// The properties of its preview whose values to mask.
    properties: Vec<usize>,
    /// All of it (a number, or an object without a preview).
    whole: bool,
}

/// Reads a console call (`Runtime.consoleAPICalled`, or `Log.entryAdded`
/// with arguments) as it came, before any pass changed it, for
/// [`late_console_entry`].
pub(super) fn console_plan(method: &str, params: &Value) -> Option<ConsolePlan> {
    let args = match method {
        "Runtime.consoleAPICalled" => params.get("args"),
        "Log.entryAdded" => params.get("entry").and_then(|entry| entry.get("args")),
        _ => None,
    }?
    .as_array()?;
    if args.is_empty() || !may_hold_a_shape(args) {
        return None;
    }
    plan_console_args(args)
}

/// [`console_plan`] without the filter before it.
fn plan_console_args(args: &[Value]) -> Option<ConsolePlan> {
    let mut plan: Vec<ArgPlan> = args.iter().map(|_| ArgPlan::default()).collect();
    let mut any = false;
    // Without a preview's properties, both readings are the same text.
    let properties = args
        .iter()
        .any(|arg| arg.pointer("/preview/properties").is_some());
    for named in [true, false].into_iter().take(if properties { 2 } else { 1 }) {
        let (text, parts) = render_console_call(args, named);
        let spans = worker_console_spans(&text, false);
        // Both are in order: each part is met by the spans from where the
        // part before left off.
        let mut first = 0;
        for part in &parts {
            while first < spans.len() && spans[first].end <= part.range.start {
                first += 1;
            }
            for span in spans[first..]
                .iter()
                .take_while(|span| span.start < part.range.end)
            {
                any = true;
                let arg = &mut plan[part.arg];
                match part.kind {
                    PartKind::String => {
                        let from = span.start.max(part.range.start) - part.range.start;
                        let to = span.end.min(part.range.end) - part.range.start;
                        arg.spans.push(from..to);
                    }
                    PartKind::Property(k) => arg.properties.push(k),
                    PartKind::Whole => arg.whole = true,
                }
            }
        }
    }
    if !any {
        return None;
    }
    // Only a string with spans to mask is kept as it was read.
    for (arg, plan) in args.iter().zip(&mut plan) {
        if !plan.spans.is_empty() {
            plan.read = string_arg(arg).map(str::to_string);
        }
    }
    Some(ConsolePlan { args: plan })
}

/// Words a shape [`console_plan`] reads without a secret's name before
/// them: [`shaped_values`] (`basic`, `bearer`, `seed`, `phrase`), the user
/// and password pairs of [`credentials`], [`joined_credentials`] and
/// [`pairs_a_user_and_password`] (`cred`, `login`, `logon`, `signin`, and
/// `logging` of `logging in`). `auth` and `code` are secrets' name stems
/// already ([`rules::secret_name_stems`]).
const SHAPE_WORDS: [&str; 9] = [
    "basic", "bearer", "seed", "phrase", "cred", "login", "logon", "signin", "logging",
];

/// The second words of two-word names, read with the word before them
/// ([`reads_with_word_before`], `API key`, `card number`, `seed phrase`)
/// and of [`pairs_a_user_and_password`] (`sign in`): the filter joins them
/// to the word before, as names are compared.
const JOINED_WORDS: [&str; 7] = ["key", "code", "number", "no", "id", "phrase", "in"];

/// The words [`may_hold_a_shape`] looks for: secrets' name stems and
/// [`SHAPE_WORDS`], without those that hold another (`password` holds
/// `pass`), which a match of the shorter one makes unneeded.
static SHAPE_TRIGGERS: std::sync::LazyLock<aho_corasick::AhoCorasick> = std::sync::LazyLock::new(|| {
    let words: std::collections::BTreeSet<&str> = rules::secret_name_stems().chain(SHAPE_WORDS).collect();
    let needed: Vec<&str> = words
        .iter()
        .copied()
        .filter(|word| !words.iter().any(|other| other != word && word.contains(other)))
        .collect();
    aho_corasick::AhoCorasick::new(needed).expect("the words form a valid automaton")
});

/// Whether a console call has a word in it that a shape [`console_plan`]
/// reads needs ([`SHAPE_TRIGGERS`]): most calls have none, and are not read
/// again. Each piece [`render_console_call`] renders ([`for_each_shown`]) is
/// written as names are compared: in lowercase, without `-`, `_`, `.`, `[`
/// and `]`, percent-encoding decoded, and with the space before a
/// [`JOINED_WORDS`] word left out (`API key` is `apikey`). Other spaces, and
/// a boundary between pieces, are kept, so no name is made of two words
/// that no shape reads as one.
fn may_hold_a_shape(args: &[Value]) -> bool {
    thread_local! {
        static TEXT: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    }
    TEXT.with(|text| {
        let mut text = text.borrow_mut();
        text.clear();
        for arg in args {
            for_each_shown(arg, &mut |piece, _| {
                write_as_names(piece, &mut text);
                if piece.contains('%') {
                    text.push('\n');
                    write_as_names(&rules::percent_decode(piece), &mut text);
                }
                text.push('\n');
            });
        }
        SHAPE_TRIGGERS.is_match(text.as_str())
    })
}

/// Writes `piece` as [`may_hold_a_shape`] compares it.
fn write_as_names(piece: &str, text: &mut String) {
    let joined = |rest: &str| {
        let word = rest
            .trim_start()
            .split(|c: char| !c.is_alphanumeric())
            .next()
            .unwrap_or_default();
        JOINED_WORDS.iter().any(|known| word.eq_ignore_ascii_case(known))
    };
    if piece.is_ascii() {
        let bytes = piece.as_bytes();
        let mut at = 0;
        while at < bytes.len() {
            let b = bytes[at];
            if b.is_ascii_whitespace() || b == 0x0b {
                // A run of spaces: one kept, or none before a joined word.
                let mut end = at;
                while end < bytes.len() && (bytes[end].is_ascii_whitespace() || bytes[end] == 0x0b) {
                    end += 1;
                }
                if !joined(&piece[end..]) {
                    text.push(' ');
                }
                at = end;
                continue;
            }
            if !matches!(b, b'-' | b'_' | b'.' | b'[' | b']') {
                text.push(char::from(b.to_ascii_lowercase()));
            }
            at += 1;
        }
        return;
    }
    let mut chars = piece.char_indices().peekable();
    while let Some((_, c)) = chars.next() {
        if c.is_whitespace() {
            while chars.next_if(|(_, c)| c.is_whitespace()).is_some() {}
            let end = chars.peek().map_or(piece.len(), |&(end, _)| end);
            if !joined(&piece[end..]) {
                text.push(' ');
            }
        } else if !matches!(c, '-' | '_' | '.' | '[' | ']') {
            text.extend(c.to_lowercase());
        }
    }
}

/// What a console argument shows, piece by piece, as [`render_console_call`]
/// renders it and [`may_hold_a_shape`] reads it: a string as it is; an
/// object's preview as each property's name and value (`Some(k)` for the
/// value of the `k`th), or its description without properties; anything
/// else as its `unserializableValue`, `description` or `value`.
fn for_each_shown(arg: &Value, f: &mut dyn FnMut(&str, Shown)) {
    if let Some(string) = string_arg(arg) {
        f(string, Shown::String);
        return;
    }
    if let Some(preview) = arg.get("preview") {
        match preview.get("properties").and_then(Value::as_array) {
            Some(properties) => {
                for (k, property) in properties.iter().enumerate() {
                    f(
                        property.get("name").and_then(Value::as_str).unwrap_or_default(),
                        Shown::Name,
                    );
                    let value = property.get("value");
                    let value = value.map_or_else(String::new, |value| {
                        value.as_str().map_or_else(|| value.to_string(), str::to_string)
                    });
                    let string = property.get("type").and_then(Value::as_str) == Some("string");
                    f(&value, Shown::Value(k, string));
                }
            }
            None => {
                if let Some(description) = preview.get("description").and_then(Value::as_str) {
                    f(description, Shown::Whole);
                }
            }
        }
        return;
    }
    let shown = ["unserializableValue", "description", "value"]
        .iter()
        .find_map(|field| arg.get(*field));
    if let Some(shown) = shown {
        match shown.as_str() {
            Some(shown) => f(shown, Shown::Whole),
            None => f(&shown.to_string(), Shown::Whole),
        }
    }
}

/// What a piece [`for_each_shown`] gives is of its argument.
#[derive(Clone, Copy)]
enum Shown {
    String,
    Name,
    /// The value of the `k`th property, and whether it is a string.
    Value(usize, bool),
    Whole,
}

/// Masks, in a console call as every other pass left it, what the shapes
/// read in a worker's console text without a secret's name right before
/// the value ([`worker_console_spans`]) mask in it: the call
/// is read as the text Chrome copies a worker's call into (the format string
/// as it is, then each argument, joined by spaces), once with objects shown
/// as their properties' names and values (`{password: 'hunter2'}`) and once
/// as their values alone (`ana hunter2`), arrays as their items. What a
/// span covers in a string argument is masked in it; an object or a number
/// with any of it masked is masked whole. Run last, as
/// [`worker_console_entry`] is, and what it masks is not remembered, so the
/// passes that remember see what they saw without it. The call is read as
/// it came ([`console_plan`]): what a pass masked before (`console.log("token",
/// "refreshed", t)` masks `refreshed`) does not hide the rest of it.
pub(super) fn late_console_entry(r: &mut Redactor, method: &str, params: &mut Value, plan: ConsolePlan) {
    let args = match method {
        "Runtime.consoleAPICalled" => params.get_mut("args"),
        "Log.entryAdded" => params.get_mut("entry").and_then(|entry| entry.get_mut("args")),
        _ => None,
    };
    let Some(Value::Array(args)) = args else { return };
    for (arg, plan) in args.iter_mut().zip(plan.args) {
        if plan.whole {
            let Value::Object(fields) = arg else { continue };
            for (field, value) in fields.iter_mut() {
                match field.as_str() {
                    "value" | "description" | "unserializableValue" => r.mask_leaf(value, Recall::Never),
                    "preview" => r.mask_preview(value, Recall::Never),
                    _ => {}
                }
            }
            continue;
        }
        if !plan.properties.is_empty()
            && let Some(Value::Array(properties)) = arg.pointer_mut("/preview/properties")
        {
            for k in plan.properties {
                if let Some(value) = properties
                    .get_mut(k)
                    .and_then(|property| property.get_mut("value"))
                {
                    r.mask_leaf(value, Recall::Never);
                }
            }
        }
        let (Some(read), false) = (plan.read, plan.spans.is_empty()) else {
            continue;
        };
        let Some(Value::String(value)) = arg.get_mut("value") else {
            continue;
        };
        let mut spans = plan.spans;
        spans.sort_by_key(|span| (span.start, std::cmp::Reverse(span.end)));
        let mut merged: Vec<Range<usize>> = Vec::with_capacity(spans.len());
        for span in spans {
            match merged.last_mut() {
                Some(previous) if span.start <= previous.end => previous.end = previous.end.max(span.end),
                _ => merged.push(span),
            }
        }
        // Where a pass changed the string since it was read, it is the read
        // string with stretches masked: its pieces between masks are found
        // in the read string in order, and a span is masked where it falls
        // in them. What falls in a mask is masked already. A string changed
        // otherwise is masked whole.
        let Some(pieces) = aligned_pieces(&read, value) else {
            *value = r.mask_as(value, Recall::Never);
            continue;
        };
        let mut masked = String::with_capacity(value.len());
        let mut copied = 0;
        let mut piece = 0;
        for span in merged {
            while piece < pieces.len() && pieces[piece].0.end <= span.start {
                piece += 1;
            }
            let mut k = piece;
            while k < pieces.len() && pieces[k].0.start < span.end {
                let (in_read, in_value) = &pieces[k];
                let from = span.start.max(in_read.start) - in_read.start + in_value.start;
                let to = span.end.min(in_read.end) - in_read.start + in_value.start;
                if from < to && from >= copied {
                    masked.push_str(&value[copied..from]);
                    masked.push_str(&r.mask_as(&value[from..to], Recall::Never));
                    copied = to;
                }
                k += 1;
            }
        }
        masked.push_str(&value[copied..]);
        *value = masked;
    }
}

/// How `now`, a string a pass may have masked stretches of since it was
/// `read`, lines up with it: each piece of `now` between masks, where it is
/// in `read` and in `now`, found in order (the first at the start, the last
/// at the end). `None` if `now` is not `read` with stretches masked.
fn aligned_pieces(read: &str, now: &str) -> Option<Vec<(Range<usize>, Range<usize>)>> {
    if read == now {
        return Some(vec![(0..read.len(), 0..now.len())]);
    }
    // A mask written in the string as it came cannot be told from one a
    // pass put there.
    if read.contains(MASK) {
        return None;
    }
    let pieces: Vec<&str> = now.split(MASK).collect();
    let last = pieces.len() - 1;
    // Where each piece starts in `read`, placed as far left as it goes...
    let mut leftmost = Vec::with_capacity(pieces.len());
    let mut in_read = 0;
    for (k, piece) in pieces.iter().enumerate() {
        let at = if k == 0 {
            read.starts_with(piece).then_some(0)?
        } else if k == last {
            let at = read.len().checked_sub(piece.len())?;
            (at >= in_read && read.is_char_boundary(at) && read[at..] == **piece).then_some(at)?
        } else {
            in_read + read[in_read..].find(piece)?
        };
        leftmost.push(at);
        in_read = at + piece.len();
    }
    // ...and as far right. A piece that could be in two places (its text is
    // also inside a stretch a pass masked) is not known to be in either:
    // the string is then masked whole, as one not lined up at all.
    let mut limit = read.len();
    for (k, piece) in pieces.iter().enumerate().rev() {
        // Between two masks with nothing between them: no text to place.
        if piece.is_empty() && k != 0 && k != last {
            continue;
        }
        let at = if k == last {
            limit - piece.len()
        } else if k == 0 {
            0
        } else {
            read[..limit].rfind(piece)?
        };
        if at != leftmost[k] {
            return None;
        }
        limit = at;
    }
    let mut in_now = 0;
    let mut aligned = Vec::with_capacity(pieces.len());
    for (piece, at) in pieces.iter().zip(leftmost) {
        if !piece.is_empty() {
            aligned.push((at..at + piece.len(), in_now..in_now + piece.len()));
        }
        in_now += piece.len() + MASK.len();
    }
    Some(aligned)
}

/// Where an argument is in the text a console call is read as.
struct ArgPart {
    arg: usize,
    range: Range<usize>,
    kind: PartKind,
}

/// What of an argument a part of the text shows.
#[derive(Clone, Copy)]
enum PartKind {
    /// A string argument, as it is.
    String,
    /// The value of the `k`th property of its preview.
    Property(usize),
    /// All of it: a number, or an object without a preview.
    Whole,
}

/// A console call as one text, its arguments joined by spaces: a string as
/// it is, a number or other value as Chrome shows it, an object as its
/// preview, with its properties' names (`{user: 'ana', password:
/// 'hunter2'}`) or without (`ana hunter2`), an array as its items. The
/// pieces are those of [`for_each_shown`], which the filter before reads.
fn render_console_call(args: &[Value], named: bool) -> (String, Vec<ArgPart>) {
    let mut text = String::new();
    let mut parts = Vec::with_capacity(args.len());
    for (at, arg) in args.iter().enumerate() {
        if at > 0 {
            text.push(' ');
        }
        let array = arg.pointer("/preview/subtype").and_then(Value::as_str) == Some("array");
        let named = named && !array;
        let properties = arg.pointer("/preview/properties").is_some();
        if named && properties {
            text.push('{');
        }
        let mut first = true;
        for_each_shown(arg, &mut |piece, shown| match shown {
            Shown::String | Shown::Whole => {
                let from = text.len();
                text.push_str(piece);
                let kind = if matches!(shown, Shown::String) {
                    PartKind::String
                } else {
                    PartKind::Whole
                };
                parts.push(ArgPart {
                    arg: at,
                    range: from..text.len(),
                    kind,
                });
            }
            Shown::Name => {
                if !first {
                    text.push_str(if named { ", " } else { " " });
                }
                first = false;
                if named {
                    text.push_str(piece);
                    text.push_str(": ");
                }
            }
            Shown::Value(k, string) => {
                let quoted = named && string;
                if quoted {
                    text.push('\'');
                }
                let from = text.len();
                text.push_str(piece);
                parts.push(ArgPart {
                    arg: at,
                    range: from..text.len(),
                    kind: PartKind::Property(k),
                });
                if quoted {
                    text.push('\'');
                }
            }
        });
        if named && properties {
            text.push('}');
        }
    }
    (text, parts)
}

/// How an argument must read to be the value a label names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ArgShape {
    /// Four to eight digits, a one-time code (`your code is %d`).
    Code,
    /// Anything shown.
    Any,
    /// Not a single plain word (`failed` after `reset password %s`).
    NotPlain,
    /// A secret's shape ([`has_a_secrets_shape`]).
    Secret,
}

/// How the argument of the `k`th placeholder of a format string must read to
/// be a value its text labels, where [`secret_named_at_end`] does not read a
/// label (`segments` are the texts before each placeholder): after a
/// secret's name that ends longer prose (`user %s logged in with password
/// %s`), not a plain word; after a word that says what happened to it
/// (`token refreshed %s`), a secret's shape; after `for` and the user
/// (`password for %s is %s`), not a plain word; and the second of a user and
/// password (`login %s / %s`), anything.
fn placeholder_shape(segments: &[&str], k: usize) -> Option<ArgShape> {
    let segment = segments[k];
    let before = k.checked_sub(1).map(|k| segments[k]);
    if secret_named_at_end(segment).is_some() {
        None
    } else if secret_named_last(segment).is_some() {
        Some(ArgShape::NotPlain)
    } else if ends_with_what_happened(segment) {
        Some(ArgShape::Secret)
    } else if before.is_some_and(|before| names_for_a_user(before, segment)) {
        Some(ArgShape::NotPlain)
    } else if before.is_some_and(|before| pairs_a_user_and_password(before, segment)) {
        Some(ArgShape::Any)
    } else if names_a_code(segment) {
        Some(ArgShape::Code)
    } else {
        None
    }
}

/// Whether a value is four to eight digits, as a one-time code or a PIN is.
fn is_code_digits(value: &str) -> bool {
    (4..=8).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit())
}

/// Whether a word of a worker's console text reads as `shape`.
fn word_reads_as(word: &ArgWord, shape: ArgShape) -> bool {
    word.readable()
        && !is_next_label(word.word)
        && match shape {
            ArgShape::Any => true,
            ArgShape::NotPlain => !word.plain,
            ArgShape::Secret => has_a_secrets_shape(word),
            ArgShape::Code => is_code_digits(word.inner),
        }
}

/// Whether a piece of console text ends with a secret's name and a word
/// that says what happened to it (`token refreshed`, `otp sent:`, `token
/// was refreshed`), as [`value_a_word_away`] reads one.
fn ends_with_what_happened(text: &str) -> bool {
    let words: Vec<&str> = text.split_whitespace().rev().take(3).collect();
    let Some(&label) = words.first() else { return false };
    if !(says_what_happened(label.trim_end_matches(',')) || labels_after_a_name(label)) {
        return false;
    }
    let name_at = if words
        .get(1)
        .is_some_and(|word| ["was", "is", "been"].contains(&word.to_ascii_lowercase().as_str()))
    {
        2
    } else {
        1
    };
    words.get(name_at).is_some_and(|word| {
        name_in_word(word).is_some_and(|name| {
            rules::is_sensitive_key(name, KeyContext::Data) && rules::prose_rule(name) != ProseRule::Never
        })
    })
}

/// Whether the text between two placeholders reads `is`, `was`, `:`, `=`,
/// `to` or `->`, after a secret's name and `for` (and a word) before the
/// first: `password for %s is %s`, `Password for user %s: %s`, `setting
/// password for %s to %s`.
fn names_for_a_user(before: &str, between: &str) -> bool {
    let between = between.trim();
    if !["is", "was", ":", "=", "to", "->"]
        .iter()
        .any(|known| between.eq_ignore_ascii_case(known))
    {
        return false;
    }
    let words: Vec<&str> = before.split_whitespace().rev().take(3).collect();
    let name = |word: Option<&&str>| {
        word.and_then(|word| name_in_word(word))
            .is_some_and(|name| rules::is_sensitive_key(name, KeyContext::Data))
    };
    let is_for = |word: Option<&&str>| word.is_some_and(|word| word.eq_ignore_ascii_case("for"));
    (is_for(words.first()) && name(words.get(1))) || (is_for(words.get(1)) && name(words.get(2)))
}

/// Whether two placeholders read as a user and a password: `/`, `:` or
/// nothing between them, after `login`, `signing in`, `auth` or `creds`
/// (`login %s / %s`, `signing in %s:%s`).
fn pairs_a_user_and_password(before: &str, between: &str) -> bool {
    const LOGINS: [&str; 10] = [
        "login",
        "logon",
        "signin",
        "sign in",
        "signing in",
        "logging in",
        "auth",
        "creds",
        "cred",
        "credentials",
    ];
    let before = before.trim_end().to_ascii_lowercase();
    ["/", ":", ""].contains(&between.trim())
        && LOGINS.iter().any(|login| {
            before
                .strip_suffix(login)
                .is_some_and(|rest| rest.is_empty() || rest.ends_with(char::is_whitespace))
        })
}

/// Whether a console argument names a one-time code: `code`, `code:`, or
/// `code` after a word that says so (`your code`, `mfa code is`).
fn names_a_code(text: &str) -> bool {
    let mut words: Vec<&str> = text.split_whitespace().rev().map(bare_label).collect();
    let verb = words
        .first()
        .is_some_and(|word| ["is", "was"].contains(&word.to_ascii_lowercase().as_str()));
    if verb {
        words.remove(0);
    }
    match words.as_slice() {
        [code] => code.eq_ignore_ascii_case("code"),
        [code, before, ..] => {
            code.eq_ignore_ascii_case("code")
                && (names_a_one_time_code(before) || (verb && !names_another_code(before)))
        }
        [] => false,
    }
}

/// Masks, in a worker's `Log.entryAdded` text as every other pass left it,
/// the console arguments that are the values of secrets named before them
/// ([`worker_console_text`]). [`Redactor::redact_cdp_event`] runs it last,
/// after the general pass and the AWS pass, so it only adds masks to what
/// they made of the text and never hides from them a secret they would
/// remember (the secret access key beside an `AKIA…` ID). Only a worker's
/// entries hold console arguments as text; the others are Chrome's own
/// sentences.
pub(super) fn worker_console_entry(r: &mut Redactor, params: &mut Value) {
    let Some(entry) = params.get_mut("entry").and_then(Value::as_object_mut) else {
        return;
    };
    if entry.get("source").and_then(Value::as_str) != Some("worker") {
        return;
    }
    if let Some(Value::String(text)) = entry.get_mut("text")
        && let Some(masked) = worker_console_text(r, text)
    {
        *text = masked;
    }
}

/// Masks the values of secrets named in a worker's console message, as
/// Chrome copies a dedicated worker's console into the page's
/// `Log.entryAdded` (`source: "worker"`): one text, the arguments joined by
/// single spaces, a format string left as it is and its arguments after it
/// (`console.log("password: %s", pw)` is `password: %s hunter2`), objects as
/// `[object Object]`. Where one argument ends and the next starts is lost,
/// so they are read back from the words (runs of anything but white space),
/// as [`console_args`] reads them:
/// - a placeholder labelled by a secret's name (`password: %s`) takes an
///   argument after the format string; as where the format string ends is
///   not known either, every word from the one it would take to the end is
///   masked;
/// - a word that names a secret, alone or with the word before it (`API
///   key`, `OTP is`), labels the next word, also across a `-` or `->`. After
///   an auth scheme (`auth Bearer …`) the value is the word after it. A
///   value with `:` or `=` before it is read as prose as the `key: value`
///   pass reads it ([`rules::prose_rule`]). After a bare name the next word
///   may as well be the rest of a sentence (`password reset email sent`,
///   `token is valid`), so a plain word is masked only where it can hold a
///   password and the text is nothing but the name and that word
///   (`console.log("password", "sunshine")`); a value of any other shape (a
///   token, a number, symbols) is masked wherever it is. A phrase
///   (`mnemonic`) runs to the end of the text, but after a bare name only if
///   it is not plain words or is as long as a wallet's (12 words or more).
///   After a label, a passphrase's plain words run to the end of the clause
///   (`secret: correct horse battery staple`).
/// - Values a name does not label right before them, told by their shape and
///   the words around them ([`shaped_values`]): `token refreshed abc123…`,
///   `creds ana hunter2`, `code 482913`, `seed abandon ability …`, `basic
///   YW5h…`, `password 'sunshine' for ana`; and an array's items
///   (`password,hunter2`).
///
/// A word that is itself a secret's name, an ordinary word or a JavaScript
/// literal (`undefined`, `null`, `true`) is never a value, and a mask
/// already in the text is never read again.
///
/// What it masks is not remembered for the by-value pass, and as it runs
/// after every pass that remembers ([`worker_console_entry`]), the memory is
/// what it would be without it, and so are the events after. A value
/// remembered here could hide a name in a later event from the `key: value`
/// pass (`token:` masked as a remembered value leaves `token: tiger`
/// unread), or a shorter form of a secret could be masked where the text
/// pass would have learned and masked the whole of it (`hunter2` of
/// `hunter2.`). Returns the masked text, or `None` if nothing was masked.
fn worker_console_text(r: &mut Redactor, text: &str) -> Option<String> {
    let merged = worker_console_spans(text, true);
    if merged.is_empty() {
        return None;
    }
    let mut masked = String::with_capacity(text.len());
    let mut copied = 0;
    for span in merged {
        let secret = &text[span.clone()];
        if secret.is_empty() || super::is_masked(secret) {
            continue;
        }
        masked.push_str(&text[copied..span.start]);
        masked.push_str(&r.mask_as(secret, Recall::Never));
        copied = span.end;
    }
    masked.push_str(&text[copied..]);
    Some(masked)
}

/// The spans of a worker's console text that [`worker_console_text`] masks,
/// in order, those that overlap merged into one. With `labels` false, only
/// the shapes read without a secret's name right before the value
/// ([`placeholder_shape`], [`shaped_values`], [`joined_values`], arrays):
/// a page's console call reads only these ([`console_plan`]), as the
/// passes before already read the labels in it, each argument on its own.
fn worker_console_spans(text: &str, labels: bool) -> Vec<Range<usize>> {
    let mut pieces = Vec::new();
    let mut start = None;
    for (at, c) in text.char_indices() {
        match (c.is_whitespace(), start) {
            (true, Some(from)) => {
                pieces.push(from..at);
                start = None;
            }
            (false, None) => start = Some(at),
            _ => {}
        }
    }
    if let Some(from) = start {
        pieces.push(from..text.len());
    }
    if pieces.is_empty() {
        return Vec::new();
    }
    let word = |i: usize| &text[pieces[i].clone()];
    // What to mask.
    let mut spans: Vec<Range<usize>> = Vec::new();
    let mut values = vec![false; pieces.len()];
    // An object as JavaScript prints it, `[object Object]`, is two words and
    // no value: taken as values already, and never masked.
    let mut objects = vec![false; pieces.len()];
    for i in 1..pieces.len() {
        let kind = word(i).strip_suffix(']').unwrap_or_default();
        if word(i - 1) == "[object" && !kind.is_empty() && kind.bytes().all(|b| b.is_ascii_alphabetic()) {
            objects[i - 1] = true;
            objects[i] = true;
            values[i - 1] = true;
            values[i] = true;
        }
    }

    // A format string's labelled placeholders take the words after it.
    // Placeholders labelled less plainly ([`placeholder_shape`]): `user %s
    // logged in with password %s`, `token refreshed %s`, `password for %s is
    // %s`, `login %s / %s`. The prose may as well go on after one (`reset
    // password %s` and `failed`), so only the words after it that read as
    // the value are masked.
    let mut text_start = 0;
    let mut segments = Vec::new();
    let mut labelled: Option<usize> = None;
    for (at, placeholder) in placeholders(text) {
        if placeholder != "%%" {
            if labelled.is_none() {
                labelled = secret_named_at_end(&text[text_start..at]).map(|_| segments.len());
            }
            segments.push(&text[text_start..at]);
        }
        text_start = at + placeholder.len();
    }
    let shaped: Vec<(usize, ArgShape)> = (0..segments.len())
        .filter_map(|k| placeholder_shape(&segments, k).map(|shape| (k, shape)))
        .collect();
    if labelled.is_some() || !shaped.is_empty() {
        // An empty argument leaves two spaces in a row and no word.
        let empty = text.as_bytes()[text_start..]
            .windows(2)
            .filter(|pair| pair == b"  ")
            .count();
        let after: Vec<usize> = (0..pieces.len())
            .filter(|&i| pieces[i].start > text_start)
            .collect();
        let from = |nth: usize| {
            after
                .iter()
                .copied()
                .skip(nth.saturating_sub(empty))
                .filter(|&i| !objects[i])
        };
        let mut take = |i: usize, shape: ArgShape| {
            let value = ArgWord::of(word(i));
            if !objects[i] && word_reads_as(&value, shape) {
                spans.push(value.span(pieces[i].start));
            }
        };
        if empty == 0 && after.len() == segments.len() {
            // As many words as placeholders: each is its argument, and only
            // the labelled one is the value (not the `10.0.0.1` after it).
            for &(nth, shape) in &shaped {
                take(after[nth], shape);
            }
        } else {
            // Each word is read once for each shape, from the first
            // placeholder of that shape on, however many placeholders.
            for kind in [
                ArgShape::Any,
                ArgShape::NotPlain,
                ArgShape::Secret,
                ArgShape::Code,
            ] {
                let first = shaped
                    .iter()
                    .filter(|(_, shape)| *shape == kind)
                    .map(|(nth, _)| *nth)
                    .min();
                if let Some(nth) = first {
                    for i in after.iter().copied().skip(nth.saturating_sub(empty)) {
                        take(i, kind);
                    }
                }
            }
        }
        if let Some(nth) = labelled.filter(|_| labels) {
            for i in from(nth) {
                values[i] = true;
                spans.push(pieces[i].clone());
            }
        }
    }

    // A secret's name labels the word after it.
    let last = pieces.len() - 1;
    let words = Words {
        text,
        pieces: &pieces,
        wallet: std::cell::OnceCell::new(),
    };
    for i in 0..last {
        if values[i] {
            continue;
        }
        let label = word(i);
        let mut at = i + 1;
        let mut separated = label.ends_with([':', '=']);
        if at < last && ["-", "->", "=>", "–", "—", ":", "="].contains(&word(at)) {
            at += 1;
            separated = true;
        }
        // Values whose shape tells them from prose without a secret's name
        // right before them ([`shaped_values`]). What these mask is only
        // added: they never mark a word as taken, and the readings below
        // still run, so all they would mask is masked as without them.
        shaped_values(&words, i, at, &mut spans);
        if !labels {
            continue;
        }
        // `secret: [redacted] horse battery staple`: the text pass masked
        // the first word of a passphrase; the rest of its clause follows.
        if separated
            && word(at) == MASK
            && name_in_word(bare_label(label)).is_some_and(may_hold_a_passphrase)
            && let Some(end) = clause_end(&words, at)
        {
            spans.push(pieces[at].start..end);
        }
        let mut value = ArgWord::of(word(at));
        if values[at] || !value.readable() {
            continue;
        }
        let scheme = rules::is_auth_scheme(value.inner);
        // The text is nothing but the name and the value: `password sunshine`,
        // but not `password was changed`.
        let verb = ["is", "was"].iter().any(|verb| label.eq_ignore_ascii_case(verb));
        let alone = |first: usize, at: usize| first == 0 && at == last && !verb;
        let phrase_long = last - at + 1 >= 12;
        // Most words are not values: a plain word after a bare name is the
        // rest of a sentence, wherever the name, unless it is all there is or
        // a wallet's phrase.
        let rest_of_sentence = |plain: bool| {
            plain
                && !separated
                && !scheme
                && !alone(i.saturating_sub(1), at)
                && !(phrase_long && may_name_a_phrase(label))
        };
        if rest_of_sentence(value.plain) {
            continue;
        }
        // A value read as prose on its core alone (`**12**`, `!Sunshine!`,
        // `id=`) is masked, but not taken: the word may still label the next
        // one (`session id= abc123`), as it did when it was read as prose.
        let mut untaken = rest_of_sentence(value.core_plain);
        let (name, first) = match name_in_word(label) {
            Some(name) => (Cow::Borrowed(name), i),
            None if i > 0 && reads_with_word_before(label) && may_name_a_secret(word(i - 1)) => {
                match secret_named_at_end(&text[pieces[i - 1].start..pieces[i].end]) {
                    Some(name) => (Cow::Owned(name), i - 1),
                    None => continue,
                }
            }
            None => continue,
        };
        if scheme {
            // `auth Bearer abc…`: the credential is the word after the scheme.
            if at == last || values[at + 1] {
                continue;
            }
            at += 1;
            value = ArgWord::of(word(at));
            if value.readable() && rules::is_credential_after_scheme(value.inner) {
                values[at] = true;
                spans.push(value.span(pieces[at].start));
            }
            continue;
        }
        // The next name (`password token: x`) is not a value; a name that
        // may hold a secret of a known shape (`card`) masks only a value of
        // that shape.
        if is_next_label(value.word)
            || (!rules::is_sensitive_key(&name, KeyContext::Data)
                && !rules::is_shaped_secret(&name, value.inner))
            || (rules::is_counter_key(&name) && value.inner.bytes().all(|b| b.is_ascii_digit()))
            || rules::is_ordinary_value_for(&name, value.inner)
        {
            continue;
        }
        // `tokens #12`: no count on its core alone, as before #105.
        untaken |= rules::is_counter_key(&name) && value.core.bytes().all(|b| b.is_ascii_digit());
        let rule = rules::prose_rule(&name);
        if rule == ProseRule::Never {
            if value.plain && !separated && !phrase_long {
                continue;
            }
            untaken |= value.core_plain && !separated && !phrase_long;
            if separated || first == 0 || phrase_long {
                spans.push(value.span(pieces[at].start).start..text.len());
                break;
            }
        }
        // A sentence goes on after a value with nothing closing it.
        let continues =
            at < last && value.closed && word(at + 1).starts_with(|c: char| c.is_ascii_lowercase());
        // `wrong password 3 times`: a count of one or two digits a sentence
        // goes on after, where no PIN, code or card security code is that
        // short. What is masked is the count, not its core: `**12**` and
        // `!@#$%12^&*(` are passwords.
        let count = |digits: &str| {
            !separated && continues && digits.len() <= 2 && digits.bytes().all(|b| b.is_ascii_digit())
        };
        let prose = |plain: bool, small_count: bool, happened: bool, count: bool| match rule {
            // `Password changed`, `otp verified`: what happened, not the value.
            ProseRule::ProseWordsOnly => (plain && !separated && (!alone(first, at) || happened)) || count,
            _ if (plain || small_count) && continues => true,
            _ => plain && !separated,
        };
        if prose(value.plain, value.small_count, value.happened, count(value.inner)) {
            continue;
        }
        untaken |= prose(
            value.core_plain,
            value.core_small_count,
            value.core_happened,
            count(value.core),
        );
        spans.push(value.span(pieces[at].start));
        // `secret: correct horse battery staple`: after a label, a
        // passphrase's words run to the end of the clause.
        if separated
            && value.plain
            && may_hold_a_passphrase(&name)
            && let Some(end) = clause_end(&words, at)
        {
            spans.push(value.span(pieces[at].start).start..end);
        }
        if untaken {
            continue;
        }
        values[at] = true;
        // `credentials ana@x.test hunter2`: a user's address and then the password.
        if value.inner.contains('@') && names_credentials(&name) && at < last && !values[at + 1] {
            let password = ArgWord::of(word(at + 1));
            if password.readable() && !is_next_label(password.word) {
                values[at + 1] = true;
                spans.push(password.span(pieces[at + 1].start));
            }
        }
    }

    // Values joined to their label, which may be the last word:
    // `creds=ana:hunter2`, `login('ana','hunter2')`, `seed=abandon …`.
    for i in 0..=last {
        joined_values(&words, i, &mut spans);
    }

    // `password,hunter2`: an array as JavaScript prints it, its items joined
    // by commas. A secret's name labels the next item
    // that is not empty (`password,,hunter2`), unless that has no digit, as
    // most arrays of names have none (`password,email,created_at`), or is a
    // count (`password,8`); `creds` labels a user and a password, `seed` a
    // wallet's words (`seed,abandon,…`, `[seed,[abandon,…]]`), and `code`
    // alone the code after it (`code,482913`).
    for (i, piece) in pieces.iter().enumerate() {
        let item = ArgWord::of(word(i));
        if objects[i] || !item.inner.contains(',') {
            continue;
        }
        let start = piece.start + (item.word.len() - item.opened.len());
        let items: Vec<(usize, ArgWord, Range<usize>)> = item
            .inner
            .split(',')
            .scan(start, |at, part| {
                let from = *at;
                *at += part.len() + 1;
                Some((from, part))
            })
            .filter(|(_, part)| !part.trim().is_empty())
            .map(|(from, part)| {
                let value = ArgWord::of(part.trim_start());
                let from = from + (part.len() - part.trim_start().len());
                let span = value.span(from);
                (from, value, span)
            })
            .collect();
        for k in 1..items.len() {
            let label = items[k - 1].1.inner;
            let (_, value, span) = &items[k];
            if label.eq_ignore_ascii_case("seed") {
                let run = items[k..]
                    .iter()
                    .take(24)
                    .take_while(|(_, item, _)| is_wallet_word(item.inner))
                    .count();
                if run >= 12 {
                    spans.push(span.start..items[k + run - 1].2.end);
                }
                continue;
            }
            if label.eq_ignore_ascii_case("code") {
                if k == 1 && k == items.len() - 1 && is_code_digits(value.inner) {
                    spans.push(span.clone());
                }
                continue;
            }
            if (label.eq_ignore_ascii_case("creds") || name_in_word(label).is_some_and(names_credentials))
                && k + 1 < items.len()
            {
                let (_, password, password_span) = &items[k + 1];
                if value.readable()
                    && (value.plain || value.inner.contains('@'))
                    && reads_as_password(password)
                {
                    spans.push(span.clone());
                    spans.push(password_span.clone());
                }
                continue;
            }
            let digits = value.inner.bytes().filter(u8::is_ascii_digit).count();
            if let Some(name) = name_in_word(label)
                && value.readable()
                && digits > 0
                && !(digits == value.inner.len() && digits <= 3)
                && !is_next_label(value.word)
                && (rules::is_sensitive_key(name, KeyContext::Data)
                    || rules::is_shaped_secret(name, value.inner))
                && !(rules::is_counter_key(name) && value.inner.bytes().all(|b| b.is_ascii_digit()))
                && !rules::is_ordinary_value_for(name, value.inner)
            {
                spans.push(span.clone());
            }
        }
    }

    // Spans that overlap are masked as one: none is cut short by another
    // that starts before it.
    spans.sort_by_key(|span| (span.start, std::cmp::Reverse(span.end)));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(spans.len());
    for span in spans {
        match merged.last_mut() {
            Some(previous) if span.start < previous.end => previous.end = previous.end.max(span.end),
            _ => merged.push(span),
        }
    }
    merged
}

/// A word of a worker's console text read as a value: without the quotes,
/// brackets and comma around it (`{password: 'hunter2'}`, `token: abc,
/// user: sam`), and what [`worker_console_text`] asks of it.
struct ArgWord<'a> {
    /// The word as written.
    word: &'a str,
    /// Without the quotes and brackets before it.
    opened: &'a str,
    /// Without those after it too: what is masked.
    inner: &'a str,
    /// Without any punctuation around it.
    core: &'a str,
    /// Letters only, and not longer than most words, but for what ends a
    /// sentence or labels it (`changed.`, `reset:`, `id=`). Read on what is masked, not
    /// on the core: `!Sunshine!` is a password, not a word.
    plain: bool,
    /// Up to three digits, and nothing else in what is masked (`#12!` is not
    /// a count).
    small_count: bool,
    /// What happened rather than a value: a plain word in the past tense
    /// (`changed`, `verified`).
    happened: bool,
    /// The three above read on the core, as they were before #105: where
    /// they say prose and the others do not, the value is masked but the
    /// word is not taken ([`worker_console_text`]).
    core_plain: bool,
    core_small_count: bool,
    core_happened: bool,
    /// Nothing closes it (no quote, bracket or comma after it).
    closed: bool,
}

impl<'a> ArgWord<'a> {
    fn of(word: &'a str) -> Self {
        let opened = word.trim_start_matches(['\'', '"', '`', '(', '[', '{']);
        let inner = opened.trim_end_matches(['\'', '"', '`', ')', ']', '}', ',', ';']);
        let core = inner.trim_matches(|c: char| !c.is_alphanumeric());
        let bare = inner.trim_end_matches(['.', '!', '?', ':', '=', '…']);
        let plain = !bare.is_empty() && bare.len() <= 16 && bare.bytes().all(|b| b.is_ascii_alphabetic());
        ArgWord {
            word,
            opened,
            inner,
            core,
            plain,
            small_count: !inner.is_empty() && inner.len() <= 3 && inner.bytes().all(|b| b.is_ascii_digit()),
            happened: plain && bare.len() > 3 && bare.to_ascii_lowercase().ends_with("ed"),
            core_plain: core.len() <= 16 && core.bytes().all(|b| b.is_ascii_alphabetic()),
            core_small_count: core.len() <= 3 && core.bytes().all(|b| b.is_ascii_digit()),
            core_happened: core.len() > 3 && core.to_ascii_lowercase().ends_with("ed"),
            closed: inner.len() == opened.len(),
        }
    }

    /// Whether it can be a value at all: something is left of it, it is not
    /// masked already, an ordinary word, a JavaScript literal, a GraphQL
    /// variable (`$password`) or a format placeholder (`%s`).
    fn readable(&self) -> bool {
        const LITERALS: [&str; 14] = [
            "undefined",
            "null",
            "true",
            "false",
            "NaN",
            "Infinity",
            "-Infinity",
            "0",
            "<none>",
            "<empty>",
            "<null>",
            "<unset>",
            "<missing>",
            "<hidden>",
        ];
        let placeholder = self
            .inner
            .get(..2)
            .is_some_and(super::text::is_format_placeholder)
            && !self.inner[2..].starts_with(|c: char| c.is_alphanumeric());
        !self.core.is_empty()
            && !self.word.contains(MASK)
            && !rules::is_prose_word(self.core)
            && !LITERALS.contains(&self.inner)
            && !self.inner.starts_with('$')
            && !placeholder
    }

    /// Where it is in the text, if the word starts at `start`.
    fn span(&self, start: usize) -> Range<usize> {
        let from = start + (self.word.len() - self.opened.len());
        from..from + self.inner.len()
    }
}

/// Whether a word may be, or end, a secret's name, cheaply: it has a letter,
/// is not long, is not a path (`/api/token`), and holds no value
/// (`token=abc`, a mask).
fn may_name_a_secret(word: &str) -> bool {
    word.len() <= 64
        && word.bytes().any(|b| b.is_ascii_alphabetic())
        && !word.contains('/')
        && !word.trim_end_matches([':', '=']).contains([':', '='])
        && !word.contains(MASK)
}

/// The secret a word names on its own (`token:`, `API_KEY=`, `pwd`), as
/// [`secret_named_at_end`] reads one word, without its allocations: this is
/// asked of most words of a worker's text.
fn name_in_word(word: &str) -> Option<&str> {
    if !may_name_a_secret(word) {
        return None;
    }
    let name = word
        .trim_end_matches([':', '='])
        .trim_matches(|c: char| !rules::is_key_char(c));
    let verb = ["is", "was"].iter().any(|verb| name.eq_ignore_ascii_case(verb));
    let named = !name.is_empty()
        && !verb
        && !super::memory::is_token_like(name)
        && rules::may_hold_secret(name, KeyContext::Data);
    named.then_some(name)
}

/// Whether a word names a secret on its own (`token:`, `API_KEY=`, `pwd`).
fn names_a_secret(word: &str) -> bool {
    name_in_word(word).is_some()
}

/// Whether a word may end the name of a phrase (`passphrase`, `seed
/// phrase`, `mnemonic`), cheaply.
fn may_name_a_phrase(word: &str) -> bool {
    let has = |part: &str| {
        word.as_bytes()
            .windows(part.len())
            .any(|window| window.eq_ignore_ascii_case(part.as_bytes()))
    };
    has("phrase") || has("mnemonic")
}

/// Whether a word is the name of the next value rather than a value: a
/// name followed by `:` or `=` (`token:`, `API_KEY=`), or one without digits
/// (`api_key`). A value that only has a name in it (`SECRET_K_3`) is a value.
fn is_next_label(word: &str) -> bool {
    names_a_secret(word) && (word.ends_with([':', '=']) || !word.bytes().any(|b| b.is_ascii_digit()))
}

/// Whether a word is read with the one before it as a name: `API key`,
/// `pin code`, `OTP is`.
fn reads_with_word_before(word: &str) -> bool {
    let word = word.trim_end_matches([':', '=']);
    ["is", "was", "key", "code", "number", "no", "id", "phrase"]
        .iter()
        .any(|second| word.eq_ignore_ascii_case(second))
}

/// The secret named by the last words of a piece of prose before a
/// placeholder, however long the prose (`logged in with password`, `the
/// API key is`), as [`secret_named_at_end`] reads its last one to three
/// words.
fn secret_named_last(text: &str) -> Option<String> {
    let text = text.trim_end();
    let mut starts = text
        .char_indices()
        .filter(|&(at, c)| !c.is_whitespace() && (at == 0 || text[..at].ends_with(char::is_whitespace)))
        .map(|(at, _)| at)
        .collect::<Vec<_>>();
    starts.reverse();
    starts
        .into_iter()
        .take(3)
        .find_map(|start| secret_named_at_end(&text[start..]))
}

/// Whether a word is HTTP Basic credentials: base64 of `user:password`,
/// printable, with a user before the colon. Prose is not (`basic auth`
/// decodes to bytes that are not text).
fn is_basic_credential(word: &str) -> bool {
    if !(8..=1024).contains(&word.len()) {
        return false;
    }
    // Written with or without its padding.
    let Ok(bytes) = base64::engine::general_purpose::STANDARD_NO_PAD.decode(word.trim_end_matches('='))
    else {
        return false;
    };
    let Ok(decoded) = std::str::from_utf8(&bytes) else {
        return false;
    };
    decoded
        .split_once(':')
        .is_some_and(|(user, password)| !user.is_empty() && !password.is_empty())
        && !decoded.chars().any(char::is_control)
}

/// The words of a worker's console text, as [`worker_console_text`] cuts it.
struct Words<'a> {
    text: &'a str,
    pieces: &'a [Range<usize>],
    /// How many words of a wallet's list run from each word, up to 24,
    /// worked out once, the first time a wallet's words are looked for.
    wallet: std::cell::OnceCell<Vec<(u8, usize)>>,
}

impl<'a> Words<'a> {
    fn last(&self) -> usize {
        self.pieces.len() - 1
    }

    fn word(&self, i: usize) -> &'a str {
        &self.text[self.pieces[i].clone()]
    }

    /// How many words of a wallet's list run from the word at `i`, up to 24
    /// ([`is_wallet_word`]), without the `.` or `!` that may end the last,
    /// and passing over the numbers of a list (`1. abandon 2. ability`).
    fn wallet_run(&self, i: usize) -> usize {
        usize::from(self.wallet_runs()[i].0)
    }

    /// Where the run of a wallet's words from the word at `i` ends
    /// ([`Words::wallet_run`]).
    fn wallet_run_end(&self, i: usize) -> usize {
        self.wallet_runs()[i].1
    }

    /// For each word, how many words of a wallet's list run from it, and
    /// where they end, worked out from the last word back.
    fn wallet_runs(&self) -> &[(u8, usize)] {
        self.wallet.get_or_init(|| {
            let mut runs = vec![(0u8, 0usize); self.pieces.len() + 1];
            for k in (0..self.pieces.len()).rev() {
                let (value, span) = self.value(k);
                let bare = value.inner.trim_end_matches(['.', '!', '?']);
                let (count, end) = runs[k + 1];
                if is_wallet_word(bare) {
                    let end = if count == 0 { span.start + bare.len() } else { end };
                    runs[k] = ((count + 1).min(24), end);
                } else if is_list_number(value.inner) {
                    // `1. abandon 2. ability …`: a list's numbers count for nothing.
                    runs[k] = (count, end);
                }
            }
            runs
        })
    }

    /// The word at `i` read as a value, and where what it masks is.
    fn value(&self, i: usize) -> (ArgWord<'a>, Range<usize>) {
        let value = ArgWord::of(self.word(i));
        let span = value.span(self.pieces[i].start);
        (value, span)
    }

    /// Whether the word at `i` is one of `known`, as a label is written
    /// (`Code:`, `(creds`, `refreshed,`).
    fn is(&self, i: usize, known: &[&str]) -> bool {
        i < self.pieces.len() && {
            let word = bare_label(self.word(i));
            known.iter().any(|known| word.eq_ignore_ascii_case(known))
        }
    }
}

/// A word as a label is written, without the quotes and brackets before it
/// and the `:`, `=` or `,` after it.
fn bare_label(word: &str) -> &str {
    word.trim_start_matches(['\'', '"', '`', '(', '[', '{'])
        .trim_end_matches([':', '=', ','])
}

/// Masks the values that a secret's name does not label right before them
/// but whose shape, with the words around them, tells them from prose. The
/// word at `i` is read as the label, and `at` is the word after it (after a
/// `-` or `:` written apart).
/// - `basic YW5hOmh1bnRlcjI=`: a Basic credential without the header's name;
/// - `code 482913`, `your code is 482913`: a one-time code ([`one_time_code`]);
/// - `seed abandon ability …`: a wallet's words ([`wallet_words`]);
/// - `creds ana hunter2`, `login with ana:hunter2`, and a text of three
///   words `login ana hunter2`: a user and a password ([`credentials`]);
/// - `token refreshed abc123…`, `password changed to hunter2`, `password for
///   ana: hunter2`: a value a word or two away from the name
///   ([`value_a_word_away`]);
/// - `password 'sunshine' for ana`: a quoted value after a secret's name,
///   plain words too, to its closing quote ([`quoted_value`]).
fn shaped_values(words: &Words, i: usize, at: usize, spans: &mut Vec<Range<usize>>) {
    let label = bare_label(words.word(i));
    // `Bearer abc123…` without the header's name, as a page's
    // `console.log("Bearer", token)` reads ([`late_console_entry`]).
    if label.eq_ignore_ascii_case("bearer") {
        let (value, span) = words.value(at);
        if value.readable() && rules::is_credential_after_scheme(value.inner) {
            spans.push(span);
        }
    }
    if label.eq_ignore_ascii_case("basic") {
        let (value, span) = words.value(at);
        if is_basic_credential(value.inner) {
            spans.push(span);
        }
    }
    if label.eq_ignore_ascii_case("code") {
        spans.extend(one_time_code(words, i, at));
    }
    // `seed phrase: abandon …`, `recovery phrase abandon …`.
    let phrase = label.eq_ignore_ascii_case("phrase")
        && i > 0
        && words.is(i - 1, &["seed", "recovery", "wallet", "backup", "secret"]);
    if phrase {
        spans.extend(wallet_words(words, at));
    }
    if label.eq_ignore_ascii_case("seed") {
        // `seed is abandon …`, `seed %s abandon …`: the words after one more.
        let skip = words.is(at, &["is", "was"])
            || words
                .word(at)
                .get(..2)
                .is_some_and(super::text::is_format_placeholder);
        let at = if skip && at < words.last() { at + 1 } else { at };
        spans.extend(wallet_words(words, at));
    }
    credentials(words, i, at, spans);
    spans.extend(value_a_word_away(words, i, at));
    spans.extend(quoted_value(words, i, at));
}

/// `code 482913`: four to eight digits after `code`, or after `code is`. A
/// code is a one-time code after a word that says so (`mfa code`, and
/// `your code` where the code ends the text), after `is` or `was` unless the word before says it is another
/// code (`exit code is 1`), and at the start of the text only where nothing
/// but punctuation comes after it (`code 482913`, but not `code 1006
/// abnormal closure`).
fn one_time_code(words: &Words, i: usize, at: usize) -> Option<Range<usize>> {
    let last = words.last();
    let verb = words.is(at, &["is", "was"]);
    let at = if verb { at + 1 } else { at };
    if at > last {
        return None;
    }
    let (value, span) = words.value(at);
    let digits = value.inner.trim_end_matches(['.', '!', '?', ':']);
    if !(4..=8).contains(&digits.len()) || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ends = (at + 1..=last).all(|k| !words.word(k).chars().any(char::is_alphanumeric));
    let named = if verb {
        i == 0 || !names_another_code(words.word(i - 1))
    } else if i == 0 {
        ends
    } else {
        // `your code 482913`, but not `Your code 2048 lines long` or `[auth]
        // code 1006 abnormal closure`: after a word that only may say so,
        // the code ends the text.
        let before = words.word(i - 1);
        let weak = ["your", "entered", "auth", "access"].iter().any(|known| {
            before
                .trim_matches(|c: char| !c.is_alphanumeric())
                .eq_ignore_ascii_case(known)
        });
        names_a_one_time_code(before) && (ends || !weak)
    };
    named.then(|| span.start..span.start + digits.len())
}

/// Whether the word before `code` makes it a one-time code (`your code`,
/// `verification code`) rather than another code (`exit code`, `error
/// code`, `postal code`).
fn names_a_one_time_code(word: &str) -> bool {
    const WORDS: [&str; 15] = [
        "your",
        "verification",
        "login",
        "signin",
        "sign-in",
        "otp",
        "sms",
        "security",
        "confirmation",
        "access",
        "auth",
        "2fa",
        "mfa",
        "one-time",
        "entered",
    ];
    let word = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '-');
    WORDS.iter().any(|known| word.eq_ignore_ascii_case(known))
}

/// Whether the word before `code is` says it is not a one-time code.
fn names_another_code(word: &str) -> bool {
    const WORDS: [&str; 22] = [
        "error", "exit", "status", "http", "response", "return", "reason", "result", "zip", "postal",
        "country", "area", "dial", "promo", "coupon", "discount", "referral", "product", "color", "char",
        "close", "source",
    ];
    let word = word.trim_matches(|c: char| !c.is_alphanumeric());
    WORDS.iter().any(|known| word.eq_ignore_ascii_case(known))
}

/// Words of the BIP-39 English list, which wallets' recovery phrases are
/// made of: `bip39_english.txt` is the list as published with BIP-39,
/// <https://github.com/bitcoin/bips/blob/master/bip-0039/english.txt>
/// (BIP-39 is under the MIT licence).
static WALLET_WORDS: std::sync::LazyLock<Vec<&'static str>> =
    std::sync::LazyLock::new(|| include_str!("bip39_english.txt").lines().collect());

/// Whether a word is on the BIP-39 English list.
fn is_wallet_word(word: &str) -> bool {
    if !(3..=8).contains(&word.len()) || !word.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    let mut lower = [0u8; 8];
    for (to, from) in lower.iter_mut().zip(word.bytes()) {
        *to = from.to_ascii_lowercase();
    }
    let lower = &lower[..word.len()];
    WALLET_WORDS
        .binary_search_by(|known| known.as_bytes().cmp(lower))
        .is_ok()
}

/// A wallet's recovery phrase from the word at `at`: 12 to 24 words of the
/// BIP-39 list, as words (`seed abandon ability …`, in quotes or not) or as
/// one array (`seed abandon,ability,…`, `['abandon','ability',…]`). The runs
/// of the list's words are worked out once for the text
/// ([`Words::wallet_run`]), so a text of `seed seed seed …` costs no more
/// than its length.
fn wallet_words(words: &Words, at: usize) -> Option<Range<usize>> {
    const MOST: usize = 24;
    let (first, span) = words.value(at);
    if first.inner.contains(',') {
        let items: Vec<&str> = first.inner.split(',').take(MOST + 1).collect();
        let all = (12..=MOST).contains(&items.len())
            && items
                .iter()
                .all(|item| is_wallet_word(item.trim().trim_matches(['\'', '"', '`'])));
        return all.then_some(span);
    }
    let count = words.wallet_run(at);
    (count >= 12).then(|| span.start..words.wallet_run_end(at))
}

/// Whether a word numbers an item of a list: `1.`, `12)`, `3:`.
fn is_list_number(word: &str) -> bool {
    let digits = word.trim_end_matches(['.', ')', ':']);
    digits.len() < word.len() && (1..=2).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
}

/// A user and a password, without labels:
/// - `creds ana hunter2`, `credentials: ana hunter2`: after `creds`, a
///   user's name (not a word of a sentence, as `creds for ana`, nor what
///   the credentials are, as `credentials provider aws_sso`) and a password
///   ([`reads_as_password`]);
/// - `creds ana:hunter2`, `login with ana:hunter2`: after `creds`, `login`,
///   `signin` or `auth`, the password after the colon, unless it is a
///   number (`login at 10:00`) or a path;
/// - `login ana hunter2`: a text of these three words alone, the password
///   as above (not `login took 250ms`, `login requires 2fa`).
fn credentials(words: &Words, i: usize, at: usize, spans: &mut Vec<Range<usize>>) {
    let last = words.last();
    let label = bare_label(words.word(i));
    let creds = name_in_word(label).is_some_and(names_credentials)
        || ["cred", "creds"]
            .iter()
            .any(|short| label.eq_ignore_ascii_case(short));
    let login = ["login", "logon", "signin", "sign-in", "auth"]
        .iter()
        .any(|known| label.eq_ignore_ascii_case(known));
    if !creds && !login {
        return;
    }
    let (user, user_span) = words.value(at);
    // `creds ana@x.test hunter2`: after an address, the next word, as after
    // `credentials` ([`worker_console_text`]).
    let address = creds && user.inner.contains('@') && user.readable();
    if at < last
        && ((user.plain && reads_as_user(&user)) || address)
        && (creds || (i == 0 && at == 1 && last == 2))
    {
        let (password, span) = words.value(at + 1);
        let lenient = address && password.readable() && !is_next_label(password.word);
        if lenient || reads_as_password(&password) {
            if creds {
                spans.push(user_span);
            }
            spans.push(span);
        }
    }
    let at = if at < last && words.is(at, &["with", "as"]) {
        at + 1
    } else {
        at
    };
    let (pair, span) = words.value(at);
    if let Some((user, password)) = pair.inner.split_once(':')
        && !user.is_empty()
        && !password.is_empty()
        && !password.bytes().all(|b| b.is_ascii_digit())
        && !pair.inner.contains('/')
    {
        spans.push(span.start + user.len() + 1..span.end);
    }
}

/// Values joined to the word at `i` that labels them: a wallet's words
/// (`seed=abandon ability …`), and a user and a password
/// ([`joined_credentials`]).
fn joined_values(words: &Words, i: usize, spans: &mut Vec<Range<usize>>) {
    // `seed=abandon ability …`: the first word is joined to the label.
    let raw = words.word(i);
    if let Some((name, first)) = raw.split_once(['=', ':'])
        && bare_label(name).eq_ignore_ascii_case("seed")
        && is_wallet_word(first)
        && words.wallet_run(i + 1) >= 11
    {
        let from = words.pieces[i].start + name.len() + 1;
        let end = words.wallet_run_end(i + 1);
        spans.push(from..end);
    }
    joined_credentials(words, i, i + 1, spans);
}

/// A user and a password joined to the label: `creds=ana:hunter2`,
/// `login(ana, hunter2)`, `login('ana','hunter2')`. The password, if it
/// is not a plain word, a number or a path, is masked.
fn joined_credentials(words: &Words, i: usize, at: usize, spans: &mut Vec<Range<usize>>) {
    const LABELS: [&str; 8] = [
        "creds",
        "cred",
        "credentials",
        "login",
        "logon",
        "signin",
        "sign-in",
        "auth",
    ];
    let raw = words.word(i);
    let start = words.pieces[i].start;
    let is_label = |name: &str| {
        LABELS
            .iter()
            .any(|known| bare_label(name).eq_ignore_ascii_case(known))
    };
    fn password(text: &str) -> Option<ArgWord<'_>> {
        let value = ArgWord::of(text);
        let number = value.inner.bytes().all(|b| b.is_ascii_digit());
        (value.readable() && !value.plain && !value.inner.contains(['/', '~']) && !number).then_some(value)
    }
    if let Some((name, pair)) = raw.split_once('=')
        && is_label(name)
        && let Some((user, pass)) = pair.split_once(':')
        && !user.is_empty()
        && let Some(value) = password(pass)
    {
        let from = start + name.len() + 1 + user.len() + 1 + (pass.len() - value.opened.len());
        spans.push(from..from + value.inner.len());
        return;
    }
    let Some((name, args)) = raw.split_once('(') else {
        return;
    };
    if !is_label(name) {
        return;
    }
    let args_start = start + name.len() + 1;
    if let Some(inside) = args.strip_suffix(')').or_else(|| args.strip_suffix(");")) {
        // `login('ana','hunter2')`, all in one word.
        if let Some((user, pass)) = inside.split_once(',')
            && !user.trim().is_empty()
            && let Some(value) = password(pass.trim_start())
        {
            let from = args_start + user.len() + 1 + (pass.len() - pass.trim_start().len());
            let from = from + (pass.trim_start().len() - value.opened.len());
            spans.push(from..from + value.inner.len());
        }
    } else if args.ends_with(',') && at < words.pieces.len() {
        // `login(ana, hunter2)`.
        let next = words.word(at);
        let next = next.strip_suffix(';').unwrap_or(next);
        if let Some(inside) = next.strip_suffix(')')
            && let Some(value) = password(inside)
        {
            let from = words.pieces[at].start + (inside.len() - value.opened.len());
            spans.push(from..from + value.inner.len());
        }
    }
}

/// Whether a name is a user's credentials (`creds`, `credentials`).
fn names_credentials(name: &str) -> bool {
    name.to_ascii_lowercase().contains("cred")
}

/// Whether a plain word after `creds` may be a user's name rather than the
/// rest of a sentence (`creds for ana`, `credentials loaded`) or what the
/// credentials are (`credentials provider`, `creds cache`).
fn reads_as_user(word: &ArgWord) -> bool {
    const WORDS: [&str; 45] = [
        "for", "via", "to", "from", "in", "on", "at", "with", "of", "by", "and", "or", "as", "into", "until",
        "since", "per", "ok", "are", "expire", "expires", "valid", "type", "provider", "region", "profile",
        "file", "cache", "helper", "store", "manager", "loader", "chain", "source", "format", "mode", "kind",
        "version", "scope", "path", "id", "key", "name", "config", "process",
    ];
    word.readable()
        && !word.happened
        && !says_what_happened(word.word)
        && !WORDS.iter().any(|known| word.inner.eq_ignore_ascii_case(known))
}

/// Whether a word after a user's name reads as a password: a value of a
/// secret's shape ([`has_a_secrets_shape`]), not a path (`/tmp/x`,
/// `~/.aws`) nor the next name.
fn reads_as_password(word: &ArgWord) -> bool {
    word.readable()
        && !is_next_label(word.word)
        && !word.inner.contains(['/', '~'])
        && has_a_secrets_shape(word)
}

/// A value a word or two away from a secret's name, where that word says
/// what was done with it or labels it:
/// - `token refreshed abc123…`, `otp sent: 482913`, `token was refreshed
///   abc123…`, `password changed to hunter2`, `token refreshed, new: abc…`:
///   after a word that says what happened ([`says_what_happened`]) or
///   labels the value ([`labels_after_a_name`]), and one `to`, `as`, `new`
///   or `value` after it;
/// - `OTP sent to +15550100 482913`: four to eight digits after `to`, `via`
///   or `for` and one word more;
/// - `password for ana: hunter2`, `password for ana is hunter2`.
///
/// Only a value of a secret's shape is masked ([`has_a_secrets_shape`]):
/// the rest of a sentence comes there as well (`token refreshed in 250ms`,
/// `token signed RS256`, `password changed 2 days ago`).
fn value_a_word_away(words: &Words, i: usize, at: usize) -> Option<Range<usize>> {
    let last = words.last();
    let label = words.word(i);
    let named = |k: usize| name_in_word(words.word(k)).map(str::to_string);
    let (name, value_at) = if words.is(i, &["for"]) {
        // `password for ana: hunter2`, `password for ana is hunter2`.
        let name = (i > 0).then(|| named(i - 1)).flatten()?;
        let user = words.word(at);
        let value_at = if user.ends_with(':') {
            at + 1
        } else if words.is(at + 1, &["is", "was"]) {
            at + 2
        } else if at < last && says_what_happened(words.word(at + 1)) {
            // `password for ana changed to hunter2`.
            if words.is(at + 2, &["to", "as"]) {
                at + 3
            } else {
                at + 2
            }
        } else {
            return None;
        };
        (name, value_at)
    } else if says_what_happened(label.trim_end_matches(',')) || labels_after_a_name(label) {
        let name = match i {
            0 => return None,
            1 => named(0)?,
            _ if words.is(i - 1, &["was", "is", "been"]) => named(i - 2).or_else(|| named(i - 1))?,
            _ => named(i - 1)?,
        };
        // `OTP sent to +15550100 482913`.
        if words.is(at, &["to", "via", "for"]) && at + 2 <= last {
            let (value, span) = words.value(at + 2);
            if (4..=8).contains(&value.inner.len())
                && value.inner.bytes().all(|b| b.is_ascii_digit())
                && named_value(&name, &value)
            {
                return Some(span);
            }
        }
        let mut value_at = at;
        if words.is(at, &["for"]) && at + 1 < last && words.word(at + 1).ends_with(':') {
            // `token refreshed for ana: abc123…`.
            value_at = at + 2;
        } else if words.is(at, &["from"]) && words.is(at + 2, &["to"]) {
            // `password changed from old1234 to hunter2`.
            value_at = at + 3;
        }
        for _ in 0..2 {
            if value_at < last && words.is(value_at, &["to", "as", "new", "value"]) {
                value_at += 1;
            }
        }
        (name, value_at)
    } else {
        return None;
    };
    if value_at > last {
        return None;
    }
    let (value, span) = words.value(value_at);
    // A number a word away is a short secret's (`pin set 1234`), not a
    // token's (`token fetched 2001`).
    let number = value.inner.bytes().all(|b| b.is_ascii_digit());
    let short = rules::prose_rule(&name) == ProseRule::ProseWordsOnly;
    (named_value(&name, &value) && has_a_secrets_shape(&value) && (!number || short)).then_some(span)
}

/// Whether a value read a word away from a secret's name is that secret's:
/// the name is sensitive, or the value has the shape the name holds
/// (`card`); not a count of a counter (`tokens`), a value that is ordinary
/// under the name (`pwd`), or a phrase (plain words, never read a word
/// away).
fn named_value(name: &str, value: &ArgWord) -> bool {
    value.readable()
        && !is_next_label(value.word)
        && (rules::is_sensitive_key(name, KeyContext::Data) || rules::is_shaped_secret(name, value.inner))
        && !(rules::is_counter_key(name) && value.inner.bytes().all(|b| b.is_ascii_digit()))
        && !rules::is_ordinary_value_for(name, value.inner)
        && rules::prose_rule(name) != ProseRule::Never
}

/// A quoted value after a secret's name, to its closing quote, plain words
/// too: `password 'sunshine' for ana`, `secret "correct horse battery
/// staple"`. A quote is closed within 16 words, or the value is not read.
fn quoted_value(words: &Words, i: usize, at: usize) -> Option<Range<usize>> {
    let name = name_in_word(bare_label(words.word(i)))?;
    let opening = words.word(at);
    let quote = opening.chars().next().filter(|c| ['\'', '"', '`'].contains(c))?;
    if !rules::is_sensitive_key(name, KeyContext::Data) || rules::prose_rule(name) == ProseRule::Never {
        return None;
    }
    let start = words.pieces[at].start + quote.len_utf8();
    let last = words.last().min(at + 15);
    for k in at..=last {
        let piece = &words.pieces[k];
        let from = if k == at { start } else { piece.start };
        let word = &words.text[from..piece.end];
        let closed = word.trim_end_matches([',', ';', '.', ')', ']', '}', ':']);
        if let Some(inside) = closed.strip_suffix(quote) {
            let end = from + inside.len();
            let value = &words.text[start..end];
            let one = ArgWord::of(value);
            let readable = value.contains(char::is_whitespace) || one.readable();
            return (end > start && readable && !value.contains(MASK)).then_some(start..end);
        }
    }
    None
}

/// Whether a secret's name may hold a passphrase of plain words, which runs
/// on after a label (`secret: correct horse battery staple`).
fn may_hold_a_passphrase(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["pass", "pwd", "secret", "phrase"]
        .iter()
        .any(|part| name.contains(part))
}

/// Where a passphrase that starts at the word at `at` ends: its plain words
/// after the first, to the word that ends the clause (`,`, `;`, `.`) or
/// before the first that is not a plain word or is a label (`token:`), at
/// most 16. A passphrase is read only where there are two words more at
/// least and none of them is a word of a sentence (`for`, `ok`, `then`):
/// after `password:` the next words are as often the rest of a sentence
/// (`password: [redacted] ok`, `password: sunshine for ana`).
fn clause_end(words: &Words, at: usize) -> Option<usize> {
    const PROSE: [&str; 40] = [
        "a", "an", "the", "and", "or", "but", "for", "to", "of", "in", "on", "at", "by", "with", "from",
        "as", "is", "was", "are", "be", "it", "this", "that", "then", "now", "ok", "okay", "done", "yes",
        "no", "not", "please", "again", "here", "there", "set", "sent", "saved", "used", "user",
    ];
    let (first, _) = words.value(at);
    let masked = first.word == MASK;
    if !masked && (!first.closed || first.inner.ends_with(['.', '!', '?', ':', '…'])) {
        return None;
    }
    let last = words.last().min(at + 16);
    let mut end = None;
    let mut count = 0;
    for k in at + 1..=last {
        let (value, span) = words.value(k);
        if !value.plain || value.word.ends_with([':', '=']) || names_a_secret(value.word) || !value.readable()
        {
            break;
        }
        let bare = value.inner.trim_end_matches(['.', '!', '?', ':', '…']);
        if PROSE.iter().any(|word| bare.eq_ignore_ascii_case(word)) {
            return None;
        }
        end = Some(span.start + bare.len());
        count += 1;
        if value.inner.len() > bare.len() || value.inner.len() < value.opened.len() {
            break;
        }
    }
    end.filter(|_| count >= 2)
}

/// Whether a word says what happened to the value named before it, so the
/// value may come after it: a word in the past tense other than those that
/// say what is wrong (`refreshed`, `generated`, but not `required` or
/// `expired`), or `sent`, `set`, `reset` or `got`.
fn says_what_happened(word: &str) -> bool {
    let word = word.trim_end_matches([':', '=']);
    let happened = word.len() > 3 && word.len() <= 16 && word.to_ascii_lowercase().ends_with("ed");
    word.bytes().all(|b| b.is_ascii_alphabetic())
        && !rules::is_prose_word(word)
        && (happened
            || ["sent", "set", "reset", "got"]
                .iter()
                .any(|known| word.eq_ignore_ascii_case(known)))
}

/// Whether a word with `:` or `=` after it introduces the value named
/// before it (`token expired: abc123…`, `password new: hunter2`): a word
/// that says what happened, or one of a few that name the value itself
/// (`value`, `raw`, `hash`). Others label something else about it (`token
/// ttl: 3600`, `token alg: RS256`).
fn labels_after_a_name(word: &str) -> bool {
    const WORDS: [&str; 14] = [
        "value",
        "val",
        "raw",
        "new",
        "current",
        "old",
        "plain",
        "plaintext",
        "string",
        "hash",
        "expired",
        "invalid",
        "rejected",
        "revoked",
    ];
    let bare = word.trim_end_matches([':', '=']);
    bare.len() < word.len()
        && (says_what_happened(bare) || WORDS.iter().any(|known| bare.eq_ignore_ascii_case(known)))
}

/// Whether a word has a secret's shape, as a value read away from its name
/// must: four to eight digits (a one-time code, a PIN), or six characters
/// or more with letters and digits in one part (`abc123def456`, `hunter2`,
/// `sk_live_51Hx…`), and not a version (`v1.2.3`), a measure (`1.5s`,
/// `1.2KB`), a date or a time, an algorithm (`RS256`), a path or a pair
/// (`expires_at=1798339153`). Words joined by `-` or `_` with letters in
/// one part and digits in another (`RSA-2048`, `kid-2026-12`, `user_42`)
/// are names, not secrets.
fn has_a_secrets_shape(word: &ArgWord) -> bool {
    let value = word.inner;
    if value.is_empty() || value.contains(['/', '=']) || word.plain {
        return false;
    }
    if value.bytes().all(|b| b.is_ascii_digit()) {
        return (4..=8).contains(&value.len());
    }
    let bytes = value.as_bytes();
    let version = value
        .strip_prefix(['v', 'V'])
        .unwrap_or(value)
        .split('.')
        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    let number = value
        .bytes()
        .take_while(|b| b.is_ascii_digit() || *b == b'.')
        .count();
    let unit = &value[number..];
    let measure = number > 0
        && (1..=3).contains(&unit.len())
        && unit.bytes().all(|b| b.is_ascii_alphabetic() || b == b'%');
    // `2026-12-28T10:00:00Z`, and written compact, `20261228T101500Z`.
    let digits = value.bytes().filter(u8::is_ascii_digit).count();
    let time = value
        .bytes()
        .all(|b| b.is_ascii_digit() || b"-:.+TZ".contains(&b))
        && (value.bytes().any(|b| b"-:".contains(&b)) || (digits >= 8 && value.contains('T')));
    let algorithm = bytes.len() == 5
        && b"HRPE".contains(&bytes[0].to_ascii_uppercase())
        && bytes[1].eq_ignore_ascii_case(&b'S')
        && bytes[2..].iter().all(u8::is_ascii_digit);
    let mixed = value.split(['-', '_', '.', ':']).any(|part| {
        part.bytes().any(|b| b.is_ascii_alphabetic()) && part.bytes().any(|b| b.is_ascii_digit())
    });
    value.len() >= 6 && mixed && !version && !measure && !time && !algorithm
}

/// The text of a string console argument (`{"type": "string", "value": …}`).
fn string_arg(arg: &Value) -> Option<&str> {
    (arg.get("type")?.as_str()? == "string")
        .then(|| arg.get("value")?.as_str())
        .flatten()
}

/// The `console.log` placeholders in a format string, with their offsets,
/// read left to right as `console.log` does: a match (`%%` or a placeholder)
/// takes both of its bytes, so `%%s` is an escaped `%` and then `s`.
fn placeholders(format: &str) -> Vec<(usize, &str)> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(offset) = format[at..].find('%') {
        at += offset;
        match format.get(at..at + 2) {
            Some(placeholder) if placeholder == "%%" || super::text::is_format_placeholder(placeholder) => {
                found.push((at, placeholder));
                at += 2;
            }
            _ => at += 1,
        }
    }
    found
}

/// The sensitive name a piece of console text ends with, if it reads as a
/// label for what comes next: a name followed by `:` or `=` (`Password:`,
/// `access token =`), by `is` or `was` (`Your OTP is`), or a text that is
/// nothing but the name (`password`, `upi pin`). A last word that is not
/// sensitive alone (`key`, `code`, `number`) is read with the word before it
/// (`API key` is `API_key`); a last word that looks like a token is a value.
fn secret_named_at_end(text: &str) -> Option<String> {
    let trimmed = text.trim_end();
    let separated = trimmed.ends_with([':', '=']);
    let text = trimmed.trim_end_matches([':', '=']).trim_end();
    let mut words: Vec<&str> = text
        .split_whitespace()
        .rev()
        .map(|word| word.trim_matches(|c: char| !rules::is_key_char(c)))
        .collect();
    let before_verb = words
        .first()
        .is_some_and(|word| ["is", "was"].contains(&word.to_ascii_lowercase().as_str()));
    if before_verb {
        words.remove(0);
    }
    let last = *words.first()?;
    if last.is_empty() || super::memory::is_token_like(last) {
        return None;
    }
    let names =
        |name: &str| rules::is_sensitive_key(name, KeyContext::Data) || rules::may_hold_shaped_secret(name);
    let second = ["key", "code", "number", "no", "id", "phrase"]
        .iter()
        .any(|word| last.eq_ignore_ascii_case(word));
    let (name, name_words) = match words.get(1) {
        Some(first) if second && !names(last) => (format!("{first}_{last}"), 2),
        _ => (last.to_string(), 1),
    };
    let labels = separated || before_verb || words.len() <= name_words.max(2);
    (labels && names(&name)).then_some(name)
}

/// Masks what a console argument shows of its value (`value`,
/// `description`, `unserializableValue`, and the values in its `preview`),
/// keeping its type. A name that may hold a secret of a known shape (`card`)
/// masks only a value of that shape.
fn mask_console_value(r: &mut Redactor, arg: &mut Value, name: &str) {
    if !rules::is_sensitive_key(name, KeyContext::Data) {
        let shown = arg
            .get("description")
            .or_else(|| arg.get("value"))
            .map(|value| value.as_str().map_or_else(|| value.to_string(), str::to_string));
        if !shown.is_some_and(|shown| rules::is_shaped_secret(name, &shown)) {
            return;
        }
    }
    let recall = rules::recall_for(name);
    let Value::Object(fields) = arg else { return };
    for (field, value) in fields.iter_mut() {
        match field.as_str() {
            "value" | "description" | "unserializableValue" => r.mask_leaf(value, recall),
            "preview" => r.mask_preview(value, recall),
            _ => {}
        }
    }
}

fn object<'a>(parent: &'a mut Map<String, Value>, key: &str) -> Option<&'a mut Map<String, Value>> {
    parent.get_mut(key).and_then(Value::as_object_mut)
}

fn url_field(r: &mut Redactor, object: &mut Map<String, Value>, key: &str) {
    if let Some(Value::String(url)) = object.get_mut(key)
        && let Some(redacted) = r.url_changed(url)
    {
        *url = redacted;
    }
}

fn fragment_field(r: &mut Redactor, object: &mut Map<String, Value>, key: &str) {
    if let Some(Value::String(fragment)) = object.get_mut(key) {
        *fragment = r.fragment_redacted(fragment);
    }
}

/// Headers and body go first, so the secrets they hold are remembered before
/// the URL is redacted.
fn request_fields(r: &mut Redactor, request: &mut Map<String, Value>) {
    let content_type = header_value(request.get("headers"), "content-type");
    if let Some(headers) = request.get_mut("headers") {
        r.headers_redacted(headers);
    }
    // Newer Chrome sends the body as base64 chunks in postDataEntries; join them
    // into postData so there is one redacted copy, then drop the raw chunks.
    // All or nothing: if any chunk has no `bytes` or is not base64, the body
    // is dropped rather than kept partly unread.
    if !request.contains_key("postData")
        && let Some(body) = joined_entries(request.get("postDataEntries"))
    {
        request.insert("postData".into(), Value::String(body));
    }
    request.remove("postDataEntries");
    if let Some(Value::String(body)) = request.get_mut("postData") {
        *body = r.body_redacted(body, content_type.as_deref());
    }
    url_field(r, request, "url");
    fragment_field(r, request, "urlFragment");
}

fn response_fields(r: &mut Redactor, response: &mut Map<String, Value>) {
    url_field(r, response, "url");
    for key in ["headers", "requestHeaders"] {
        if let Some(headers) = response.get_mut(key) {
            r.headers_redacted(headers);
        }
    }
    // Raw header text and TLS details duplicate the maps above or add nothing to a report.
    for key in ["headersText", "requestHeadersText", "securityDetails"] {
        response.remove(key);
    }
}

/// Raster image types whose bytes are kept as they came, base64, for the
/// report to show: a picture is not text to redact, as a screenshot is not.
/// SVG is text, and is redacted as text.
const KEPT_IMAGES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/avif",
    "image/x-icon",
    "image/vnd.microsoft.icon",
];

/// Bytes that end a value in the usual text formats: quotes, whitespace,
/// and the separators of JSON, query strings, headers and markup.
fn is_delimiter(c: u8) -> bool {
    c.is_ascii_whitespace() || matches!(c, b'"' | b'\'' | b',' | b';' | b'&' | b'<' | b'>')
}

/// A run longer than this at the end of a cut body is a value of its own
/// (a long token), masked rather than dropped.
const MAX_CUT_RUN: usize = 4096;

/// Where the value a body was cut in starts: just after the last delimiter
/// (`!`, `$`, `\/`, `\u002B` are not delimiters), or 0 when there is none.
fn cut_value_start(body: &str) -> usize {
    // Delimiters are ASCII, so the place after one is a character boundary.
    body.bytes().rposition(is_delimiter).map_or(0, |i| i + 1)
}

/// Masks the secret form fields, meta tags and textareas of an HTML body,
/// and of HTML inside other text that is not JSON (a JSON body's strings are
/// read by [`mask_html_in_strings`]): in a script or other text, also where
/// it is written escaped (`\"`, `\u003c`).
fn mask_html_fields(r: &mut Redactor, mime: &str, body: &mut String) {
    if (super::html::is_html(mime, body) || super::html::has_fields(body))
        && let Cow::Owned(masked) = r.redact_html_fields(body)
    {
        *body = masked;
    }
    if let Some(plain) = super::html::unescaped_fields(body)
        && let Some(masked) = r.redact_escaped_html_fields(body, plain)
    {
        *body = masked;
    }
}

/// Whether a JSON body may hold HTML fields in its strings: markup, or
/// markup written escaped (`\u003c…`, `\x3c…`, `&lt;…`, and any of them
/// escaped again inside a string).
fn may_hold_html_fields(body: &str) -> bool {
    super::html::has_fields(body)
        || ["\\u003c", "\\u003C", "\\x3c", "\\x3C", "&lt;"]
            .iter()
            .any(|escaped| body.contains(escaped))
}

/// Masks the HTML fields in every string of a JSON value, markup in it and
/// markup written escaped in it (a script, entities); whether any changed.
fn mask_html_in_strings(r: &mut Redactor, value: &mut Value) -> bool {
    match value {
        Value::String(text) => {
            let mut changed = false;
            if super::html::has_fields(text)
                && let Cow::Owned(masked) = r.redact_html_fields(text)
            {
                *text = masked;
                changed = true;
            }
            if let Some(plain) = super::html::unescaped_fields(text)
                && let Some(masked) = r.redact_escaped_html_fields(text, plain)
            {
                *text = masked;
                changed = true;
            }
            changed
        }
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |changed, item| mask_html_in_strings(r, item) | changed),
        Value::Object(fields) => fields
            .values_mut()
            .fold(false, |changed, item| mask_html_in_strings(r, item) | changed),
        _ => false,
    }
}

/// Whether `bytes` start as a PNG, JPEG, GIF, WebP, AVIF or ICO file does.
fn is_picture(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(b"\xff\xd8\xff")
        || bytes.starts_with(b"GIF87a")
        || bytes.starts_with(b"GIF89a")
        || (bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP")
        || (bytes.len() >= 12 && &bytes[4..8] == b"ftyp" && matches!(&bytes[8..12], b"avif" | b"avis"))
        || bytes.starts_with(b"\x00\x00\x01\x00")
}

/// Whether `base64` is valid standard base64 whose bytes start as a picture
/// does ([`is_picture`]): what decoding it whole and looking at the start
/// would say, but decoded a chunk at a time into a small buffer, so an
/// image of megabytes is not copied to be checked, and not decoded past
/// its first chunk when that is not a picture.
fn decodes_to_picture(base64: &[u8]) -> bool {
    use base64::Engine;
    /// A multiple of 4: every chunk but the last is whole base64 quads.
    const CHUNK: usize = 4096;
    let engine = &base64::engine::general_purpose::STANDARD;
    let mut buffer = [0u8; CHUNK / 4 * 3];
    let mut rest = base64;
    let mut first = true;
    loop {
        let last = rest.len() <= CHUNK;
        let (chunk, tail) = rest.split_at(rest.len().min(CHUNK));
        // Padding is only valid at the end of the whole text.
        if !last && chunk.contains(&b'=') {
            return false;
        }
        let Ok(len) = engine.decode_slice(chunk, &mut buffer) else {
            return false;
        };
        if first && !is_picture(&buffer[..len]) {
            return false;
        }
        if last {
            return true;
        }
        first = false;
        rest = tail;
    }
}

/// A response body: text is redacted as a request body is, by its type and
/// shape; a raster image is kept if it is base64; any other binary body is
/// dropped, as there is no telling what it holds.
fn response_body(r: &mut Redactor, params: &mut Map<String, Value>) {
    let mime = params
        .get("mimeType")
        .and_then(Value::as_str)
        .map(|m| {
            m.split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    let base64 = params
        .get("base64Encoded")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let truncated = params.get("truncated").and_then(Value::as_bool).unwrap_or(false);
    let Some(Value::String(body)) = params.get_mut("body") else {
        params.remove("body");
        return;
    };
    if !base64 {
        // How many containers a cut JSON body left open ([`super::repair::close_json`]).
        let mut cut_open = 0;
        // The start of a member's name the cut came in (`…, "la`).
        let cut_name = if truncated {
            cut_member_name(body)
        } else {
            String::new()
        };
        // A body sent only in part may end inside a secret, and a piece of
        // a token is not shaped like one: what follows the last delimiter
        // goes, so no half-token is left to read.
        if truncated {
            // The value it was cut in goes: dropped when short, masked when
            // a long run (a token of several KiB), so the cut still shows.
            let start = cut_value_start(body);
            if body.len() - start <= MAX_CUT_RUN {
                body.truncate(start);
            } else {
                let masked = r.mask(&body[start..]);
                body.truncate(start);
                body.push_str(&masked);
            }
            // A JSON body is closed again where its last complete value
            // ended, so the JSON rules read it (nested keys, name and value
            // pairs); one that cannot be is left to the text passes.
            // (One nested past the parser's depth limit falls through too:
            // the closers it gained do not change what those passes find.)
            if body.trim_start().starts_with(['{', '['])
                && let Some((closed, open)) = super::repair::close_json(body)
            {
                *body = closed;
                cut_open = open;
            }
        }
        // A JSON body is parsed once for both passes: the HTML fields in
        // its strings, then the JSON rules.
        let trimmed = body.trim();
        if trimmed.starts_with(['{', '['])
            && let Ok(mut value) = serde_json::from_str::<Value>(trimmed)
        {
            let before = r.count;
            if may_hold_html_fields(body) {
                mask_html_in_strings(r, &mut value);
            }
            r.redact_value(&mut value);
            r.adding(|r| mask_values_of_cut_pairs(r, &mut value, cut_open, &cut_name));
            // Read parsed, so an escape (`\n`) does not join the word after it.
            if r.aws_event {
                r.mask_aws_secrets(&mut value);
            }
            if r.count != before {
                *body = value.to_string();
            }
            return;
        }
        // Form fields and meta tags first: the text passes would not see a
        // CSRF token in a `value` attribute.
        mask_html_fields(r, &mime, body);
        *body = r.body_redacted(body, Some(&mime));
        return;
    }
    // The type is the server's word; the bytes must say they are a picture.
    let image = KEPT_IMAGES.contains(&mime.as_str()) && decodes_to_picture(body.as_bytes());
    if !image {
        params.remove("body");
        params.insert("omitted".into(), Value::String("binary body".into()));
    }
}

/// The objects a cut left open (`open` of them, the chain of last values
/// from the top) may have had their `name` cut off: `{"value": "Zz9…",
/// "na` is `{"name": "api_key", "value": "Zz9…"}` sent in part. After the
/// JSON rules, a `value` they kept as the last member of one that names
/// nothing (the cut came right after it: a `value` followed by other
/// fields, `{"value": …, "label": …`, is no name and value pair) is masked
/// when it is a token shape or remembered (and is remembered, as such a
/// value is anywhere), or random-looking ([`looks_random`]: masked only,
/// since nothing says it is a secret).
///
/// When the cut came inside the next member's name, a name that cannot
/// become one of the fields that name a value (`"la`, the start of
/// `label`) says the pair was not cut: nothing is masked then.
fn mask_values_of_cut_pairs(r: &mut Redactor, value: &mut Value, open: usize, cut_name: &str) {
    if !cut_name.is_empty() && !super::NAME_FIELDS.iter().any(|field| field.starts_with(cut_name)) {
        return;
    }
    let mut container = value;
    for _ in 0..open {
        let next = match container {
            Value::Object(map) => {
                let field = match map.keys().next_back().map(String::as_str) {
                    Some("value") => Some("value"),
                    Some("valuePreview") => Some("valuePreview"),
                    _ => None,
                };
                if !super::names_a_field(map)
                    && let Some(field) = field
                    && let Some(Value::String(text)) = map.get_mut(field)
                    && !text.contains(super::MASK)
                {
                    if r.is_known_or_token_shaped(text) {
                        *text = r.mask(text);
                    } else if looks_random(text) {
                        *text = r.mask_only(text);
                    }
                }
                map.values_mut().next_back()
            }
            Value::Array(items) => items.last_mut(),
            _ => None,
        };
        let Some(next) = next else { return };
        container = next;
    }
}

/// The start of a member's name a JSON body was cut in (`{"value": "…",
/// "na` gives `na`), or nothing.
fn cut_member_name(body: &str) -> String {
    let Some(quote) = body.rfind('"') else {
        return String::new();
    };
    let name = &body[quote + 1..];
    let before = body[..quote].trim_end();
    if before.ends_with(',') && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        name.to_string()
    } else {
        String::new()
    }
}

/// A value that reads as a generated secret rather than an identifier:
/// 12 characters or more of letters, digits, `-` and `_` only, with lower
/// and upper case letters and a digit (`Zz9Yy8Xx7Ww6`). Versions, file
/// names and i18n keys (a `.`), hex hashes and UUIDs (one case), and
/// product codes (`SKU-59455-VMF`, no lower case) are not.
///
/// Nor are camel-case names with a number (`MyProductName2024`,
/// `userProfile2`): a value with a run of 4 lower-case letters or more
/// needs 2 digits or more among its letters (a number at the end does not
/// count). The price is a random value with such a run and fewer such
/// digits (about a third of 20 random letters and digits have a run of
/// 4): it is kept, unless it is remembered or shaped like a known token.
fn looks_random(value: &str) -> bool {
    let bytes = value.as_bytes();
    let shaped = bytes.len() >= 12
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        && bytes.iter().any(u8::is_ascii_lowercase)
        && bytes.iter().any(u8::is_ascii_uppercase)
        && bytes.iter().any(u8::is_ascii_digit);
    if !shaped {
        return false;
    }
    let lower_run = bytes.split(|b| !b.is_ascii_lowercase()).any(|run| run.len() >= 4);
    let body = value.trim_end_matches(|c: char| c.is_ascii_digit());
    !lower_run || body.bytes().filter(u8::is_ascii_digit).count() >= 2
}

fn cookie_list(r: &mut Redactor, params: &mut Map<String, Value>, key: &str) {
    if let Some(Value::Array(entries)) = params.get_mut(key) {
        for entry in entries.iter_mut().filter_map(Value::as_object_mut) {
            if let Some(cookie) = object(entry, "cookie") {
                cookie_value(r, cookie);
            }
        }
    }
}

fn cookie_value(r: &mut Redactor, cookie: &mut Map<String, Value>) {
    let name = cookie
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if let Some(Value::String(value)) = cookie.get_mut("value")
        && !value.is_empty()
    {
        *value = r.mask_cookie_value(&name, value);
    }
}

fn header_value(headers: Option<&Value>, name: &str) -> Option<String> {
    headers?
        .as_object()?
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .and_then(|(_, value)| value.as_str().map(str::to_string))
}

/// The `postDataEntries` chunks decoded and joined, or `None` if any chunk is
/// missing its bytes or is not base64.
fn joined_entries(entries: Option<&Value>) -> Option<String> {
    let entries = entries?.as_array()?;
    let mut bytes = Vec::new();
    for entry in entries {
        let chunk = entry.get("bytes")?.as_str()?;
        bytes.extend(base64::engine::general_purpose::STANDARD.decode(chunk).ok()?);
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::{KNOWN, Map, Value, apply_rules, is_known};
    use base64::Engine as _;

    /// Decoding a chunk at a time says what decoding the whole text does,
    /// for valid and broken base64 of pictures and other bytes, of lengths
    /// around the chunk size.
    #[test]
    fn a_picture_is_recognised_as_by_decoding_it_whole() {
        let engine = &base64::engine::general_purpose::STANDARD;
        let whole = |text: &[u8]| engine.decode(text).is_ok_and(|bytes| super::is_picture(&bytes));
        let mut seed = 0x853c_49e6_748f_ea9bu64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let heads: [&[u8]; 4] = [b"\x89PNG\r\n\x1a\n", b"\xff\xd8\xff", b"GIF89a", b"not a picture"];
        let mut pictures = 0;
        for _ in 0..3_000 {
            let mut bytes = heads[next(heads.len())].to_vec();
            let len = [
                0, 1, 2, 3, 3_060, 3_069, 3_070, 3_071, 3_072, 6_140, 6_150, 20_000,
            ][next(12)]
                + next(4);
            bytes.extend((0..len).map(|_| next(256) as u8));
            let mut text = engine.encode(&bytes).into_bytes();
            match next(6) {
                0 => {
                    let at = next(text.len());
                    text[at] = b"=!-_ \n"[next(6)];
                }
                1 => {
                    let cut = 1 + next(3.min(text.len() - 1));
                    text.truncate(text.len() - cut);
                }
                2 => {
                    let at = next(text.len());
                    text.insert(at, b'=');
                }
                _ => {}
            }
            assert_eq!(
                super::decodes_to_picture(&text),
                whole(&text),
                "{} bytes",
                text.len()
            );
            pictures += usize::from(whole(&text));
        }
        assert!(pictures > 1_000, "pictures: {pictures}");
    }

    use super::super::{MASK, Redactor, Verdict};
    use serde_json::json;

    #[test]
    fn a_text_body_with_a_character_across_byte_15_is_redacted() {
        // Byte 15 falls inside `日`: reading the start as HTML panicked, and
        // the event was lost.
        for mime in [Some("text/plain"), None] {
            let mut r = Redactor::new();
            let mut params = json!({"requestId": "1", "body": "abcdefghijklmn日本語 password=hunter22", "base64Encoded": false});
            if let Some(mime) = mime {
                params["mimeType"] = json!(mime);
            }
            assert_eq!(
                r.redact_cdp_event("Network.responseBody", &mut params),
                Verdict::Keep
            );
            assert_eq!(
                params["body"],
                json!(format!("abcdefghijklmn日本語 password={MASK}"))
            );
        }
    }

    #[test]
    fn request_will_be_sent() {
        let mut r = Redactor::new();
        let mut p = json!({
            "documentURL": "https://x.test/reset?token=SECRET_DOC",
            "initiator": {"type": "script", "url": "https://x.test/app.js?key=SECRET_INIT",
                "stack": {"callFrames": [{"url": "https://x.test/reset?token=SECRET_DOC"}]}},
            "request": {
                "url": "https://x.test/api?token=SECRET_Q&page=2",
                "urlFragment": "#access_token=SECRET_FRAG",
                "headers": {"Authorization": "Bearer SECRET_AUTH", "Content-Type": "application/json",
                    "Referer": "https://x.test/reset?token=SECRET_DOC"},
                "postDataEntries": [{"bytes": "eyJwYXNzd29yZCI6IlNFQ1JFVF9CT0RZIn0="}]
            }
        });
        assert_eq!(
            r.redact_cdp_event("Network.requestWillBeSent", &mut p),
            Verdict::Keep
        );
        let out = p.to_string();
        assert!(!out.contains("SECRET"), "{out}");
        assert_eq!(p["request"]["url"], "https://x.test/api?token=[redacted]&page=2");
        assert_eq!(p["request"]["postData"], r#"{"password":"[redacted]"}"#);
        assert!(p["request"].get("postDataEntries").is_none());
        assert_eq!(p["request"]["headers"]["Content-Type"], "application/json");
    }

    #[test]
    fn redirect_location() {
        let mut r = Redactor::new();
        let mut p = json!({"request": {"url": "https://x.test/next"},
            "redirectResponse": {"status": 302, "headers": {"Location": "https://x.test/cb?code=SECRET_CODE#id_token=SECRET_ID"}}});
        let _ = r.redact_cdp_event("Network.requestWillBeSent", &mut p);
        assert!(!p.to_string().contains("SECRET"), "{p}");
    }

    #[test]
    fn response_received() {
        let mut r = Redactor::new();
        let mut p = json!({"response": {
            "url": "https://x.test/me",
            "status": 200,
            "headers": {"set-cookie": "sid=SECRET_SID", "content-type": "application/json"},
            "requestHeaders": {"cookie": "sid=SECRET_OLD"},
            "headersText": "HTTP/1.1 200 OK\r\nset-cookie: sid=SECRET_SID"
        }});
        assert_eq!(
            r.redact_cdp_event("Network.responseReceived", &mut p),
            Verdict::Keep
        );
        assert!(!p.to_string().contains("SECRET"), "{p}");
        assert_eq!(p["response"]["headers"]["content-type"], "application/json");
    }

    #[test]
    fn extra_info_events() {
        let mut r = Redactor::new();
        let mut sent = json!({"requestId": "1", "headers": {"Cookie": "sid=SECRET_C"},
            "associatedCookies": [{"blockedReasons": [], "cookie": {"name": "sid", "value": "SECRET_V"}}]});
        assert_eq!(
            r.redact_cdp_event("Network.requestWillBeSentExtraInfo", &mut sent),
            Verdict::Keep
        );
        let mut received = json!({"requestId": "1", "headers": {"set-cookie": "sid=SECRET_S"},
            "blockedCookies": [{"cookieLine": "a=SECRET_B; Path=/", "cookie": {"name": "a", "value": "SECRET_B"}}],
            "headersText": "set-cookie: sid=SECRET_S"});
        assert_eq!(
            r.redact_cdp_event("Network.responseReceivedExtraInfo", &mut received),
            Verdict::Keep
        );
        assert!(!sent.to_string().contains("SECRET"), "{sent}");
        assert!(!received.to_string().contains("SECRET"), "{received}");
        assert_eq!(sent["associatedCookies"][0]["cookie"]["name"], "sid");
    }

    #[test]
    fn extra_info_cookies_are_remembered_only_when_sensitive() {
        let mut r = Redactor::new();
        let mut sent = json!({"requestId": "1", "headers": {}, "associatedCookies": [
            {"blockedReasons": [], "cookie": {"name": "_ga", "value": "GA1.1.1234567890.1798062486"}},
            {"blockedReasons": [], "cookie": {"name": "session_id", "value": "s3ss-abcdef-123456"}}]});
        let _ = r.redact_cdp_event("Network.requestWillBeSentExtraInfo", &mut sent);
        assert_eq!(
            r.redact_text("ga GA1.1.1234567890.1798062486 sess s3ss-abcdef-123456"),
            "ga GA1.1.1234567890.1798062486 sess [redacted]"
        );
    }

    #[test]
    fn request_headers_are_remembered_before_the_url() {
        let mut r = Redactor::new();
        let mut p = json!({"request": {"url": "https://x.test/files/k9Xb2-opaque-77Qz1/download",
            "headers": {"X-Api-Key": "k9Xb2-opaque-77Qz1"}}});
        let _ = r.redact_cdp_event("Network.requestWillBeSent", &mut p);
        assert_eq!(p["request"]["url"], "https://x.test/files/[redacted]/download");
    }

    #[test]
    fn unnamed_fields_of_known_events_are_scanned() {
        let mut r = Redactor::new();
        let mut received = json!({"requestId": "1", "headers": {},
            "exemptedCookies": [{"cookieLine": "sid=SECRET_X; Path=/", "cookie": {"name": "sid", "value": "SECRET_X"}}]});
        let _ = r.redact_cdp_event("Network.responseReceivedExtraInfo", &mut received);
        let mut nav = json!({"frame": {"id": "1", "url": "https://x.test/", "name": "token=SECRET_NAME"}});
        let _ = r.redact_cdp_event("Page.frameNavigated", &mut nav);
        assert!(!received.to_string().contains("SECRET"), "{received}");
        assert!(!nav.to_string().contains("SECRET"), "{nav}");
    }

    #[test]
    fn authorization_keeps_its_scheme_through_the_general_pass() {
        let mut r = Redactor::new();
        let mut p = json!({"request": {"url": "https://x.test/", "headers": {"Authorization": "Bearer abcdefghijkl"}}});
        let _ = r.redact_cdp_event("Network.requestWillBeSent", &mut p);
        assert_eq!(p["request"]["headers"]["Authorization"], "Bearer [redacted]");
    }

    #[test]
    fn navigation_events() {
        let mut r = Redactor::new();
        let mut nav = json!({"frame": {"id": "1", "url": "https://x.test/cb",
            "urlFragment": "#access_token=SECRET_NAV", "unreachableUrl": "https://x.test/?token=SECRET_U"}});
        assert_eq!(r.redact_cdp_event("Page.frameNavigated", &mut nav), Verdict::Keep);
        let mut within = json!({"frameId": "1", "url": "https://x.test/#/cb?token=SECRET_W"});
        assert_eq!(
            r.redact_cdp_event("Page.navigatedWithinDocument", &mut within),
            Verdict::Keep
        );
        assert!(!nav.to_string().contains("SECRET"), "{nav}");
        assert!(!within.to_string().contains("SECRET"), "{within}");
    }

    #[test]
    fn console_exception_and_log() {
        let mut r = Redactor::new();
        let mut console = json!({"type": "log", "args": [
            {"type": "string", "value": "auth Bearer SECRET_TOKEN1"},
            {"type": "object", "preview": {"properties": [{"name": "password", "type": "string", "value": "SECRET_P"}]}}
        ]});
        let mut exception = json!({"exceptionDetails": {"text": "Uncaught", "url": "https://x.test/?token=SECRET_E",
            "exception": {"description": "Error: failed https://x.test/api?key=SECRET_K"}}});
        let mut log = json!({"entry": {"source": "network", "level": "error",
            "text": "Failed to load resource: 401", "url": "https://x.test/me?access_token=SECRET_L"}});
        assert_eq!(
            r.redact_cdp_event("Runtime.consoleAPICalled", &mut console),
            Verdict::Keep
        );
        assert_eq!(
            r.redact_cdp_event("Runtime.exceptionThrown", &mut exception),
            Verdict::Keep
        );
        assert_eq!(r.redact_cdp_event("Log.entryAdded", &mut log), Verdict::Keep);
        for v in [&console, &exception, &log] {
            assert!(!v.to_string().contains("SECRET"), "{v}");
        }
        assert_eq!(console["args"][0]["value"], format!("auth Bearer {MASK}"));
    }

    /// The events of a frame on another site or a worker, which carry
    /// `stepcastTarget`, are redacted field for field as the same events of
    /// the top frame, and keep the origin they came from readable.
    #[test]
    fn child_session_events_are_redacted_as_the_top_frames() {
        let events = [
            (
                "Network.requestWillBeSent",
                json!({"requestId": "7.1", "type": "Fetch",
                "documentURL": "https://widget.test:8443/frame?session=SECRET_DOC",
                "request": {"method": "POST", "url": "https://api.test/pay?token=SECRET_Q&n=1",
                    "headers": {"Authorization": "Bearer SECRET_AUTH12345", "Content-Type": "application/json"},
                    "postData": "{\"password\":\"SECRET_BODY\",\"card\":\"4242424242424242\"}"}}),
            ),
            (
                "Network.requestWillBeSentExtraInfo",
                json!({"requestId": "7.1",
                "headers": {"Cookie": "sid=SECRET_COOKIE", "authorization": "Bearer SECRET_AUTH12345"}}),
            ),
            (
                "Network.responseReceived",
                json!({"requestId": "7.1", "type": "Fetch",
                "response": {"url": "https://api.test/pay?token=SECRET_Q&n=1", "status": 200,
                    "headers": {"set-cookie": "sid=SECRET_SET; Path=/", "content-type": "application/json"}}}),
            ),
            (
                "Network.responseReceivedExtraInfo",
                json!({"requestId": "7.1",
                "headers": {"set-cookie": "sid=SECRET_SET; Path=/"}, "headersText": "set-cookie: sid=SECRET_SET"}),
            ),
            (
                "Network.responseBody",
                json!({"requestId": "7.1", "mimeType": "application/json",
                "base64Encoded": false, "body": "{\"access_token\":\"SECRET_BODYTOKEN9fK2mQ7x\"}"}),
            ),
            (
                "Network.loadingFinished",
                json!({"requestId": "7.1", "encodedDataLength": 120}),
            ),
            (
                "Network.loadingFailed",
                json!({"requestId": "7.2", "errorText": "net::ERR_FAILED"}),
            ),
            (
                "Runtime.consoleAPICalled",
                json!({"type": "log", "args": [
                {"type": "string", "value": "password"}, {"type": "string", "value": "SECRET_PW"},
                {"type": "string", "value": "auth Bearer SECRET_TOKEN_CONSOLE1"}]}),
            ),
            (
                "Runtime.exceptionThrown",
                json!({"exceptionDetails": {"text": "Uncaught",
                "url": "https://widget.test:8443/w.js?key=SECRET_E",
                "exception": {"description": "Error: Bearer SECRET_THROWN1234 failed"}}}),
            ),
            (
                "Log.entryAdded",
                json!({"entry": {"source": "javascript", "level": "error",
                "text": "token=SECRET_LOG", "url": "https://api.test/me?access_token=SECRET_LOGURL",
                "args": [{"type": "string", "value": "otp"}, {"type": "string", "value": "482913"}]}}),
            ),
        ];
        for (kind, origin) in [
            ("iframe", "https://widget.test:8443"),
            ("worker", "http://127.0.0.1:4100"),
            ("service_worker", "http://127.0.0.1:4100"),
            ("shared_worker", ""),
        ] {
            let target = json!({"type": kind, "origin": origin});
            let (mut top, mut child) = (Redactor::new(), Redactor::new());
            for (method, params) in &events {
                let mut from_top = params.clone();
                let mut from_child = params.clone();
                from_child["stepcastTarget"] = target.clone();
                assert_eq!(
                    top.redact_cdp_event(method, &mut from_top),
                    Verdict::Keep,
                    "{method}"
                );
                assert_eq!(
                    child.redact_cdp_event(method, &mut from_child),
                    Verdict::Keep,
                    "{method}"
                );
                assert!(!from_top.to_string().contains("SECRET"), "{method}: {from_top}");
                assert_eq!(from_child["stepcastTarget"], target, "{method}: {from_child}");
                from_child.as_object_mut().unwrap().remove("stepcastTarget");
                assert_eq!(from_child, from_top, "{method} from a {kind}");
            }
            assert_eq!(child.count(), top.count(), "{kind}");
        }
    }

    #[test]
    fn frames_and_workers_not_recorded_are_kept_redacted() {
        let mut r = Redactor::new();
        let mut one = json!({"stepcastTarget": {"type": "iframe", "origin": "https://pay.test"},
            "reason": "Chrome did not let the debugger in (token=SECRET_R)"});
        assert_eq!(r.redact_cdp_event("Target.notRecorded", &mut one), Verdict::Keep);
        assert!(!one.to_string().contains("SECRET"), "{one}");
        assert_eq!(one["stepcastTarget"]["origin"], "https://pay.test");
        let mut all = json!({"reason": "this Chrome cannot debug frames on other origins or workers"});
        assert_eq!(r.redact_cdp_event("Target.notRecorded", &mut all), Verdict::Keep);
        assert_eq!(
            all["reason"],
            "this Chrome cannot debug frames on other origins or workers"
        );
    }

    /// A worker's `Log.entryAdded` entry as Chrome 160 sends it for a
    /// dedicated worker's console call, with `text` in place.
    fn worker_entry(text: &str) -> serde_json::Value {
        json!({"entry": {"source": "worker", "level": "info", "text": text,
            "timestamp": 1798339153087.129, "url": "http://127.0.0.1:8000/worker.js", "lineNumber": 1,
            "stackTrace": {"callFrames": [{"functionName": "", "scriptId": "3",
                "url": "http://127.0.0.1:8000/worker.js", "lineNumber": 1, "columnNumber": 8}]},
            "workerId": "FE814BE6C39669ED9B5ABC99EC90106E"}})
    }

    fn worker_text(r: &mut Redactor, text: &str) -> String {
        let mut p = worker_entry(text);
        assert_eq!(r.redact_cdp_event("Log.entryAdded", &mut p), Verdict::Keep);
        p["entry"]["text"].as_str().unwrap().to_string()
    }

    #[test]
    fn worker_console_arguments_in_log_entries_are_masked() {
        // The texts are what Chrome sent for each call, in the comment.
        for (text, masked) in [
            // console.log('password', 'x')
            ("password x", "password [redacted]"),
            // console.log('password', secret) in the bench `frames` page
            ("password SECRET_WORKER_CONSOLE_7f3a9c21", "password [redacted]"),
            ("Password: hunter2", "Password: [redacted]"),
            // console.log('token:', t)
            ("token: SECRET_T_2", "token: [redacted]"),
            // console.log('api_key=', k)
            ("api_key= SECRET_K_3", "api_key= [redacted]"),
            ("API key SECRET_K_3", "API key [redacted]"),
            ("pin 4321", "pin [redacted]"),
            ("card 4111 1111 1111 1111", "card [redacted]"),
            ("card 4111111111111111", "card [redacted]"),
            ("upi pin 4321 entered", "upi pin [redacted] entered"),
            // A secret's name in the middle: console.log('user', 'ana', 'password', pw, 'ok')
            (
                "user ana password SECRET_PW_1 ok",
                "user ana password [redacted] ok",
            ),
            (
                "login user: ana password: SECRET_PW_1 ok",
                "login user: ana password: [redacted] ok",
            ),
            (
                "round 3 session abc123def456 token: SECRET_T_2 done",
                "round 3 session [redacted] token: [redacted] done",
            ),
            // A format string is not applied: console.log('password: %s', pw)
            ("password: %s SECRET_PW_1", "password: %s [redacted]"),
            // console.log('user %s password %s', 'ana', '', pw): an empty argument
            // leaves two spaces and no word, so the word before it is masked too.
            (
                "user %s password %s ana  SECRET_PW_1",
                "user %s password %s [redacted]  [redacted]",
            ),
            // Where the format string ends is not known: what follows its placeholder is masked.
            (
                "password: %s, thanks ana SECRET_PW_1",
                "password: %s, [redacted] [redacted] [redacted]",
            ),
            (
                "seed phrase: abandon ability able about",
                "seed phrase: [redacted]",
            ),
            (
                "mnemonic abandon ability able about above absent absorb abstract absurd abuse access accident",
                "mnemonic [redacted]",
            ),
            // After a dash or an arrow, across a line break, a tab or a no-break space.
            ("password - hunter2", "password - [redacted]"),
            ("password -> hunter2", "password -> [redacted]"),
            ("password hunter2\nnext line", "password [redacted]\nnext line"),
            ("login\npassword\thunter2", "login\npassword\t[redacted]"),
            ("password\u{a0}hunter2", "password\u{a0}[redacted]"),
            ("password  hunter2", "password  [redacted]"),
            // After an auth scheme, the credential.
            ("auth abc123def456ghi789", "auth [redacted]"),
            ("Auth Zx81Kq0Pw2LmNb7Vc6Xz", "Auth [redacted]"),
            ("auth Basic dXNlcjpwYXNz", "auth Basic [redacted]"),
            // A placeholder glued to a value: console.log('password', '%sabc123')
            ("password %sabc123", "password [redacted]"),
            (
                "credentials ana@x.test hunter2",
                "credentials [redacted] [redacted]",
            ),
            ("OTP is 482913", "OTP is [redacted]"),
            ("Your OTP is 482913", "Your OTP is [redacted]"),
            // console.log({password: p}) is `[object Object]`; JavaScript-like text of one is masked too.
            ("{password: 'SECRET_PW_1'}", "{password: '[redacted]'}"),
            (
                "{api_key: 'SECRET_K_3', round: 3}",
                "{api_key: '[redacted]', round: 3}",
            ),
            // The text pass still runs.
            (
                "WORKER round 3: Authorization: Bearer SECRET_WORKER_LOGTEXT_7f3a9c21",
                "WORKER round 3: Authorization: Bearer [redacted]",
            ),
            ("Error: boom api_key=SECRET_K_3", "Error: boom api_key=[redacted]"),
        ] {
            let mut r = Redactor::new();
            assert_eq!(worker_text(&mut r, text), masked, "{text}");
        }
        // What it masks is not remembered: the events after are as without it.
        let mut r = Redactor::new();
        let _ = worker_text(&mut r, "password SECRET_WORKER_CONSOLE_7f3a9c21");
        let mut later = json!({"type": "log", "args": [{"type": "string", "value": "sent SECRET_WORKER_CONSOLE_7f3a9c21"}]});
        let _ = r.redact_cdp_event("Runtime.consoleAPICalled", &mut later);
        assert_eq!(later["args"][0]["value"], "sent SECRET_WORKER_CONSOLE_7f3a9c21");
    }

    #[test]
    fn ordinary_worker_log_lines_are_kept() {
        for text in [
            "password reset email sent",
            "change your password here",
            "password is required",
            "Token refreshed",
            "token expired, signing in again",
            "session 3 updates",
            "token 1 of 3",
            "please note your recovery phrase now",
            "[object Object]",
            "[object Object] 1,a",
            "n 3 true null undefined",
            "WORKER round 3 done",
            "password: %s",
            "pwd: /home/sam/project",
            "login(password: $password, otp: $otp)",
            "Card added",
            "card 3 of 5",
            "KEEP_added_item token=[redacted] KEEP_added_item",
            "KEEP_label API key panel KEEP_label API key panel",
            // `is` and `was` do not label a plain word.
            "token is valid",
            "Password changed",
            "otp verified",
            "POST /api/token 200",
            "session is active",
            "password was changed",
            "refresh token is stale",
            "Authorization header attached",
            "auth Basic authentication failed",
            // Phrases of plain words after a bare name, and ordinary words.
            "passphrase required",
            "Seed phrase copied to clipboard",
            "mnemonic generated",
            // JavaScript literals.
            "password undefined",
            "token null",
            "session false",
            "token true",
            "token NaN",
            "token 0",
            "token [object Object]",
            "token %o [object Object]",
            "User entered wrong password 3 times",
            "token <none>",
            "password <empty>",
            "password [object Map] [object Object]",
        ] {
            let mut r = Redactor::new();
            assert_eq!(worker_text(&mut r, text), text);
            assert_eq!(r.count(), 0, "{text}");
        }
        // Other entries are Chrome's own sentences, which only the text pass reads.
        let text = "[DOM] Input elements should have autocomplete attributes (suggested: \"current-password\"): (More info: https://goo.gl/9p2vKq)";
        let mut p = json!({"entry": {"source": "rendering", "level": "verbose", "text": text}});
        let _ = Redactor::new().redact_cdp_event("Log.entryAdded", &mut p);
        assert_eq!(p["entry"]["text"], text);
    }

    /// A text that any shape a page's console call reads masks something in
    /// passes the filter that spares the others that reading
    /// ([`super::may_hold_a_shape`]).
    fn shape_read_after_the_filter(text: &str) {
        let read = !super::worker_console_spans(text, false).is_empty();
        let passes = super::may_hold_a_shape(&[json!({"type": "string", "value": text})]);
        assert!(!read || passes, "the console filter would skip {text:?}");
    }

    /// Every console call a shape masks something in passes the filter,
    /// whatever its arguments are: strings, numbers, objects with their
    /// previews, arrays, descriptions and unserializable values.
    #[test]
    fn the_console_filter_spares_no_call_a_shape_reads() {
        let object = |properties: &[(&str, &str)], array: bool| {
            let properties: Vec<Value> = properties
                .iter()
                .map(|(name, value)| json!({"name": name, "type": "string", "value": value}))
                .collect();
            let mut preview = json!({"type": "object", "description": "Object", "overflow": false, "properties": properties});
            if array {
                preview["subtype"] = json!("array");
            }
            json!({"type": "object", "className": "Object", "description": "Object", "preview": preview})
        };
        let string = |text: &str| json!({"type": "string", "value": text});
        let number = |n: u64| json!({"type": "number", "value": n, "description": n.to_string()});
        let seed = "abandon ability able about above absent absorb abstract absurd abuse access accident";
        let calls: Vec<Vec<Value>> = vec![
            vec![
                string("user %s logged in with password %s"),
                string("ana"),
                string("hunter2"),
            ],
            vec![string("password for %s is %s"), string("ana"), string("hunter2")],
            vec![string("login %s / %s"), string("ana"), string("hunter2")],
            vec![string("logging in %s:%s"), string("ana"), string("hunter2")],
            vec![string("signing in %s:%s"), string("ana"), string("hunter2")],
            vec![string("token refreshed %s"), string("abc123def456")],
            vec![string("otp sent:"), number(482913)],
            vec![string("your code is %d"), number(482913)],
            vec![string("code"), number(482913)],
            vec![string("creds"), string("ana"), string("hunter2")],
            vec![string("creds"), object(&[("0", "ana"), ("1", "hunter2")], true)],
            vec![string("seed"), string(seed)],
            vec![
                string("seed"),
                object(&[("0", "abandon"), ("1", "ability")], true),
            ],
            vec![string("basic"), string("YW5hOmh1bnRlcjI=")],
            vec![string("Bearer"), string("abc123def456")],
            vec![string("API key %s"), string("SECRET_K_3")],
            vec![
                string("user %s logged in with password %s"),
                object(&[("name", "ana")], false),
                string("hunter2"),
            ],
            vec![object(&[("user", "ana"), ("password", "hunter2")], false)],
            vec![string("logged in with p%61ssword %s"), string("hunter2")],
            vec![
                json!({"type": "bigint", "unserializableValue": "482913n"}),
                string("code"),
            ],
            vec![json!({"type": "symbol", "description": "Symbol(token refreshed abc123def456)"})],
        ];
        for args in &calls {
            let read = super::plan_console_args(args).is_some();
            assert!(
                !read || super::may_hold_a_shape(args),
                "the console filter would skip {args:?}"
            );
        }
        // A shape masks in most of these, so the check is not empty; a call
        // with no such word does not pass.
        let read = calls
            .iter()
            .filter(|args| super::plan_console_args(args).is_some())
            .count();
        assert!(read >= 15, "only {read} of {} calls are read", calls.len());
        assert!(!super::may_hold_a_shape(&[string(
            "fetch finished, rendering the dashboard for user 42"
        )]));
    }

    /// Review of #129, round 4: a piece between masks whose text is also
    /// inside an earlier mask could be placed there, and a span after it
    /// was lost; such a string is masked whole now.
    #[test]
    fn a_piece_that_could_be_in_two_places_masks_the_string_whole() {
        let read = "b ab   bba ";
        let now = "[redacted]b [redacted][redacted]";
        assert!(super::aligned_pieces(read, now).is_none());
        // Nor is one with a mask written in it as it came.
        assert!(super::aligned_pieces("[redacted]ab[", "[redacted][redacted][").is_none());
        // Lined up only one way, it is lined up.
        let pieces = super::aligned_pieces("token abc ok", "token [redacted] ok").unwrap();
        assert_eq!(pieces, vec![(0..6, 0..6), (9..12, 16..19)]);
    }

    /// Review of #129, round 3: where a pass changed a console string since it
    /// was read, the two are lined up once, not looked for again from each
    /// span (2 MB took 145 s), and no mask is lost.
    #[test]
    fn a_console_string_changed_by_a_pass_is_lined_up_in_linear_time() {
        let unit = "creds ana hunter2x9Q ";
        let time = |size: usize| {
            let text = format!("password: hunter2x9Q {}", unit.repeat(size / unit.len()));
            let mut params = json!({"type": "log", "args": [{"type": "string", "value": text}]});
            let started = std::time::Instant::now();
            let _ = Redactor::new().redact_cdp_event("Runtime.consoleAPICalled", &mut params);
            let elapsed = started.elapsed().as_secs_f64();
            let out = params["args"][0]["value"].as_str().unwrap().to_string();
            (elapsed, out)
        };
        let (small, out) = time(200_000);
        assert!(!out.contains("hunter2x9Q"), "a mask was lost");
        let (large, out) = time(2_000_000);
        assert!(!out.contains("hunter2x9Q"), "a mask was lost");
        // Ten times the text, about ten times the time, not a hundred.
        assert!(
            large < 0.5 || large / small < 30.0,
            "200 KB {small:.3} s, 2 MB {large:.3} s"
        );
    }

    /// The shapes of #105: each masked, and the prose beside it that must
    /// stay shown.
    #[test]
    fn worker_console_shapes_without_a_label_beside_them() {
        let wallet = "abandon ability able about above absent absorb abstract absurd abuse access accident";
        let (seed, seed_separated) = (format!("seed {wallet}"), format!("seed: {wallet}"));
        let seed_then = format!("seed {wallet} loaded");
        let seed_quoted = format!("seed \"{wallet}\"");
        let seed_array = format!("seed {}", wallet.replace(' ', ","));
        let seed_js = format!("seed ['{}']", wallet.replace(' ', "','"));
        let seed_longer = format!("seed {wallet} xy");
        let seed_is = format!("seed is {wallet}");
        let seed_joined = format!("seed={wallet}");
        let seed_placeholder = format!("seed %s {wallet}");
        let numbered: Vec<String> = wallet
            .split(' ')
            .enumerate()
            .map(|(k, w)| format!("{}. {w}", k + 1))
            .collect();
        let seed_numbered = format!("seed {}", numbered.join(" "));
        let seed_items = format!("seed,{}", wallet.replace(' ', ","));
        let seed_nested = format!("[seed,[{}]]", wallet.replace(' ', ","));
        for (text, masked) in [
            // What is masked is read, not its core: symbols around one or two
            // digits are a password, not a count.
            ("password !@#$%12^&*( rejected", "password [redacted] rejected"),
            ("password **12** was wrong", "password [redacted] was wrong"),
            ("password ##99## failed again", "password [redacted] failed again"),
            ("password !Sunshine! for ana", "password [redacted] for ana"),
            ("token #12! sent", "token [redacted] sent"),
            // A label is not a value of the name before it.
            ("session id= abc123def456", "session id= [redacted]"),
            (
                "secret key= {dragon99} color: red",
                "secret key= {[redacted]} color: red",
            ),
            // A word between the name and the value.
            ("token refreshed abc123def456", "token refreshed [redacted]"),
            ("token refreshed abc123\u{2026}", "token refreshed [redacted]"),
            ("otp sent: 482913", "otp sent: [redacted]"),
            ("token expired: abc123def456", "token expired: [redacted]"),
            ("OTP generated 482913 for ana", "OTP generated [redacted] for ana"),
            (
                "api_key rotated sk_live_51Hxyz0123456789abcd",
                "api_key rotated [redacted]",
            ),
            // Prose before a placeholder.
            (
                "user %s logged in with password %s ana hunter2",
                "user %s logged in with password %s ana [redacted]",
            ),
            (
                "signing in %s with the API key %s ana SECRET_K_3",
                "signing in %s with the API key %s ana [redacted]",
            ),
            // A user and a password after `creds`, without labels.
            ("creds ana hunter2", "creds [redacted] [redacted]"),
            (
                "credentials ana hunter2 loaded",
                "credentials [redacted] [redacted] loaded",
            ),
            ("creds: ana hunter2", "creds: [redacted] [redacted]"),
            // A Basic credential without the header's name.
            ("basic YW5hOmh1bnRlcjI=", "basic [redacted]"),
            (
                "sending Basic YW5hOmh1bnRlcjI= now",
                "sending Basic [redacted] now",
            ),
            // Arrays.
            ("password,hunter2", "password,[redacted]"),
            ("token,abc123def456,user,ana", "token,[redacted],user,ana"),
            ("['password,hunter2']", "['password,[redacted]']"),
            // A one-time code.
            ("code 482913", "code [redacted]"),
            ("Your code: 482913", "Your code: [redacted]"),
            ("verification code 48291", "verification code [redacted]"),
            // A wallet's words after `seed`.
            (seed.as_str(), "seed [redacted]"),
            (seed_separated.as_str(), "seed: [redacted]"),
            // From the review of #129: the shapes in other forms.
            ("password,,hunter2", "password,,[redacted]"),
            ("\"creds ana hunter2\"", "\"creds [redacted] [redacted]\""),
            ("(creds ana hunter2)", "(creds [redacted] [redacted])"),
            ("creds ana:hunter2", "creds ana:[redacted]"),
            ("login with ana:hunter2", "login with ana:[redacted]"),
            ("signin as ana:Hunter2!", "signin as ana:[redacted]"),
            ("code is 482913", "code is [redacted]"),
            ("the code was 482913", "the code was [redacted]"),
            (
                "your verification code is 482913",
                "your verification code is [redacted]",
            ),
            ("password changed to hunter2", "password changed to [redacted]"),
            ("token set to abc123def456", "token set to [redacted]"),
            (
                "token was refreshed abc123def456",
                "token was refreshed [redacted]",
            ),
            (
                "token refreshed, new: abc123def456",
                "token refreshed, new: [redacted]",
            ),
            (
                "token rotated, new value abc123def456",
                "token rotated, new value [redacted]",
            ),
            ("OTP sent to +15550100 482913", "OTP sent to +15550100 [redacted]"),
            ("password for ana: hunter2", "password for ana: [redacted]"),
            ("password for ana is hunter2", "password for ana is [redacted]"),
            ("secret: correct horse battery staple", "secret: [redacted]"),
            (
                "secret: correct horse battery, then more",
                "secret: [redacted], then more",
            ),
            ("password 'sunshine' for ana", "password '[redacted]' for ana"),
            ("secret \"correct horse battery staple\"", "secret \"[redacted]\""),
            ("login ana hunter2", "login ana [redacted]"),
            ("auth ana Hunter2!", "auth ana [redacted]"),
            (
                "user %s logged in with password %s from %s ana hunter2 10.0.0.1",
                "user %s logged in with password %s from %s ana [redacted] 10.0.0.1",
            ),
            (
                "password for %s is %s ana hunter2",
                "password for %s is %s ana [redacted]",
            ),
            (
                "token for %s: %s ana abc123def456",
                "token for %s: %s ana [redacted]",
            ),
            ("login %s / %s ana hunter2", "login %s / %s ana [redacted]"),
            ("signing in %s:%s ana hunter2", "signing in %s:%s ana [redacted]"),
            ("token refreshed %s abc123def456", "token refreshed %s [redacted]"),
            ("creds ana@x.test hunter2", "creds [redacted] [redacted]"),
            ("basic YW5hOmh1bnRlcjI", "basic [redacted]"),
            // From the review of #129, round 2.
            ("creds,ana,hunter2", "creds,[redacted],[redacted]"),
            ("code,482913", "code,[redacted]"),
            (
                "token refreshed for ana: abc123def456",
                "token refreshed for ana: [redacted]",
            ),
            (
                "password for ana changed to hunter2",
                "password for ana changed to [redacted]",
            ),
            (
                "password changed from old1234 to hunter2",
                "password changed from old1234 to [redacted]",
            ),
            ("creds=ana:hunter2", "creds=ana:[redacted]"),
            ("login(ana, hunter2)", "login(ana, [redacted])"),
            ("login('ana','hunter2')", "login('ana','[redacted]')"),
            ("your code is %d 482913", "your code is %d [redacted]"),
            ("Bearer abc123def456", "Bearer [redacted]"),
            (seed_is.as_str(), "seed is [redacted]"),
            (seed_joined.as_str(), "seed=[redacted]"),
            (seed_placeholder.as_str(), "seed %s [redacted]"),
            (seed_numbered.as_str(), "seed [redacted]"),
            (seed_items.as_str(), "seed,[redacted]"),
            (seed_nested.as_str(), "[seed,[[redacted]]]"),
            (seed_then.as_str(), "seed [redacted] loaded"),
            (seed_quoted.as_str(), "seed \"[redacted]\""),
            (seed_array.as_str(), "seed [redacted]"),
            (seed_js.as_str(), "seed ['[redacted]']"),
            (seed_longer.as_str(), "seed [redacted] xy"),
        ] {
            let mut r = Redactor::new();
            assert_eq!(worker_text(&mut r, text), masked, "{text}");
            shape_read_after_the_filter(text);
        }
        for text in [
            // Counts and words.
            "wrong password 3 times",
            "otp 42 sent",
            "Password changed.",
            "password reset: done",
            "password reset\u{2026} sent",
            // What happened, and the rest of a sentence after it.
            "token refreshed in 250ms",
            "token refreshed 250ms ago",
            "token refreshed 3 times",
            "password changed 2 days ago",
            "token refreshed 2026-12-28T10:00:00Z",
            "otp sent to ana",
            "otp sent: check your phone",
            "token expired: please sign in again",
            "token type: Bearer",
            "token error: invalid_grant",
            "token length: 32",
            "token issued: 2026-12-28T10:00:00Z",
            "password required 8chars",
            "password expired 2026-12-01",
            "User entered wrong password 3 times",
            "seed phrase generated",
            // Plain words after a placeholder of longer prose.
            "user %s changed the password %s ana ok",
            "user %s logged in with password %s",
            // Not a user and a password.
            "creds for ana",
            "credentials loaded 3",
            "creds expire 2027-01-01",
            "credentials saved to disk",
            "creds refreshed in 250ms",
            // Not a Basic credential.
            "basic auth enabled",
            "basic dXNlcg==",
            "Basic authentication failed",
            // Arrays of names, and plain words.
            "password,email,name",
            "1,a",
            "tokens,42",
            // Other codes.
            "exit code 1234",
            "error code 10061",
            "code 42",
            "status code 200",
            "code abc",
            // Not a wallet's words.
            "seed data loaded",
            "seed 42",
            "seed abandon ability able about above absent absorb abstract absurd abuse access",
            // Over-masking found in the review of #129.
            "Your code 2048 lines long",
            "token expired: 20261228T101500Z",
            "token fetched 2001",
            "login took 250ms",
            "login requires 2fa",
            "signin via sso2",
            "login at 10:00",
            "auth via https://x.test/a:b",
            "token signed RS256",
            "token refreshed 1.5s before expiry",
            "token refreshed x2",
            "token refreshed #3",
            "token received HTTP/1.1 200",
            "key generated RSA-2048",
            "key rotated kid-2026-12",
            "token refreshed user_42",
            "session refreshed: expires_at=1798339153",
            "token ttl: 3600",
            "token alg: RS256",
            "password policy: min8",
            "credentials provider aws_sso",
            "credentials region us-east-1",
            "creds store /tmp/creds.json",
            "credentials file ~/.aws/credentials",
            "code 1006 abnormal closure",
            "code: 10061 connection refused",
            "the code 1234 is deprecated",
            "new code 2048 deployed",
            "Error code is 1234",
            "columns: id,name,password,created_at",
            "password,8",
            "token,1,2,3",
            "seed data for every user and order from the main table now again",
            "seed users from the fixture file then start the app and run tests",
        ] {
            let mut r = Redactor::new();
            assert_eq!(worker_text(&mut r, text), text);
            shape_read_after_the_filter(text);
            assert_eq!(r.count(), 0, "{text}");
        }
    }

    /// Review of #129: every reading of a word looks a bounded number of
    /// words ahead, so the words that start one, repeated, cost no more than
    /// their length (`seed seed seed …` took 3.7 s for 50 KB, quadratic):
    /// four times the text takes about four times the time, not sixteen.
    #[test]
    fn worker_text_of_repeated_labels_is_linear() {
        let time = |text: &str| {
            let started = std::time::Instant::now();
            let _ = worker_text(&mut Redactor::new(), text);
            started.elapsed().as_secs_f64()
        };
        let mut slow = Vec::new();
        for (unit, then) in [
            "seed ",
            "seed abandon ",
            "code is ",
            "code 1234 ",
            "creds ana ",
            "login with ",
            "token refreshed to ",
            "password for ana: ",
            "password '",
            "secret: correct ",
            "password,,",
            "otp sent to ",
            "user %s password %s ",
            "seed 1. abandon ",
            "seed,abandon,",
            "creds,ana,",
            "login(ana, ",
            "Bearer ",
        ]
        .iter()
        .map(|unit| (unit.to_string(), String::new()))
        .chain(
            // Placeholders, then the words after the format string: each
            // word is given to its placeholder once (it was read once for
            // every placeholder before it, 10 s for 200 KB).
            [
                ("token refreshed %s ", "abc123def "),
                ("password for %s is %s ", "abc123def "),
                ("login %s / %s ", "abc123def "),
                ("user %s logged in with password %s ", "x1y2z3abc "),
                ("your code is %d ", "482913 "),
            ]
            .iter()
            .map(|(format, word)| (format.to_string(), word.to_string())),
        ) {
            let text = |size: usize| {
                if then.is_empty() {
                    unit.repeat(size / unit.len())
                } else {
                    format!(
                        "{}{}",
                        unit.repeat(size / 2 / unit.len()),
                        then.repeat(size / 2 / then.len())
                    )
                }
            };
            let (half, whole) = (text(12_500), text(50_000));
            // The best of three, so a busy machine slows neither alone.
            let best = |text: &str| (0..3).map(|_| time(text)).fold(f64::MAX, f64::min);
            let (half, whole) = (best(&half), best(&whole));
            if whole > 0.05 && whole / half > 8.0 {
                slow.push(format!(
                    "{unit:?} {then:?}: 12.5 KB {half:.3} s, 50 KB {whole:.3} s"
                ));
            }
        }
        // A page's console call of many placeholders and as many arguments.
        let call = |size: usize| {
            let count = size / 30;
            let mut args = vec![json!({"type": "string", "value": "token refreshed %s ".repeat(count)})];
            args.extend((0..count).map(|_| json!({"type": "string", "value": "abc123def"})));
            json!({"type": "log", "args": args})
        };
        let time_call = |size: usize| {
            (0..3)
                .map(|_| {
                    let mut params = call(size);
                    let started = std::time::Instant::now();
                    let _ = Redactor::new().redact_cdp_event("Runtime.consoleAPICalled", &mut params);
                    started.elapsed().as_secs_f64()
                })
                .fold(f64::MAX, f64::min)
        };
        let (half, whole) = (time_call(12_500), time_call(50_000));
        if whole > 0.05 && whole / half > 8.0 {
            slow.push(format!("page call: 12.5 KB {half:.3} s, 50 KB {whole:.3} s"));
        }
        assert!(slow.is_empty(), "{slow:#?}");
    }

    /// Through one session, what the worker pass masks is not remembered: a
    /// name such as `token:` remembered would be masked in every event
    /// after, and the `key: value` pass would no longer see the key.
    #[test]
    fn names_masked_in_worker_text_are_not_remembered() {
        for (events, later, secret) in [
            (
                &[
                    ("javascript", "password: hunter2x"),
                    ("worker", "password: %s hunter2x token: x"),
                ][..],
                "token: tiger hunter2x",
                "tiger",
            ),
            (
                &[("worker", "password: %s hunter2x API_KEY= x")][..],
                "API_KEY= cvv",
                "cvv",
            ),
            (
                &[("worker", "passwd API_KEY= x"), ("worker", "x password API_KEY=")][..],
                "API_KEY= cvv",
                "cvv",
            ),
            (&[("worker", "password token: x")][..], "token: tiger", "tiger"),
        ] {
            let mut r = Redactor::new();
            for (source, text) in events {
                let mut p = json!({"entry": {"source": source, "level": "info", "text": text}});
                let _ = r.redact_cdp_event("Log.entryAdded", &mut p);
            }
            let mut p = json!({"entry": {"source": "javascript", "level": "info", "text": later}});
            let _ = r.redact_cdp_event("Log.entryAdded", &mut p);
            let out = p["entry"]["text"].as_str().unwrap();
            assert!(!out.contains(secret), "{events:?} then {later} => {out}");
        }
    }

    /// An AWS secret access key beside its ID in a worker's console is
    /// remembered by the AWS pass, which runs before the worker pass, so it
    /// is masked where it shows again later in the session.
    #[test]
    fn an_aws_secret_in_worker_text_is_remembered_by_the_aws_pass() {
        let key = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        for worker in [
            format!("secretAccessKey {key} accessKeyId AKIAIOSFODNN7EXAMPLE"),
            format!("secret: %s {key} AKIAIOSFODNN7EXAMPLE"),
            format!("AWS creds AKIAIOSFODNN7EXAMPLE secret {key}"),
        ] {
            let mut r = Redactor::new();
            let mut p = worker_entry(&worker);
            let _ = r.redact_cdp_event("Log.entryAdded", &mut p);
            assert!(!p.to_string().contains(key), "{p}");
            let mut log = json!({"entry": {"source": "javascript", "level": "error",
                "text": format!("S3 SignatureDoesNotMatch for {key}")}});
            let _ = r.redact_cdp_event("Log.entryAdded", &mut log);
            let mut request = json!({"requestId": "1", "request": {"url": "https://x.test/", "method": "POST",
                "headers": {}, "postData": format!("{{\"note\": \"{key}\"}}")}});
            let _ = r.redact_cdp_event("Network.requestWillBeSent", &mut request);
            for later in [&log, &request] {
                assert!(!later.to_string().contains(key), "{worker} then {later}");
            }
        }
    }

    /// The one-word reading is the one `secret_named_at_end` gives.
    #[test]
    fn a_word_names_what_it_names_in_text() {
        for word in [
            "password",
            "Password:",
            "PASSWORD=",
            "pwd",
            "pw",
            "pass",
            "bypass",
            "token:",
            "tokens",
            "api_key=",
            "API_KEY",
            "apiKey",
            "key",
            "code",
            "pin",
            "upi_pin",
            "otp",
            "OTP:",
            "cvv",
            "card",
            "card:",
            "pan",
            "vid",
            "session",
            "sid",
            "auth",
            "Authorization:",
            "secret",
            "SECRET_K_3",
            "hunter2",
            "is",
            "was",
            "mnemonic",
            "passphrase",
            "\"password\":",
            "(password",
            "password)",
            "x-api-key:",
            "ssn",
            "csrf-token",
            "a",
            "",
            "::",
            "[redacted]",
            "token=abc",
            "/api/token",
            "日本",
            "pässwörd",
            "user[password]",
        ] {
            assert_eq!(
                super::name_in_word(word).map(str::to_string),
                super::secret_named_at_end(word).filter(|_| super::may_name_a_secret(word)),
                "{word:?}"
            );
            // A word that names a secret passes the page console filter.
            if super::name_in_word(word).is_some() {
                assert!(
                    super::may_hold_a_shape(&[json!({"type": "string", "value": word})]),
                    "{word:?}"
                );
            }
        }
    }

    #[test]
    fn unknown_events_are_dropped() {
        let mut r = Redactor::new();
        for method in [
            "Network.webSocketFrameSent",
            "Fetch.requestPaused",
            "Target.targetInfoChanged",
        ] {
            let mut p = json!({"token": "x"});
            assert_eq!(r.redact_cdp_event(method, &mut p), Verdict::Drop, "{method}");
        }
    }

    #[test]
    fn handled_fields_are_not_scanned_twice() {
        let mut r = Redactor::new();
        let mut p = json!({"request": {
            "url": "https://x.test/a;jsessionid=SECRET_J?token=SECRET_T",
            "headers": {"Authorization": "Bearer abcdefghijkl1", "Cookie": "sid=SECRET_C"},
            "postData": "{\"password\":\"SECRET_B\"}",
            "trustTokenParams": {"operation": "Redemption", "refreshPolicy": "UseCached",
                "issuers": ["https://issuer.example"]}
        }, "documentURL": "https://u:SECRET_U@x.test/"});
        let _ = r.redact_cdp_event("Network.requestWillBeSent", &mut p);
        assert!(!p.to_string().contains("SECRET"), "{p}");
        assert_eq!(r.count(), 6, "one per secret: {p}");
        assert_eq!(p["request"]["trustTokenParams"]["operation"], "Redemption");
        assert_eq!(
            p["request"]["trustTokenParams"]["issuers"][0],
            "https://issuer.example"
        );
    }

    #[test]
    fn header_exemptions_survive_the_general_pass() {
        let mut r = Redactor::new();
        let mut p = json!({"response": {"url": "https://x.test/", "headers": {
            "Access-Control-Allow-Credentials": "true",
            "WWW-Authenticate": "Bearer realm=\"api\"",
            "Set-Cookie": "sid=SECRET_S; Path=/"
        }}});
        let _ = r.redact_cdp_event("Network.responseReceived", &mut p);
        let headers = &p["response"]["headers"];
        assert_eq!(headers["Access-Control-Allow-Credentials"], "true");
        assert_eq!(headers["WWW-Authenticate"], "Bearer realm=\"api\"");
        assert_eq!(headers["Set-Cookie"], "sid=[redacted]; Path=/");
    }

    #[test]
    fn console_format_with_escaped_percent_does_not_panic() {
        for (format, count) in [("Discount 50%%off", 2), ("%%s", 2), ("100%%c", 2), ("%s%%d", 3)] {
            let mut r = Redactor::new();
            let mut args = vec![json!({"type": "string", "value": format})];
            args.extend((1..count).map(|_| json!({"type": "string", "value": "x"})));
            let mut p = json!({"type": "log", "args": args});
            let _ = r.redact_cdp_event("Runtime.consoleAPICalled", &mut p);
            assert_eq!(p["args"][0]["value"], format, "{p}");
            assert_eq!(p["args"][1]["value"], "x", "{p}");
        }
        // `%%` is an escaped `%`; the placeholder after it still takes the
        // next argument.
        let mut r = Redactor::new();
        let mut p = json!({"type": "log", "args": [
            {"type": "string", "value": "100%% sure, password: %s"},
            {"type": "string", "value": "SECRET_PW"}
        ]});
        let _ = r.redact_cdp_event("Runtime.consoleAPICalled", &mut p);
        assert!(!p.to_string().contains("SECRET_PW"), "{p}");
    }

    #[test]
    fn console_map_entry_of_a_password() {
        let mut r = Redactor::new();
        let mut p = json!({"type": "log", "args": [{"type": "object", "subtype": "map", "preview": {
            "type": "object", "subtype": "map", "overflow": false, "properties": [],
            "entries": [{"key": {"type": "string", "description": "password", "overflow": false, "properties": []},
                "value": {"type": "string", "description": "hunter2", "overflow": false, "properties": []}}]}}]});
        let _ = r.redact_cdp_event("Runtime.consoleAPICalled", &mut p);
        assert!(!p.to_string().contains("hunter2"), "{p}");
    }

    #[test]
    fn response_bodies_are_redacted_by_their_type() {
        let mut r = Redactor::new();
        let mut p = json!({"requestId": "1", "mimeType": "application/json", "base64Encoded": false,
            "body": "{\"user\":\"sam\",\"access_token\":\"9fK2mQ7xL4pR8sV1wZ3yT6uN\"}", "size": 52});
        assert!(matches!(
            r.redact_cdp_event("Network.responseBody", &mut p),
            Verdict::Keep
        ));
        assert!(!p.to_string().contains("9fK2mQ7xL4pR8sV1wZ3yT6uN"), "{p}");
        assert!(p["body"].as_str().unwrap().contains("sam"), "{p}");
        // What a body held is remembered, as a request body's is.
        let mut later =
            json!({"request": {"url": "https://x.test/?t=9fK2mQ7xL4pR8sV1wZ3yT6uN", "headers": {}}});
        let _ = r.redact_cdp_event("Network.requestWillBeSent", &mut later);
        assert!(!later.to_string().contains("9fK2mQ7xL4pR8sV1wZ3yT6uN"), "{later}");

        let mut html = json!({"requestId": "2", "mimeType": "text/html; charset=utf-8", "base64Encoded": false,
            "body": "<p>password: hunter2hunter2</p>"});
        let _ = r.redact_cdp_event("Network.responseBody", &mut html);
        assert!(!html.to_string().contains("hunter2hunter2"), "{html}");
    }

    #[test]
    fn a_secret_cut_by_the_end_of_a_truncated_body_is_left_out() {
        let jwt_start = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.Sfl";
        let long_jwt = format!(
            "eyJhbGciOiJIUzI1NiJ9.{}",
            "eyJzdWIiOiIxMjM0NTY3ODkwIn0".repeat(400)
        );
        for (mime, body, secret) in [
            (
                "application/json",
                r#"{"items":[1,2],"password":"Hu!nt3r$"#.to_string(),
                "Hu!nt3r",
            ),
            (
                "application/json",
                r#"{"next":"https:\/\/a.test\/cb?token=Ab12Cd34\/Ef56"#.to_string(),
                "Ab12Cd34",
            ),
            (
                "application/json",
                r#"{"key":"QmFzZTY0\u002BWith\u002BPlus"#.to_string(),
                "QmFzZTY0",
            ),
            (
                "application/json",
                format!(r#"{{"id_token":"{}"#, &long_jwt[..6000]),
                "eyJzdWIiOiIxMjM0NTY3ODkwIn0",
            ),
            (
                "application/json",
                r#"{"items":[1,2],"access_token":"q8Zr4LmN2pXv"#.to_string(),
                "q8Zr4LmN2pXv",
            ),
            (
                "text/html",
                r#"<input type="hidden" name="authenticity_token" value="Zk3mQ9xL2p"#.to_string(),
                "Zk3mQ9xL2p",
            ),
            ("text/plain", format!("see {jwt_start}"), "Sfl"),
        ] {
            let mut r = Redactor::new();
            let mut p = json!({"requestId": "1", "mimeType": mime, "base64Encoded": false, "body": body, "truncated": true});
            let _ = r.redact_cdp_event("Network.responseBody", &mut p);
            assert!(!p["body"].as_str().unwrap().contains(secret), "{mime}: {p}");
        }
        // Not truncated: the end is the end, and nothing is cut.
        let mut r = Redactor::new();
        let mut p =
            json!({"requestId": "1", "mimeType": "text/plain", "base64Encoded": false, "body": "total 42"});
        let _ = r.redact_cdp_event("Network.responseBody", &mut p);
        assert_eq!(p["body"], "total 42");
    }

    #[test]
    fn a_cut_json_body_is_closed_so_its_pairs_and_nested_keys_are_read() {
        let pair = |i: usize| {
            format!(
                r#"{{"id":{i},"name":"api_key","value":"Q1w2E3r4T5y6U7i8O9p{i:04}","note":"plain text {i}"}}"#
            )
        };
        let mut list = String::from("[");
        while list.len() < 300 * 1024 {
            let i = list.len();
            list.push_str(&pair(i));
            list.push(',');
        }
        for cut in [
            format!("{list}{{\"id\":1,\"name\":\"api_key\",\"value\":\"Zz9Yy8Xx7Ww6"),
            format!("{list}{{\"cfg\":{{\"auth\":{{\"password\":\"Hunter2Hunter2!\",\"more\":{{\"x\":"),
            format!("{list}{{\"s\":\"esc \\\" quote and \\u0041 then"),
            format!("{list}{{\"n\":12345"),
            format!("{list}{{\"card\":{{\"n\":4111111111111111,\"m\":[5555555555554444,1],\"z\":12"),
        ] {
            let mut r = Redactor::new();
            let mut p = json!({"requestId": "1", "mimeType": "application/json", "base64Encoded": false, "body": cut, "truncated": true});
            let _ = r.redact_cdp_event("Network.responseBody", &mut p);
            let out = p["body"].as_str().unwrap();
            assert!(
                !out.contains("Q1w2E3r4T5y6U7i8O9p"),
                "a pair before the cut is masked"
            );
            assert!(!out.contains("Hunter2Hunter2!") && !out.contains("Zz9Yy8Xx7Ww6"));
            assert!(
                !out.contains("4111111111111111") && !out.contains("5555555555554444"),
                "card numbers as JSON numbers"
            );
            let value: serde_json::Value = serde_json::from_str(out).expect("the stored body is JSON again");
            assert!(value.as_array().unwrap().len() > 1000);
            assert!(out.contains("plain text"), "ordinary values stay");
        }
    }

    #[test]
    fn a_value_whose_name_was_cut_off_is_masked_when_shaped_like_a_secret() {
        let pair = r#"{"id":1,"name":"api_key","value":"Q1w2E3r4T5y6U7i8O9p0"}"#;
        for (cut, secret) in [
            (format!(r#"[{pair},{{"value":"Zz9Yy8Xx7Ww6","na"#), "Zz9Yy8Xx7Ww6"),
            (format!(r#"[{pair},{{"value":"Zz9Yy8Xx7Ww6","#), "Zz9Yy8Xx7Ww6"),
            (format!(r#"[{pair},{{"value":"Zz9Yy8Xx7Ww6""#), "Zz9Yy8Xx7Ww6"),
            (
                r#"[{"valuePreview":"ghp_abcdefghijklmnopqrstuvwxyz0123","ty"#.to_string(),
                "ghp_abcdefghijklmnopqrstuvwxyz0123",
            ),
        ] {
            let mut r = Redactor::new();
            let mut p = json!({"requestId": "1", "mimeType": "application/json", "base64Encoded": false, "body": cut, "truncated": true});
            let _ = r.redact_cdp_event("Network.responseBody", &mut p);
            let out = p["body"].as_str().unwrap();
            assert!(!out.contains(secret) && !out.contains("Q1w2E3r4"), "{out}");
            serde_json::from_str::<serde_json::Value>(out).expect("JSON");
        }
        // Masked for its looks only, it is not remembered for the session.
        let mut r = Redactor::new();
        let mut p = json!({"requestId": "1", "mimeType": "application/json", "base64Encoded": false,
            "body": r#"[{"value":"Zz9Yy8Xx7Ww6","na"#, "truncated": true});
        let _ = r.redact_cdp_event("Network.responseBody", &mut p);
        assert!(!p.to_string().contains("Zz9Yy8Xx7Ww6"), "{p}");
        assert_eq!(r.redact_text("Zz9Yy8Xx7Ww6"), "Zz9Yy8Xx7Ww6");
        // Ordinary values, values named before the cut, objects the cut did
        // not reach and bodies sent whole are kept.
        for (body, truncated, kept) in [
            (r#"[{"value":"dark mode","na"#, true, "dark mode"),
            (
                r#"[{"name":"build","value":"Zz9Yy8Xx7Ww6","no"#,
                true,
                "Zz9Yy8Xx7Ww6",
            ),
            (
                r#"[{"value":"Zz9Yy8Xx7Ww6","ok":true},{"value":"plain","na"#,
                true,
                "Zz9Yy8Xx7Ww6",
            ),
            (r#"[{"value":"Zz9Yy8Xx7Ww6"}]"#, false, "Zz9Yy8Xx7Ww6"),
            // Cut inside a name that is not one of a pair's (`label`).
            (r#"[{"value":"Zz9Yy8Xx7Ww6","la"#, true, "Zz9Yy8Xx7Ww6"),
            // A value with other fields after it is no name and value pair.
            (
                r#"[{"value":"vSUayJwFS2vocolE","label":"résumé","no"#,
                true,
                "vSUayJwFS2vocolE",
            ),
            (
                r#"[{"value":"Zz9Yy8Xx7Ww6","meta":{"updated":"2026"#,
                true,
                "Zz9Yy8Xx7Ww6",
            ),
            // Identifiers that are not secrets: product codes, versions,
            // i18n keys, file names, hashes and UUIDs.
            (
                r#"[{"sku":"S1","value":"SKU-59455-VMF","pr"#,
                true,
                "SKU-59455-VMF",
            ),
            (r#"[{"value":"v1.10.17-beta1","na"#, true, "v1.10.17-beta1"),
            (
                r#"[{"value":"nav.menu.Item3Title","na"#,
                true,
                "nav.menu.Item3Title",
            ),
            (
                r#"[{"value":"Report-Q3-2026.pdf","na"#,
                true,
                "Report-Q3-2026.pdf",
            ),
            (
                r#"[{"value":"722e1a6795269aa59de3a84201bdd9cd","na"#,
                true,
                "722e1a6795269aa59de3a84201bdd9cd",
            ),
            (
                r#"[{"value":"0f8fad5b-d9cb-469f-a165-70867728950e","na"#,
                true,
                "0f8fad5b-d9cb-469f-a165-70867728950e",
            ),
        ] {
            let mut r = Redactor::new();
            let mut p = json!({"requestId": "1", "mimeType": "application/json", "base64Encoded": false, "body": body, "truncated": truncated});
            let _ = r.redact_cdp_event("Network.responseBody", &mut p);
            assert!(p["body"].as_str().unwrap().contains(kept), "{body}: {p}");
        }
    }

    #[test]
    fn a_cut_json_string_value_keeps_what_came() {
        let html = "<p>Some text and more text.</p>\\n".repeat(10_000);
        let mut r = Redactor::new();
        let body = format!(r#"{{"id":1,"html":"{html}<p>token=q8Zr4LmN2pXv7TkW9sYb and the rest"#);
        let mut p = json!({"requestId": "1", "mimeType": "application/json", "base64Encoded": false, "body": body, "truncated": true});
        let _ = r.redact_cdp_event("Network.responseBody", &mut p);
        let out: serde_json::Value = serde_json::from_str(p["body"].as_str().unwrap()).expect("JSON");
        let kept = out["html"].as_str().unwrap();
        assert!(kept.len() > 300_000, "the string is kept, not dropped");
        assert!(
            !kept.contains("q8Zr4LmN2pXv7TkW9sYb"),
            "{}",
            &kept[kept.len() - 80..]
        );
    }

    #[test]
    fn html_written_escaped_in_json_or_scripts_is_masked() {
        let cases = [
            (
                "application/json",
                r#"{"html":"\u003cinput type=\"hidden\" name=\"csrf_token\" value=\"q8Zr4LmN2pXv7TkW9sYb\"\u003e","after":"x"}"#,
            ),
            (
                "application/json",
                r#"{"a":"<textarea>recovery codes 1234","api_key":"AbCdEf0123456789XyZ"}"#,
            ),
            (
                "application/json",
                r#"{"a":"<input type=hidden name=t value=","password":"Hunter2Hunter2!"}"#,
            ),
            (
                "application/javascript",
                r#"var f = "<input type=\"hidden\" name=\"authenticity_token\" value=\"q8Zr4LmN2pXv7TkW9sYb\">";"#,
            ),
            (
                "application/javascript",
                r#"var f = '\u003cmeta name=\u0022csrf-token\u0022 content=\u0022q8Zr4LmN2pXv7TkW9sYb\u0022\u003e';"#,
            ),
        ];
        for (mime, body) in cases {
            let mut r = Redactor::new();
            let mut p = json!({"requestId": "1", "mimeType": mime, "base64Encoded": false, "body": body});
            let _ = r.redact_cdp_event("Network.responseBody", &mut p);
            let out = p["body"].as_str().unwrap();
            for secret in [
                "q8Zr4LmN2pXv7TkW9sYb",
                "recovery codes",
                "AbCdEf0123456789XyZ",
                "Hunter2Hunter2!",
            ] {
                assert!(!out.contains(secret), "{secret} in {out}");
            }
        }
    }

    #[test]
    fn html_written_escaped_is_masked_where_it_is_written() {
        let script = |body: &str| {
            let mut r = Redactor::new();
            let mut p = json!({"requestId": "1", "mimeType": "application/javascript", "base64Encoded": false, "body": body});
            let _ = r.redact_cdp_event("Network.responseBody", &mut p);
            p["body"].as_str().unwrap().to_string()
        };
        // The value escaped too: `\/`, `\u0026`, `\x3c` and character references.
        for (body, secret) in [
            (
                r#"var f = "\u003cinput type=\u0022hidden\u0022 name=\u0022t\u0022 value=\u0022q8Zr\/4LmN\u00262pXv\u0022\u003e";"#,
                r"q8Zr\/4LmN\u00262pXv",
            ),
            (
                r#"var f = "\x3cinput type=\x22hidden\x22 name=\x22t\x22 value=\x22q8Zr4LmN2pXv7TkW\x22\x3e";"#,
                "q8Zr4LmN2pXv7TkW",
            ),
            (
                r#"var f = "&lt;input type=&quot;hidden&quot; value=&quot;q8Zr&#52;LmN&#x32;pXv&quot;&gt;";"#,
                "q8Zr&#52;LmN&#x32;pXv",
            ),
            (
                r#"var f = "\u0026lt;input type=\u0026quot;password\u0026quot; value=\u0026quot;Hunter2Hunter2\u0026quot;\u0026gt;";"#,
                "Hunter2Hunter2",
            ),
        ] {
            let out = script(body);
            assert!(!out.contains(secret), "{secret} in {out}");
            assert!(out.contains("[redacted]"), "{out}");
        }
        // Only the field is masked: the same words elsewhere in the script stay.
        let out = script(
            r#"var t = "\u003cinput type=\u0022hidden\u0022 name=\u0022_method\u0022 value=\u0022patch\u0022\u003e\u003ctextarea\u003eWrite here\u003c/textarea\u003e"; function patch(){ return "Write here"; } patch();"#,
        );
        assert!(
            !out.contains(r"value=\u0022patch") && !out.contains(r"\u003eWrite here"),
            "{out}"
        );
        assert!(
            out.contains("function patch(){ return \"Write here\"; } patch();"),
            "{out}"
        );
    }

    #[test]
    fn html_written_escaped_inside_json_strings_is_masked() {
        for (body, secret) in [
            (
                r#"{"page":"var f = \"\\u003cinput type=\\u0022password\\u0022 value=\\u0022Hunter2Hunter2\\u0022\\u003e\";"}"#,
                "Hunter2Hunter2",
            ),
            (
                r#"{"form":"&lt;input type=&quot;hidden&quot; name=&quot;csrf&quot; value=&quot;q8Zr4LmN2pXv&quot;&gt;"}"#,
                "q8Zr4LmN2pXv",
            ),
            (
                r#"{"x":"\\x3cinput type=\\x22hidden\\x22 value=\\x22q8Zr4LmN2pXv\\x22\\x3e"}"#,
                "q8Zr4LmN2pXv",
            ),
        ] {
            let mut r = Redactor::new();
            let mut p = json!({"requestId": "1", "mimeType": "application/json", "base64Encoded": false, "body": body});
            let _ = r.redact_cdp_event("Network.responseBody", &mut p);
            let out = p["body"].as_str().unwrap();
            assert!(!out.contains(secret), "{out}");
            serde_json::from_str::<serde_json::Value>(out).expect("still JSON");
        }
    }

    #[test]
    fn html_fragments_in_json_bodies_are_masked() {
        let mut r = Redactor::new();
        let body = r#"{"html":"<form><input type=\"hidden\" name=\"csrf_token\" value=\"q8Zr4LmN2pXv7TkW9sYb\"></form>"}"#;
        let mut p =
            json!({"requestId": "1", "mimeType": "application/json", "base64Encoded": false, "body": body});
        let _ = r.redact_cdp_event("Network.responseBody", &mut p);
        assert!(!p.to_string().contains("q8Zr4LmN2pXv7TkW9sYb"), "{p}");
    }

    #[test]
    fn csrf_tokens_in_html_bodies_are_masked() {
        let mut r = Redactor::new();
        let html = concat!(
            "<!doctype html><meta name=\"csrf-token\" content=\"Ab12Cd34Ef56Gh78Ij90\">",
            "<form><input type=\"hidden\" name=\"authenticity_token\" value=\"Zk3mQ9xL2pR7sV1w==\">",
            "<input type=\"hidden\" name=\"csrf_token\" value=\"q8Zr4LmN2pXv7TkW9sYb3HcJ\"></form>"
        );
        let mut p = json!({"requestId": "1", "mimeType": "text/html", "base64Encoded": false, "body": html});
        let _ = r.redact_cdp_event("Network.responseBody", &mut p);
        for secret in [
            "Ab12Cd34Ef56Gh78Ij90",
            "Zk3mQ9xL2pR7sV1w==",
            "q8Zr4LmN2pXv7TkW9sYb3HcJ",
        ] {
            assert!(!p.to_string().contains(secret), "{secret}: {p}");
        }
        assert!(r.count() >= 3);
    }

    #[test]
    fn response_images_are_kept_and_other_binary_bodies_dropped() {
        let mut r = Redactor::new();
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let mut p = json!({"requestId": "1", "mimeType": "image/png", "base64Encoded": true, "body": png});
        let _ = r.redact_cdp_event("Network.responseBody", &mut p);
        assert_eq!(p["body"], png);
        let mut zip = json!({"requestId": "2", "mimeType": "application/zip", "base64Encoded": true, "body": "UEsDBBQAAAAI"});
        let _ = r.redact_cdp_event("Network.responseBody", &mut zip);
        assert!(zip.get("body").is_none(), "{zip}");
        assert_eq!(zip["omitted"], "binary body");
        // JSON served as image/png is not a picture, whatever its type says.
        let json = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            r#"{"access_token":"q8Zr4LmN2pXv7TkW9sYb3HcJ"}"#,
        );
        let mut lie = json!({"requestId": "4", "mimeType": "image/png", "base64Encoded": true, "body": json});
        let _ = r.redact_cdp_event("Network.responseBody", &mut lie);
        assert!(lie.get("body").is_none(), "{lie}");
        // An image that is not base64 is not an image.
        let mut fake = json!({"requestId": "3", "mimeType": "image/png", "base64Encoded": true, "body": "password=hunter2!"});
        let _ = r.redact_cdp_event("Network.responseBody", &mut fake);
        assert!(!fake.to_string().contains("hunter2"), "{fake}");
    }

    #[test]
    fn every_known_event_has_its_rules_and_no_other_is_kept() {
        let mut r = Redactor::new();
        for method in KNOWN {
            assert!(apply_rules(&mut r, method, &mut Map::new()).is_some(), "{method}");
        }
        for method in [
            "Network.webSocketFrameSent",
            "Page.screencastFrame",
            "",
            "network.requestwillbesent",
        ] {
            assert!(!is_known(method));
            assert!(apply_rules(&mut r, method, &mut Map::new()).is_none(), "{method}");
        }
    }

    #[test]
    fn a_redactor_that_masks_nothing_keeps_known_events_as_they_came() {
        let mut off = Redactor::off();
        let mut event = serde_json::json!({
            "requestId": "1",
            "request": {
                "url": "https://api.test/me?access_token=abc123secret",
                "headers": {"Authorization": "Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJl", "Cookie": "sid=s3cr3t"},
                "postData": "{\"password\":\"hunter2\",\"card\":\"4111 1111 1111 1111\"}"
            }
        });
        let before = event.clone();
        assert_eq!(
            off.redact_cdp_event("Network.requestWillBeSent", &mut event),
            Verdict::Keep
        );
        assert_eq!(event, before);
        let mut body = serde_json::json!({"requestId": "1", "body": "{\"token\":\"ghp_0123456789abcdefghijklmnopqrstuvwxyz\"}"});
        let before = body.clone();
        assert_eq!(
            off.redact_cdp_event("Network.responseBody", &mut body),
            Verdict::Keep
        );
        assert_eq!(body, before);
        let mut extra = serde_json::json!({"requestId": "1", "headers": {"set-cookie": "sid=s3cr3t"}, "headersText": "HTTP/1.1 200\r\nset-cookie: sid=s3cr3t"});
        let before = extra.clone();
        assert_eq!(
            off.redact_cdp_event("Network.responseReceivedExtraInfo", &mut extra),
            Verdict::Keep
        );
        assert_eq!(extra, before);
        assert_eq!(
            off.redact_cdp_event("Network.webSocketFrameSent", &mut serde_json::json!({})),
            Verdict::Drop
        );
        assert_eq!(
            off.redact_cdp_event("Network.loadingFinished", &mut serde_json::json!(1)),
            Verdict::Drop
        );
        assert_eq!(off.count(), 0);
        // The same event with redaction on is masked, as always.
        let mut on = Redactor::new();
        let mut event = before_on();
        assert_eq!(
            on.redact_cdp_event("Network.requestWillBeSent", &mut event),
            Verdict::Keep
        );
        assert_ne!(event, before_on());
        assert!(on.count() > 0);
    }

    fn before_on() -> Value {
        serde_json::json!({"request": {"url": "https://api.test/me?access_token=abc123secret", "headers": {"Authorization": "Bearer abc.def.ghi"}}})
    }
}
