//! Values an HTML page carries in its markup rather than its text, masked
//! before the text passes read the page: the `value` of form fields (a
//! hidden `authenticity_token` or `csrf_token` is where Rails, Django and
//! others put the CSRF token), the `content` of `<meta>` tags that hold a
//! token (`<meta name="csrf-token">`), and what a `<textarea>` holds. The
//! replay masks the same fields for the same reason (see replay.rs).

use super::Redactor;
use super::memory::is_token_like;
use regex::{Captures, Regex};
use std::sync::LazyLock;

static INPUT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<input\b[^>]*>").expect("input pattern"));
static META: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<meta\b[^>]*>").expect("meta pattern"));
static TEXTAREA: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)(<textarea\b[^>]*>)(.*?)(</textarea\s*>)").expect("textarea pattern"));
/// One attribute of a tag: its name, and its value quoted either way or bare.
static ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)\s([a-z_:][-a-z0-9_:.]*)\s*=\s*("[^"]*"|'[^']*'|[^\s"'>]+)"#)
        .expect("attribute pattern")
});
/// What a `<meta>` names when its content is a secret.
static SECRET_META: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)csrf|xsrf|token|nonce|secret|api[-_]?key|auth|session|signature")
        .expect("meta name pattern")
});
/// Inputs whose value is a label on screen, not data.
const BUTTONS: [&str; 4] = ["button", "submit", "reset", "image"];

/// Whether a body is HTML or XHTML, by its type or, without one, its start.
pub(super) fn is_html(mime: &str, body: &str) -> bool {
    if mime.contains("html") {
        return true;
    }
    if !mime.is_empty() && mime != "text/plain" {
        return false;
    }
    let start: String = body
        .trim_start()
        .chars()
        .take(15)
        .collect::<String>()
        .to_ascii_lowercase();
    start.starts_with("<!doctype html") || start.starts_with("<html")
}

impl Redactor {
    /// `html` with the values of its form fields, token-holding `<meta>`
    /// tags and `<textarea>`s masked; each counts as a redaction.
    pub(super) fn redact_html_fields(&mut self, html: &str) -> String {
        let html = INPUT.replace_all(html, |tag: &Captures| {
            let tag = &tag[0];
            let button =
                attribute(tag, "type").is_some_and(|t| BUTTONS.iter().any(|b| t.eq_ignore_ascii_case(b)));
            if button {
                tag.to_string()
            } else {
                self.mask_attribute(tag, "value")
            }
        });
        let html = META.replace_all(&html, |tag: &Captures| {
            let tag = &tag[0];
            let named = ["name", "property", "http-equiv", "itemprop"]
                .iter()
                .filter_map(|name| attribute(tag, name))
                .any(|name| SECRET_META.is_match(&name));
            let token = attribute(tag, "content").is_some_and(|content| is_token_like(&content));
            if named || token {
                self.mask_attribute(tag, "content")
            } else {
                tag.to_string()
            }
        });
        TEXTAREA
            .replace_all(&html, |parts: &Captures| {
                let text = &parts[2];
                if text.trim().is_empty() || super::is_masked(text.trim()) {
                    return parts[0].to_string();
                }
                format!("{}{}{}", &parts[1], self.mask(text.trim()), &parts[3])
            })
            .into_owned()
    }

    /// `tag` with the value of its attribute `name` masked, if it has one.
    fn mask_attribute(&mut self, tag: &str, name: &str) -> String {
        let Some(found) = ATTRIBUTE
            .captures_iter(tag)
            .find(|c| c[1].eq_ignore_ascii_case(name))
        else {
            return tag.to_string();
        };
        let quoted = found.get(2).expect("value group");
        let raw = quoted.as_str();
        let (open, value, close) = match raw.chars().next() {
            Some(q @ ('"' | '\'')) => (q.to_string(), &raw[1..raw.len() - 1], q.to_string()),
            _ => (String::new(), raw, String::new()),
        };
        if value.is_empty() || super::is_masked(value) {
            return tag.to_string();
        }
        let masked = self.mask(value);
        format!(
            "{}{open}{masked}{close}{}",
            &tag[..quoted.start()],
            &tag[quoted.end()..]
        )
    }
}

/// The value of attribute `name` of `tag`, unquoted.
fn attribute(tag: &str, name: &str) -> Option<String> {
    ATTRIBUTE
        .captures_iter(tag)
        .find(|c| c[1].eq_ignore_ascii_case(name))
        .map(|c| c[2].trim_matches(['"', '\'']).to_string())
}

#[cfg(test)]
mod tests {
    use super::super::Redactor;

    fn redact(html: &str) -> (String, usize) {
        let mut r = Redactor::new();
        let out = r.redact_html_fields(html);
        (out, r.count())
    }

    #[test]
    fn csrf_fields_and_meta_are_masked() {
        let (out, count) = redact(concat!(
            r#"<form><input type="hidden" name="authenticity_token" value="Zk3mQ9xL2pR7sV1w=="/>"#,
            r#"<input type=hidden name=csrf_token value=q8Zr4LmN2pXv7TkW9sYb3HcJ>"#,
            r#"<input type="submit" value="Sign in"><input name="q" value=""></form>"#,
            r#"<meta name="csrf-token" content="a1B2c3D4e5F6g7H8i9J0"><meta name="description" content="A shop">"#,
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
        assert!(out.contains(r#"value="Sign in""#), "{out}");
        assert!(out.contains(r#"content="A shop""#), "{out}");
        assert!(
            out.contains(r#"name="authenticity_token" value="[redacted]""#),
            "{out}"
        );
        assert_eq!(count, 4);
    }

    #[test]
    fn html_is_told_by_type_or_start() {
        assert!(super::is_html("text/html", ""));
        assert!(super::is_html("application/xhtml+xml", ""));
        assert!(super::is_html("", "  <!DOCTYPE html><p>"));
        assert!(!super::is_html("application/json", "<html>"));
    }
}
