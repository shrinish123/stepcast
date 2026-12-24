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
    /// is treated as JSON. A JSON body with nothing to mask is returned exactly
    /// as recorded, so its number formatting and precision are kept.
    pub fn redact_body(&mut self, body: &str, content_type: Option<&str>) -> String {
        let content_type = content_type.unwrap_or("");
        let lower_type = content_type.to_ascii_lowercase();
        let trimmed = body.trim();

        if trimmed.starts_with(['{', '[']) {
            if let Ok(mut value) = serde_json::from_str::<Value>(trimmed) {
                let before = self.count;
                self.redact_json(&mut value);
                return if self.count == before {
                    body.to_string()
                } else {
                    value.to_string()
                };
            }
        }
        if lower_type.contains("multipart/form-data") || is_multipart(trimmed) {
            return self.redact_multipart(body, boundary_param(content_type, body).as_deref());
        }
        let looks_like_form = trimmed.contains('=') && !trimmed.chars().any(char::is_whitespace);
        if lower_type.contains("x-www-form-urlencoded") || (looks_like_form && !lower_type.contains("json")) {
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
            } else if let Some(name) = field
                .as_deref()
                .filter(|f| rules::is_sensitive_key(f, KeyContext::Url))
            {
                let ending = &line[content.len()..];
                let masked = self.mask_key(name, content);
                out.push_str(&masked);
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

/// The boundary from `multipart/form-data; boundary=…`, kept in its original
/// case (Chrome's are `----WebKitFormBoundaryAbC123…`), or else the first line
/// of the body that starts with `--`, when the header names none or one the
/// body does not use.
fn boundary_param(content_type: &str, body: &str) -> Option<String> {
    let from_header = content_type
        .to_ascii_lowercase()
        .find("boundary=")
        .and_then(|start| content_type[start + "boundary=".len()..].split(';').next())
        .map(|value| value.trim().trim_matches('"'))
        .filter(|value| !value.is_empty() && body.contains(&format!("--{value}")));
    if let Some(boundary) = from_header {
        return Some(boundary.to_string());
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

    #[test]
    fn multipart_with_a_chrome_boundary() {
        let body = "------WebKitFormBoundaryAbC123xYz\r\nContent-Disposition: form-data; name=\"user\"\r\n\r\nsam\r\n------WebKitFormBoundaryAbC123xYz\r\nContent-Disposition: form-data; name=\"password\"\r\n\r\nhunter2\r\n------WebKitFormBoundaryAbC123xYz--\r\n";
        for content_type in [
            Some("multipart/form-data; boundary=----WebKitFormBoundaryAbC123xYz"),
            Some("Multipart/Form-Data; Boundary=\"----WebKitFormBoundaryAbC123xYz\""),
            // A header boundary the body does not use falls back to the body's own.
            Some("multipart/form-data; boundary=something-else"),
            None,
        ] {
            let mut r = Redactor::new();
            let out = r.redact_body(body, content_type);
            assert!(!out.contains("hunter2"), "{content_type:?}: {out}");
            assert!(out.contains("\r\nsam\r\n"), "{content_type:?}: {out}");
        }
    }

    #[test]
    fn json_with_nothing_to_mask_is_returned_as_recorded() {
        let mut r = Redactor::new();
        let body = "{\"id\":12345678901234567890123,\"f\":1.10,\"e\":1e2}\n";
        assert_eq!(r.redact_body(body, Some("application/json")), body);
        assert_eq!(r.count(), 0);
    }

    #[test]
    fn json_inside_a_form_field() {
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_body(
                "payload=%7B%22password%22%3A%22SECRET_PL%22%7D&lang=en",
                Some("application/x-www-form-urlencoded")
            ),
            "payload=[redacted]&lang=en"
        );
        assert_eq!(
            r.redact_body("payload=%7B%22theme%22%3A%22dark%22%7D", None),
            "payload=%7B%22theme%22%3A%22dark%22%7D"
        );
        assert_eq!(r.count(), 1);
    }

    #[test]
    fn escaped_json_in_a_text_body() {
        let mut r = Redactor::new();
        let out = r.redact_body(
            "{\"a\":1}\n{\"body\":\"{\\\"password\\\":\\\"SECRET_ND\\\"}\"}\n",
            Some("application/x-ndjson"),
        );
        assert!(!out.contains("SECRET_ND"), "{out}");
    }
}
