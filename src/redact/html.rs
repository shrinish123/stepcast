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
    let start = body.trim_start();
    let start = &start[..start.len().min(15)];
    let lower = start.to_ascii_lowercase();
    lower.starts_with("<!doctype html") || lower.starts_with("<html") || lower.starts_with("<!--")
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

    /// Masks, counts and remembers the secret field values of `html`, and
    /// returns them, for text that holds HTML escaped (a script's string),
    /// where they are then masked as written.
    pub(super) fn html_field_values(&mut self, html: &str) -> Vec<String> {
        let mut values = Vec::new();
        for (start, end) in field_ranges(html) {
            let value = html[start..end].trim();
            if value.is_empty() || super::is_masked(value) || values.iter().any(|v| v == value) {
                continue;
            }
            self.mask(value);
            values.push(value.to_string());
        }
        values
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

/// `text` with the escapes a script or JSON string puts in HTML undone
/// (`\"`, `\'`, `\/`, `\u003c`, `\u003e`, `\u0022`, `\u0027`, `\u0026`),
/// and HTML entities when it holds markup written as `&lt;…`; `None` when
/// it has none.
pub(super) fn unescaped(text: &str) -> Option<String> {
    let backslashed = backslash_unescaped(text);
    let base = backslashed.as_deref().unwrap_or(text);
    // HTML written inside an attribute: `&lt;input value=&quot;…&quot;&gt;`.
    if base.contains("&lt;") {
        let plain = base
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&#x27;", "'")
            .replace("&amp;", "&");
        return Some(plain);
    }
    backslashed
}

fn backslash_unescaped(text: &str) -> Option<String> {
    if !text.contains('\\') {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut changed = false;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let (with, used) = match after.as_bytes().first() {
            Some(b'"') => ("\"", 1),
            Some(b'\'') => ("'", 1),
            Some(b'/') => ("/", 1),
            Some(b'u') | Some(b'U') if after.len() >= 5 => match after[1..5].to_ascii_lowercase().as_str() {
                "003c" => ("<", 5),
                "003e" => (">", 5),
                "0022" => ("\"", 5),
                "0027" => ("'", 5),
                "0026" => ("&", 5),
                _ => ("\\", 0),
            },
            _ => ("\\", 0),
        };
        changed |= used > 0;
        out.push_str(with);
        rest = &after[used..];
    }
    out.push_str(rest);
    changed.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::super::Redactor;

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
        assert!(super::has_fields(
            r#"{"html":"<form><INPUT type=hidden value=x>"}"#
        ));
        assert!(!super::has_fields(r#"{"a":1}"#));
    }
}
