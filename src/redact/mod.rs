//! Redaction, applied before any recorded event is written to disk.
//!
//! Secrets are found in three ways:
//! - by name: header names, and keys in JSON, form bodies, URLs and
//!   `key=value` text ([`rules`]);
//! - by shape: bearer tokens, JWTs, prefixed API keys and private keys in free
//!   text, header values and URLs;
//! - by value: a token-like value masked by name or shape is remembered and
//!   masked wherever it appears again later in the session, in text, values
//!   and URLs ([`memory`]).
//!
//! Event types the redactor does not know are dropped rather than kept
//! ([`Verdict::Drop`]), so adding a new event to the recorder needs a matching
//! rule in [`cdp`].
//!
//! Conventions: methods that take `&str` return the redacted copy; methods that
//! take `&mut Value` redact in place.

mod body;
mod cdp;
mod memory;
pub(crate) mod rules;
mod url;

use memory::SecretMemory;
use rules::KeyContext;
use serde_json::Value;

/// The text that replaces every redacted value.
pub const MASK: &str = "[redacted]";

/// Whether a recorded event is kept (after redaction) or dropped.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Keep,
    Drop,
}

/// Redacts the events of one session and counts what it replaced.
#[derive(Debug, Default)]
pub struct Redactor {
    count: usize,
    memory: SecretMemory,
}

impl Redactor {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// How many values have been masked so far. A value masked in several
    /// places counts once per place, so this is approximate.
    pub fn count(&self) -> usize {
        self.count
    }

    /// Masks one secret, remembering it for the by-value pass, and returns the mask.
    fn mask(&mut self, secret: &str) -> String {
        self.memory.remember(secret);
        self.mask_only(secret)
    }

    /// Masks a value without remembering it, for values that are rarely reused
    /// elsewhere and churn a lot (most cookies).
    fn mask_only(&mut self, _value: &str) -> String {
        self.count += 1;
        MASK.to_string()
    }

    /// Redacts free text: remembered secrets, URLs inside the text, token shapes
    /// and `key=value` pairs with sensitive key names.
    pub fn redact_text(&mut self, text: &str) -> String {
        let (mut out, hits) = self.memory.mask_in(text, MASK);
        self.count += hits;
        if rules::URL_IN_TEXT.is_match(&out) {
            out = rules::URL_IN_TEXT
                .replace_all(&out, |caps: &regex::Captures| self.redact_url(&caps[0]))
                .into_owned();
        }
        out = self.mask_token_shapes(&out);
        self.mask_key_values(&out)
    }

    /// Masks token shapes (bearer tokens, JWTs, API keys) and remembered values,
    /// without the URL and `key=value` passes. Used on URLs themselves.
    fn mask_token_shapes(&mut self, text: &str) -> String {
        let mut out = text.to_string();
        for shape in rules::TOKEN_SHAPES.iter() {
            out = self.mask_matches(&shape.pattern, &out, |value| {
                !shape.needs_token_like_value || memory::looks_like_token(value) || value.contains('=')
            });
        }
        out
    }

    /// Replaces the first capture group of each match that `accept` agrees with.
    fn mask_matches(&mut self, pattern: &regex::Regex, text: &str, accept: impl Fn(&str) -> bool) -> String {
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for caps in pattern.captures_iter(text) {
            let Some(secret) = caps.get(1) else { continue };
            if text[secret.start()..].starts_with(MASK) || !accept(secret.as_str()) {
                continue;
            }
            out.push_str(&text[last..secret.start()]);
            out.push_str(&self.mask(secret.as_str()));
            last = secret.end();
        }
        if last == 0 {
            return text.to_string();
        }
        out.push_str(&text[last..]);
        out
    }

    /// `password=...`, `auth_token: "..."`, `"otp": "..."` in free text.
    fn mask_key_values(&mut self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for caps in rules::KEY_VALUE_IN_TEXT.captures_iter(text) {
            let key = &caps[1];
            let Some(value) = caps.get(2).or_else(|| caps.get(3)).or_else(|| caps.get(4)) else {
                continue;
            };
            let masked_already = text[value.start()..].starts_with(MASK);
            if value.as_str().is_empty() || masked_already || !rules::is_sensitive_key(key, KeyContext::Data)
            {
                continue;
            }
            out.push_str(&text[last..value.start()]);
            out.push_str(&self.mask(value.as_str()));
            last = value.end();
        }
        if last == 0 {
            return text.to_string();
        }
        out.push_str(&text[last..]);
        out
    }

    /// Whether a value looks like a token, whatever key it is stored under.
    fn looks_like_token(&self, value: &str) -> bool {
        self.memory.contains(value)
            || rules::TOKEN_SHAPES
                .iter()
                .any(|shape| !shape.needs_token_like_value && shape.pattern.is_match(value))
    }

    /// Redacts a header map (`{"Authorization": "..."}`) in place.
    ///
    /// `Authorization` keeps its scheme (`Bearer [redacted]`), cookies keep
    /// their names (`sid=[redacted]; theme=[redacted]`), URL headers such as
    /// `Referer`, `Location` and `:path` get URL redaction, and every other
    /// value is scanned as free text.
    pub fn redact_headers(&mut self, headers: &mut Value) {
        let Value::Object(map) = headers else { return };
        for (name, value) in map.iter_mut() {
            let Value::String(text) = value else { continue };
            if text.is_empty() {
                continue;
            }
            *text = if rules::is_cookie_header(name) {
                self.redact_cookies(name, text)
            } else if rules::keeps_auth_scheme(name) {
                self.redact_credential(text)
            } else if rules::is_sensitive_header(name) {
                self.mask(text)
            } else if rules::is_url_header(name) {
                self.redact_url(text)
            } else {
                self.redact_text(text)
            };
        }
    }

    /// `Bearer abc` becomes `Bearer [redacted]`; a bare value becomes `[redacted]`.
    fn redact_credential(&mut self, value: &str) -> String {
        match value.split_once(' ') {
            Some((scheme, secret))
                if scheme.len() <= 12 && scheme.chars().all(|c| c.is_ascii_alphabetic()) =>
            {
                format!("{scheme} {}", self.mask(secret))
            }
            _ => self.mask(value),
        }
    }

    /// Masks every cookie value, keeping cookie names and `Set-Cookie`
    /// attributes. Chrome joins several `Set-Cookie` headers with newlines.
    /// Values of cookies with sensitive names (session, sid, token) are also
    /// remembered for the by-value pass.
    fn redact_cookies(&mut self, header: &str, value: &str) -> String {
        let set_cookie = header.eq_ignore_ascii_case("set-cookie");
        value
            .split('\n')
            .map(|line| {
                line.split(';')
                    .enumerate()
                    .map(|(i, part)| {
                        // In Set-Cookie only the first pair is the cookie; the rest are attributes.
                        let is_cookie = !set_cookie || i == 0;
                        match part.split_once('=') {
                            Some((name, secret)) if is_cookie && !secret.trim().is_empty() => {
                                let mask = if rules::is_sensitive_key(name.trim(), KeyContext::Data) {
                                    self.mask(secret)
                                } else {
                                    self.mask_only(secret)
                                };
                                format!("{name}={mask}")
                            }
                            // A cookie without a name is all value.
                            None if is_cookie && !part.trim().is_empty() => {
                                let leading = &part[..part.len() - part.trim_start().len()];
                                format!("{leading}{}", self.mask(part.trim()))
                            }
                            _ => part.to_string(),
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(";")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Redacts a JSON value in place: values under sensitive keys, URLs in
    /// URL-valued fields, and secrets in every string.
    pub fn redact_json(&mut self, value: &mut Value) {
        match value {
            Value::Object(map) => {
                // Console objects arrive as Chrome property previews:
                // {"name": "password", "type": "string", "value": "hunter2"}.
                let preview_of_secret = map
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| rules::is_sensitive_key(name, KeyContext::Data));
                for (key, child) in map.iter_mut() {
                    let secret_value = preview_of_secret && key == "value";
                    match child {
                        _ if secret_value || rules::is_sensitive_key(key, KeyContext::Data) => {
                            self.mask_all(child)
                        }
                        Value::String(text) if is_url_key(key) => *text = self.redact_url_or_text(text),
                        _ => self.redact_json(child),
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.redact_json(item)),
            Value::String(text) => *text = self.redact_text(text),
            _ => {}
        }
    }

    /// A field named like a URL may still hold something else, such as a curl command.
    fn redact_url_or_text(&mut self, value: &str) -> String {
        if url::looks_like_url(value) {
            self.redact_url(value)
        } else {
            self.redact_text(value)
        }
    }

    /// Masks every string and number under a sensitive key, at any depth.
    /// Booleans and nulls say nothing secret and are kept.
    fn mask_all(&mut self, value: &mut Value) {
        match value {
            // Already redacted by a field-specific rule, such as "Bearer [redacted]".
            Value::String(text) if text.contains(MASK) => {}
            Value::String(text) if !text.is_empty() => *text = self.mask(text),
            Value::Number(n) => {
                let n = n.to_string();
                *value = Value::String(self.mask(&n));
            }
            Value::Object(map) => map.values_mut().for_each(|child| self.mask_all(child)),
            Value::Array(items) => items.iter_mut().for_each(|child| self.mask_all(child)),
            _ => {}
        }
    }

    /// Redacts one Chrome DevTools Protocol event in place, or says to drop it.
    pub fn redact_cdp_event(&mut self, method: &str, params: &mut Value) -> Verdict {
        cdp::redact(self, method, params)
    }
}

/// Keys whose string values are URLs: `url`, `documentURL`, `redirectUri`, `href`, ...
fn is_url_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.ends_with("url") || lower.ends_with("uri") || lower == "href" || lower == "referrer"
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_masks_nested_secret_objects() {
        let mut r = Redactor::new();
        let mut v = json!({"tokens": {"access": "SECRET_A", "refresh": "SECRET_R"}, "auth": {"user": "x", "pass": "SECRET_P"}});
        r.redact_json(&mut v);
        let out = v.to_string();
        assert!(!out.contains("SECRET"), "{out}");
    }

    #[test]
    fn json_keeps_counts_flags_and_order() {
        let mut r = Redactor::new();
        let mut v = json!({"z": 1, "max_tokens": 1024, "hasPassword": false, "password_min_length": 8,
            "key": "Enter", "code": "ERR_NETWORK", "a": 2});
        let before = v.to_string();
        r.redact_json(&mut v);
        assert_eq!(v.to_string(), before);
        assert_eq!(r.count(), 0);
    }

    #[test]
    fn json_masks_numbers_under_sensitive_keys() {
        let mut r = Redactor::new();
        let mut v = json!({"pin": 1234, "password": 12345678, "otp_code": 456789, "remember": true});
        r.redact_json(&mut v);
        assert_eq!(
            v,
            json!({"pin": MASK, "password": MASK, "otp_code": MASK, "remember": true})
        );
    }

    #[test]
    fn console_property_previews() {
        let mut r = Redactor::new();
        let mut v = json!({"type": "object", "preview": {"properties": [
            {"name": "password", "type": "string", "value": "SECRET_CON"},
            {"name": "email", "type": "string", "value": "a@b.c"}
        ]}});
        r.redact_json(&mut v);
        assert_eq!(v["preview"]["properties"][0]["value"], MASK);
        assert_eq!(v["preview"]["properties"][1]["value"], "a@b.c");
    }

    #[test]
    fn url_fields_inside_json() {
        let mut r = Redactor::new();
        let mut v = json!({
            "documentURL": "https://app.test/reset?token=SECRET_DOC",
            "initiator": {"url": "https://app.test/?jwt=x"},
            "redirectUrl": "reset?token=SECRET_REL",
            "curl": "curl -H 'Authorization: Bearer SECRET_CURL1234'"
        });
        r.redact_json(&mut v);
        assert!(!v.to_string().contains("SECRET"), "{v}");
        assert_eq!(v["initiator"]["url"], "https://app.test/?jwt=[redacted]");
    }

    #[test]
    fn text_masks_secrets_and_keeps_prose() {
        let mut r = Redactor::new();
        let out = r.redact_text(
            "auth Bearer SECRET_BEARER1 and Basic dXNlcjpTRUNSRVQ= then fetch https://api.test/x?token=SECRET_URL password=SECRET_PW",
        );
        assert!(!out.contains("SECRET"), "{out}");
        assert!(!out.contains("dXNlcjpTRUNSRVQ"), "{out}");
        assert!(out.starts_with("auth Bearer [redacted] and Basic [redacted] then fetch https://api.test/x?token=[redacted] password=[redacted]"), "{out}");
    }

    #[test]
    fn prose_is_not_redacted_or_remembered() {
        let mut r = Redactor::new();
        let prose = "Basic authentication required. Invalid token provided. token: undefined";
        assert_eq!(
            r.redact_text(prose),
            "Basic authentication required. Invalid token provided. token: [redacted]"
        );
        assert_eq!(
            r.redact_text("authentication failed for user"),
            "authentication failed for user"
        );
        assert_eq!(r.redact_text("value was undefined"), "value was undefined");
    }

    #[test]
    fn key_values_in_text() {
        let mut r = Redactor::new();
        let out = r.redact_text(
            r#"auth_token=S1 csrf_token: "S2" newPassword=abc;def&next=1 user_password: 'ab cdefgh' otp=123456 status code: 404"#,
        );
        assert_eq!(
            out,
            r#"auth_token=[redacted] csrf_token: "[redacted]" newPassword=[redacted]&next=1 user_password: '[redacted]' otp=[redacted] status code: 404"#
        );
    }

    #[test]
    fn text_leaves_timestamps_alone() {
        let mut r = Redactor::new();
        assert_eq!(r.redact_text("row 1798062486761-0"), "row 1798062486761-0");
        assert_eq!(r.count(), 0);
    }

    #[test]
    fn remembered_values_are_masked_elsewhere() {
        let mut r = Redactor::new();
        let mut h = json!({"X-Api-Key": "k-1234567890abc"});
        r.redact_headers(&mut h);
        assert_eq!(
            r.redact_text("calling with k-1234567890abc"),
            "calling with [redacted]"
        );
        assert_eq!(
            r.redact_url("https://a.test/api/k-1234567890abc/info"),
            "https://a.test/api/[redacted]/info"
        );
    }

    #[test]
    fn ordinary_cookie_values_are_not_remembered() {
        let mut r = Redactor::new();
        let mut h = json!({"Cookie": "consent=accepted-all-2026; theme=dark-mode-v2"});
        r.redact_headers(&mut h);
        assert_eq!(
            r.redact_text("consent accepted-all-2026"),
            "consent accepted-all-2026"
        );
    }

    #[test]
    fn headers() {
        let mut r = Redactor::new();
        let mut h = json!({
            "Authorization": "Bearer SECRET_AUTH",
            "Cookie": "sid=SECRET_SID; theme=dark; SECRET_NAMELESS",
            "Set-Cookie": "sid=SECRET_NEW; Path=/; HttpOnly\nlang=en; Path=/",
            "Referer": "https://app.test/reset?token=SECRET_REF",
            "Location": "https://app.test/cb?code=SECRET_CODE#id_token=SECRET_LOC",
            ":path": "/cb?code=SECRET_PATH&state=1",
            "Refresh": "5; url=https://a.test/?token=SECRET_REFRESH",
            "X-Api-Key": "abc defghijk",
            "X-Custom": "Bearer SECRET_CUSTOM1",
            "Accept": "application/json",
            "X-Empty-Token": ""
        });
        r.redact_headers(&mut h);
        assert!(!h.to_string().contains("SECRET"), "{h}");
        assert_eq!(h["Authorization"], "Bearer [redacted]");
        assert_eq!(h["Cookie"], "sid=[redacted]; theme=[redacted]; [redacted]");
        assert_eq!(
            h["Set-Cookie"],
            "sid=[redacted]; Path=/; HttpOnly\nlang=[redacted]; Path=/"
        );
        assert_eq!(h[":path"], "/cb?code=[redacted]&state=1");
        assert_eq!(h["X-Api-Key"], MASK);
        assert_eq!(h["Accept"], "application/json");
        assert_eq!(h["X-Empty-Token"], "");
    }

    #[test]
    fn token_shapes() {
        let mut r = Redactor::new();
        for secret in [
            "sk-proj-abcdefghijklmnopqrstuvwx",
            "sk-ant-api03-abcdefghijklmnopqrstu",
            "ASIAABCDEFGHIJKLMNOP",
            "hf_abcdefghijklmnopqrstuvwxyzABCDEF",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEow\n-----END RSA PRIVATE KEY-----",
        ] {
            let out = r.redact_text(&format!("key is {secret} ok"));
            assert_eq!(out, "key is [redacted] ok", "{secret}");
        }
    }

    #[test]
    fn already_masked_check_is_exact() {
        let mut r = Redactor::new();
        assert_eq!(r.redact_text("password=[hunter2]"), "password=[redacted]");
    }
}
