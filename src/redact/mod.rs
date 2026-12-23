//! Redaction, applied before any recorded event is written to disk.
//!
//! It works on structure (header maps, JSON bodies, form bodies, URL query
//! strings) rather than raw text, so numbers such as timestamps are never
//! mistaken for card numbers. Free text only gets the token patterns in
//! [`rules::TOKEN_PATTERNS`].

mod cdp;
pub mod rules;

use serde_json::Value;

/// The text that replaces every redacted value.
pub const MASK: &str = "[redacted]";

/// Redacts values and counts how many it replaced, for the report summary.
#[derive(Debug, Default)]
pub struct Redactor {
    count: usize,
}

impl Redactor {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many values have been redacted so far.
    pub fn count(&self) -> usize {
        self.count
    }

    fn masked(&mut self) -> Value {
        self.count += 1;
        Value::String(MASK.into())
    }

    /// Replaces token-shaped substrings (bearer tokens, JWTs, API keys) in free text.
    pub fn text(&mut self, text: &str) -> String {
        let mut out = text.to_string();
        for pattern in rules::TOKEN_PATTERNS.iter() {
            let hits = pattern.find_iter(&out).count();
            if hits > 0 {
                self.count += hits;
                out = pattern.replace_all(&out, MASK).into_owned();
            }
        }
        out
    }

    /// Masks the values of sensitive query parameters, keeping the rest of the URL.
    pub fn url(&mut self, url: &str) -> String {
        let Some((base, rest)) = url.split_once('?') else {
            return url.to_string();
        };
        let (query, fragment) = match rest.split_once('#') {
            Some((query, fragment)) => (query, Some(fragment)),
            None => (rest, None),
        };
        let mut out = format!("{base}?{}", self.query(query));
        if let Some(fragment) = fragment {
            out.push('#');
            out.push_str(fragment);
        }
        out
    }

    /// Masks sensitive values in an `a=1&b=2` string (query strings and form bodies).
    pub fn query(&mut self, query: &str) -> String {
        query
            .split('&')
            .map(|pair| match pair.split_once('=') {
                Some((key, value)) if rules::is_sensitive_key(key) && !value.is_empty() => {
                    self.count += 1;
                    format!("{key}={MASK}")
                }
                _ => pair.to_string(),
            })
            .collect::<Vec<_>>()
            .join("&")
    }

    /// Masks sensitive entries of a header map (`{"Authorization": "..."}`).
    pub fn headers(&mut self, headers: &mut Value) {
        let Value::Object(map) = headers else { return };
        for (name, value) in map.iter_mut() {
            let empty = value.as_str().is_some_and(str::is_empty);
            if rules::is_sensitive_header(name) && !empty {
                *value = self.masked();
            }
        }
    }

    /// Walks a JSON value: masks scalars under sensitive keys and scans strings for tokens.
    pub fn json(&mut self, value: &mut Value) {
        match value {
            Value::Object(map) => {
                for (key, child) in map.iter_mut() {
                    let scalar = !(child.is_object() || child.is_array() || child.is_null());
                    if scalar && rules::is_sensitive_key(key) {
                        *child = self.masked();
                    } else {
                        self.json(child);
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.json(item)),
            Value::String(text) => *text = self.text(text),
            _ => {}
        }
    }

    /// Redacts a request body: JSON, form-encoded, or plain text.
    pub fn body(&mut self, body: &str) -> String {
        if let Ok(mut value) = serde_json::from_str::<Value>(body) {
            self.json(&mut value);
            return value.to_string();
        }
        let looks_like_form = body.contains('=') && !body.chars().any(char::is_whitespace);
        if looks_like_form {
            return self.query(body);
        }
        self.text(body)
    }

    /// Redacts one Chrome DevTools Protocol event in place.
    pub fn cdp_event(&mut self, method: &str, params: &mut Value) {
        cdp::redact(self, method, params);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn url_keeps_safe_params_and_fragment() {
        let mut r = Redactor::new();
        assert_eq!(
            r.url("https://x.test/cb?code=abc&state=1#top"),
            "https://x.test/cb?code=[redacted]&state=1#top"
        );
        assert_eq!(r.url("https://x.test/plain"), "https://x.test/plain");
        assert_eq!(r.count(), 1);
    }

    #[test]
    fn json_body() {
        let mut r = Redactor::new();
        let out = r.body(r#"{"email":"a@b.c","password":"hunter2","profile":{"apiKey":"k1"}}"#);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["password"], MASK);
        assert_eq!(v["profile"]["apiKey"], MASK);
        assert_eq!(v["email"], "a@b.c");
        assert_eq!(r.count(), 2);
    }

    #[test]
    fn form_body() {
        let mut r = Redactor::new();
        assert_eq!(
            r.body("user=sam&password=x&remember=1"),
            "user=sam&password=[redacted]&remember=1"
        );
    }

    #[test]
    fn timestamps_are_left_alone() {
        let mut r = Redactor::new();
        let mut v = json!({"t": 1798062486761u64, "id": "1798062486761", "msg": "row 1798062486761-0"});
        let before = v.clone();
        r.json(&mut v);
        assert_eq!(v, before);
        assert_eq!(r.count(), 0);
    }

    #[test]
    fn tokens_in_free_text() {
        let mut r = Redactor::new();
        let out = r.text("sending Bearer test-token-abc with eyJhbGciOi.eyJzdWIiOi.c2lnbmF0dXJl");
        assert!(!out.contains("test-token-abc"));
        assert!(!out.contains("eyJhbGciOi"));
        assert_eq!(r.count(), 2);
    }

    #[test]
    fn headers_skip_empty_values() {
        let mut r = Redactor::new();
        let mut h = json!({"Authorization": "", "Cookie": "sid=1", "Accept": "*/*"});
        r.headers(&mut h);
        assert_eq!(h, json!({"Authorization": "", "Cookie": MASK, "Accept": "*/*"}));
        assert_eq!(r.count(), 1);
    }
}
