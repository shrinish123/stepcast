//! Request body redaction, chosen by the request's `Content-Type` when known
//! and by the body's shape otherwise.

use super::Redactor;
use super::rules::{self, KeyContext};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

static PART_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)(?:^|;)\s*name="([^"]*)""#).expect("part name pattern is valid"));

impl Redactor {
    /// Redacts a request body: JSON, form-encoded, multipart, or plain text.
    ///
    /// The shape of the body wins over a generic `Content-Type`: `fetch` with a
    /// string body sends JSON as `text/plain`, so anything that parses as JSON
    /// is treated as JSON.
    pub fn redact_body(&mut self, body: &str, content_type: Option<&str>) -> String {
        let content_type = content_type.unwrap_or("").to_ascii_lowercase();
        let trimmed = body.trim();

        if trimmed.starts_with(['{', '[']) {
            if let Ok(mut value) = serde_json::from_str::<Value>(trimmed) {
                self.redact_json(&mut value);
                return value.to_string();
            }
        }
        if content_type.contains("multipart/form-data") || is_multipart(trimmed) {
            return self.redact_multipart(body, boundary_param(&content_type, body).as_deref());
        }
        let looks_like_form = trimmed.contains('=') && !trimmed.chars().any(char::is_whitespace);
        if content_type.contains("x-www-form-urlencoded")
            || (looks_like_form && !content_type.contains("json"))
        {
            // Form bodies are compared trimmed: a trailing newline carries nothing.
            return self.redact_query(trimmed);
        }
        self.redact_text(body)
    }

    /// Masks the values of sensitive fields in a `multipart/form-data` body.
    /// Each part has headers (`Content-Disposition: form-data; name="password"`),
    /// a blank line, then its value, up to the next boundary line.
    fn redact_multipart(&mut self, body: &str, boundary: Option<&str>) -> String {
        let Some(boundary) = boundary else {
            return self.redact_text(body);
        };
        let delimiter = format!("--{boundary}");
        let mut out = String::with_capacity(body.len());
        let mut in_headers = false;
        let mut field: Option<String> = None;
        for line in body.split_inclusive('\n') {
            let content = line.trim_end_matches(['\r', '\n']);
            if content.starts_with(&delimiter) {
                in_headers = true;
                field = None;
                out.push_str(line);
            } else if in_headers {
                if content.is_empty() {
                    in_headers = false;
                } else if let Some(name) = disposition_name(content) {
                    field = Some(name);
                }
                out.push_str(line);
            } else if field
                .as_deref()
                .is_some_and(|f| rules::is_sensitive_key(f, KeyContext::Url))
            {
                let ending = &line[content.len()..];
                out.push_str(&self.mask(content));
                out.push_str(ending);
            } else {
                out.push_str(&self.redact_text(line));
            }
        }
        out
    }
}

fn is_multipart(body: &str) -> bool {
    body.contains("Content-Disposition: form-data")
}

/// The boundary from `multipart/form-data; boundary=…`, or else the first
/// line of the body that starts with `--`.
fn boundary_param(content_type: &str, body: &str) -> Option<String> {
    if let Some(start) = content_type.find("boundary=") {
        let value = content_type[start + "boundary=".len()..]
            .split(';')
            .next()?
            .trim()
            .trim_matches('"');
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    body.lines()
        .map(str::trim)
        .find(|line| line.starts_with("--") && line.len() > 2)
        .map(|line| line[2..].to_string())
}

/// The `name` of a `Content-Disposition: form-data; name="…"` header line,
/// ignoring `filename="…"`.
fn disposition_name(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let rest = lower.strip_prefix("content-disposition:")?;
    let offset = line.len() - rest.len();
    PART_NAME
        .captures(&line[offset..])
        .map(|caps| caps[1].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redact::MASK;

    #[test]
    fn json_body_keeps_field_order() {
        let mut r = Redactor::new();
        let out = r.redact_body(
            r#"{"tokens":{"a":"SECRET"},"b":1,"a":2}"#,
            Some("application/json"),
        );
        assert_eq!(out, r#"{"tokens":{"a":"[redacted]"},"b":1,"a":2}"#);
    }

    #[test]
    fn form_body_with_trailing_newline() {
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_body("user=sam&password=SECRET\n", None),
            "user=sam&password=[redacted]"
        );
        assert_eq!(
            r.redact_body("user=sam&code=123456", Some("application/x-www-form-urlencoded")),
            "user=sam&code=[redacted]"
        );
    }

    #[test]
    fn multipart_body() {
        let mut r = Redactor::new();
        let body = "------b\r\nContent-Disposition: form-data; name=\"user\"\r\n\r\nsam\r\n------b\r\nContent-Disposition: form-data; name=\"password\"\r\n\r\nSECRET_MP\r\n------b--\r\n";
        let out = r.redact_body(body, Some("multipart/form-data; boundary=----b"));
        assert!(!out.contains("SECRET_MP"), "{out}");
        assert!(out.contains("\r\nsam\r\n"));
        assert!(out.contains(&format!("\r\n{MASK}\r\n")));
    }

    #[test]
    fn graphql_inline_arguments() {
        let mut r = Redactor::new();
        let out = r.redact_body(
            r#"{"query":"mutation { login(email: \"a@b.c\", password: \"SECRET_GQL\") { id } }"}"#,
            Some("application/json"),
        );
        assert!(!out.contains("SECRET_GQL"), "{out}");
        assert!(out.contains("a@b.c"));
    }

    #[test]
    fn json_sent_as_text_plain() {
        let mut r = Redactor::new();
        let out = r.redact_body(
            r#"{"card_number":"4111111111111111","cvv":"123","otp":"123456","pin":"9999","session":"SECRET"}"#,
            Some("text/plain;charset=UTF-8"),
        );
        assert_eq!(
            out,
            r#"{"card_number":"[redacted]","cvv":"[redacted]","otp":"[redacted]","pin":"[redacted]","session":"[redacted]"}"#
        );
        assert_eq!(
            r.redact_body("user=a&otp=123456&code=SECRET", Some("text/plain")),
            "user=a&otp=[redacted]&code=[redacted]"
        );
    }

    #[test]
    fn multipart_with_preamble_and_filename_first() {
        let mut r = Redactor::new();
        let body = "\r\n--b\r\nContent-Disposition: form-data; filename=\"x\"; name=\"password\"\r\n\r\nSECRET_MP\r\n--b--\r\n";
        let out = r.redact_body(body, Some("multipart/form-data; boundary=b"));
        assert!(!out.contains("SECRET_MP"), "{out}");
    }

    #[test]
    fn plain_text_body() {
        let mut r = Redactor::new();
        assert_eq!(r.redact_body("hello world", Some("text/plain")), "hello world");
    }
}
