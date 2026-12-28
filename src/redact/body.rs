//! Request body redaction, chosen by the request's `Content-Type` when known
//! and by the body's shape otherwise.

// Written before the bump to Rust 1.88 (which rmcp needs), from which clippy
// suggests let-chains. Remove once the stacked PRs have landed and this
// module is updated.
#![allow(clippy::collapsible_if)]

use super::rules::{self, KeyContext};
use super::{MAX_NESTING, Redactor};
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
        if self.off {
            return body.to_string();
        }
        self.guarded(|r| r.body_redacted(body, content_type))
    }

    /// [`Redactor::redact_body`] inside its guard, for the passes that read one
    /// on the way.
    pub(super) fn body_redacted(&mut self, body: &str, content_type: Option<&str>) -> String {
        let content_type = content_type.unwrap_or("");
        let lower_type = content_type.to_ascii_lowercase();
        let trimmed = body.trim();

        if trimmed.starts_with(['{', '[']) {
            if let Ok(mut value) = serde_json::from_str::<Value>(trimmed) {
                let before = self.count;
                self.redact_value(&mut value);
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
        if lower_type.contains("x-www-form-urlencoded") {
            // Form bodies are compared trimmed: a trailing newline carries nothing.
            return self.query_redacted(trimmed);
        }
        let looks_like_form = trimmed.contains('=') && !trimmed.chars().any(char::is_whitespace);
        if looks_like_form && !lower_type.contains("json") {
            // A body that only looks like a form may be other text without
            // spaces (`user:sam;password:hunter2`, `v=1&<password>…</password>`):
            // the text passes read it first, then the form rules. Both read
            // it as one entry ([`Redactor::entry`]), so the form rules read
            // what the text passes made of it as they always did.
            let entry = self.mode == super::Reading::Entry;
            let stages = |r: &mut Self, text: &str| {
                let text = r.redact_text(text);
                Some(r.query_redacted(&text))
            };
            let out = match entry {
                true => self.with_additions(trimmed, stages),
                false => self.entry(trimmed, stages),
            }
            .unwrap_or_else(|| trimmed.to_string());
            // Encoded secrets in the paths of its URLs, last.
            return match entry {
                true => self.encoded_paths_in_text_changed(&out).unwrap_or(out),
                false => out,
            };
        }
        self.redact_text(body)
    }

    /// Redacts a `multipart/form-data` body part by part. Each part has
    /// headers (`Content-Disposition: form-data; name="password"`), a blank
    /// line, then its value up to the next boundary line. A sensitive field's
    /// value is masked whole; any other value, an uploaded file included, is
    /// redacted as a body of its own, so a private key spread over several
    /// lines is found.
    fn redact_multipart(&mut self, body: &str, boundary: Option<&str>) -> String {
        let Some(boundary) = boundary else {
            return self.redact_text(body);
        };
        let delimiter = format!("--{boundary}");
        let mut out = String::with_capacity(body.len());
        let mut in_headers = false;
        let mut part = PartHeaders::default();
        // Where the value of the current part starts in `body`.
        let mut value_start: Option<usize> = None;
        let mut offset = 0;
        for line in body.split_inclusive('\n') {
            let line_start = offset;
            offset += line.len();
            let content = line.trim_end_matches(['\r', '\n']);
            if content.starts_with(&delimiter) {
                if let Some(start) = value_start.take() {
                    self.push_part_value(&mut out, &body[start..line_start], &part);
                }
                // `--boundary--` closes the body; anything after it is an epilogue.
                in_headers = !content[delimiter.len()..].starts_with("--");
                part = PartHeaders::default();
                out.push_str(line);
            } else if in_headers {
                if content.is_empty() {
                    in_headers = false;
                    value_start = Some(offset);
                } else {
                    part.read(content);
                }
                out.push_str(line);
            } else if value_start.is_none() {
                // Preamble before the first boundary, or epilogue after the last.
                out.push_str(&self.redact_text(line));
            }
        }
        if let Some(start) = value_start {
            // A body cut off before its closing boundary.
            self.push_part_value(&mut out, &body[start..], &part);
        }
        out
    }

    /// Redacts one part's value and appends it. The line break before the
    /// next boundary belongs to the boundary and is kept as it is. A part is
    /// redacted as a body of its own one layer deeper; past [`MAX_NESTING`]
    /// layers of multipart in multipart it is masked unread, so a body nested
    /// thousands of times neither exhausts the stack nor costs quadratic time.
    fn push_part_value(&mut self, out: &mut String, value: &str, part: &PartHeaders) {
        let content = value
            .strip_suffix("\r\n")
            .or_else(|| value.strip_suffix('\n'))
            .unwrap_or(value);
        let ending = &value[content.len()..];
        if content.is_empty() {
            // Nothing to redact.
        } else if let Some(name) = part.name.as_deref().filter(|name| {
            rules::is_sensitive_key(name, KeyContext::Url) || rules::holds_shaped_secret(name, content)
        }) {
            out.push_str(&self.mask_key(name, content));
        } else if self.nesting >= MAX_NESTING {
            out.push_str(&self.mask_only(content));
        } else {
            // One layer deeper, which bounds the depth; a part, so it is
            // read as a body ([`Redactor::opened_inside`]).
            self.nesting += 1;
            self.parts += 1;
            let redacted = self.body_redacted(content, part.content_type.as_deref());
            self.parts -= 1;
            self.nesting -= 1;
            out.push_str(&redacted);
        }
        out.push_str(ending);
    }
}

/// The headers of one multipart part that redaction needs.
#[derive(Default)]
struct PartHeaders {
    /// The field name, from `Content-Disposition: form-data; name="…"`.
    name: Option<String>,
    content_type: Option<String>,
}

impl PartHeaders {
    fn read(&mut self, line: &str) {
        if let Some(name) = disposition_name(line) {
            self.name = Some(name);
        } else if let Some((header, value)) = line.split_once(':') {
            if header.trim().eq_ignore_ascii_case("content-type") {
                self.content_type = Some(value.trim().to_string());
            }
        }
    }
}

/// A part header, in any case: `Content-Disposition: form-data`.
static PART_DISPOSITION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)content-disposition:[ \t]*form-data").expect("disposition pattern is valid")
});

fn is_multipart(body: &str) -> bool {
    PART_DISPOSITION.is_match(body)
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
    fn multipart_file_with_a_private_key() {
        let mut r = Redactor::new();
        let body = "--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"key.pem\"\r\nContent-Type: application/octet-stream\r\n\r\n-----BEGIN RSA PRIVATE KEY-----\r\nMIIEowIBAAKCAQEAsecretline1\r\nSECRETLINE2abcdefghijklmnop\r\n-----END RSA PRIVATE KEY-----\r\n\r\n--b\r\nContent-Disposition: form-data; name=\"note\"\r\n\r\nline one\r\nline two\r\n--b--\r\n";
        let out = r.redact_body(body, Some("multipart/form-data; boundary=b"));
        assert_eq!(
            out,
            "--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"key.pem\"\r\nContent-Type: application/octet-stream\r\n\r\n[redacted]\r\n\r\n--b\r\nContent-Disposition: form-data; name=\"note\"\r\n\r\nline one\r\nline two\r\n--b--\r\n"
        );
    }

    #[test]
    fn multipart_json_part_and_multi_line_password() {
        let mut r = Redactor::new();
        let body = "--b\r\nContent-Disposition: form-data; name=\"operations\"\r\nContent-Type: application/json\r\n\r\n{\"variables\":{\"auth\":{\"user\":\"sam\"}}}\r\n--b\r\nContent-Disposition: form-data; name=\"password\"\r\n\r\npart one\r\npart two\r\n--b--\r\nsent with token=SECRET_EPI";
        let out = r.redact_body(body, Some("multipart/form-data; boundary=b"));
        assert!(
            !out.contains("sam") && !out.contains("part one") && !out.contains("part two"),
            "{out}"
        );
        assert!(
            out.ends_with("name=\"password\"\r\n\r\n[redacted]\r\n--b--\r\nsent with token=[redacted]"),
            "{out}"
        );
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
