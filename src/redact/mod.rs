//! Redaction, applied before any recorded event is written to disk.
//!
//! Secrets are found in three ways:
//! - by name: header names, and keys in JSON, form bodies, URLs and
//!   `key=value` text ([`rules`]);
//! - by shape: bearer tokens, JWTs, prefixed API keys and private keys in free
//!   text, header values and URLs;
//! - by value: a value masked by name or shape is remembered and masked
//!   wherever it appears again later in the session, in text, values and URLs
//!   ([`memory`]).
//!
//! Event types the redactor does not know are dropped rather than kept
//! ([`Verdict::Drop`]), so adding a new event to the recorder needs a matching
//! rule in [`cdp`].
//!
//! Conventions: methods that take `&str` return the redacted copy; methods that
//! take `&mut Value` redact in place.
//!
//! Known limitation: a JSON body in which something was masked is written back
//! through `serde_json`, so integers wider than 64 bits lose precision there.
//! Bodies with nothing to mask are returned exactly as recorded.

mod body;
mod cdp;
mod memory;
pub(crate) mod rules;
mod url;

use memory::{Recall, SecretMemory};
use rules::KeyContext;
use serde_json::Value;
use std::ops::Range;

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
    /// How deep the redactor is inside encoded values (`?next=%2Fcb%3Ftoken%3D…`).
    nesting: u8,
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

    /// Masks one secret found by shape, remembering it if it looks like a token.
    fn mask(&mut self, secret: &str) -> String {
        self.mask_as(secret, Recall::IfTokenLike)
    }

    /// Masks the value of a sensitive key, remembering it as the key allows
    /// (passwords even when short, signatures never).
    fn mask_key(&mut self, key: &str, secret: &str) -> String {
        self.mask_as(secret, rules::recall_for(key))
    }

    /// Masks a value without remembering it, for values that are rarely reused
    /// elsewhere and churn a lot (most cookies).
    fn mask_only(&mut self, value: &str) -> String {
        self.mask_as(value, Recall::Never)
    }

    /// Counts one masked value and remembers it as `recall` allows.
    fn mask_as(&mut self, secret: &str, recall: Recall) -> String {
        if secret.contains(MASK) {
            // Part of the value was masked by an earlier rule (`AKIA…:[redacted]`);
            // remember the rest on its own.
            for piece in secret.split(MASK) {
                self.memory
                    .remember(piece.trim_matches(|c: char| !c.is_alphanumeric()), recall);
            }
        } else {
            self.memory.remember(secret, recall);
        }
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
                .replace_all(&out, |caps: &regex::Captures| {
                    // A `data://` or `javascript://` URL is redacted as text, by the
                    // passes below; redacting it as a URL would come back here.
                    if url::has_opaque_scheme(&caps[0]) {
                        caps[0].to_string()
                    } else {
                        self.redact_url(&caps[0])
                    }
                })
                .into_owned();
        }
        out = self.mask_token_shapes(&out);
        self.mask_key_values(&out)
    }

    /// Masks token shapes (bearer tokens, JWTs, API keys), without the URL and
    /// `key=value` passes. Used on URLs themselves.
    fn mask_token_shapes(&mut self, text: &str) -> String {
        let mut out = text.to_string();
        for shape in rules::TOKEN_SHAPES.iter() {
            out = self.mask_matches(&shape.pattern, &out, |value| {
                !shape.needs_token_like_value || rules::looks_like_credential(value)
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
            if secret.as_str() == MASK || !accept(secret.as_str()) {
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

    /// `password=...`, `auth_token: "..."`, `"otp": "..."` and
    /// `Authorization: Basic ...` in free text.
    fn mask_key_values(&mut self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for caps in rules::KEY_VALUE_IN_TEXT.captures_iter(text) {
            let key = &caps[1];
            let Some(value) = (2..=5).find_map(|group| caps.get(group)) else {
                continue;
            };
            // A GraphQL variable definition, `($password: String!)`, names a type
            // (unlike a shell or PHP assignment, `$password = "…"`).
            let key_span = caps.get(1).map_or(0..0, |m| m.range());
            if text[..key_span.start].ends_with('$') && text[key_span.end..value.start()].contains(':') {
                continue;
            }
            let bare = caps.get(5).is_some();
            let Some(span) = secret_span(text, key, value.range(), bare) else {
                continue;
            };
            // A credential after `Authorization: Basic` can run past the next match.
            if span.start < last {
                continue;
            }
            out.push_str(&text[last..span.start]);
            out.push_str(&self.mask_key(key, &text[span.clone()]));
            last = span.end;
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
    /// `Referer`, `Location` and `:path` get URL redaction, auth challenges
    /// (`WWW-Authenticate`) are kept, and every other value is scanned as free
    /// text.
    pub fn redact_headers(&mut self, headers: &mut Value) {
        let Value::Object(map) = headers else { return };
        for (name, value) in map.iter_mut() {
            let Value::String(text) = value else { continue };
            if text.is_empty() || rules::is_challenge_header(name) {
                continue;
            }
            *text = if rules::is_cookie_header(name) {
                self.redact_cookies(name, text)
            } else if rules::keeps_auth_scheme(name) {
                self.redact_credential(name, text)
            } else if rules::is_sensitive_header(name) {
                self.mask_key(name, text)
            } else if rules::is_url_header(name) {
                self.redact_url(text)
            } else {
                self.redact_text(text)
            };
        }
    }

    /// `Bearer abc` becomes `Bearer [redacted]`; a bare value becomes `[redacted]`.
    fn redact_credential(&mut self, header: &str, value: &str) -> String {
        if is_masked(value) {
            return value.to_string();
        }
        match value.split_once(' ') {
            Some((scheme, secret)) if rules::is_scheme_word(scheme) => {
                format!("{scheme} {}", self.mask_key(header, secret))
            }
            _ => self.mask_key(header, value),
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
                                format!("{name}={}", self.mask_cookie_value(name.trim(), secret))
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

    /// Masks one cookie value, remembering it only when the cookie's name is
    /// sensitive (session, sid, token): other cookies churn and are rarely
    /// repeated elsewhere.
    fn mask_cookie_value(&mut self, name: &str, value: &str) -> String {
        if value == MASK {
            MASK.to_string()
        } else if rules::is_sensitive_key(name, KeyContext::Data) {
            self.mask_key(name, value)
        } else {
            self.mask_only(value)
        }
    }

    /// Redacts a JSON value in place: values under sensitive keys, URLs in
    /// URL-valued fields, and secrets in every string.
    pub fn redact_json(&mut self, value: &mut Value) {
        match value {
            Value::Object(map) => {
                let secret_preview = console_preview_of_secret(map);
                for (key, child) in map.iter_mut() {
                    if let (Some(name), "value" | "valuePreview") = (secret_preview.as_deref(), key.as_str())
                    {
                        self.mask_preview(child, rules::recall_for(name));
                        continue;
                    }
                    match child {
                        Value::Number(_) if rules::is_counter_key(key) => {}
                        _ if rules::is_sensitive_key(key, KeyContext::Data) => {
                            self.mask_all(child, rules::recall_for(key))
                        }
                        Value::String(text) if is_url_key(key) => *text = self.redact_url_or_text(text),
                        Value::String(text)
                            if rules::may_hold_card_number(key) && rules::is_card_number(text) =>
                        {
                            *text = self.mask(text)
                        }
                        Value::Number(n)
                            if rules::may_hold_card_number(key) && rules::is_card_number(&n.to_string()) =>
                        {
                            self.mask_leaf(child, Recall::IfTokenLike)
                        }
                        _ => self.redact_json(child),
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.redact_json(item)),
            Value::String(text) => *text = self.redact_text(text),
            _ => {}
        }
    }

    /// Masks what a console preview of a sensitive name shows: a property's
    /// `value`, a Map entry's `value` preview, and the properties inside an
    /// object or array preview (`valuePreview`). Property names and types are
    /// kept, so the report still shows the shape of what was logged.
    fn mask_preview(&mut self, preview: &mut Value, recall: Recall) {
        match preview {
            Value::Object(fields) => {
                for (field, child) in fields.iter_mut() {
                    match field.as_str() {
                        "name" | "type" | "subtype" | "className" | "overflow" => {}
                        _ => self.mask_preview(child, recall),
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.mask_preview(item, recall)),
            leaf => self.mask_leaf(leaf, recall),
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
    /// Booleans, nulls and counts (`{"tokens_details": {"cached_tokens": 0}}`)
    /// say nothing secret and are kept. Nested leaves are remembered as their
    /// own key allows, or only if they look random when their key is ordinary
    /// (`{"session": {"expires_at": …}}`).
    fn mask_all(&mut self, value: &mut Value, recall: Recall) {
        match value {
            Value::Object(map) => {
                for (key, child) in map.iter_mut() {
                    if child.is_number() && rules::is_counter_key(key) {
                        continue;
                    }
                    let recall = if rules::is_sensitive_key(key, KeyContext::Data) {
                        rules::recall_for(key)
                    } else {
                        Recall::IfOpaque
                    };
                    self.mask_all(child, recall);
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|child| self.mask_all(child, recall)),
            leaf => self.mask_leaf(leaf, recall),
        }
    }

    /// Masks one string or number, unless it is already masked.
    fn mask_leaf(&mut self, value: &mut Value, recall: Recall) {
        match value {
            Value::String(text) if !text.is_empty() && !is_masked(text) => {
                *text = self.mask_as(text, recall);
            }
            Value::Number(n) => {
                let n = n.to_string();
                *value = Value::String(self.mask_as(&n, recall));
            }
            _ => {}
        }
    }

    /// Redacts one Chrome DevTools Protocol event in place, or says to drop it.
    pub fn redact_cdp_event(&mut self, method: &str, params: &mut Value) -> Verdict {
        cdp::redact(self, method, params)
    }
}

/// Where the secret of a `key: value` match in free text is, if it has one.
/// `bare` values are unquoted, so they can be prose or a scheme word.
fn secret_span(text: &str, key: &str, value: Range<usize>, bare: bool) -> Option<Range<usize>> {
    if !rules::is_sensitive_key(key, KeyContext::Data) {
        return None;
    }
    let mut span = value;
    // A bare value ends at `;`, as in cookie text `sid=abc; theme=dark`.
    if bare && text[span.clone()].ends_with(';') {
        span.end -= 1;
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
        // A GraphQL variable or template placeholder: `login(password: $password)`.
        || (bare && (secret.starts_with('$') || rules::is_prose_word(secret)))
        || (rules::is_counter_key(key) && secret.bytes().all(|b| b.is_ascii_digit()));
    (!ordinary).then_some(span)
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

/// Whether a value is exactly what this module writes in place of a secret:
/// the mask, or an auth scheme followed by it (`Bearer [redacted]`).
fn is_masked(value: &str) -> bool {
    value == MASK
        || value
            .split_once(' ')
            .is_some_and(|(scheme, rest)| rest == MASK && rules::is_scheme_word(scheme))
}

/// The sensitive name of a Chrome console preview, whose `value` is then the secret:
/// a property `{"name": "password", "value": "hunter2"}`, or a Map entry
/// `{"key": {"description": "password"}, "value": {"description": "hunter2"}}`.
fn console_preview_of_secret(map: &serde_json::Map<String, Value>) -> Option<String> {
    let name = map
        .get("name")
        .and_then(Value::as_str)
        .or_else(|| map.get("key")?.get("description")?.as_str())?;
    rules::is_sensitive_key(name, KeyContext::Data).then(|| name.to_string())
}

/// Keys whose string values are URLs: `url`, `documentURL`, `redirectUri`, `href`, ...
fn is_url_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.ends_with("url")
        || lower.ends_with("uri")
        || ["href", "referrer", "referer"].contains(&lower.as_str())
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

    #[test]
    fn authorization_in_text_keeps_its_scheme() {
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_text("curl -H 'Authorization: Basic dXNlcjpwYXNz' https://a.test/"),
            "curl -H 'Authorization: Basic [redacted]' https://a.test/"
        );
        assert_eq!(
            r.redact_text("Authorization: Bearer abcdefghijklmnopqrstuvwxyz"),
            "Authorization: Bearer [redacted]"
        );
        assert_eq!(
            r.redact_text(r#"{"Authorization": "Bearer abcdefghijklmnop"}"#),
            r#"{"Authorization": "Bearer [redacted]"}"#
        );
        assert_eq!(
            r.redact_text("Authorization: Bearer [redacted]"),
            "Authorization: Bearer [redacted]"
        );
    }

    #[test]
    fn partly_masked_values_are_masked_whole() {
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_text("credentials=AKIAIOSFODNN7EXAMPLE:wJalrXUtnFEMIK7MDENGbPxRfiCYEXAMPLEKEY"),
            "credentials=[redacted]"
        );
        // The part not caught by shape is remembered on its own.
        assert_eq!(
            r.redact_text("secret wJalrXUtnFEMIK7MDENGbPxRfiCYEXAMPLEKEY again"),
            "secret [redacted] again"
        );
        assert_eq!(r.redact_text("password=[redacted]tail"), "password=[redacted]");
        let mut v = json!({"password": "[redacted]tail", "token": "Bearer [redacted]", "pin": MASK});
        r.redact_json(&mut v);
        assert_eq!(
            v,
            json!({"password": MASK, "token": "Bearer [redacted]", "pin": MASK})
        );
    }

    #[test]
    fn ordinary_leaves_under_a_sensitive_parent_are_not_remembered() {
        let mut r = Redactor::new();
        let mut v = json!({"session": {"expires_at": "2026-12-24T10:00:00.000Z", "user_id": 123456789012i64,
            "home": "https://app.example.com/dashboard", "id": "sess-00000001-abcdef", "token": "short1"}});
        r.redact_json(&mut v);
        assert_eq!(v["session"]["expires_at"], MASK);
        assert_eq!(
            r.redact_text("at 2026-12-24T10:00:00.000Z user 123456789012 https://app.example.com/dashboard"),
            "at 2026-12-24T10:00:00.000Z user 123456789012 https://app.example.com/dashboard"
        );
        assert_eq!(r.redact_text("id sess-00000001-abcdef"), "id [redacted]");
    }

    #[test]
    fn remembered_values_match_whole_tokens_only() {
        let mut r = Redactor::new();
        let mut v = json!({"token": "123456789012"});
        r.redact_json(&mut v);
        assert_eq!(r.redact_text("id 9123456789012345"), "id 9123456789012345");
        assert_eq!(r.redact_text("id 123456789012."), "id [redacted].");
    }

    #[test]
    fn short_passwords_are_remembered() {
        let mut r = Redactor::new();
        let _ = r.redact_body(
            r#"{"email":"a@b.c","password":"hunter2"}"#,
            Some("application/json"),
        );
        assert_eq!(
            r.redact_text("debug login a@b.c hunter2 / hunter22"),
            "debug login a@b.c [redacted] / hunter22"
        );
        assert_eq!(
            r.redact_url("https://a.test/api?u=a&p=hunter2"),
            "https://a.test/api?u=a&p=[redacted]"
        );
        // Placeholders in password fields are not.
        let _ = r.redact_body(r#"{"password":"undefined"}"#, Some("application/json"));
        assert_eq!(r.redact_text("value was undefined"), "value was undefined");
    }

    #[test]
    fn signatures_are_not_remembered_and_the_cap_forgets_oldest() {
        let mut r = Redactor::new();
        for i in 0..1100 {
            let _ = r.redact_url(&format!(
                "https://bucket.s3.amazonaws.com/img{i}.png?X-Amz-Signature=deadbeef{i:08}cafebabe"
            ));
        }
        assert_eq!(
            r.redact_text("sig deadbeef00000001cafebabe"),
            "sig deadbeef00000001cafebabe"
        );
        for i in 0..1100 {
            let mut h = json!({"X-Api-Key": format!("key-{i:08}-abcdef")});
            r.redact_headers(&mut h);
        }
        let mut h = json!({"Authorization": "Bearer NEWTOKEN_abc123def456ghi789"});
        r.redact_headers(&mut h);
        assert_eq!(
            r.redact_text(r#"{"note": "NEWTOKEN_abc123def456ghi789"}"#),
            r#"{"note": "[redacted]"}"#
        );
    }

    #[test]
    fn ordinary_keys_and_prose_in_text() {
        let mut r = Redactor::new();
        for text in [
            "tokenizer: bert-base",
            "tokens: 1500",
            "secretary: Bob",
            "signatureAlgorithm: RS256",
            "Invalid password: must be 8 characters",
            "password: required",
            "https://a.test/x?q=1&tokenizer=bert",
        ] {
            assert_eq!(r.redact_text(text), text);
        }
        assert_eq!(r.count(), 0);
        let mut v = json!({"tokens": 1500, "refreshTokens": 3});
        r.redact_json(&mut v);
        assert_eq!(v, json!({"tokens": 1500, "refreshTokens": 3}));
    }

    #[test]
    fn session_cookies_and_escaped_json_in_text() {
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_text("document.cookie: _myapp_session=abcDEF123ghiJKL456--deadbeef; theme=dark"),
            "document.cookie: _myapp_session=[redacted]; theme=dark"
        );
        assert_eq!(
            r.redact_text("cookie connect.sid=s%3Aabc123def456.ghi; laravel_session=eyJpdiI6IkFCQyJ9"),
            "cookie connect.sid=[redacted]; laravel_session=[redacted]"
        );
        assert_eq!(
            r.redact_text(r#"body {\"password\":\"SECRET_ESC\",\"x\":1}"#),
            r#"body {\"password\":\"[redacted]\",\"x\":1}"#
        );
        let mut h = json!({"Cookie": "_myapp_session=abcDEF123ghiJKL456--deadbeef"});
        r.redact_headers(&mut h);
        assert_eq!(
            r.redact_text("again abcDEF123ghiJKL456--deadbeef"),
            "again [redacted]"
        );
    }

    #[test]
    fn connection_strings_in_text() {
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_text("connect ECONNREFUSED postgres://admin:S3cretPass@db:5432/app"),
            "connect ECONNREFUSED postgres://admin:[redacted]@db:5432/app"
        );
        assert_eq!(
            r.redact_text("mongodb+srv://app:pw-123456@cluster0.x.net/db and redis://:hunter22@cache:6379"),
            "mongodb+srv://app:[redacted]@cluster0.x.net/db and redis://:[redacted]@cache:6379"
        );
        assert_eq!(
            r.redact_text("s3://AKIAIOSFODNN7EXAMPLE:wJalrXUtnFEMIK7MDENG@bucket/key"),
            "s3://[redacted]:[redacted]@bucket/key"
        );
    }

    #[test]
    fn console_map_entries() {
        let mut r = Redactor::new();
        let mut v = json!({"type": "object", "subtype": "map", "preview": {"entries": [
            {"key": {"type": "string", "description": "password"}, "value": {"type": "string", "description": "hunter2"}},
            {"key": {"type": "string", "description": "theme"}, "value": {"type": "string", "description": "dark"}}
        ]}});
        r.redact_json(&mut v);
        let entries = &v["preview"]["entries"];
        assert_eq!(entries[0]["value"]["description"], MASK);
        assert_eq!(entries[0]["value"]["type"], "string");
        assert_eq!(entries[1]["value"]["description"], "dark");
    }

    #[test]
    fn auth_challenges_cors_and_custom_auth_headers() {
        let mut r = Redactor::new();
        let mut h = json!({
            "Access-Control-Allow-Credentials": "true",
            "Access-Control-Allow-Headers": "Authorization, X-Api-Key",
            "WWW-Authenticate": "Bearer realm=\"example.com\", error=\"invalid_token\"",
            "X-Custom-Auth": "Bearer SECRET12345",
            "X-Foo": "Bearer SECRET12345"
        });
        r.redact_headers(&mut h);
        assert_eq!(h["Access-Control-Allow-Credentials"], "true");
        assert_eq!(h["Access-Control-Allow-Headers"], "Authorization, X-Api-Key");
        assert_eq!(
            h["WWW-Authenticate"],
            "Bearer realm=\"example.com\", error=\"invalid_token\""
        );
        assert_eq!(h["X-Custom-Auth"], "Bearer [redacted]");
        assert_eq!(h["X-Foo"], "Bearer [redacted]");
        assert_eq!(
            r.redact_text("Bearer realm=example.com"),
            "Bearer realm=example.com"
        );
    }

    #[test]
    fn more_token_shapes() {
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_text("using ya29.a0AfH6SMBx3abcdefGHIJKLmnopQRSTuv for drive"),
            "using [redacted] for drive"
        );
        assert_eq!(
            r.redact_text("key: -----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC"),
            "key: [redacted]"
        );
    }

    #[test]
    fn console_previews_of_secret_objects_and_arrays() {
        let mut r = Redactor::new();
        let mut v = json!({"type": "object", "preview": {"type": "object", "properties": [
            {"name": "password", "type": "object", "subtype": "array", "value": "Array(1)",
                "valuePreview": {"type": "object", "subtype": "array", "properties": [
                    {"name": "0", "type": "string", "value": "SECRET_ARR"}]}},
            {"name": "session", "type": "object", "value": "Object",
                "valuePreview": {"type": "object", "properties": [
                    {"name": "id", "type": "string", "value": "SECRET_SESS"}]}}
        ]}});
        r.redact_json(&mut v);
        assert!(!v.to_string().contains("SECRET"), "{v}");
        let session = &v["preview"]["properties"][1]["valuePreview"]["properties"][0];
        assert_eq!(session["name"], "id");
        assert_eq!(session["type"], "string");
    }

    #[test]
    fn ordinary_data_named_like_secrets() {
        let mut r = Redactor::new();
        let mut v = json!({
            "ticket": {"subject": "Printer broken", "priority": "urgent"},
            "tokenUsage": {"promptTokens": 10, "completionTokens": 20},
            "prompt_tokens_details": {"cached_tokens": 0}
        });
        r.redact_json(&mut v);
        assert_eq!(v["ticket"]["subject"], "Printer broken");
        assert_eq!(v["tokenUsage"]["promptTokens"], 10);
        assert_eq!(v["prompt_tokens_details"]["cached_tokens"], 0);
    }

    #[test]
    fn card_numbers_and_recovery_codes() {
        let mut r = Redactor::new();
        let mut v = json!({"card": {"number": "4111 1111 1111 1111", "cvc": "737"},
            "pan": 5555555555554444u64, "recovery_codes": ["abcd-1234", "efgh-5678"],
            "order": {"number": "1234567890123"}, "page": {"number": 2}});
        r.redact_json(&mut v);
        assert_eq!(
            v,
            json!({"card": {"number": MASK, "cvc": MASK}, "pan": MASK, "recovery_codes": [MASK, MASK],
                "order": {"number": "1234567890123"}, "page": {"number": 2}})
        );
        assert_eq!(
            r.redact_body("card[number]=4242424242424242&card[exp_month]=12", None),
            "card[number]=[redacted]&card[exp_month]=12"
        );
    }

    #[test]
    fn graphql_variables_are_kept() {
        let mut r = Redactor::new();
        let query = "mutation Login($password: String!, $otp: String) { login(password: $password, otp: $otp) { token } }";
        assert_eq!(r.redact_text(query), query);
        assert_eq!(r.redact_text("$password = 'hunter2'"), "$password = '[redacted]'");
        assert_eq!(
            r.redact_text(r#"login(password: "hunter2")"#),
            r#"login(password: "[redacted]")"#
        );
    }

    #[test]
    fn a_private_key_without_its_end_line_does_not_mask_the_rest() {
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_text("config:\n-----BEGIN PRIVATE KEY-----\n(paste yours here)\n\nThen run setup."),
            "config:\n[redacted](paste yours here)\n\nThen run setup."
        );
        assert_eq!(
            r.redact_text(
                "PRIVATE_KEY=\"-----BEGIN PRIVATE KEY----- MIIEvQIB ADANBgkq -----END PRIVATE KEY-----\" ok"
            ),
            "PRIVATE_KEY=\"[redacted]\" ok"
        );
        assert_eq!(
            r.redact_text("{\\\"key\\\":\\\"-----BEGIN EC PRIVATE KEY-----\\\\nMHcCAQEE\\\\nIDx9\\\\n-----END EC PRIVATE KEY-----\\\\n\\\"}"),
            "{\\\"key\\\":\\\"[redacted]\\\\n\\\"}"
        );
    }

    #[test]
    fn prose_after_a_key_and_text_after_a_mask() {
        let mut r = Redactor::new();
        for text in [
            "password: String must contain at least 8 character(s)",
            "Error: token: expected string, received undefined",
            "The token: it must be random.",
        ] {
            assert_eq!(r.redact_text(text), text);
        }
        let mut h = json!({"Link": "<https://cdn.test/a.js?token=SECRET_L>; rel=preload"});
        r.redact_headers(&mut h);
        assert_eq!(h["Link"], "<https://cdn.test/a.js?token=[redacted]>; rel=preload");
        assert_eq!(r.count(), 1);
    }

    #[test]
    fn url_keys_include_referer_and_data_urls() {
        let mut r = Redactor::new();
        let mut v = json!({"referer": "https://a.test/?code=SECRET_REF",
            "url": "data:text/html,<a href='?token=SECRET_DATA'>"});
        r.redact_json(&mut v);
        assert!(!v.to_string().contains("SECRET"), "{v}");
        assert_eq!(v["referer"], "https://a.test/?code=[redacted]");
    }
}
