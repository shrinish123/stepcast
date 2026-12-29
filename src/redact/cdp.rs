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

mod websocket;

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

/// Whether `method` is one of a WebSocket's events.
pub(super) fn is_websocket(method: &str) -> bool {
    websocket::EVENTS.contains(&method)
}

/// Whether stepcast stores events of type `method`.
pub(super) fn is_known(method: &str) -> bool {
    KNOWN.contains(&method) || websocket::EVENTS.contains(&method)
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
                r.response_headers_redacted(headers);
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
            // The page's own entry (`stepcast:`) is a message and its data,
            // not a format string: a `%` in the message must not stop the
            // name it ends with labelling the data.
            let custom = params.contains_key("stepcast");
            if let Some(Value::Array(args)) = params.get_mut("args") {
                console_args(r, args);
                if custom
                    && let [message, data] = args.as_mut_slice()
                    && let Some(name) = string_arg(message).and_then(secret_named_at_end)
                {
                    mask_console_value(r, data, &name);
                }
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
        // A socket's handshake, frames and close (src/redact/cdp/websocket.rs).
        _ => return websocket::apply_rules(r, method, params),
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
    if pieces.len() < 2 {
        return None;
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
    let mut text_start = 0;
    let mut taken = 0;
    let mut labelled: Option<usize> = None;
    for (at, placeholder) in placeholders(text) {
        if placeholder != "%%" {
            if labelled.is_none() {
                labelled = secret_named_at_end(&text[text_start..at]).map(|_| taken);
            }
            taken += 1;
        }
        text_start = at + placeholder.len();
    }
    if let Some(nth) = labelled {
        // An empty argument leaves two spaces in a row and no word.
        let empty = text.as_bytes()[text_start..]
            .windows(2)
            .filter(|pair| pair == b"  ")
            .count();
        let after = (0..pieces.len()).filter(|&i| pieces[i].start > text_start);
        for i in after.skip(nth.saturating_sub(empty)).filter(|&i| !objects[i]) {
            values[i] = true;
            spans.push(pieces[i].clone());
        }
    }

    // A secret's name labels the word after it.
    let last = pieces.len() - 1;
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
        if value.plain
            && !separated
            && !scheme
            && !alone(i.saturating_sub(1), at)
            && !(phrase_long && may_name_a_phrase(label))
        {
            continue;
        }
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
            || (rules::is_counter_key(&name) && value.core.bytes().all(|b| b.is_ascii_digit()))
            || rules::is_ordinary_value_for(&name, value.inner)
        {
            continue;
        }
        let rule = rules::prose_rule(&name);
        if rule == ProseRule::Never {
            if value.plain && !separated && !phrase_long {
                continue;
            }
            if separated || first == 0 || phrase_long {
                spans.push(value.span(pieces[at].start).start..text.len());
                break;
            }
        }
        // A sentence goes on after a value with nothing closing it.
        let continues =
            at < last && value.closed && word(at + 1).starts_with(|c: char| c.is_ascii_lowercase());
        // `Password changed`, `otp verified`: what happened, not the value.
        let happened = value.core.len() > 3 && value.core.to_ascii_lowercase().ends_with("ed");
        // `wrong password 3 times`: a count of one or two digits a sentence
        // goes on after, where no PIN, code or card security code is that short.
        let count = !separated
            && continues
            && value.core.len() <= 2
            && value.core.bytes().all(|b| b.is_ascii_digit());
        let prose = match rule {
            ProseRule::ProseWordsOnly => {
                (value.plain && !separated && (!alone(first, at) || happened)) || count
            }
            _ if (value.plain || value.small_count) && continues => true,
            _ => value.plain && !separated,
        };
        if prose {
            continue;
        }
        values[at] = true;
        spans.push(value.span(pieces[at].start));
        // `credentials ana@x.test hunter2`: a user's address and then the password.
        if value.inner.contains('@')
            && name.to_ascii_lowercase().contains("cred")
            && at < last
            && !values[at + 1]
        {
            let password = ArgWord::of(word(at + 1));
            if password.readable() && !is_next_label(password.word) {
                values[at + 1] = true;
                spans.push(password.span(pieces[at + 1].start));
            }
        }
    }

    if spans.is_empty() {
        return None;
    }
    spans.sort_by_key(|span| span.start);
    let mut masked = String::with_capacity(text.len());
    let mut copied = 0;
    for span in spans {
        let secret = &text[span.clone()];
        if span.start < copied || secret.is_empty() || super::is_masked(secret) {
            continue;
        }
        masked.push_str(&text[copied..span.start]);
        masked.push_str(&r.mask_as(secret, Recall::Never));
        copied = span.end;
    }
    masked.push_str(&text[copied..]);
    Some(masked)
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
    /// Letters only, and not longer than most words.
    plain: bool,
    /// Up to three digits.
    small_count: bool,
    /// Nothing closes it (no quote, bracket or comma after it).
    closed: bool,
}

impl<'a> ArgWord<'a> {
    fn of(word: &'a str) -> Self {
        let opened = word.trim_start_matches(['\'', '"', '`', '(', '[', '{']);
        let inner = opened.trim_end_matches(['\'', '"', '`', ')', ']', '}', ',', ';']);
        let core = inner.trim_matches(|c: char| !c.is_alphanumeric());
        ArgWord {
            word,
            opened,
            inner,
            core,
            plain: core.len() <= 16 && core.bytes().all(|b| b.is_ascii_alphabetic()),
            small_count: core.len() <= 3 && core.bytes().all(|b| b.is_ascii_digit()),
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
    if let Some(headers) = response.get_mut("headers") {
        r.response_headers_redacted(headers);
    }
    if let Some(headers) = response.get_mut("requestHeaders") {
        r.headers_redacted(headers);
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
        }
    }

    #[test]
    fn unknown_events_are_dropped() {
        let mut r = Redactor::new();
        for method in [
            "Network.eventSourceMessageReceived",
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
        for method in super::websocket::EVENTS {
            assert!(is_known(method));
            assert!(apply_rules(&mut r, method, &mut Map::new()).is_some(), "{method}");
        }
        for method in [
            "Network.eventSourceMessageReceived",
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
            off.redact_cdp_event("Network.eventSourceMessageReceived", &mut serde_json::json!({})),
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
