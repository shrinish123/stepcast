//! Redaction, applied before any recorded event is written to disk.
//!
//! Secrets are found in three ways:
//! - by name: header names, and keys in JSON, form bodies and URLs ([`rules`]);
//! - by shape: bearer tokens, JWTs and prefixed API keys in free text and values;
//! - by value: a value masked by name or shape (8 characters or more) is
//!   remembered and masked wherever it appears again in the session, such as an
//!   auth header value that later shows up in a console message.
//!
//! Event types the redactor does not know are dropped rather than kept
//! ([`Verdict::Drop`]), so adding a new event to the recorder needs a matching
//! redaction rule here.
//!
//! Conventions: methods that take `&str` return the redacted copy; methods that
//! take `&mut Value` redact in place.

mod body;
mod cdp;
pub(crate) mod rules;
mod url;

use rules::KeyContext;
use serde_json::Value;

/// The text that replaces every redacted value.
pub const MASK: &str = "[redacted]";

/// Values shorter than this are not remembered for the by-value pass, so
/// short masked values like `1234` do not wipe unrelated text.
const MIN_REMEMBERED_LEN: usize = 8;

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
    remembered: Vec<String>,
}

impl Redactor {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// How many values have been masked so far. A value masked in several
    /// places counts once per place.
    pub fn count(&self) -> usize {
        self.count
    }

    /// Records one masked value and returns the mask.
    fn mask(&mut self, secret: &str) -> String {
        self.count += 1;
        let secret = secret.trim();
        if secret.len() >= MIN_REMEMBERED_LEN
            && secret != MASK
            && !self.remembered.iter().any(|s| s == secret)
        {
            self.remembered.push(secret.to_string());
        }
        MASK.to_string()
    }

    fn is_remembered(&self, value: &str) -> bool {
        self.remembered.iter().any(|s| s == value.trim())
    }

    /// Redacts free text: remembered secrets, URLs inside the text, token shapes
    /// and `key=value` pairs with sensitive key names.
    pub fn redact_text(&mut self, text: &str) -> String {
        let mut out = text.to_string();
        for secret in self.remembered.clone() {
            let hits = out.matches(secret.as_str()).count();
            if hits > 0 {
                self.count += hits;
                out = out.replace(secret.as_str(), MASK);
            }
        }
        if rules::URL_IN_TEXT.is_match(&out) {
            out = rules::URL_IN_TEXT
                .replace_all(&out, |caps: &regex::Captures| self.redact_url(&caps[0]))
                .into_owned();
        }
        for pattern in rules::TOKEN_SHAPES.iter() {
            out = self.mask_capture(pattern, &out);
        }
        self.mask_capture(&rules::KEY_VALUE_IN_TEXT, &out)
    }

    /// Replaces the first capture group of each match, keeping the rest.
    fn mask_capture(&mut self, pattern: &regex::Regex, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for caps in pattern.captures_iter(text) {
            let Some(secret) = caps.get(1) else { continue };
            if secret.as_str().starts_with('[') {
                continue; // already masked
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

    /// Whether a value looks like a token, whatever key it is stored under.
    fn looks_like_token(&self, value: &str) -> bool {
        self.is_remembered(value) || rules::TOKEN_SHAPES.iter().any(|p| p.is_match(value))
    }

    /// Redacts a header map (`{"Authorization": "..."}`) in place.
    ///
    /// Credential headers keep their scheme (`Bearer [redacted]`), cookies keep
    /// their names (`sid=[redacted]; theme=[redacted]`), URL headers such as
    /// `Referer` and `Location` get URL redaction, and every other value is
    /// scanned for token shapes.
    pub fn redact_headers(&mut self, headers: &mut Value) {
        let Value::Object(map) = headers else { return };
        for (name, value) in map.iter_mut() {
            let Value::String(text) = value else { continue };
            if text.is_empty() {
                continue;
            }
            *text = if rules::is_cookie_header(name) {
                self.redact_cookies(name, text)
            } else if rules::is_sensitive_header(name) {
                self.redact_credential(text)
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

    /// Masks every cookie value, keeping cookie names and `Set-Cookie` attributes.
    /// Chrome joins several `Set-Cookie` headers with newlines.
    fn redact_cookies(&mut self, header: &str, value: &str) -> String {
        let set_cookie = header.eq_ignore_ascii_case("set-cookie");
        value
            .split('\n')
            .map(|line| {
                line.split(';')
                    .enumerate()
                    .map(|(i, part)| match part.split_once('=') {
                        // In Set-Cookie only the first pair is the cookie; the rest are attributes.
                        Some((name, secret)) if !set_cookie || i == 0 => {
                            if secret.trim().is_empty() {
                                part.to_string()
                            } else {
                                format!("{name}={}", self.mask(secret))
                            }
                        }
                        _ => part.to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join(";")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Redacts a JSON value in place: values under sensitive keys, URLs in
    /// URL-valued fields, and token shapes in every string.
    pub fn redact_json(&mut self, value: &mut Value) {
        match value {
            Value::Object(map) => {
                // Console objects arrive as Chrome property previews:
                // {"name": "password", "type": "string", "value": "hunter2"}.
                let named_secret = map
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| rules::is_sensitive_key(name, KeyContext::Data))
                    .map(str::to_string);
                for (key, child) in map.iter_mut() {
                    if let Some(name) = named_secret.as_deref().filter(|_| key == "value") {
                        self.mask_all(name, child);
                    } else if rules::is_sensitive_key(key, KeyContext::Data) {
                        self.mask_all(key, child);
                    } else if is_url_key(key) && child.is_string() {
                        if let Value::String(url) = child {
                            *url = self.redact_url(url);
                        }
                    } else {
                        self.redact_json(child);
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.redact_json(item)),
            Value::String(text) => *text = self.redact_text(text),
            _ => {}
        }
    }

    /// Masks every string under a sensitive key, at any depth. Numbers are
    /// masked only for keys that usually hold numeric secrets (PINs, codes).
    fn mask_all(&mut self, key: &str, value: &mut Value) {
        match value {
            Value::String(text) if !text.is_empty() => *text = self.mask(text),
            Value::Number(n) if rules::is_numeric_secret(key) => {
                let n = n.to_string();
                *value = Value::String(self.mask(&n));
            }
            Value::Object(map) => map.values_mut().for_each(|child| self.mask_all(key, child)),
            Value::Array(items) => items.iter_mut().for_each(|child| self.mask_all(key, child)),
            _ => {}
        }
    }

    /// Redacts one Chrome DevTools Protocol event in place, or says to drop it.
    pub fn redact_cdp_event(&mut self, method: &str, params: &mut Value) -> Verdict {
        cdp::redact(self, method, params)
    }
}

/// Keys whose string values are URLs: `url`, `documentURL`, `initiatorUrl`, `href`, ...
fn is_url_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.ends_with("url") || key.ends_with("uri") || key == "href" || key == "referrer"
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
    fn json_masks_numeric_secrets_only_for_numeric_keys() {
        let mut r = Redactor::new();
        let mut v = json!({"pin": 1234, "password": 99, "otp_code": 456789});
        r.redact_json(&mut v);
        assert_eq!(v, json!({"pin": MASK, "password": 99, "otp_code": MASK}));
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
        let mut v = json!({"documentURL": "https://app.test/reset?token=SECRET_DOC", "initiator": {"url": "https://app.test/?jwt=x"}});
        r.redact_json(&mut v);
        assert!(!v.to_string().contains("SECRET_DOC"));
        assert_eq!(v["initiator"]["url"], "https://app.test/?jwt=[redacted]");
    }

    #[test]
    fn text_tokens_urls_and_key_values() {
        let mut r = Redactor::new();
        let out = r.redact_text(
            "auth Bearer SECRET_BEARER1 and Basic dXNlcjpTRUNSRVQ= then fetch https://api.test/x?token=SECRET_URL password=SECRET_PW",
        );
        assert!(!out.contains("SECRET"), "{out}");
        assert!(!out.contains("dXNlcjpTRUNSRVQ"), "{out}");
        assert!(out.contains("Bearer [redacted]"), "{out}");
        assert!(out.contains("https://api.test/x?token=[redacted]"), "{out}");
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
        let mut h = json!({"X-Api-Key": "k-1234567890"});
        r.redact_headers(&mut h);
        assert_eq!(
            r.redact_text("calling with k-1234567890"),
            "calling with [redacted]"
        );
    }

    #[test]
    fn headers() {
        let mut r = Redactor::new();
        let mut h = json!({
            "Authorization": "Bearer SECRET_AUTH",
            "Cookie": "sid=SECRET_SID; theme=dark",
            "Set-Cookie": "sid=SECRET_NEW; Path=/; HttpOnly\nlang=en; Path=/",
            "Referer": "https://app.test/reset?token=SECRET_REF",
            "Location": "https://app.test/cb?code=SECRET_CODE#id_token=SECRET_LOC",
            "X-Custom": "Bearer SECRET_CUSTOM1",
            "Accept": "application/json",
            "X-Empty-Token": ""
        });
        r.redact_headers(&mut h);
        assert!(!h.to_string().contains("SECRET"), "{h}");
        assert_eq!(h["Authorization"], "Bearer [redacted]");
        assert_eq!(h["Cookie"], "sid=[redacted]; theme=[redacted]");
        assert_eq!(
            h["Set-Cookie"],
            "sid=[redacted]; Path=/; HttpOnly\nlang=[redacted]; Path=/"
        );
        assert_eq!(h["Accept"], "application/json");
        assert_eq!(h["X-Empty-Token"], "");
    }
}
