//! Values an HTML page carries in its markup rather than its text, masked
//! before the text passes read the page: the `value` of form fields that
//! hold a secret (a hidden `authenticity_token` or `csrf_token` input is
//! where Rails, Django and others put the CSRF token; a password field; a
//! field or button named like a secret; a value shaped like a token), the
//! `content` of `<meta>` tags that hold one (`<meta name="csrf-token">`),
//! and what a `<textarea>` holds. The replay masks the same fields for the
//! same reason (see replay.rs).
//!
//! Tags are read with a small tokenizer that knows quotes, so a `>` inside a
//! quoted value does not end the tag, and an attribute right after a quote
//! or a `/` still counts. A tag or value cut off at the end of the body (a
//! body the extension sent only the start of) is still read.

use super::Redactor;
use super::memory::is_token_like;
use super::rules::{self, KeyContext};
use regex::Regex;
use std::borrow::Cow;
use std::sync::LazyLock;

/// Where a tag of interest starts; the tokenizer reads the rest.
static TAG_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<(input|button|meta|textarea)\b").expect("tag pattern"));
static TEXTAREA_END: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)</textarea\s*>").expect("end pattern"));
/// Inputs whose value is a label on screen, not data.
const LABELS: [&str; 4] = ["button", "submit", "reset", "image"];
/// Inputs whose value is always a secret, whatever they are named.
const SECRET_INPUTS: [&str; 2] = ["hidden", "password"];
/// Words in a `<meta>` name that say its content is a secret. Whole words
/// only: `author` is not `auth`.
const SECRET_META_WORDS: [&str; 10] = [
    "csrf",
    "xsrf",
    "token",
    "nonce",
    "secret",
    "apikey",
    "auth",
    "session",
    "signature",
    "key",
];

/// Whether a body is HTML or XHTML, by its type or, without one, its start.
pub(super) fn is_html(mime: &str, body: &str) -> bool {
    if mime.contains("html") {
        return true;
    }
    if !mime.is_empty() && mime != "text/plain" {
        return false;
    }
    // Bytes, not characters: the first 15 may end inside one (`日本…`).
    let start = body.trim_start().as_bytes();
    let starts_with = |prefix: &[u8]| {
        start
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    };
    starts_with(b"<!doctype html") || starts_with(b"<html") || starts_with(b"<!--")
}

/// Whether any text, HTML or not (JSON or a script with an HTML fragment
/// in it), holds a tag whose values are masked.
pub(super) fn has_fields(text: &str) -> bool {
    TAG_START.is_match(text)
}

/// One attribute of a tag: its name, and its value's place in the tag
/// without quotes, when it has a value.
struct Attribute<'a> {
    name: &'a str,
    value: Option<(usize, usize)>,
}

/// The attributes of the tag that starts at `tag` (after `<name`), and
/// where the tag ends: after its `>`, or the end of the text when it was
/// cut off.
fn attributes(text: &str, mut at: usize) -> (Vec<Attribute<'_>>, usize) {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    loop {
        while at < bytes.len() && (bytes[at].is_ascii_whitespace() || bytes[at] == b'/') {
            at += 1;
        }
        if at >= bytes.len() {
            return (found, at);
        }
        if bytes[at] == b'>' {
            return (found, at + 1);
        }
        let name_start = at;
        while at < bytes.len() && !matches!(bytes[at], b'=' | b'>' | b'/') && !bytes[at].is_ascii_whitespace()
        {
            at += 1;
        }
        let name = &text[name_start..at];
        let mut probe = at;
        while probe < bytes.len() && bytes[probe].is_ascii_whitespace() {
            probe += 1;
        }
        if probe >= bytes.len() || bytes[probe] != b'=' {
            found.push(Attribute { name, value: None });
            if name.is_empty() {
                // A stray quote or other byte: step over it.
                at += 1;
            }
            continue;
        }
        at = probe + 1;
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        let value = match bytes.get(at) {
            Some(&quote @ (b'"' | b'\'')) => {
                let start = at + 1;
                let end = text[start..]
                    .find(quote as char)
                    .map_or(text.len(), |i| start + i);
                at = (end + 1).min(text.len());
                (start, end)
            }
            _ => {
                let start = at;
                while at < bytes.len() && bytes[at] != b'>' && !bytes[at].is_ascii_whitespace() {
                    at += 1;
                }
                (start, at)
            }
        };
        found.push(Attribute {
            name,
            value: Some(value),
        });
    }
}

fn value_of<'a>(text: &'a str, attributes: &[Attribute<'_>], name: &str) -> Option<&'a str> {
    attributes
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(name))
        .and_then(|a| a.value)
        .map(|(start, end)| &text[start..end])
}

fn value_range(attributes: &[Attribute<'_>], name: &str) -> Option<(usize, usize)> {
    attributes
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(name))
        .and_then(|a| a.value)
}

/// Whether a field named `name` holds a secret by its name.
fn secret_name(name: &str) -> bool {
    rules::is_sensitive_key(name, KeyContext::Data) || secret_words(name)
}

/// Whether `name`, split into words, has a word that names a secret.
fn secret_words(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| SECRET_META_WORDS.contains(&word))
        || lower.replace(['-', '_'], "").contains("apikey")
}

impl Redactor {
    /// `html` with the values of its secret-holding form fields and
    /// buttons, token-holding `<meta>` tags and `<textarea>`s masked; each
    /// counts as a redaction. Unchanged text is not copied.
    pub(super) fn redact_html_fields<'a>(&mut self, html: &'a str) -> Cow<'a, str> {
        let mut out = String::new();
        let mut copied = 0;
        for (start, end) in field_ranges(html) {
            let value = html[start..end].trim();
            if value.is_empty() || super::is_masked(value) {
                continue;
            }
            out.push_str(&html[copied..start]);
            out.push_str(&self.mask(value));
            copied = end;
        }
        if copied == 0 {
            return Cow::Borrowed(html);
        }
        out.push_str(&html[copied..]);
        Cow::Owned(out)
    }

    /// Masks the secret fields of `source` where it holds HTML written
    /// escaped (a script's string, a JSON value, an attribute): the fields
    /// are found in `plain`, its unescaped copy, and the bytes of `source`
    /// they came from are masked, so only those spans change, however the
    /// value was escaped. `None` when none is masked.
    pub(super) fn redact_escaped_html_fields(&mut self, source: &str, plain: Unescaped) -> Option<String> {
        // The spans of `source` to mask, found first so the output is
        // allocated once at its final size.
        let mut spans = Vec::new();
        let mut copied = 0;
        for (start, end) in field_ranges(&plain.text) {
            let field = &plain.text[start..end];
            let value = field.trim();
            if value.is_empty() || super::is_masked(value) {
                continue;
            }
            let start = start + (field.len() - field.trim_start().len());
            let (from, to) = (plain.source(start), plain.source(start + value.len()));
            if from < copied || from >= to {
                continue;
            }
            self.mask(value);
            spans.push((from, to));
            copied = to;
        }
        // The copy is not needed for the output: freed before it is made.
        drop(plain);
        if spans.is_empty() {
            return None;
        }
        let masked: usize = spans.iter().map(|(from, to)| to - from).sum();
        let mut out = String::with_capacity(source.len() - masked + spans.len() * super::MASK.len());
        let mut copied = 0;
        for (from, to) in spans {
            out.push_str(&source[copied..from]);
            out.push_str(super::MASK);
            copied = to;
        }
        out.push_str(&source[copied..]);
        Some(out)
    }
}

/// The byte ranges of `html` that hold a secret: field and button values,
/// meta content, textarea text, in order.
fn field_ranges(html: &str) -> Vec<(usize, usize)> {
    {
        let mut masks: Vec<(usize, usize)> = Vec::new();
        let mut at = 0;
        while let Some(found) = TAG_START.find_at(html, at) {
            let tag = found.as_str()[1..].to_ascii_lowercase();
            let (attrs, end) = attributes(html, found.end());
            at = end.max(found.end());
            let value = |name| value_of(html, &attrs, name);
            match tag.as_str() {
                "input" | "button" => {
                    let kind = value("type").unwrap_or(if tag == "button" { "submit" } else { "text" });
                    let label = tag == "input" && LABELS.iter().any(|l| kind.eq_ignore_ascii_case(l));
                    let named = value("name").or(value("id")).is_some_and(secret_name);
                    let secret_kind = SECRET_INPUTS.iter().any(|s| kind.eq_ignore_ascii_case(s));
                    let token = value("value").is_some_and(is_token_like);
                    if (!label || named)
                        && (secret_kind || named || token)
                        && let Some(range) = value_range(&attrs, "value")
                    {
                        masks.push(range);
                    }
                }
                "meta" => {
                    let named = ["name", "property", "http-equiv", "itemprop"]
                        .iter()
                        .filter_map(|name| value(name))
                        .any(secret_words);
                    let token = value("content").is_some_and(is_token_like);
                    if (named || token)
                        && let Some(range) = value_range(&attrs, "content")
                    {
                        masks.push(range);
                    }
                }
                _ => {
                    // A textarea: what it holds, to its end tag or the end of the body.
                    let close = TEXTAREA_END.find_at(html, end).map_or(html.len(), |m| m.start());
                    masks.push((end, close));
                    at = close;
                }
            }
        }
        masks
    }
}

/// Text with its escapes undone, and where each of its bytes came from.
pub(super) struct Unescaped {
    pub(super) text: String,
    /// The escapes each layer undid, the first layer (backslashes) first.
    layers: Vec<EscapeMap>,
}

/// Where the bytes of a text with escapes undone came from. Only the
/// escapes are kept, each as where it starts in the output and how far the
/// output then lags the input (escapes are longer than what they give), so
/// the map costs 8 bytes an escape and nothing for the text between them.
/// Offsets are 32-bit: the texts read are at most a few MiB ([`fits`]).
#[derive(Default)]
pub(super) struct EscapeMap(Vec<Escape>);

#[derive(Clone, Copy)]
struct Escape {
    /// Where the character it gave starts in the output.
    out: u32,
    /// How many bytes the input is ahead of the output after it.
    shift: u32,
}

impl EscapeMap {
    fn with_capacity(escapes: usize) -> Self {
        Self(Vec::with_capacity(escapes))
    }

    /// Notes an escape of `src_len` bytes at `src` that gave `out_len` bytes
    /// at `out`. Escapes are noted in order.
    pub(super) fn push(&mut self, out: usize, src: usize, out_len: usize, src_len: usize) {
        let shift = (src + src_len) - (out + out_len);
        self.0.push(Escape {
            out: out as u32,
            shift: shift as u32,
        });
    }

    /// The offset in the input of the byte at `at` in the output (or of its
    /// end), for `at` on a character boundary: where the escape or the
    /// character it came from starts.
    pub(super) fn source(&self, at: usize) -> usize {
        let n = self.0.partition_point(|e| e.out as usize <= at);
        match n.checked_sub(1).map(|n| self.0[n]) {
            None => at,
            // The character an escape gave: where the escape starts.
            Some(e) if e.out as usize == at => at + n.checked_sub(2).map_or(0, |p| self.0[p].shift as usize),
            Some(e) => at + e.shift as usize,
        }
    }
}

/// Whether `text` is short enough for an [`EscapeMap`]'s offsets.
pub(super) fn fits(text: &str) -> bool {
    u32::try_from(text.len()).is_ok()
}

impl Unescaped {
    /// The offset in the source of the byte at `at` in the text (or of its end).
    fn source(&self, at: usize) -> usize {
        self.layers.iter().rev().fold(at, |at, layer| layer.source(at))
    }
}

/// `text` as a page reads it where it holds HTML written escaped, when that
/// holds a field [`field_ranges`] reads: the escapes of a script or JSON
/// string undone (`\"`, `\/`, `\xHH`, `\uXXXX` and its surrogate pairs,
/// `\u{…}`), then HTML character references (`&lt;`, `&quot;`, `&#NN;`,
/// `&#xHH;`), as in `"\u0026lt;input value=…"`. `None` when it has no
/// escape or no field. Linear in the text; the map back to it is built
/// only for a text with fields, and keeps only the escapes.
pub(super) fn unescaped_fields(text: &str) -> Option<Unescaped> {
    // (No look for tag names first: escaped markup need not spell them,
    // `\u0069\u006eput`.)
    if !fits(text) {
        return None;
    }
    let plain = unescape(text, None)?;
    if !has_fields(&plain) {
        return None;
    }
    drop(plain);
    let mut layers = Vec::with_capacity(2);
    let text = unescape(text, Some(&mut layers))?;
    Some(Unescaped { text, layers })
}

/// Undoes both layers of escapes in `text`, keeping each layer's escapes in
/// `layers` when it is given; `None` when there is none.
fn unescape(text: &str, mut layers: Option<&mut Vec<EscapeMap>>) -> Option<String> {
    let mut escapes = layers.as_ref().map(|_| EscapeMap::default());
    let mut backslashed = undo(text, '\\', backslash, escapes.as_mut());
    // Kept while the second layer is read: no larger than it needs to be.
    if let Some(first) = backslashed.as_mut() {
        first.shrink_to_fit();
    }
    if let (Some(layers), Some(escapes)) = (layers.as_deref_mut(), escapes.take()) {
        layers.push(escapes);
    }
    let mut escapes = layers.as_ref().map(|_| EscapeMap::default());
    let references = undo(
        backslashed.as_deref().unwrap_or(text),
        '&',
        reference,
        escapes.as_mut(),
    );
    if let (Some(layers), Some(escapes)) = (layers, escapes) {
        layers.push(escapes);
    }
    references.or(backslashed)
}

/// Undoes one layer of escapes: `decode` reads the escape at the start of
/// the text it is given (which starts with `marker`) as a character and the
/// bytes it takes, or `None` when it is no escape. Each escape undone goes
/// in `escapes` when it is given. `None` when nothing changed.
fn undo(
    text: &str,
    marker: char,
    decode: fn(&str) -> Option<(char, usize)>,
    mut escapes: Option<&mut EscapeMap>,
) -> Option<String> {
    if !text.contains(marker) {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    if let Some(escapes) = escapes.as_deref_mut() {
        // At most one escape per marker: no doubling of the map as it grows.
        *escapes = EscapeMap::with_capacity(text.matches(marker).count());
    }
    let mut changed = false;
    let mut at = 0;
    while let Some(found) = text[at..].find(marker) {
        let start = at + found;
        out.push_str(&text[at..start]);
        let (c, used) = decode(&text[start..]).unwrap_or((marker, 1));
        if used > 1 {
            changed = true;
            if let Some(escapes) = escapes.as_deref_mut() {
                escapes.push(out.len(), start, c.len_utf8(), used);
            }
        }
        out.push(c);
        at = start + used;
    }
    out.push_str(&text[at..]);
    changed.then_some(out)
}

/// `text` as a number in `radix`, when it is nothing but its digits (no
/// sign, which `from_str_radix` would take).
fn digits(text: &str, radix: u32) -> Option<u32> {
    if text.is_empty() || !text.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    u32::from_str_radix(text, radix).ok()
}

/// The escape of a script or JSON string at the start of `escape`.
fn backslash(escape: &str) -> Option<(char, usize)> {
    let bytes = escape.as_bytes();
    let simple = match bytes.get(1)? {
        b'"' => Some('"'),
        b'\'' => Some('\''),
        b'/' => Some('/'),
        b'\\' => Some('\\'),
        b'n' => Some('\n'),
        b't' => Some('\t'),
        b'r' => Some('\r'),
        _ => None,
    };
    if let Some(c) = simple {
        return Some((c, 2));
    }
    match bytes[1] {
        b'x' => Some((char::from_u32(digits(escape.get(2..4)?, 16)?)?, 4)),
        b'u' if bytes.get(2) == Some(&b'{') => {
            // Up to six digits: the search stops there, so it stays linear.
            let close = bytes[3..]
                .iter()
                .take(7)
                .position(|&b| b == b'}')
                .filter(|&n| n >= 1)?;
            let code = digits(&escape[3..3 + close], 16)?;
            Some((char::from_u32(code)?, close + 4))
        }
        b'u' => {
            let unit = |at: usize| digits(escape.get(at..at + 4)?, 16);
            let high = unit(2)?;
            if (0xd800..0xdc00).contains(&high) {
                // The second half of a pair is another `\u` escape.
                let low = escape.get(6..8).filter(|&u| u == "\\u").and_then(|_| unit(8));
                if let Some(low) = low.filter(|low| (0xdc00..0xe000).contains(low)) {
                    let code = 0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00);
                    return Some((char::from_u32(code)?, 12));
                }
            }
            Some((char::from_u32(high).unwrap_or(char::REPLACEMENT_CHARACTER), 6))
        }
        _ => None,
    }
}

/// The HTML character reference at the start of `reference`.
fn reference(reference: &str) -> Option<(char, usize)> {
    // The longest reference read, `&#x10FFFF;`, is ten bytes.
    let end = reference.bytes().skip(1).take(10).position(|b| b == b';')? + 1;
    let name = &reference[1..end];
    let c = match name {
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "amp" => '&',
        "nbsp" => '\u{a0}',
        _ => {
            let code = match name.strip_prefix('#')? {
                hex if hex.starts_with(['x', 'X']) => digits(&hex[1..], 16)?,
                decimal => digits(decimal, 10)?,
            };
            char::from_u32(code)?
        }
    };
    Some((c, end + 1))
}

#[cfg(test)]
mod tests {
    use super::super::Redactor;

    #[test]
    fn a_sign_is_no_digit_of_an_escape() {
        assert_eq!(super::reference("&#34;"), Some(('"', 5)));
        assert_eq!(super::reference("&#+34;"), None);
        assert_eq!(super::reference("&#x+22;"), None);
        assert_eq!(super::backslash(r"\u0022"), Some(('"', 6)));
        assert_eq!(super::backslash(r"\u+022"), None);
        assert_eq!(super::backslash(r"\x+2"), None);
        assert_eq!(super::backslash(r"\u{+22}"), None);
    }

    fn redact(html: &str) -> (String, usize) {
        let mut r = Redactor::new();
        let out = r.redact_html_fields(html).into_owned();
        (out, r.count())
    }

    #[test]
    fn csrf_fields_and_meta_are_masked() {
        let (out, count) = redact(concat!(
            r#"<form><input type="hidden" name="authenticity_token" value="Zk3mQ9xL2pR7sV1w=="/>"#,
            r#"<input type=hidden name=csrf_token value=q8Zr4LmN2pXv7TkW9sYb3HcJ>"#,
            r#"<input type="submit" value="Sign in"><input name="q" value="red shoes"></form>"#,
            r#"<meta name="csrf-token" content="a1B2c3D4e5F6g7H8i9J0"><meta name="description" content="A shop">"#,
            r#"<meta name="author" content="Sam Lee">"#,
            r#"<textarea name="notes">my recovery codes 1234</textarea>"#,
        ));
        for secret in [
            "Zk3mQ9xL2pR7sV1w==",
            "q8Zr4LmN2pXv7TkW9sYb3HcJ",
            "a1B2c3D4e5F6g7H8i9J0",
            "recovery codes",
        ] {
            assert!(!out.contains(secret), "{secret} in {out}");
        }
        for kept in [
            r#"value="Sign in""#,
            r#"value="red shoes""#,
            r#"content="A shop""#,
            r#"content="Sam Lee""#,
        ] {
            assert!(out.contains(kept), "{kept} in {out}");
        }
        assert!(
            out.contains(r#"name="authenticity_token" value="[redacted]""#),
            "{out}"
        );
        assert_eq!(count, 4);
    }

    #[test]
    fn quotes_slashes_buttons_and_cut_off_tags_do_not_hide_a_token() {
        let (out, _) = redact(concat!(
            r#"<input data-x="a>b" type="hidden" name="t1" value="Tk1aaaaBBBBccccDDDD">"#,
            r#"<input type="hidden"name="t2"value="Tk2aaaaBBBBccccDDDD">"#,
            r#"<input/type="hidden"/value="Tk3aaaaBBBBccccDDDD">"#,
            r#"<button name="token" value="Tk4aaaaBBBBccccDDDD">Go</button>"#,
            r#"<textarea>Tk5 unclosed text"#,
        ));
        for secret in ["Tk1", "Tk2", "Tk3", "Tk4", "Tk5"] {
            assert!(!out.contains(secret), "{secret} in {out}");
        }
        let (cut, _) = redact(r#"<input type="hidden" name="authenticity_token" value="Zk3mQ9xL2p"#);
        assert!(!cut.contains("Zk3mQ9xL2p"), "{cut}");
    }

    #[test]
    fn unchanged_html_is_not_copied() {
        let mut r = Redactor::new();
        let html = r#"<p>hello</p><input name="q" value="shoes">"#;
        assert!(matches!(
            r.redact_html_fields(html),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    #[test]
    fn html_is_told_by_type_or_start() {
        assert!(super::is_html("text/html", ""));
        assert!(super::is_html("application/xhtml+xml", ""));
        assert!(super::is_html("", "  <!DOCTYPE html><p>"));
        assert!(super::is_html("", "<!-- built --><html>"));
        assert!(!super::is_html("application/json", "<html>"));
        assert!(super::is_html("text/plain", "<HTML lang=en>"));
        assert!(super::is_html("", "<!doctype HTML>"));
        assert!(!super::is_html("", "<htm"));
        // The first 15 bytes may end inside a character.
        for start in [
            "abcdefghijklmn日本語",
            "<!doctype htm日本",
            "日本語のテキスト",
            "a\u{1F600}\u{1F600}\u{1F600}\u{1F600}",
        ] {
            assert!(!super::is_html("", start), "{start}");
            assert!(!super::is_html("text/plain", start), "{start}");
        }
        assert!(super::has_fields(
            r#"{"html":"<form><INPUT type=hidden value=x>"}"#
        ));
        assert!(!super::has_fields(r#"{"a":1}"#));
    }
}
