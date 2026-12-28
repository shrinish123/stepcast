//! Free-text redaction: console messages, exception text, log entries,
//! header values and any other string that is not a URL, body or header map.
//!
//! [`Redactor::redact_text`] runs these passes in order:
//! 1. text that is JSON as a whole is parsed and redacted as JSON;
//! 2. remembered secrets ([`super::memory`]);
//! 3. cookie strings: `Cookie:` and `Set-Cookie:` lines, and text that reads
//!    as `document.cookie` (see below);
//! 4. URLs, of any scheme, including connection strings, and relative URLs
//!    with a query or fragment (`/login?next=…`);
//! 5. token shapes ([`rules::TOKEN_SHAPES`]), passwords told in a sentence
//!    ("Your password is hunter22"), and card numbers on their own
//!    (`card_spans`): 13 to 19 digits in whole groups joined by spaces or
//!    dashes, that pass the Luhn check and start as a card network's do (2,
//!    3, 4, 5 or 6; a millisecond timestamp starts with 1), also with more
//!    digits before or after them (an expiry, a CVV) and glued to letters;
//! 6. JSON hidden in an encoding: base64 (`eyJ…`, `ew0K…`) and percent
//!    encoding (`%7B%22…`), opened and masked whole if anything inside is
//!    secret;
//! 7. XML elements with sensitive names and text content (`<password>…</password>`);
//! 8. `key: value` pairs with sensitive keys, also inside HTML-escaped and
//!    `\u0022`-escaped JSON (`{&quot;password&quot;:…}`), with separators
//!    written as entities or in full width (`password&#58; …`, `password：…`),
//!    and one-time codes in JSON inside text, beside what they verify.
//!
//! Where passes could disagree, this is the precedence:
//! - Cookie strings versus `key=value` pairs. Text that is nothing but
//!   `name=value; name=value` is a cookie string only if one of its names is a
//!   cookie name (sensitive, or starting with `_` as tracking and framework
//!   cookies do) or one of its values looks like a token; then every value is
//!   masked, as in a `Cookie` header. Otherwise (`status=200; duration=35ms`,
//!   `width=1280; height=720`) it is left to the `key=value` pass, which masks
//!   sensitive keys only. Header values ([`TextKind::HeaderValue`]) are never
//!   read as cookie strings: `Keep-Alive: timeout=5; max=100` is parameters.
//! - Prose versus secret keys. A bare value after a sensitive key may be the
//!   start of a sentence (`password: required`, `session: 3 updates`); the
//!   key decides how far that reading goes ([`rules::prose_rule`]): never for
//!   phrases, only ordinary words for passwords, PINs, one-time codes, card
//!   security codes and personal identifiers (so `cvv: 123 entered` is
//!   masked), and also counts and plain words for other keys. A word that
//!   starts a sentence (`password: This field is required.`) is prose when
//!   another word follows it, and a label naming the key (`password:
//!   Password`) is not a value.
//! - Passphrases versus the words after a value. After a password-like key
//!   and a space, a value of letters goes on over the next words of letters
//!   (`password: correct horse battery staple`), up to the end of the line,
//!   the next key or a word of a sentence (`secret: swordfish is wrong`).
//! - A value's shape over its key's silence: a card number, PAN or Aadhaar
//!   number is masked under keys that may hold one, and token shapes are
//!   masked under any key or none.

// Written before the bump to Rust 1.88 (which rmcp needs), from which clippy
// suggests let-chains. Remove once the stacked PRs have landed and this
// module is updated.
#![allow(clippy::collapsible_if)]

use super::html::EscapeMap;
use super::rules::{self, KeyContext, ProseRule};
use super::{MASK, MAX_NESTING, Redactor, is_masked, url};
use aho_corasick::AhoCorasick;
use base64::Engine;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use regex::Regex;
use serde_json::Value;
use std::ops::Range;
use std::sync::LazyLock;

/// The opening tag of an XML element: `<password>`, `<wsse:Password Type="…">`.
static XML_OPEN_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<[A-Za-z_][\w.:-]*(?:\s[^<>]*)?>").expect("xml tag pattern is valid"));

/// A `Cookie:` or `Set-Cookie:` line. Groups: the prefix, `set-` if present, the cookies.
static COOKIE_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^([ \t]*(set-)?cookie:[ \t]*)([^\r\n]*[^\s])").expect("cookie line pattern is valid")
});

/// Text that is nothing but two or more `name=value` cookie pairs joined by
/// `; `, as `document.cookie` returns them. Connection strings join their
/// pairs with a bare `;` and are left to the `key=value` pass.
static COOKIE_PAIRS: LazyLock<Regex> = LazyLock::new(|| {
    let pair = r#"[A-Za-z0-9_.!#$%*+^|~-]+=(?:"[^"]*"|[^\s;,"\\]*)"#;
    Regex::new(&format!(r"^{pair}(?:;[ \t]+{pair})+;?$")).expect("cookie pairs pattern is valid")
});

/// Base64 that decodes to JSON: `{"` is `eyJ`, `{\r\n` is `ew0K`, `{\n ` is
/// `ewog` and `[{"` is `W3si`. Group 1 is the run. A run followed by `.` is a
/// JSON Web Token's part, left to the token shapes.
static BASE64_JSON: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"{}((?:eyJ|ew0K|ewog|W3si)[A-Za-z0-9+/_-]{{8,}}={{0,2}})",
        rules::TOKEN_START
    ))
    .expect("base64 json pattern is valid")
});

/// A run of percent-encoded text: group 1, from a letter, digit or escape to
/// the last character a URL leaves unencoded.
/// A `session` or `auth` pair in a URL in text, whose value may be a state
/// (`/a?session=new&tab=1`), shown by [`Redactor::with_states_shown`].
static STATE_IN_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)[?&#;](session|auth)=([a-z0-9]+)").expect("valid pattern"));
static PERCENT_RUN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^A-Za-z0-9])([A-Za-z0-9._~!*'()+-]*%[0-9A-Fa-f]{2}[A-Za-z0-9%._~!*'()+-]*)")
        .expect("percent run pattern is valid")
});

/// Base64 decoders that accept missing padding and loose trailing bits, as
/// base64 in the wild has both.
static BASE64_STANDARD: GeneralPurpose = GeneralPurpose::new(&base64::alphabet::STANDARD, LENIENT);
static BASE64_URL_SAFE: GeneralPurpose = GeneralPurpose::new(&base64::alphabet::URL_SAFE, LENIENT);
const LENIENT: GeneralPurposeConfig = GeneralPurposeConfig::new()
    .with_decode_padding_mode(DecodePaddingMode::RequireNone)
    .with_decode_allow_trailing_bits(true);

/// HTML character references and JavaScript escapes for quotes and
/// ampersands, decoded before the `key: value` pass so JSON inside an HTML
/// attribute or a JavaScript string is read as JSON. The first
/// [`QUOTE_ENTITIES`] are those; the rest are separators written as entities
/// or in full width, read by a pass of their own ([`Redactor::added_masks`]).
const ENTITIES: [(&str, char); 21] = [
    ("&quot;", '"'),
    ("&#34;", '"'),
    ("&#x22;", '"'),
    ("&#39;", '\''),
    ("&#x27;", '\''),
    ("&apos;", '\''),
    ("&amp;", '&'),
    (r"\u0022", '"'),
    (r"\u0027", '\''),
    (r"\x22", '"'),
    (r"\x27", '\''),
    ("&#58;", ':'),
    ("&#x3a;", ':'),
    ("&#x3A;", ':'),
    ("&colon;", ':'),
    ("&#61;", '='),
    ("&#x3d;", '='),
    ("&#x3D;", '='),
    ("&equals;", '='),
    ("\u{FF1A}", ':'),
    ("\u{FF1D}", '='),
];

/// How many of [`ENTITIES`] stand for quotes and ampersands.
const QUOTE_ENTITIES: usize = 11;

/// The quote and ampersand [`ENTITIES`] in one automaton: a text full of `&`
/// (a long query string) is read once for all of them, not once for each.
static ENTITY_MATCHER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::new(ENTITIES[..QUOTE_ENTITIES].iter().map(|(entity, _)| entity))
        .expect("entities form a valid automaton")
});

/// The shortest text [`rules::PASSWORD_IN_PROSE`] can match: `passwd is 123456`.
const MIN_PASSWORD_IN_PROSE: usize = 15;

/// The separators of [`ENTITIES`]: `:` and `=` as HTML character references
/// (`password&#58; …`) and in full width (`password：…`, U+FF1A and U+FF1D).
const WRITTEN_SEPARATORS: [&str; 10] = [
    "&#58;", "&#x3a;", "&#x3A;", "&colon;", "&#61;", "&#x3d;", "&#x3D;", "&equals;", "\u{FF1A}", "\u{FF1D}",
];

/// The separators written as entities ([`WRITTEN_SEPARATORS`]), found in one
/// search: HTML holds many `&`, and a search per entity read it eight times.
static WRITTEN_ENTITY_MATCHER: LazyLock<AhoCorasick> =
    LazyLock::new(|| AhoCorasick::new(&WRITTEN_SEPARATORS[..8]).expect("entities form a valid automaton"));

/// Whether `text` holds a separator written as an entity or in full width:
/// each kind is looked for only where the text can hold it.
fn has_written_separator(text: &str) -> bool {
    let full_width = &WRITTEN_SEPARATORS[8..];
    let bytes = text.as_bytes();
    // The first byte of both full-width separators in UTF-8.
    (bytes.contains(&0xEF) && full_width.iter().any(|separator| text.contains(separator)))
        || (bytes.contains(&b'&') && WRITTEN_ENTITY_MATCHER.is_match(text))
}

/// What a text is, where that changes how it is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TextKind {
    /// Console messages, exception text, log entries, string values.
    Free,
    /// The value of an HTTP header that has no rule of its own: its
    /// `name=value; …` parts are parameters, not cookies.
    HeaderValue,
}

/// The spans of `text` that hold a card number: a window of whole digit
/// groups of 13 to 19 digits that passes the Luhn check and starts as a card
/// network's number does (Visa 4, Mastercard 51-55 and 22-27, American
/// Express and Diners 3, Discover, RuPay and UnionPay 6). Groups are joined
/// by any run of white space (spaces, tabs, line breaks, no-break and thin
/// spaces) or by one `-`, `.`, `/`, `+` or `%20`. Every window of a run of
/// groups is tried, so digits before or after the card (an expiry, a CVV, a
/// quantity) do not hide it, and windows that pass and overlap are masked as
/// one. Digits are told by their bytes, so a card glued to a letter of any
/// script (`卡号4111…`, `card_4111…`) is found. One in ten windows passes
/// the Luhn check by chance; the network's start rules out millisecond
/// timestamps (1…). Each window is checked in constant time from sums kept
/// as it grows, so a long run of short groups costs no more than its length.
fn card_spans(text: &str) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    // Fewer than 13 digits in all: no card. Most text stops here.
    if bytes.iter().filter(|b| b.is_ascii_digit()).nth(12).is_none() {
        return Vec::new();
    }
    let mut spans: Vec<Range<usize>> = Vec::new();
    let mut run = DigitRun::default();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        // A run of groups starts here (the byte before is no digit).
        run.groups.clear();
        let mut digits = 0;
        loop {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            run.groups.push(start..i);
            digits += i - start;
            match separator_len(bytes, i) {
                Some(len) if bytes.get(i + len).is_some_and(u8::is_ascii_digit) => i += len,
                _ => break,
            }
        }
        // A window is whole groups of 13 to 19 digits: a run of fewer
        // digits, or of longer groups only (a long id), has none.
        if digits >= 13 && run.groups.iter().any(|group| group.len() <= 19) {
            run.card_windows(bytes, &mut spans);
        }
    }
    spans
}

/// Whether `text` is one card number, whole, as [`card_spans`] finds them.
pub(super) fn is_card_number_text(text: &str) -> bool {
    card_spans(text).first() == Some(&(0..text.len()))
}

/// How many bytes at `i` join two groups of a card number's digits: a run
/// of white space (ASCII, no-break U+00A0, the U+2000 to U+200A spaces,
/// U+202F, U+3000), or one `-`, `.`, `/`, `+`, or `%20`; `None` for none.
fn separator_len(bytes: &[u8], i: usize) -> Option<usize> {
    let mut at = i;
    loop {
        let rest = &bytes[at.min(bytes.len())..];
        let len = match rest {
            [b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c, ..] => 1,
            [0xc2, 0xa0, ..] => 2,
            [0xe2, 0x80, 0x80..=0x8a | 0xaf, ..] | [0xe3, 0x80, 0x80, ..] => 3,
            _ => 0,
        };
        if len == 0 {
            break;
        }
        at += len;
    }
    if at > i {
        return Some(at - i);
    }
    match &bytes[i.min(bytes.len())..] {
        [b'-' | b'.' | b'/' | b'+', ..] => Some(1),
        [b'%', b'2', b'0', ..] => Some(3),
        _ => None,
    }
}

/// One run of digit groups: their bytes in the text.
#[derive(Default)]
struct DigitRun {
    groups: Vec<Range<usize>>,
}

/// A digit as the Luhn check doubles it.
fn luhn_doubled(digit: u32) -> u32 {
    match digit * 2 {
        d if d > 9 => d - 9,
        d => d,
    }
}

impl DigitRun {
    /// Adds the span of each window of whole groups that holds a card
    /// number to `spans`, joining overlapping ones. From each group that
    /// starts as a card does, the window grows a group at a time, keeping
    /// the Luhn sums of its digits by the parity of their place from its
    /// start, as they are and doubled: each window is checked in constant
    /// time, and each digit is read at most 19 times however short the
    /// groups.
    fn card_windows(&self, bytes: &[u8], spans: &mut Vec<Range<usize>>) {
        for first in 0..self.groups.len() {
            let start = self.groups[first].start;
            if !starts_as_card(&bytes[start..]) {
                continue;
            }
            let mut plain = [0u32; 2];
            let mut doubled = [0u32; 2];
            let mut count = 0usize;
            for group in &self.groups[first..] {
                if count + group.len() > 19 {
                    break;
                }
                for &b in &bytes[group.clone()] {
                    let digit = u32::from(b - b'0');
                    plain[count % 2] += digit;
                    doubled[count % 2] += luhn_doubled(digit);
                    count += 1;
                }
                if count < 13 {
                    continue;
                }
                // From the right, the last digit counts as it is, the one
                // before it doubled, and so on.
                let kept = (count - 1) % 2;
                if !(plain[kept] + doubled[1 - kept]).is_multiple_of(10) {
                    continue;
                }
                let span = start..group.end;
                match spans.last_mut() {
                    Some(previous) if previous.end >= span.start => previous.end = previous.end.max(span.end),
                    _ => spans.push(span),
                }
            }
        }
    }
}

/// Whether digits (ASCII) start as a card network's number does: see
/// [`card_spans`]. The second digit is the next byte: a card's first group
/// has at least two digits.
fn starts_as_card(digits: &[u8]) -> bool {
    matches!(
        digits,
        [b'3' | b'4' | b'6', ..] | [b'5', b'1'..=b'5', ..] | [b'2', b'2'..=b'7', ..]
    )
}

impl Redactor {
    /// Redacts free text: see the [module docs](self) for the passes.
    pub fn redact_text(&mut self, text: &str) -> String {
        self.guarded(|r| r.redact_text_as(text, TextKind::Free))
    }

    pub(super) fn redact_text_as(&mut self, text: &str, kind: TextKind) -> String {
        self.redact_text_changed(text, kind)
            .unwrap_or_else(|| text.to_string())
    }

    /// Redacts a string in place, leaving it untouched (and unallocated) when
    /// nothing in it is secret.
    pub(super) fn redact_string(&mut self, text: &mut String) {
        if let Some(redacted) = self.redact_text_changed(text, TextKind::Free) {
            *text = redacted;
        }
    }

    /// [`Redactor::redact_text_as`], or `None` when the text comes out as it
    /// went in. Each pass hands on the text it was given unless it changed
    /// something, so text without secrets, most of it, is not copied.
    pub(super) fn redact_text_changed(&mut self, text: &str, kind: TextKind) -> Option<String> {
        if self.off {
            return None;
        }
        if let Some(out) = self.redact_text_as_json(text) {
            return out;
        }
        self.around_memory(text, |r, text| r.text_passes(text, kind))
    }

    /// The passes of the text pipeline after the remembered values.
    fn text_passes(&mut self, text: &str, kind: TextKind) -> Option<String> {
        let out = self.first_passes(text, kind);
        self.with_added_masks(text, out)
    }

    /// `out`, what the other passes made of `text`, with what the passes
    /// added later find in `text` masked on top.
    pub(super) fn with_added_masks(&mut self, text: &str, out: Option<String>) -> Option<String> {
        // Only in a text read on its own: inside a URL, another value (a
        // query value, a cookie) or an event with an AWS access key ID (whose
        // 40-character words are masked after its texts), the outer reading
        // goes by what the passes above leave, as it always did.
        if self.in_url || self.nesting > 0 || self.aws_event {
            return out;
        }
        // What the passes added later find is masked on top of what the
        // others leave, never fed to them: a pass that masks a route glued
        // to the next key (`#/reset/<token>pin=…`) or cuts a private key in
        // two must not keep the others from finding them.
        // They mask this text only: what they find is not remembered, so the
        // memory learns what it always did, from the passes above.
        let (count, dry_run) = (self.count, self.dry_run);
        self.dry_run = true;
        let added = self.added_masks(text);
        (self.count, self.dry_run) = (count, dry_run);
        let out = if added.is_empty() {
            out
        } else {
            let base = out.clone().unwrap_or_else(|| text.to_string());
            match with_masks(text, &base, added) {
                Some(joined) if joined != base => {
                    self.count += joined
                        .matches(MASK)
                        .count()
                        .saturating_sub(base.matches(MASK).count());
                    Some(joined)
                }
                _ => out,
            }
        };
        self.with_states_shown(text, out)
    }

    /// `out` with the states under `session` or `auth` in the URLs of `text`
    /// (`/a?session=new&tab=1`) shown again where a mask holds exactly one:
    /// the URL pass masks them in a text, as the passes after it read what
    /// it leaves, so they are shown only once those are done, and what they
    /// found and remembered is what it would be with the states masked.
    fn with_states_shown(&mut self, text: &str, out: Option<String>) -> Option<String> {
        let Some(masked) = out.as_deref() else {
            return out;
        };
        if !text.contains('=') || !STATE_IN_URL.is_match(text) {
            return out;
        }
        let shown: Vec<Range<usize>> = STATE_IN_URL
            .captures_iter(text)
            .filter_map(|caps| {
                let (key, value) = (caps.get(1)?, caps.get(2)?);
                // The whole value: it ends the URL or a pair.
                let whole = text[value.end()..].chars().next().is_none_or(|c| {
                    c.is_whitespace() || matches!(c, '&' | '#' | ';' | '"' | '\'' | '<' | '>' | ')' | ']')
                });
                (whole && rules::is_state_value_for(key.as_str(), value.as_str())).then(|| value.range())
            })
            .collect();
        if shown.is_empty() {
            return out;
        }
        let Some(ranges) = masked_ranges(text, masked) else {
            return out;
        };
        let kept: Vec<Range<usize>> = ranges.iter().filter(|r| !shown.contains(r)).cloned().collect();
        if kept.len() == ranges.len() {
            return out;
        }
        self.count = self.count.saturating_sub(ranges.len() - kept.len());
        let mut joined = String::with_capacity(masked.len());
        let mut at = 0;
        for range in kept {
            joined.push_str(&text[at..range.start]);
            joined.push_str(MASK);
            at = range.end;
        }
        joined.push_str(&text[at..]);
        (joined != text).then_some(joined)
    }

    /// The passes of the text pipeline, each on what the ones before it left.
    fn first_passes(&mut self, text: &str, kind: TextKind) -> Option<String> {
        let mut out = None;
        // Which bytes the text holds, to skip the passes it cannot concern:
        // each pass below is skipped only when a byte it must find is absent.
        let mut bytes = ByteSet::of(text);
        let then = |out: &mut Option<String>, bytes: &mut ByteSet, next: Option<String>| {
            if let Some(next) = next {
                *bytes = ByteSet::of(&next);
                *out = Some(next);
            }
        };
        // `; ` between cookie pairs, or `cookie:`.
        if bytes.any(b";:") {
            let next = self.redact_cookie_text(out.as_deref().unwrap_or(text), kind);
            then(&mut out, &mut bytes, next);
        }
        // `://`, or a relative URL's `/`.
        if bytes.any(b"/") {
            let next = self.redact_urls_in_text(out.as_deref().unwrap_or(text));
            then(&mut out, &mut bytes, next);
        }
        let next = self.token_shapes_masked(out.as_deref().unwrap_or(text));
        then(&mut out, &mut bytes, next);
        // Card numbers on their own: digits, thirteen at least (the pass
        // counts them first).
        if bytes.any(b"0123456789") {
            let next = self.card_numbers_masked(out.as_deref().unwrap_or(text));
            then(&mut out, &mut bytes, next);
        }
        // `eyJ`, `ew0K`, `ewog`, `W3si`, or a percent escape.
        if bytes.all(b"eyJ")
            || bytes.all(b"ew0K")
            || bytes.all(b"ewog")
            || bytes.all(b"W3si")
            || bytes.any(b"%")
        {
            let next = self.mask_encoded_json(out.as_deref().unwrap_or(text));
            then(&mut out, &mut bytes, next);
        }
        // A closing tag's `</`.
        if bytes.all(b"</") {
            let next = self.mask_xml_elements(out.as_deref().unwrap_or(text));
            then(&mut out, &mut bytes, next);
        }
        // A separator.
        if bytes.any(b":=") {
            let next = self.mask_key_values(out.as_deref().unwrap_or(text));
            then(&mut out, &mut bytes, next);
        }
        out
    }

    /// The ranges of `text` the later passes mask, found in `text` as it
    /// is: hash-router routes (`#/reset/<token>`), passwords told in a
    /// sentence ("Your password is hunter22"), runs percent-encoded twice
    /// (`token%253D…`), and `key: value` pairs with a separator written as an
    /// entity or in full width (`password&#58; …`). The caller counts the
    /// masks they add.
    fn added_masks(&mut self, text: &str) -> Vec<Range<usize>> {
        let mut ranges = Vec::new();
        let bytes = text.as_bytes();
        // A route starts `#/` or `#!/`, which two quick searches tell before
        // the pattern reads the text.
        if bytes.contains(&b'#') && (text.contains("#/") || text.contains("#!/")) {
            for caps in rules::HASH_ROUTE_IN_TEXT.captures_iter(text) {
                let route = caps.get(1).expect("group 1");
                if let Some(redacted) = self.url_changed(route.as_str())
                    && let Some(masked) = masked_ranges(route.as_str(), &redacted)
                {
                    ranges.extend(
                        masked
                            .into_iter()
                            .map(|r| route.start() + r.start..route.start() + r.end),
                    );
                }
            }
        }
        if text.len() >= MIN_PASSWORD_IN_PROSE && rules::PASSWORD_IN_PROSE.is_match(text) {
            for caps in rules::PASSWORD_IN_PROSE.captures_iter(text) {
                let found = caps.get(1).expect("group 1");
                let secret = found.as_str();
                // `password is api_key: …` names the next key, not a password.
                let names_a_key = text[found.end()..]
                    .trim_start_matches([' ', '\t'])
                    .starts_with([':', '=']);
                if !names_a_key && !secret.contains(MASK) && rules::is_password_in_prose(secret) {
                    ranges.push(found.range());
                }
            }
        }
        // Runs percent-encoded twice: `token%253D…`, `%257B%2522password%2522…`.
        if text.contains("%25") {
            let twice = ["%257b%2522", "%255b%257b", "%255b%2522", "%253d"];
            let runs: Vec<Range<usize>> = PERCENT_RUN
                .captures_iter(text)
                .filter_map(|caps| caps.get(1).map(|run| run.range()))
                .collect();
            for run in runs {
                let lower = text[run.clone()].to_ascii_lowercase();
                if twice.iter().any(|escape| lower.contains(escape))
                    && self.holds_encoded_secret(&text[run.clone()])
                {
                    ranges.push(run);
                }
            }
        }
        if has_written_separator(text) && super::html::fits(text) {
            let (decoded, offsets) = decode_entities(text, &ENTITIES);
            ranges.extend(
                key_value_spans(&decoded)
                    .into_iter()
                    .filter(|pair| !pair.shown)
                    .map(|pair| offsets.source(pair.span.start)..offsets.source(pair.span.end)),
            );
        }
        ranges
    }

    /// Text that is JSON as a whole (a stringified object in a console message,
    /// a persisted store) is redacted as JSON, so nested objects and arrays of
    /// pairs are handled as they are in bodies. It is written back only if
    /// something was masked. Returns `None` for text that is not JSON, and
    /// `Some(None)` for JSON with nothing masked, which no other pass reads.
    fn redact_text_as_json(&mut self, text: &str) -> Option<Option<String>> {
        let trimmed = text.trim();
        if !trimmed.starts_with(['{', '[']) || self.nesting >= MAX_NESTING {
            return None;
        }
        let mut value: Value = serde_json::from_str(trimmed).ok()?;
        let before = self.count;
        self.nesting += 1;
        self.redact_value(&mut value);
        self.nesting -= 1;
        Some((self.count != before).then(|| value.to_string()))
    }

    /// Absolute URLs of any scheme, then relative ones: those with a query or
    /// fragment get URL redaction, other paths only the path rules (one-time
    /// tokens after `/reset/`, `;jsessionid=`).
    ///
    /// Only the URLs that change are replaced, and the text is copied only
    /// if one does: script bodies hold thousands of `/` (division, comments,
    /// paths) and almost none of them is a secret.
    fn redact_urls_in_text(&mut self, text: &str) -> Option<String> {
        let url_in_text = std::mem::replace(&mut self.url_in_text, true);
        let out = self.urls_in_text_changed(text);
        self.url_in_text = url_in_text;
        out
    }

    fn urls_in_text_changed(&mut self, text: &str) -> Option<String> {
        let mut out = None;
        if text.contains("://") {
            let mut changes = Vec::new();
            for caps in rules::URL_IN_TEXT.captures_iter(text) {
                let url = caps.get(1).expect("group 1");
                // A `data://` or `javascript://` URL is redacted as text, by the
                // passes below; redacting it as a URL would come back here.
                if !url::has_opaque_scheme(url.as_str())
                    && let Some(redacted) = self.url_changed(url.as_str())
                {
                    changes.push((url.range(), redacted));
                }
            }
            out = splice(text, changes);
        }
        let current = out.as_deref().unwrap_or(text);
        if current.contains('/') {
            let mut changes = Vec::new();
            for caps in rules::RELATIVE_URL_IN_TEXT.captures_iter(current) {
                let found = caps.get(1).expect("group 1");
                // A path that ends inside a mask put in by the pass above
                // (`/s://?auth=[redacted]`, where the pattern stops at `]`)
                // ends where the mask starts, so the mask stays whole.
                let range = found.start()..mask_start_cut_at(current, found.end()).unwrap_or(found.end());
                let path = &current[range.clone()];
                let redacted = if path.contains(['?', '#']) {
                    self.url_changed(path)
                } else {
                    self.path_changed(path)
                };
                if let Some(redacted) = redacted {
                    changes.push((range, redacted));
                }
            }
            out = splice(current, changes).or(out);
        }
        out
    }

    /// Masks token shapes (bearer tokens, JWTs, API keys), without the URL and
    /// `key=value` passes, also on URLs themselves; `None` when nothing was
    /// masked. The shapes run in order, each on what the ones before it left;
    /// a short text is first checked against all of them at once, and checked
    /// again only after a shape changed it.
    pub(super) fn token_shapes_masked(&mut self, text: &str) -> Option<String> {
        if self.off {
            return None;
        }
        let mut out: Option<String> = None;
        let mut candidates = rules::token_shape_candidates(text);
        for (index, shape) in rules::TOKEN_SHAPES.iter().enumerate() {
            if !candidates.may_match(index) {
                continue;
            }
            let current = out.as_deref().unwrap_or(text);
            let secrets: Vec<Range<usize>> = shape
                .secrets(current)
                .into_iter()
                .filter(|span| {
                    let secret = &current[span.clone()];
                    secret != MASK
                        && (!shape.needs_token_like_value || rules::is_credential_after_scheme(secret))
                })
                .collect();
            if secrets.is_empty() {
                continue;
            }
            let mut masked = String::with_capacity(current.len());
            let mut last = 0;
            for span in secrets {
                masked.push_str(&current[last..span.start]);
                masked.push_str(&self.mask(&current[span.clone()]));
                last = span.end;
            }
            masked.push_str(&current[last..]);
            candidates = rules::token_shape_candidates(&masked);
            out = Some(masked);
        }
        out
    }

    /// Card numbers on their own in the text, or `None` when there is none
    /// (the text is not copied then). See [`card_spans`].
    pub(super) fn card_numbers_masked(&mut self, text: &str) -> Option<String> {
        let spans = card_spans(text);
        if spans.is_empty() {
            return None;
        }
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for span in spans {
            out.push_str(&text[last..span.start]);
            out.push_str(&self.mask(&text[span.clone()]));
            last = span.end;
        }
        out.push_str(&text[last..]);
        Some(out)
    }

    /// JSON hidden in base64 (`saved eyJhY2Nlc3NfdG9rZW4iOi…`, a payment
    /// gateway's base64 request body, an OAuth `state`) or in percent encoding
    /// (`payload=%7B%22password%22…`) is decoded and redacted; if anything in
    /// it was secret, the whole encoded run is masked. Runs nested deeper than
    /// [`MAX_NESTING`] are masked unread.
    fn mask_encoded_json(&mut self, text: &str) -> Option<String> {
        let mut out = None;
        if ["eyJ", "ew0K", "ewog", "W3si"]
            .iter()
            .any(|prefix| text.contains(prefix))
        {
            out = self.mask_runs(text, &BASE64_JSON, |r, run| {
                let after = run.end;
                let encoded = &run.text[run.start..run.end];
                if run.text[after..].starts_with('.') {
                    return false;
                }
                let Some(mut json) = decode_base64_json(encoded) else {
                    return false;
                };
                r.holds_secret_inside(|r| r.redact_value(&mut json))
            });
        }
        let current = out.as_deref().unwrap_or(text);
        if current.contains('%') {
            let masked = self.mask_runs(current, &PERCENT_RUN, |r, run| {
                let encoded = &run.text[run.start..run.end];
                let lower = encoded.to_ascii_lowercase();
                if !["%7b%22", "%5b%7b", "%5b%22", "%3d"]
                    .iter()
                    .any(|escape| lower.contains(escape))
                {
                    return false;
                }
                r.holds_encoded_secret(encoded)
            });
            if masked.is_some() {
                out = masked;
            }
        }
        out
    }

    /// Whether a percent-encoded run holds a secret once decoded.
    fn holds_encoded_secret(&mut self, encoded: &str) -> bool {
        let decoded = url::decode_repeatedly(encoded);
        self.holds_secret_inside(|r| {
            let _ = r.redact_text_changed(&decoded, TextKind::Free);
        })
    }

    /// Masks the group-1 runs of `pattern` in `text` for which `holds_secret`
    /// says so; `None` when it masks none.
    fn mask_runs(
        &mut self,
        text: &str,
        pattern: &Regex,
        mut holds_secret: impl FnMut(&mut Self, Run) -> bool,
    ) -> Option<String> {
        let spans: Vec<Range<usize>> = pattern
            .captures_iter(text)
            .filter_map(|caps| caps.get(1).map(|run| run.range()))
            .collect();
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for span in spans {
            let run = Run {
                text,
                start: span.start,
                end: span.end,
            };
            if holds_secret(self, run) {
                out.push_str(&text[last..span.start]);
                out.push_str(&self.mask_only(&text[span.clone()]));
                last = span.end;
            }
        }
        if last == 0 {
            return None;
        }
        out.push_str(&text[last..]);
        Some(out)
    }

    /// Runs `redact` one layer deeper and says whether it masked anything.
    /// What it found is remembered but not counted: the caller masks the
    /// whole value once. Too deep to open, it says yes.
    pub(super) fn holds_secret_inside(&mut self, redact: impl FnOnce(&mut Self)) -> bool {
        if self.nesting >= MAX_NESTING {
            return true;
        }
        let before = self.count;
        self.nesting += 1;
        self.inside += 1;
        redact(self);
        self.inside -= 1;
        self.nesting -= 1;
        let found = self.count > before;
        self.count = before;
        found
    }

    /// Cookie strings in text are masked as cookie headers are: every value,
    /// keeping the names and `Set-Cookie` attributes. Text that is only
    /// `name=value; …` pairs counts as a cookie string only as the module docs
    /// say, and never in a header value.
    fn redact_cookie_text(&mut self, text: &str, kind: TextKind) -> Option<String> {
        let trimmed = text.trim();
        if kind == TextKind::Free
            && trimmed.contains("; ")
            && COOKIE_PAIRS.is_match(trimmed)
            && reads_as_cookies(trimmed)
        {
            let start = text.len() - text.trim_start().len();
            let cookies = self.redact_cookies("cookie", trimmed);
            return Some(format!(
                "{}{cookies}{}",
                &text[..start],
                &text[start + trimmed.len()..]
            ));
        }
        // `cookie:` in any case, as the pattern reads it: `Set-CooKie:` too,
        // and with a Kelvin sign (U+212A), which the pattern's Unicode case
        // folding reads as a `k`.
        let names_cookie = text
            .as_bytes()
            .windows(b"cookie:".len())
            .any(|w| w.eq_ignore_ascii_case(b"cookie:"))
            || text.contains('\u{212A}');
        if !names_cookie || !COOKIE_LINE.is_match(text) {
            return None;
        }
        let replaced = COOKIE_LINE
            .replace_all(text, |caps: &regex::Captures| {
                let header = if caps.get(2).is_some() {
                    "set-cookie"
                } else {
                    "cookie"
                };
                format!("{}{}", &caps[1], self.redact_cookies(header, &caps[3]))
            })
            .into_owned();
        Some(replaced)
    }

    /// Masks the content of XML elements with sensitive names:
    /// `<password>hunter2</password>`, `<apiKey>…</apiKey>`, `<ns:Token>…</ns:Token>`.
    /// Only text content is masked, up to the element's own closing tag.
    fn mask_xml_elements(&mut self, text: &str) -> Option<String> {
        if !text.contains("</") {
            return None;
        }
        let mut out = String::new();
        let mut last = 0;
        let mut cdata_ends = CdataEnds::default();
        for tag in XML_OPEN_TAG.find_iter(text) {
            let name_end = text[tag.start() + 1..]
                .find(|c: char| c.is_whitespace() || c == '>')
                .map_or(tag.end(), |i| tag.start() + 1 + i);
            let name = &text[tag.start() + 1..name_end];
            let local = name.rsplit(':').next().unwrap_or(name);
            if tag.start() < last || !rules::is_sensitive_key(local, KeyContext::Data) {
                continue;
            }
            // Text content, or a CDATA section: `<password><![CDATA[…]]></password>`.
            let after = &text[tag.end()..];
            let content_len = match after.strip_prefix("<![CDATA[") {
                Some(_) => {
                    let cdata_start = tag.end() + "<![CDATA[".len();
                    cdata_ends
                        .find(text, cdata_start)
                        .map_or(after.len(), |end| end + "]]>".len() - tag.end())
                }
                None => after.find('<').unwrap_or(after.len()),
            };
            let content = &after[..content_len];
            let closes = text[tag.end() + content_len..]
                .strip_prefix("</")
                .and_then(|rest| rest.strip_prefix(name))
                .is_some_and(|rest| rest.trim_start().starts_with('>'));
            if !closes {
                continue;
            }
            let secret = content
                .trim()
                .strip_prefix("<![CDATA[")
                .and_then(|cdata| cdata.strip_suffix("]]>"))
                .unwrap_or(content.trim());
            if secret.is_empty() || is_masked(secret) {
                continue;
            }
            // Whitespace and CDATA markers around the secret are kept.
            let start = tag.end() + content.find(secret).unwrap_or(0);
            out.push_str(&text[last..start]);
            out.push_str(&self.mask_key(local, secret));
            last = start + secret.len();
        }
        if last == 0 {
            return None;
        }
        out.push_str(&text[last..]);
        Some(out)
    }

    /// `password=...`, `auth_token: "..."`, `"otp": "..."` and
    /// `Authorization: Basic ...` in free text. HTML-escaped and
    /// `\u0022`-escaped quotes (`{&quot;password&quot;:&quot;…&quot;}`) are read
    /// as quotes.
    fn mask_key_values(&mut self, text: &str) -> Option<String> {
        if !text.contains([':', '=']) {
            return None;
        }
        let bytes = text.as_bytes();
        let has_entities = (bytes.contains(&b'&') || bytes.contains(&b'\\'))
            && super::html::fits(text)
            && ENTITY_MATCHER.is_match(text);
        // Inside a URL, or a reading that only finds out whether a value
        // holds a secret, labels and states are masked as any secret: the
        // reading around goes by what this pass leaves.
        let show = !self.in_url && self.inside == 0;
        let (secrets, spans): (Vec<(String, String)>, Vec<Range<usize>>) = if has_entities {
            let (decoded, offsets) = decode_entities(text, &ENTITIES[..QUOTE_ENTITIES]);
            key_value_spans(&decoded)
                .into_iter()
                .filter(|pair| !(show && pair.shown))
                .map(|pair| {
                    (
                        (pair.key, decoded[pair.span.start..pair.remembered].to_string()),
                        offsets.source(pair.span.start)..offsets.source(pair.span.end),
                    )
                })
                .unzip()
        } else {
            key_value_spans(text)
                .into_iter()
                .filter(|pair| !(show && pair.shown))
                .map(|pair| {
                    (
                        (pair.key, text[pair.span.start..pair.remembered].to_string()),
                        pair.span,
                    )
                })
                .unzip()
        };
        if spans.is_empty() {
            return None;
        }
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for ((key, secret), span) in secrets.iter().zip(spans) {
            out.push_str(&text[last..span.start]);
            out.push_str(&self.mask_key(key, secret));
            last = span.end;
        }
        out.push_str(&text[last..]);
        Some(out)
    }
}

/// The ASCII bytes a text holds, found in one pass, so that a pass looking
/// for `</` or `://` is skipped without a search when `<` or `/` is absent.
#[derive(Clone, Copy)]
struct ByteSet(u128);

impl ByteSet {
    fn of(text: &str) -> Self {
        Self(
            text.bytes()
                .filter(u8::is_ascii)
                .fold(0, |set, b| set | (1u128 << b)),
        )
    }

    fn has(self, b: u8) -> bool {
        b.is_ascii() && self.0 & (1u128 << b) != 0
    }

    /// Whether the text holds any of `bytes`.
    fn any(self, bytes: &[u8]) -> bool {
        bytes.iter().any(|&b| self.has(b))
    }

    /// Whether the text holds every one of `bytes`.
    fn all(self, bytes: &[u8]) -> bool {
        bytes.iter().all(|&b| self.has(b))
    }
}

/// A run found by [`Redactor::mask_runs`], with the text around it.
struct Run<'a> {
    text: &'a str,
    start: usize,
    end: usize,
}

/// Base64 that decodes to a JSON object or array.
fn decode_base64_json(encoded: &str) -> Option<Value> {
    let trimmed = encoded.trim_end_matches('=');
    let engine = if trimmed.contains(['-', '_']) {
        &BASE64_URL_SAFE
    } else {
        &BASE64_STANDARD
    };
    let bytes = engine.decode(trimmed).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    matches!(value, Value::Object(_) | Value::Array(_)).then_some(value)
}

/// Whether `name=value; …` text (already matched by [`COOKIE_PAIRS`]) is a
/// cookie string: one of its names is a cookie name or one of its values
/// looks like a token. See the module docs.
fn reads_as_cookies(text: &str) -> bool {
    text.split(';')
        .filter_map(|pair| pair.trim().split_once('='))
        .any(|(name, value)| {
            let value = value.trim_matches('"');
            name.starts_with('_')
                || rules::is_sensitive_key(name, KeyContext::Data)
                || super::memory::is_token_like(value)
        })
}

/// Where `]]>` first comes at or after a place in one text, remembering the
/// last search so that many unterminated `<![CDATA[` sections cost one scan.
#[derive(Default)]
struct CdataEnds {
    /// The last search: where it started, and where it found `]]>` (or `None`).
    last: Option<(usize, Option<usize>)>,
}

impl CdataEnds {
    fn find(&mut self, text: &str, from: usize) -> Option<usize> {
        if let Some((searched_from, found)) = self.last {
            // Nothing between `searched_from` and `found` (or the end) is `]]>`.
            match found {
                None if from >= searched_from => return None,
                Some(end) if (searched_from..=end).contains(&from) => return Some(end),
                _ => {}
            }
        }
        let found = text[from..].find("]]>").map(|i| from + i);
        self.last = Some((from, found));
        found
    }
}

/// The secrets of the `key: value` pairs in `text`, with their keys, in order
/// and without overlaps.
///
/// Every identifier followed by `:`, `=` or `=>` is a candidate key, found by
/// [`rules::KEY_IN_TEXT`] in one pass; only sensitive ones have their value
/// read. Candidates end at their separator, so a value that holds another
/// pair is searched too (in `Error: token: abc` the value of `Error` holds
/// `token`), and work stays linear: a bare value inside one already measured
/// shares its end ([`ValueEnds`]).
///
/// Each secret comes with where the part of it that is remembered ends: all
/// of it, but a passphrase read over several words (`swordfish sent to
/// server`) is remembered by its first word, the value a one-word reading
/// has, so the memory learns what it always did.
///
/// A label or a state that is shown (`auth.login.password: Password`,
/// `auth: ok`) is found as any secret is, so the pairs after it are read as
/// they were before such values were shown, and then left as it is.
fn key_value_spans(text: &str) -> Vec<KeyValue> {
    let mut locations = rules::VALUE_AFTER_KEY.capture_locations();
    let mut ends = PairEnds::new();
    let mut code_checks = 0;
    let mut pairs: Vec<KeyValue> = Vec::new();
    for found in rules::KEY_IN_TEXT.find_iter(text) {
        let key_start = found.start();
        if pairs.last().is_some_and(|last| key_start < last.span.end) {
            // Inside a secret already found.
            continue;
        }
        match read_pair(text, key_start, &mut locations, &mut ends, &mut code_checks) {
            None => {}
            Some(Pair::List(items)) => pairs.extend(items),
            Some(Pair::One(pair)) => {
                if pairs.last().is_some_and(|last| pair.span.start < last.span.end) {
                    continue;
                }
                pairs.push(pair);
            }
        }
    }
    pairs
}

/// A secret after a key in text ([`key_value_spans`]).
struct KeyValue {
    span: Range<usize>,
    key: String,
    /// Where the part of the secret that is remembered ends.
    remembered: usize,
    /// A label or a state, found as a secret but shown and not remembered.
    shown: bool,
}

/// What one key in text holds ([`read_pair`]).
enum Pair {
    One(KeyValue),
    /// The items of a YAML list under the key.
    List(Vec<KeyValue>),
}

/// Where bare values and phrases end, measured once for the values that share an end.
struct PairEnds {
    bare: ValueEnds,
    phrase: ValueEnds,
}

impl PairEnds {
    fn new() -> Self {
        Self {
            bare: ValueEnds::new(rules::ends_bare_value),
            phrase: ValueEnds::new(ends_phrase),
        }
    }
}

/// The secret, if any, after the key found at `key_start`. `code_checks`
/// counts the `code` keys read inside JSON ([`secret_code_in_json`]).
fn read_pair(
    text: &str,
    key_start: usize,
    locations: &mut regex::CaptureLocations,
    ends: &mut PairEnds,
    code_checks: &mut usize,
) -> Option<Pair> {
    let key_end = text[key_start..]
        .find(|c: char| !rules::is_key_char(c))
        .map_or(text.len(), |i| key_start + i);
    let (key, name_start) = two_word_key(text, key_start, key_end);
    let context = if text[..name_start].ends_with(['?', '&', '#', ';']) {
        // A query or form pair in text: `/cb?code=…`, `…;AccountKey=…`.
        KeyContext::Url
    } else {
        KeyContext::Data
    };
    if !rules::may_hold_secret(&key, context) {
        // `code` in JSON inside text is secret beside what it verifies:
        // `verify {"phone": "…", "code": "482913"}`.
        if key == "code" && context == KeyContext::Data && *code_checks < MAX_CODE_CHECKS {
            *code_checks += 1;
            let span = secret_code_in_json(text, key_start)?;
            let remembered = span.end;
            return Some(Pair::One(KeyValue {
                span,
                key,
                remembered,
                shown: false,
            }));
        }
        return None;
    }
    // Anchored at the key, so a key without a value costs nothing more.
    let at_key = &text[key_start..];
    rules::VALUE_AFTER_KEY.captures_read(locations, at_key)?;
    let ((start, end), group) = (2..=5).find_map(|group| Some((locations.get(group)?, group)))?;
    let bare = group == 5;
    let value_start = key_start + start;
    let value = if !bare {
        value_start..key_start + end
    } else if rules::is_phrase_key(&key) {
        // `mnemonic: abandon ability able …` runs to the end of the line.
        let end = ends.phrase.end_of(text, key_start + end);
        value_start..value_start + text[value_start..end].trim_end().len()
    } else {
        let end = ends.bare.end_of(text, key_start + end);
        let value = value_start..end;
        if rules::may_hold_grouped_number(&key) {
            extend_digit_groups(text, value)
        } else {
            value
        }
    };
    // A GraphQL variable definition, `($password: String!)`, names a type
    // (unlike a shell or PHP assignment, `$password = "…"`).
    if text[..key_start].ends_with('$') && text[key_end..value.start].contains(':') {
        return None;
    }
    // A YAML list under the key: `secrets:\n  - abc\n  - def`.
    if bare
        && text[key_end..value.start].contains('\n')
        && text[value.start..].starts_with("- ")
        && rules::is_sensitive_key(&key, context)
    {
        let items = yaml_list_items(text, value.start)
            .into_iter()
            .map(|item| KeyValue {
                remembered: item.end,
                span: item,
                key: key.clone(),
                shown: false,
            })
            .collect();
        return Some(Pair::List(items));
    }
    // A label is shown after `: ` under a dotted path, as translation files
    // write UI strings (`auth.login.password: Password`), never after `=` in
    // properties or env files (`spring.datasource.password=Password`), under
    // a bare key (`password: "Password"` may be the password), or under a
    // quoted key, as in JSON inside text, whose other fields are not read.
    let separator = text[key_end..value.start].trim_end_matches(['"', '\'']);
    let label_allowed =
        key.contains('.') && separator.ends_with(": ") && !text[..name_start].ends_with(['"', '\'']);
    let (span, remembered, shown) = secret_span(text, &key, context, value, bare, label_allowed)?;
    Some(Pair::One(KeyValue {
        span,
        key,
        remembered,
        shown,
    }))
}

/// How many `code` keys in one text are read as part of the JSON object
/// around them ([`secret_code_in_json`]), at most: each costs up to two
/// [`MAX_CODE_OBJECT`] stretches of the text, so a text of many `code` keys
/// stays linear.
const MAX_CODE_CHECKS: usize = 256;
/// Longest JSON object around a `code` key that is read.
const MAX_CODE_OBJECT: usize = 1024;

/// The value of a `"code"` key at `key_start` in JSON inside text, when the
/// object around it holds a secret code as a parsed one would
/// ([`super::holds_secret_code`]): a one-time code beside the phone number,
/// email or session it verifies, or an OAuth code beside its redirect URI.
fn secret_code_in_json(text: &str, key_start: usize) -> Option<Range<usize>> {
    if !text[..key_start].ends_with('"') {
        return None;
    }
    // The `{` that opens the object: the first one before the key that is
    // not closed again before it.
    let mut window_start = key_start.saturating_sub(MAX_CODE_OBJECT);
    while !text.is_char_boundary(window_start) {
        window_start += 1;
    }
    let mut depth = 0usize;
    let open = text[window_start..key_start].bytes().rposition(|b| match b {
        b'}' => {
            depth += 1;
            false
        }
        b'{' if depth == 0 => true,
        b'{' => {
            depth -= 1;
            false
        }
        _ => false,
    })? + window_start;
    let mut window_end = (open + MAX_CODE_OBJECT).min(text.len());
    while !text.is_char_boundary(window_end) {
        window_end -= 1;
    }
    let object = &text[open..window_end];
    let mut values = serde_json::Deserializer::from_str(object).into_iter::<Value>();
    let Some(Ok(Value::Object(map))) = values.next() else {
        return None;
    };
    let end = open + values.byte_offset();
    if end <= key_start || !super::holds_secret_code(&map) {
        return None;
    }
    // The value of this key, as the pattern finds it.
    let caps = rules::VALUE_AFTER_KEY.captures(&text[key_start..end])?;
    let value = caps.get(2).or_else(|| caps.get(5))?;
    let mut span = key_start + value.start()..key_start + value.end();
    if caps.get(5).is_some() {
        // A bare number runs to the end of its digits.
        span.end = span.start
            + text[span.start..end]
                .bytes()
                .take_while(u8::is_ascii_digit)
                .count();
    }
    let secret = &text[span.clone()];
    (!secret.is_empty() && !is_masked(secret)).then_some(span)
}

/// The key that ends at `key_end`, and where its name starts. `key`,
/// `secret`, `token` and `phrase` take the word before them when they are
/// not sensitive alone in that place, so `API Key: …`, `"access key": …` and
/// `seed phrase: …` are read as `API_Key`, `access_key` and `seed_phrase`.
fn two_word_key(text: &str, key_start: usize, key_end: usize) -> (String, usize) {
    let word = &text[key_start..key_end];
    let single = || (word.to_string(), key_start);
    let second = ["key", "secret", "token", "phrase"]
        .iter()
        .any(|second| word.eq_ignore_ascii_case(second));
    if !second || rules::is_sensitive_key(word, KeyContext::Data) {
        return single();
    }
    let Some(before) = text[..key_start].strip_suffix(' ') else {
        return single();
    };
    let first_start = before
        .rfind(|c: char| !rules::is_key_char(c))
        .map_or(0, |i| i + before[i..].chars().next().map_or(1, char::len_utf8));
    let first = &before[first_start..];
    if first.is_empty() {
        return single();
    }
    (format!("{first}_{word}"), first_start)
}

/// A grouped number goes on across a single space or dash before another
/// group of up to six digits (`4111 1111 1111 1111`, `2345-6789-0123`), up to
/// 19 digits, a card number's longest.
fn extend_digit_groups(text: &str, value: Range<usize>) -> Range<usize> {
    let digits = |s: &str| s.bytes().filter(u8::is_ascii_digit).count();
    if value.is_empty() || !text[value.clone()].bytes().all(|b| b.is_ascii_digit()) {
        return value;
    }
    let mut end = value.end;
    let mut count = digits(&text[value.clone()]);
    loop {
        let rest = &text[end..];
        let Some(group) = rest.strip_prefix([' ', '-']) else {
            break;
        };
        let len = group.bytes().take_while(u8::is_ascii_digit).count();
        let ends_word = !group[len..].starts_with(|c: char| c.is_ascii_alphanumeric());
        if len == 0 || len > 6 || !ends_word || count + len > 19 {
            break;
        }
        count += len;
        end += 1 + len;
    }
    value.start..end
}

/// The items of a YAML list that starts at `first` (`- abc`), one per line at
/// the same indentation. Each item is a span; the dashes are kept.
fn yaml_list_items(text: &str, first: usize) -> Vec<Range<usize>> {
    let line_start = text[..first].rfind('\n').map_or(0, |i| i + 1);
    let indent = &text[line_start..first];
    let mut items = Vec::new();
    let mut at = line_start;
    while at < text.len() {
        let line_end = text[at..].find('\n').map_or(text.len(), |i| at + i);
        let line = text[at..line_end].trim_end_matches('\r');
        let Some(item) = line.strip_prefix(indent).and_then(|rest| rest.strip_prefix("- ")) else {
            break;
        };
        let item_start = line_end - (text[at..line_end].len() - (indent.len() + 2));
        let trimmed = item.trim();
        if !trimmed.is_empty() && !is_masked(trimmed) {
            let start = item_start + (item.len() - item.trim_start().len());
            items.push(start..start + trimmed.len());
        }
        at = line_end + 1;
    }
    items
}

/// Whether `c` ends a phrase value in text ([`rules::is_phrase_key`]): a line
/// break, a separator or a quote, but not a space.
fn ends_phrase(c: char) -> bool {
    matches!(c, '\n' | '\r' | ',' | '&' | ')' | '}' | '"' | '\'' | '`' | '<')
}

/// Where values end, remembering the last stretch measured: every value that
/// continues inside it ends where it does, so a text such as
/// `password:password:password:…` is measured once, not once per key.
struct ValueEnds {
    ends_value: fn(char) -> bool,
    measured: Option<Range<usize>>,
}

impl ValueEnds {
    fn new(ends_value: fn(char) -> bool) -> Self {
        Self {
            ends_value,
            measured: None,
        }
    }

    /// Where a value whose rest starts at `from` ends.
    fn end_of(&mut self, text: &str, from: usize) -> usize {
        if let Some(measured) = &self.measured {
            if measured.start <= from && from <= measured.end {
                return measured.end;
            }
        }
        let end = text[from..]
            .find(self.ends_value)
            .map_or(text.len(), |i| from + i);
        self.measured = Some(from..end);
        end
    }
}

/// Where the secret of a `key: value` match in free text is, if it has one,
/// where the part of it to remember ends ([`key_value_spans`]), and whether
/// it is a label (where `label_allowed`) or a state, to be shown. `bare`
/// values are unquoted, so they can be prose or a scheme word.
fn secret_span(
    text: &str,
    key: &str,
    context: KeyContext,
    value: Range<usize>,
    bare: bool,
    label_allowed: bool,
) -> Option<(Range<usize>, usize, bool)> {
    let shaped = rules::may_hold_shaped_secret(key) && rules::is_shaped_secret(key, &text[value.clone()]);
    if !shaped && !rules::is_sensitive_key(key, context) {
        return None;
    }
    let mut span = value;
    if bare {
        // A bare value ends at `;` before another pair, as in cookie text
        // `sid=abc; theme=dark` or a connection string `AccountKey=…;EndpointSuffix=…`.
        if let Some(cut) = pair_after_semicolon(&text[span.clone()]) {
            span.end = span.start + cut;
        } else if text[span.clone()].ends_with(';') {
            span.end -= 1;
        }
    }
    if rules::is_authorization_key(key) {
        if let Some(credential) = credential_after_scheme(text, span.clone(), bare) {
            span = credential;
        }
    }
    let secret = &text[span.clone()];
    let ordinary = secret.is_empty()
        || is_masked(secret)
        // Already masked by the URL pass, and followed by punctuation: `token=[redacted]>`.
        || (secret.starts_with(MASK) && !secret[MASK.len()..].contains(char::is_alphanumeric))
        // A GraphQL variable, a template or a format placeholder:
        // `login(password: $password)`, `console.log("password: %s", pw)`.
        || (bare && (secret.starts_with('$') || is_format_placeholder(secret) || reads_as_prose(text, key, span.clone())))
        || (rules::is_counter_key(key) && secret.bytes().all(|b| b.is_ascii_digit()))
        || rules::is_ordinary_value_for(key, secret);
    if ordinary {
        return None;
    }
    // A label in UI strings (`auth.login.password: Password`) or a state
    // (`auth: ok`): found where a secret would be, and shown.
    if (label_allowed && rules::is_label_of(key, secret)) || rules::is_state_value_for(key, secret) {
        return Some((span.clone(), span.end, true));
    }
    // Spaced from its separator (`password: correct horse`, not
    // `password=hunter2 next`), a passphrase may go on over several words;
    // its first word is the part remembered.
    let one_word = span.end;
    if bare && text[..span.start].ends_with([' ', '\t']) && rules::may_hold_passphrase(key) {
        span.end = passphrase_end(text, span.clone());
    }
    Some((span, one_word, false))
}

/// Most words a passphrase after a password-like key runs to in text.
const MAX_PASSPHRASE_WORDS: usize = 8;
/// Longest word of such a passphrase.
const MAX_PASSPHRASE_WORD_LEN: usize = 24;

/// Where a bare value of letters after a password-like key and a space ends
/// when it is a passphrase (`password: correct horse battery staple`): it goes on across
/// single spaces before more words of letters, up to the end of the line or
/// a word that ends otherwise (`hunter2`, `user:`), an ordinary word of a
/// sentence (`secret is wrong`), or [`MAX_PASSPHRASE_WORDS`] words. A value
/// that is not a word of letters (`hunter2 sent`) ends where it did.
fn passphrase_end(text: &str, value: Range<usize>) -> usize {
    let is_word = |word: &str| {
        (1..=MAX_PASSPHRASE_WORD_LEN).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_alphabetic())
    };
    if !is_word(&text[value.clone()]) {
        return value.end;
    }
    let mut end = value.end;
    for _ in 1..MAX_PASSPHRASE_WORDS {
        let Some(rest) = text[end..].strip_prefix(' ') else {
            break;
        };
        let len = rest
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(rest.len());
        let word = &rest[..len];
        // A word glued to anything but the end of the text, white space or
        // punctuation that ends a value is not one of the phrase (`user:`, `bob@x`).
        // Punctuation ends one only before white space or the end of the
        // text: in `session.token=…` the dot joins a key.
        let after = &rest[len..];
        // A word before `:` or `=` is the next key (`password: foo token = x`).
        if after.trim_start_matches([' ', '\t']).starts_with([':', '=']) {
            break;
        }
        let ends_word = after.is_empty()
            || after.starts_with(char::is_whitespace)
            || (after.starts_with(['.', ',', ';', '!', '?', ')', '"', '\''])
                && after[1..].chars().next().is_none_or(char::is_whitespace));
        // An article goes on with the phrase (`Use The Force`); another
        // ordinary word starts a sentence (`swordfish is wrong`).
        let article = ["a", "an", "the"].iter().any(|a| word.eq_ignore_ascii_case(a));
        if !is_word(word) || !ends_word || (rules::is_prose_word(word) && !article) {
            break;
        }
        end += 1 + len;
    }
    end
}

/// A `console.log` format placeholder: `%s`, `%d`, `%i`, `%f`, `%o`, `%O`, `%c`.
pub(super) fn is_format_placeholder(value: &str) -> bool {
    matches!(value, "%s" | "%d" | "%i" | "%f" | "%o" | "%O" | "%c")
}

/// Where a `;` in a bare value starts another `name=` pair, if one does.
fn pair_after_semicolon(value: &str) -> Option<usize> {
    value.match_indices(';').map(|(i, _)| i).find(|&i| {
        let rest = value[i + 1..].trim_start();
        let name_len = rest.find(|c: char| !rules::is_key_char(c)).unwrap_or(rest.len());
        name_len > 0 && rest[name_len..].starts_with('=')
    })
}

/// Whether a bare value is the start of a sentence rather than a secret, as
/// far as its key allows ([`rules::prose_rule`]): an ordinary word
/// (`password: required`), or a small count or short plain word that a
/// sentence goes on after (`session: 3 updates`, `auth: login succeeded`).
fn reads_as_prose(text: &str, key: &str, span: Range<usize>) -> bool {
    let rule = rules::prose_rule(key);
    if rule == ProseRule::Never {
        return false;
    }
    let value = &text[span.clone()];
    if rules::is_prose_word(value) {
        return true;
    }
    // `password: This field is required.`: a word that starts a sentence,
    // after `: `, then the rest of a sentence on the line, which an ordinary
    // word in lowercase other than an article shows (`Use The Force` and
    // `Max Power` may be the passphrase).
    if text[..span.start].ends_with(": ") && rules::is_sentence_start(value) {
        let line = text[span.end..].split(['\n', '\r']).next().unwrap_or_default();
        let sentence = line.split_whitespace().any(|word| {
            let word = word.trim_end_matches(['.', ',', '!', '?', ';', ':']);
            word.bytes().all(|b| b.is_ascii_lowercase())
                && !matches!(word, "a" | "an" | "the" | "it")
                && rules::is_prose_word(word)
        });
        if sentence {
            return true;
        }
    }
    if rule == ProseRule::ProseWordsOnly {
        return false;
    }
    let continues = text[span.end..]
        .strip_prefix(' ')
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_lowercase()));
    let small_count = value.len() <= 3 && value.bytes().all(|b| b.is_ascii_digit());
    // A run of lowercase letters longer than most words is more likely a token.
    let plain_word = value.len() <= 16 && value.bytes().all(|b| b.is_ascii_lowercase());
    continues && (small_count || plain_word)
}

/// In `Authorization: Basic abc` the secret is `abc`, not the scheme. A bare
/// value is the scheme alone, so the credential is the word after it.
fn credential_after_scheme(text: &str, value: Range<usize>, bare: bool) -> Option<Range<usize>> {
    let content = &text[value.clone()];
    if bare {
        if !rules::is_auth_scheme(content) {
            return None;
        }
        let rest = &text[value.end..];
        let gap = rest.len() - rest.trim_start_matches([' ', '\t']).len();
        let length = rest[gap..]
            .find(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '"' | '\''))
            .unwrap_or(rest.len() - gap);
        (gap > 0 && length > 0).then(|| value.end + gap..value.end + gap + length)
    } else {
        let (scheme, credential) = content.split_once(char::is_whitespace)?;
        let credential = credential.trim_start();
        (rules::is_auth_scheme(scheme) && !credential.is_empty())
            .then(|| value.end - credential.len()..value.end)
    }
}

/// `text` with [`ENTITIES`] decoded, and where its bytes came from in
/// `text`, so spans found in the decoded text can be masked in the original.
fn decode_entities(text: &str, entities: &[(&str, char)]) -> (String, EscapeMap) {
    let mut decoded = String::with_capacity(text.len());
    let mut map = EscapeMap::default();
    let mut at = 0;
    let full_width = entities.len() > QUOTE_ENTITIES;
    while let Some(found) = text[at..]
        .find(|c: char| c == '&' || c == '\\' || (full_width && matches!(c, '\u{FF1A}' | '\u{FF1D}')))
    {
        let i = at + found;
        decoded.push_str(&text[at..i]);
        match entities.iter().find(|(entity, _)| text[i..].starts_with(entity)) {
            Some((entity, c)) => {
                map.push(decoded.len(), i, c.len_utf8(), entity.len());
                decoded.push(*c);
                at = i + entity.len();
            }
            None => {
                // `&` or `\`, one byte.
                decoded.push_str(&text[i..i + 1]);
                at = i + 1;
            }
        }
    }
    decoded.push_str(&text[at..]);
    (decoded, map)
}

/// Where `out` masks `original`: `out` is `original` with ranges of it
/// replaced by [`MASK`], and these are the ranges, in order (empty where a
/// mask was put between two characters). `None` if `out` is not such a text.
/// Text kept between two masks is matched where it first occurs.
pub(super) fn masked_ranges(original: &str, out: &str) -> Option<Vec<Range<usize>>> {
    let mut pieces = out.split(MASK);
    let first = pieces.next().unwrap_or_default();
    if !original.starts_with(first) {
        return None;
    }
    let mut at = first.len();
    let mut ranges = Vec::new();
    let mut pieces = pieces.peekable();
    while let Some(piece) = pieces.next() {
        let end = if pieces.peek().is_none() {
            // The last piece ends the text.
            let end = original.len().checked_sub(piece.len())?;
            (end >= at && original.ends_with(piece)).then_some(end)?
        } else {
            at + original[at..].find(piece)?
        };
        ranges.push(at..end);
        at = end + piece.len();
    }
    // Without a mask, `out` must be `original` itself.
    (!ranges.is_empty() || out == original).then_some(ranges)
}

/// `base` (`original` with masks in it) with `extra` ranges of `original`
/// masked too: the result shows nothing either hides. Ranges that overlap
/// become one mask. `base` itself when `extra` adds nothing, and `None` if
/// `base` is not `original` with ranges masked.
pub(super) fn with_masks(original: &str, base: &str, extra: Vec<Range<usize>>) -> Option<String> {
    let mut ranges = masked_ranges(original, base)?;
    let covered = |range: &Range<usize>| {
        if range.start == range.end {
            return true;
        }
        let k = ranges.partition_point(|r| r.end < range.end);
        k < ranges.len() && ranges[k].start <= range.start
    };
    if extra.iter().all(covered) {
        return Some(base.to_string());
    }
    ranges.extend(extra);
    ranges.sort_by_key(|range| (range.start, range.end));
    ranges.dedup();
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            // Overlapping, or an empty range inside or at the edge of another.
            Some(last)
                if range.start < last.end
                    || (range.start == range.end && range.start <= last.end)
                    || (last.start == last.end && last.start == range.start) =>
            {
                last.end = last.end.max(range.end);
            }
            _ => merged.push(range),
        }
    }
    let mut out = String::with_capacity(original.len());
    let mut at = 0;
    for range in merged {
        out.push_str(&original[at..range.start]);
        out.push_str(MASK);
        at = range.end;
    }
    out.push_str(&original[at..]);
    // Text kept between masks may occur more than once, and then be matched
    // in the wrong place: what comes out must show nothing `base` hides.
    shows_no_more(&out, base).then_some(out)
}

/// Whether `masked` shows nothing `other` does not: every piece of it
/// between masks is found in `other`, in order, and not across a mask of
/// `other`.
fn shows_no_more(masked: &str, other: &str) -> bool {
    let mut at = 0;
    masked.split(MASK).filter(|piece| !piece.is_empty()).all(|piece| {
        loop {
            let Some(i) = other[at..].find(piece) else {
                break false;
            };
            let (start, end) = (at + i, at + i + piece.len());
            if !in_a_mask(other, start) && !in_a_mask(other, end) {
                at = end;
                break true;
            }
            // Found across a mask: look again from the next character.
            at = start + piece.chars().next().map_or(1, char::len_utf8);
        }
    })
}

/// Whether a mask in `text` holds the place between bytes `at - 1` and
/// `at` (a mask begun before `at` and ending after it).
fn in_a_mask(text: &str, at: usize) -> bool {
    let bytes = text.as_bytes();
    let from = at.saturating_sub(MASK.len() - 1);
    let to = (at + MASK.len() - 1).min(bytes.len());
    bytes[from..to]
        .windows(MASK.len())
        .enumerate()
        .any(|(i, window)| window == MASK.as_bytes() && from + i < at && at < from + i + MASK.len())
}

/// `original` with every range that `a` or `b` masks in it masked; `None`
/// if either is not `original` with ranges masked.
#[cfg(test)]
pub(super) fn union_of_masks(original: &str, a: &str, b: &str) -> Option<String> {
    with_masks(original, a, masked_ranges(original, b)?)
}

/// Where the mask starts that `at` falls inside, if it does (`at` is after
/// `[red` in `…[redacted]…`).
fn mask_start_cut_at(text: &str, at: usize) -> Option<usize> {
    (1..MASK.len()).find_map(|len| {
        (text[..at].ends_with(&MASK[..len]) && text[at..].starts_with(&MASK[len..])).then(|| at - len)
    })
}

/// `text` with the ranges given a new text replaced by it, in order, or
/// `None` if none comes out different.
fn splice(text: &str, changes: Vec<(Range<usize>, String)>) -> Option<String> {
    let mut changes = changes
        .into_iter()
        .filter(|(range, new)| *new != text[range.clone()])
        .peekable();
    changes.peek()?;
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (range, new) in changes {
        out.push_str(&text[at..range.start]);
        out.push_str(&new);
        at = range.end;
    }
    out.push_str(&text[at..]);
    Some(out)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// The one search for entity separators finds what a search per
    /// separator finds.
    #[test]
    fn written_separators_are_found_in_one_search() {
        let pieces = [
            "&#58;", "&#x3A;", "&#x3a;", "&colon;", "&COLON;", "&#61;", "&#x3D;", "&equals;", "&#5", "&",
            "\u{FF1A}", "\u{FF1D}", "\u{FF1B}", "x", " ", "日本", "#/", "#!/",
        ];
        let mut checked = 0;
        for a in pieces {
            for b in pieces {
                for c in pieces {
                    let text = format!("{a}{b}{c}");
                    assert_eq!(
                        has_written_separator(&text),
                        WRITTEN_SEPARATORS
                            .iter()
                            .any(|separator| text.contains(separator)),
                        "{text:?}"
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked > 5_000);
    }

    // ---- review #37 round 3: adversarial checks (scratch only) ----

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn digits(&mut self, n: usize) -> String {
            (0..n)
                .map(|_| char::from(b'0' + (self.next() % 10) as u8))
                .collect()
        }
    }

    #[test]
    #[ignore = "a report: the review's card shapes"]
    fn adv3_card_shapes() {
        let mut r = Redactor::new();
        for text in [
            "4111-1111 1111-1111",
            "3782 822463 10005",
            "3782-822463-10005",
            "4111\n1111\n1111\n1111",
            "4111\t1111\t1111\t1111",
            "4111  1111  1111  1111",
            "4111\u{a0}1111\u{a0}1111\u{a0}1111",
            "4111\u{2009}1111\u{2009}1111\u{2009}1111",
            "4111\u{202f}1111\u{202f}1111\u{202f}1111",
            "4111.1111.1111.1111",
            "4111/1111/1111/1111",
            "4111+1111+1111+1111",
            "n=4111%201111%201111%201111",
            "n=4111+1111+1111+1111&x=1",
            "https://shop.example/pay?n=4111111111111111&x=1",
            "https://shop.example/cards/4111111111111111/charge",
            r#"{"n":"4111 1111 1111 1111"}"#,
            r#"{"n":4111111111111111}"#,
            "４１１１１１１１１１１１１１１１",
            "4111 1111 1111 111",
            "41111111 11111111",
            "4 1 1 1 1 1 1 1 1 1 1 1 1 1 1 1",
            "6011 0009 9013 9424",
            "3530 1113 3330 0000",
            "5555 5555 5555 4444 and 5105 1051 0510 5100",
        ] {
            let out = r.redact_text(text);
            println!(
                "ADV3 card {:?} -> {:?} {}",
                text,
                out,
                if out.contains(MASK) { "MASKED" } else { "SHOWN" }
            );
        }
    }

    fn rate(label: &str, n: usize, mut make: impl FnMut(&mut Rng) -> String) {
        let mut rng = Rng(0x9E3779B97F4A7C15);
        let mut r = Redactor::new();
        let mut hit = 0;
        let mut sample = None;
        for _ in 0..n {
            let s = make(&mut rng);
            if card_spans(&s).is_empty() {
                continue;
            }
            hit += 1;
            if sample.is_none() {
                sample = Some((s.clone(), r.redact_text(&s)));
            }
        }
        println!(
            "ADV3 FP {label}: {hit}/{n} = {:.1}% e.g. {sample:?}",
            100.0 * hit as f64 / n as f64
        );
    }

    #[test]
    #[ignore = "a report: false positives of the card pass"]
    fn adv3_false_positive_rates() {
        let n = 20_000;
        rate("IN mobile +91 98xxx xxxxx", n, |g| {
            format!("+91 9{} {}", g.digits(4), g.digits(5))
        });
        rate("two IN mobiles joined by a space", n, |g| {
            format!(
                "9{} {} 9{} {}",
                g.digits(4),
                g.digits(5),
                g.digits(4),
                g.digits(5)
            )
        });
        rate("US phone 415 555 2671", n, |g| {
            format!("+1 {} {} {}", g.digits(3), g.digits(3), g.digits(4))
        });
        rate("two US phones dash, space", n, |g| {
            format!(
                "{}-{}-{} {}-{}-{}",
                g.digits(3),
                g.digits(3),
                g.digits(4),
                g.digits(3),
                g.digits(3),
                g.digits(4)
            )
        });
        rate("ISO date time", n, |g| {
            format!(
                "2026-{:02}-{:02} {:02}:{:02}:{:02}",
                g.next() % 12 + 1,
                g.next() % 28 + 1,
                g.next() % 24,
                g.next() % 60,
                g.next() % 60
            )
        });
        rate("date range", n, |g| {
            format!(
                "2026-{:02}-{:02} 2027-{:02}-{:02}",
                g.next() % 12 + 1,
                g.next() % 28 + 1,
                g.next() % 12 + 1,
                g.next() % 28 + 1
            )
        });
        rate("version string", n, |g| {
            format!(
                "v{}.{}.{} build {}",
                g.next() % 30,
                g.next() % 50,
                g.next() % 200,
                g.digits(6)
            )
        });
        rate("Amazon.in order 40x-7-7", n, |g| {
            format!("order 40{}-{}-{}", g.next() % 8 + 2, g.digits(7), g.digits(7))
        });
        rate("Amazon.com order 11x-7-7", n, |g| {
            format!("order 11{}-{}-{}", g.next() % 4 + 1, g.digits(7), g.digits(7))
        });
        rate("16-digit order id 4xxx", n, |g| {
            format!("order 4{}", g.digits(15))
        });
        rate("EAN-13 400-440 (DE)", n, |g| {
            format!("gtin {}{}", 400 + g.next() % 41, g.digits(10))
        });
        rate("IMEI 35xxxxxxxxxxxxx (Luhn)", n, |g| {
            let body = format!("35{}", g.digits(12));
            let mut s = 0;
            for (i, c) in body.bytes().rev().enumerate() {
                let mut d = (c - b'0') as u32;
                if i % 2 == 0 {
                    d *= 2;
                    if d > 9 {
                        d -= 9;
                    }
                }
                s += d;
            }
            format!("IMEI {body}{}", (10 - s % 10) % 10)
        });
        rate("USPS tracking 9400 grouped by 4", n, |g| {
            format!(
                "9400 1{} {} {} {} {}",
                g.digits(3),
                g.digits(4),
                g.digits(4),
                g.digits(4),
                g.digits(2)
            )
        });
        rate("8 two-digit numbers", n, |g| {
            (0..8)
                .map(|_| format!("{:02}", g.next() % 100))
                .collect::<Vec<_>>()
                .join(" ")
        });
        rate("Instagram id 31xxxxxxxxxxxxxxxxx in URL", n, |g| {
            format!("https://www.instagram.com/p/x?id=31{}", g.digits(17))
        });
        rate("hex sha256", n, |g| {
            (0..64)
                .map(|_| char::from(b"0123456789abcdef"[(g.next() % 16) as usize]))
                .collect()
        });
        rate("uuid", n, |g| {
            let h: String = (0..32)
                .map(|_| char::from(b"0123456789abcdef"[(g.next() % 16) as usize]))
                .collect();
            format!(
                "{}-{}-{}-{}-{}",
                &h[0..8],
                &h[8..12],
                &h[12..16],
                &h[16..20],
                &h[20..32]
            )
        });
        rate("ms timestamp + 3-digit status", n, |g| {
            format!(
                "{} 200 {}",
                1_766_568_600_000u64 + g.next() % 10_000_000,
                g.digits(3)
            )
        });
        rate("IN bank account 12 digits + IFSC", n, |g| {
            format!("acct {} ifsc HDFC0{}", g.digits(12), g.digits(6))
        });
    }

    #[test]
    #[ignore = "measurement"]
    fn adv3_card_pass_pathological() {
        use std::time::Instant;
        let bodies = [
            ("single digits joined by spaces", "4 ".repeat(2_000_000)),
            ("two-digit groups", "41 ".repeat(1_400_000)),
            ("four-digit groups", "4111 ".repeat(800_000)),
            ("dash joined 1-digit", "4-".repeat(2_000_000)),
            ("digits only 4MB", "4".repeat(4_000_000)),
            ("digits with letters every 13", "4111111111111a".repeat(300_000)),
        ];
        for (label, body) in &bodies {
            let mut r = Redactor::new();
            let t = Instant::now();
            let n = r.card_numbers_masked(body).map_or(0, |s| s.len());
            let card = t.elapsed().as_secs_f64();
            let t = Instant::now();
            let m = r.redact_text(body).len();
            let full = t.elapsed().as_secs_f64();
            let mb = body.len() as f64 / 1e6;
            println!(
                "ADV3 PERF {label}: {mb:.1} MB card pass {:.1} MB/s, text pass {:.1} MB/s [{n} {m}]",
                mb / card,
                mb / full
            );
        }
    }

    #[test]
    #[ignore = "a measurement: cargo test --release -- --ignored perf_text_pass --nocapture"]
    fn perf_text_pass() {
        use std::time::Instant;
        let mut log = String::new();
        let mut i: u64 = 0;
        while log.len() < 4 << 20 {
            i += 1;
            log.push_str(&format!("[{}] GET /api/items/{} 200 in {}ms user=user{} order 40212345{:08} total=₹{}.00 note: résumé ok\n", 1766568600000u64 + i, i * 7919, i % 300, i % 97, i, i % 10000));
        }
        let mut json = String::from("[");
        for k in 0..40_000u64 {
            json.push_str(&format!(
                "{{\"id\":{},\"sku\":\"SKU-{}\",\"price\":{}.5,\"desc\":\"Lorem ipsum dolor sit amet\"}},",
                4_000_000_000_000u64 + k,
                k,
                k
            ));
        }
        json.push_str("{}]");
        let bodies = [
            ("log 4MB with digits + utf8", log.clone()),
            ("ascii log 4MB", log.replace('₹', "Rs").replace('é', "e")),
            ("json 4MB array", json),
            (
                "prose 4.5MB",
                "The quick brown fox jumps over the lazy dog. ".repeat(100_000),
            ),
        ];
        for (label, body) in &bodies {
            let mut r = Redactor::new();
            let warm: String = body.chars().take(1000).collect();
            let _ = r.redact_text(&warm);
            let t = Instant::now();
            let mut total = 0;
            for _ in 0..3 {
                total += r.redact_text(body).len();
            }
            let full = t.elapsed().as_secs_f64() / 3.0;
            let t = Instant::now();
            let mut c = 0;
            for _ in 0..3 {
                c += r.card_numbers_masked(body).map_or(0, |s| s.len());
            }
            let card = t.elapsed().as_secs_f64() / 3.0;
            let mb = body.len() as f64 / 1e6;
            println!(
                "PERF {label}: {mb:.1} MB, text pass {:.1} MB/s ({:.0} ms), card pass alone {:.1} MB/s ({:.0} ms, {:.0}% of pass) [{total} {c}]",
                mb / full,
                full * 1e3,
                mb / card,
                card * 1e3,
                100.0 * card / full
            );
        }
    }

    #[test]
    fn card_numbers_on_their_own_are_masked_and_other_digits_kept() {
        let mut r = Redactor::new();
        for card in [
            "4111 1111 1111 1111",
            "4242424242424242",
            "5555-5555-5555-4444",
            "378282246310005",
            "6011111111111117",
        ] {
            let out = r.redact_text(&format!("paid with {card} today"));
            assert_eq!(out, format!("paid with {MASK} today"), "{card}");
        }
        for (text, kept_part) in [
            ("4111 1111 1111 1111 12/27", " 12/27"),
            ("4111111111111111 123", " 123"),
            ("card 4111 1111 1111 1111 12 27 123", "card "),
            ("qty 2 4111 1111 1111 1111", "qty "),
            ("卡号4111111111111111", "卡号"),
            ("nº4111111111111111", "nº"),
            ("card_4111111111111111", "card_"),
            ("3782 822463 10005", ""),
            ("4111\n1111\n1111\n1111", ""),
            ("4111\t1111\t1111\t1111", ""),
            ("4111  1111  1111  1111", ""),
            ("4111\u{a0}1111\u{a0}1111\u{a0}1111", ""),
            ("4111\u{202f}1111\u{202f}1111\u{202f}1111", ""),
            ("4111.1111.1111.1111", ""),
            ("4111/1111/1111/1111", ""),
            ("n=4111+1111+1111+1111&x=1", "&x=1"),
            ("n=4111%201111%201111%201111", "n="),
            (r#"{"note":"paid 4111111111111111"}"#, "paid "),
        ] {
            let out = r.redact_text(text);
            assert!(!out.contains("4111") && !out.contains("3782"), "{text} -> {out}");
            assert!(out.contains(MASK) && out.contains(kept_part), "{text} -> {out}");
        }
        for kept in [
            // A millisecond timestamp, a phone number, an order id that fails Luhn.
            "at 1766568600123 ms",
            "+91 98765 43210",
            "order 4111111111111112",
            "build 20261225143000",
            "+1 415 555 2671",
            "1766568600123456",
            "order 402-1234567-1234567",
        ] {
            assert_eq!(r.redact_text(kept), kept);
        }
    }

    /// Texts built from pieces of every token shape, separators, escapes and
    /// random characters, short and long, for differential tests.
    pub(crate) fn shape_texts(count: usize) -> Vec<String> {
        const PIECES: &[&str] = &[
            "Bearer ",
            "bearer%20",
            "Basic ",
            "Token+",
            "Bot ",
            "eyJhbGciOiJIUzI1NiJ9",
            ".eyJzdWIiOiIxIn0",
            ".sig_abcdEFGH12",
            "sk-proj-",
            "sk-ant-",
            "sk_live_",
            "pk_test_",
            "whsec_",
            "ghp_",
            "github_pat_",
            "xoxb-",
            "xapp-",
            "glpat-",
            "npm_",
            "SG.",
            "hf_",
            "shpat_",
            "GOCSPX-",
            "sbp_",
            "ya29.",
            "tk.eyJ",
            "MTIzNDU2Nzg5MDEyMzQ1Njc4",
            ".GhIjKl.",
            "EAA",
            "AKIA",
            "ASIA",
            "AIza",
            "123456789:AA",
            "base64url.bearer.authorization.k8s.io.",
            "-----BEGIN RSA PRIVATE KEY-----",
            "-----END RSA PRIVATE KEY-----",
            "\\n",
            "auth_token=",
            "Auth-Token: ",
            "curl -u ",
            "mysql -p",
            "mysqldump x -p",
            "otp is ",
            "OTP: ",
            "verification code ",
            "UPI PIN ",
            "aadhaar no ",
            "PAN ",
            "ABCDE1234F",
            "1234 5678 9012",
            "482913",
            "%22",
            "%7B",
            "\\u0022",
            "\"",
            "'",
            ":",
            "=",
            " ",
            "\n",
            "/",
            "?",
            "&",
            "#",
            "@",
            "é",
            "日本",
            "[redacted]",
            "0123456789abcdef0123456789abcdef",
            "Abc123xyz789QRS456tuv",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "https://x.test/p?q=1",
        ];
        const CHARS: &[u8] = b"abcXYZ0189_-.+/=:% ";
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as usize
        };
        (0..count)
            .map(|i| {
                let target = match i % 10 {
                    0 => 300 + next() % 400,
                    _ => next() % 120,
                };
                let mut text = String::new();
                while text.len() < target {
                    if next() % 3 == 0 {
                        for _ in 0..1 + next() % 40 {
                            text.push(CHARS[next() % CHARS.len()] as char);
                        }
                    } else {
                        text.push_str(PIECES[next() % PIECES.len()]);
                    }
                }
                text
            })
            .collect()
    }

    /// The token shapes as they ran before the combined check: every shape,
    /// on what the shapes before it left.
    fn token_shapes_one_by_one(r: &mut Redactor, text: &str) -> String {
        let mut out = text.to_string();
        for shape in rules::TOKEN_SHAPES.iter() {
            let secrets: Vec<Range<usize>> = shape
                .secrets(&out)
                .into_iter()
                .filter(|span| {
                    let secret = &out[span.clone()];
                    secret != MASK
                        && (!shape.needs_token_like_value || rules::is_credential_after_scheme(secret))
                })
                .collect();
            let mut masked = String::with_capacity(out.len());
            let mut last = 0;
            for span in secrets {
                masked.push_str(&out[last..span.start]);
                masked.push_str(&r.mask(&out[span.clone()]));
                last = span.end;
            }
            masked.push_str(&out[last..]);
            out = masked;
        }
        out
    }

    #[test]
    fn token_shapes_mask_as_they_did_one_by_one() {
        let (mut fast, mut slow) = (Redactor::new(), Redactor::new());
        let mut masked = 0;
        for text in shape_texts(4_000) {
            let expected = token_shapes_one_by_one(&mut slow, &text);
            let got = fast.token_shapes_masked(&text);
            assert_eq!(got.as_deref().unwrap_or(&text), expected, "{text:?}");
            assert_eq!(got.is_some(), expected != text, "{text:?}");
            masked += usize::from(got.is_some());
            assert_eq!(fast.count(), slow.count(), "{text:?}");
        }
        assert!(masked > 200, "the texts hold tokens: {masked}");
    }

    /// The text pipeline with every pass run, as before passes were skipped
    /// by the bytes a text holds.
    fn redact_text_every_pass(r: &mut Redactor, text: &str, kind: TextKind) -> String {
        if let Some(out) = r.redact_text_as_json(text) {
            return out.unwrap_or_else(|| text.to_string());
        }
        let every_pass = |r: &mut Redactor, text: &str| {
            let mut out = text.to_string();
            out = r.redact_cookie_text(&out, kind).unwrap_or(out);
            out = r.redact_urls_in_text(&out).unwrap_or(out);
            out = r.token_shapes_masked(&out).unwrap_or(out);
            out = r.card_numbers_masked(&out).unwrap_or(out);
            out = r.mask_encoded_json(&out).unwrap_or(out);
            out = r.mask_xml_elements(&out).unwrap_or(out);
            out = r.mask_key_values(&out).unwrap_or(out);
            (out != text).then_some(out)
        };
        r.around_memory(text, every_pass)
            .unwrap_or_else(|| text.to_string())
    }

    #[test]
    fn what_a_text_shows_is_read_between_its_masks() {
        assert!(shows_no_more("a [redacted] b", "a [redacted] b [redacted]"));
        assert!(shows_no_more("[redacted] b", "a [redacted] b"));
        assert!(!shows_no_more("a b", "a [redacted] b"));
        // A piece found only across a mask of the other text is shown by it.
        assert!(!shows_no_more("acted] x", "[redacted] x"));
        assert!(!shows_no_more("b a", "a [redacted] b"));
        // Or inside one, or from its start.
        assert!(!shows_no_more("x redacted y", "x [redacted] y"));
        assert!(!shows_no_more("[redac", "x [redacted] y"));
        // Found again after a place across a mask.
        assert!(shows_no_more("ed] ab", "[redacted] ab ed] ab"));
    }

    #[test]
    fn a_relative_url_does_not_cut_a_mask() {
        // The absolute-URL pass masks `auth`'s value; the relative-URL
        // pattern, which stops before `]`, read `/s://?auth=[redacted` and
        // masked that again, leaving a `]` behind, and remembered the cut
        // mask as a value.
        for (text, expected) in [
            ("/s://?auth=: x", "/s://?auth=[redacted] x"),
            ("x /s://?auth=: x", "x /s://?auth=[redacted] x"),
            ("/a?auth=: x", "/a?auth=[redacted] x"),
        ] {
            let mut r = Redactor::new();
            assert_eq!(r.redact_text(text), expected);
            // Nothing of the mask was remembered.
            assert_eq!(r.redact_text("[redacted"), "[redacted");
        }
    }

    #[test]
    fn skipped_passes_change_nothing() {
        const PIECES: &[&str] = &[
            "password=hunter22",
            "token: abc123def456ghi",
            "Cookie: sid=abcdef123456; theme=dark",
            "sid=s3cr3tv4lu3x; _ga=GA1.2",
            "https://x.test/cb?code=abc123&state=1",
            "/reset/Qm9iMTIzNDU2Nzg5",
            "<password>hunter22</password>",
            "eyJwYXNzd29yZCI6Imh1bnRlcjIyIn0",
            "%7B%22password%22%3A%22hunter22%22%7D",
            "{\"otp\": \"482913\"}",
            "&quot;secret&quot;:&quot;abc123def&quot;",
            "Bearer abcdefgh12345678",
            "a",
            "1",
            " ",
            ";",
            ":",
            "=",
            "/",
            "<",
            "%",
            "e",
            "y",
            "J",
            "W",
            "3",
            "\n",
            "é",
        ];
        let mut texts = shape_texts(2_000);
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..2_000 {
            let mut text = String::new();
            for _ in 0..1 + seed % 6 {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                text.push_str(PIECES[(seed >> 33) as usize % PIECES.len()]);
            }
            texts.push(text);
        }
        let (mut fast, mut slow) = (Redactor::new(), Redactor::new());
        for text in &texts {
            for kind in [TextKind::Free, TextKind::HeaderValue] {
                let expected = redact_text_every_pass(&mut slow, text, kind);
                assert_eq!(fast.redact_text_as(text, kind), expected, "{text:?}");
                assert_eq!(fast.count(), slow.count(), "{text:?}");
            }
        }
    }

    #[test]
    fn cookie_lines_in_any_case() {
        for line in [
            "Cookie: sid=abc123def456",
            "cookie: sid=abc123def456",
            "COOKIE: sid=abc123def456",
            "CoOkIe: sid=abc123def456",
            "cOOKIE: sid=abc123def456",
            "Set-CooKie: sid=abc123def456; Path=/",
            "request headers:\n  coOKie: sid=abc123def456",
        ] {
            let out = Redactor::new().redact_text(line);
            assert!(!out.contains("abc123def456"), "{line:?} -> {out:?}");
            assert!(out.contains("sid=[redacted]"), "{line:?} -> {out:?}");
        }
        let prose = "the cookie: crumbs everywhere";
        assert!(Redactor::new().redact_text(prose).contains("crumbs"));
    }

    #[test]
    fn entities_map_back_to_the_original() {
        let (decoded, offsets) = decode_entities("a&quot;é&amp;b", &ENTITIES);
        assert_eq!(decoded, "a\"é&b");
        // Each character of the decoded text, and its end.
        let starts: Vec<usize> = [0, 1, 2, 4, 5, 6].iter().map(|&at| offsets.source(at)).collect();
        assert_eq!(starts, [0, 1, 7, 9, 14, 15]);
    }

    fn redact(text: &str) -> String {
        Redactor::new().redact_text(text)
    }

    #[test]
    fn json_text_is_redacted_as_json() {
        assert_eq!(
            redact(
                r#"{"session":{"id":"s3ss-abc-123","user":"sam"},"auth":{"pw":"hunter2"},"theme":"dark"}"#
            ),
            r#"{"session":{"id":"[redacted]","user":"[redacted]"},"auth":{"pw":"[redacted]"},"theme":"dark"}"#
        );
        assert_eq!(
            redact(r#"{"cardNumber":"4111111111111111","ssn":"123-45-6789","mfa":"123456","id":7}"#),
            r#"{"cardNumber":"[redacted]","ssn":"[redacted]","mfa":"[redacted]","id":7}"#
        );
        assert_eq!(
            redact(r#"[["email","a@b.c"],["password","hunter2"]]"#),
            r#"[["email","a@b.c"],["password","[redacted]"]]"#
        );
        // Escaped once and twice (persisted stores).
        assert_eq!(
            redact(r#"{"user":"{\"accessToken\":\"abc123def\",\"name\":\"sam\"}"}"#),
            r#"{"user":"{\"accessToken\":\"[redacted]\",\"name\":\"sam\"}"}"#
        );
        assert_eq!(
            redact(r#"{"auth":"{\\\"token\\\":\\\"abc123def\\\"}"}"#),
            r#"{"auth":"[redacted]"}"#
        );
        // Escaped JSON that is not a whole text, escaped twice.
        assert_eq!(
            redact(r#"stored {\\\"token\\\":\\\"abc123def\\\",\\\"n\\\":1}"#),
            r#"stored {\\\"token\\\":\\\"[redacted]\\\",\\\"n\\\":1}"#
        );
        // Nothing to mask: kept as written, spacing included.
        let plain = "{ \"theme\": \"dark\", \"n\": 1.50 }";
        assert_eq!(redact(plain), plain);
    }

    #[test]
    fn key_values_with_any_key_and_other_separators() {
        assert_eq!(
            redact(r#"{"password"=>"hunter2", "token"=>"abc123", "name"=>"sam"}"#),
            r#"{"password"=>"[redacted]", "token"=>"[redacted]", "name"=>"sam"}"#
        );
        // A key the old keyword list missed, inside text that is not JSON.
        assert_eq!(
            redact(r#"payload {"cardNumber":"4111 1111 1111 1111","ssn":"123-45-6789","pw":"x9"} sent"#),
            r#"payload {"cardNumber":"[redacted]","ssn":"[redacted]","pw":"[redacted]"} sent"#
        );
        // `{` after a sensitive key opens an object; it is not the value.
        assert_eq!(
            redact(r#"state {"session":{"user":"sam"} ok"#),
            r#"state {"session":{"user":"sam"} ok"#
        );
        // An escaped quote inside a value does not end it.
        assert_eq!(
            redact(r#"login(password: "ab\"cd1234", next: 1)"#),
            r#"login(password: "[redacted]", next: 1)"#
        );
        // A non-secret key whose value holds the next key.
        assert_eq!(redact("Error: token: abc123def"), "Error: token: [redacted]");
    }

    #[test]
    fn relative_urls_in_text() {
        assert_eq!(
            redact("Navigated to /auth/callback?code=4%2F0AX4XfWhabc123&state=xyz"),
            "Navigated to /auth/callback?code=[redacted]&state=xyz"
        );
        assert_eq!(
            redact("Error: bad state for /cb?code=abc123xyz&state=x"),
            "Error: bad state for /cb?code=[redacted]&state=x"
        );
        // `code` outside a query is an ordinary word.
        assert_eq!(redact("exit code: 137"), "exit code: 137");
    }

    #[test]
    fn connection_strings() {
        assert_eq!(
            redact(
                "DefaultEndpointsProtocol=https;AccountName=acct;AccountKey=Eby8vdM02x/K1SZ==;EndpointSuffix=core.windows.net"
            ),
            "DefaultEndpointsProtocol=https;AccountName=acct;AccountKey=[redacted];EndpointSuffix=core.windows.net"
        );
        assert_eq!(
            redact(
                "upload s3://AKIAIOSFODNN7EXAMPLE:wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY@bucket/key done"
            ),
            "upload s3://[redacted]:[redacted]@bucket/key done"
        );
    }

    #[test]
    fn cookie_strings_in_text() {
        assert_eq!(
            redact("li_at=AQEDARabc; JSESSIONID=\"ajax:123\"; theme=dark"),
            "li_at=[redacted]; JSESSIONID=[redacted]; theme=[redacted]"
        );
        assert_eq!(
            redact(
                "GET / HTTP/1.1\nCookie: sid=abc; lang=en\nSet-Cookie: token=xyz; Path=/; HttpOnly\nAccept: */*"
            ),
            "GET / HTTP/1.1\nCookie: sid=[redacted]; lang=[redacted]\nSet-Cookie: token=[redacted]; Path=/; HttpOnly\nAccept: */*"
        );
        // Text that only mentions a cookie keeps ordinary values readable.
        assert_eq!(
            redact("document.cookie: _myapp_session=abcDEF123; theme=dark"),
            "document.cookie: _myapp_session=[redacted]; theme=dark"
        );
    }

    #[test]
    fn xml_and_html_escaped_json() {
        assert_eq!(
            redact(
                "<login><username>sam</username><password> hunter2 </password><wsse:Password Type=\"t\">pw</wsse:Password><code>x = 1</code></login>"
            ),
            "<login><username>sam</username><password> [redacted] </password><wsse:Password Type=\"t\">[redacted]</wsse:Password><code>x = 1</code></login>"
        );
        assert_eq!(
            redact("<auth><token><![CDATA[abc<123>]]></token><note>x</note></auth>"),
            "<auth><token><![CDATA[[redacted]]]></token><note>x</note></auth>"
        );
        assert_eq!(
            redact(
                r#"<div data-props="{&quot;csrf_token&quot;:&quot;abc123XYZ&quot;,&quot;password&quot;:&quot;a&amp;b&quot;,&quot;theme&quot;:&quot;dark&quot;}">"#
            ),
            r#"<div data-props="{&quot;csrf_token&quot;:&quot;[redacted]&quot;,&quot;password&quot;:&quot;[redacted]&quot;,&quot;theme&quot;:&quot;dark&quot;}">"#
        );
    }

    #[test]
    fn tokens_after_escapes() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJlLXNpZw";
        assert_eq!(
            redact(&format!("state=%7B%22t%22%3A%22{jwt}%22%7D")),
            "state=%7B%22t%22%3A%22[redacted]%22%7D"
        );
        assert_eq!(redact("x%3Dsk_live_abcdefghij1234567890"), "x%3D[redacted]");
        assert_eq!(
            redact("Authorization%3A%20Bearer%20abcdef123456ghi"),
            "Authorization%3A%20Bearer%20[redacted]"
        );
        assert_eq!(
            redact(&format!(r#"{{\u0022t\u0022:\u0022{jwt}\u0022}}"#)),
            r#"{\u0022t\u0022:\u0022[redacted]\u0022}"#
        );
        // Inside a longer word it is not a token.
        assert_eq!(redact(&format!("x{jwt}")), format!("x{jwt}"));
    }

    #[test]
    fn more_token_shapes() {
        for secret in [
            "EAAGm0PX4ZCpsBAKZCZBabc123def456ghi789jkl",
            "GOCSPX-AbCdEfGhIjKlMnOpQrStUvWxYz12",
            "whsec_AbCdEfGhIjKlMnOpQrStUvWxYz123456",
            "sbp_0123456789abcdef0123456789abcdef01234567",
            "123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw",
        ] {
            assert_eq!(
                redact(&format!("key {secret} ok")),
                "key [redacted] ok",
                "{secret}"
            );
        }
        assert_eq!(
            redact("https://api.telegram.org/bot123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw/sendMessage"),
            "https://api.telegram.org/bot[redacted]/sendMessage"
        );
        // Base64 runs that only start like a Facebook token.
        assert_eq!(
            redact("data /EAAAAAAAAAAAAAAAAAAAAAAAAAAA/"),
            "data /EAAAAAAAAAAAAAAAAAAAAAAAAAAA/"
        );
    }

    #[test]
    fn prose_and_counts_after_a_key() {
        for text in [
            "auth: login succeeded for sam@example.com in 120ms",
            "[HMR] connected. session: 3 updates",
            "What does `password: required` mean?",
            "otp: not received? resend",
            ":root{--secret-color:#f00}",
        ] {
            assert_eq!(redact(text), text);
        }
        // A password can be a word, even mid-sentence; a PIN, a one-time code
        // or a card security code is never a count, whatever follows it.
        assert_eq!(redact("password: sunshine is set"), "password: [redacted] is set");
        for (text, masked) in [
            ("pin: 4321 entered", "pin: [redacted] entered"),
            ("pin: 3 items", "pin: [redacted] items"),
            ("pin: 123 is set", "pin: [redacted] is set"),
            ("otp: 482 sent", "otp: [redacted] sent"),
            ("cvv: 123 entered by user", "cvv: [redacted] entered by user"),
            ("card cvc: 737 accepted", "card cvc: [redacted] accepted"),
            ("cvv=123 ok", "cvv=[redacted] ok"),
            ("csc: 123 was valid", "csc: [redacted] was valid"),
            ("password: 123 is set", "password: [redacted] is set"),
            ("otp1: 4 otp2: 8", "otp1: [redacted] otp2: [redacted]"),
        ] {
            assert_eq!(redact(text), masked, "{text}");
        }
    }

    #[test]
    fn pairs_after_a_semicolon() {
        assert_eq!(pair_after_semicolon("abc;EndpointSuffix=x"), Some(3));
        assert_eq!(pair_after_semicolon("abc;def&next=1"), None);
        assert_eq!(pair_after_semicolon("abc;"), None);
    }
}
