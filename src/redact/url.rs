//! URL redaction: query parameters, fragments (including OAuth implicit-flow
//! tokens and hash-router queries), passwords in the authority, path
//! parameters such as `;jsessionid=`, and tokens in the path of reset,
//! verification and invitation links.
//!
//! Works on the text rather than through a URL parser so the rest of the URL
//! is kept exactly as recorded.

use super::memory::{self, Recall};
use super::rules::{self, KeyContext};
use super::{MASK, Redactor};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

static PATH_PARAM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r";([^=;/?#]+)=([^;/?#]*)").expect("path parameter pattern is valid"));

const SCHEMES: [&str; 4] = ["http://", "https://", "ws://", "wss://"];
/// Schemes whose URLs have no query to parse. Their text is still scanned,
/// except for `blob:` URLs and base64 `data:` URLs, which hold no secrets
/// worth the cost of scanning megabytes of encoded bytes.
const OPAQUE_SCHEMES: [&str; 3] = ["data:", "blob:", "javascript:"];
/// How many layers of encoded values (`?next=%2Fcb%3Fnext%3D…`) are opened.
const MAX_NESTING: u8 = 4;
/// Path segments after which random-looking segments are one-time tokens:
/// `/reset/MQ/c4g7xz-5f8a…/` (Django), `/reset-password/3f9a…` (Laravel),
/// `/email/verify/42/9f86…`, `/invite/AbC123xYz789`. Whole segments, compared
/// without case or separators, so a repository named `tokenizers` is not one.
const TOKEN_PATH_WORDS: [&str; 22] = [
    "reset",
    "resetpassword",
    "passwordreset",
    "verify",
    "verifyemail",
    "verification",
    "emailverification",
    "confirm",
    "confirmemail",
    "confirmation",
    "activate",
    "activation",
    "magic",
    "magiclink",
    "invite",
    "invites",
    "invitation",
    "invitations",
    "acceptinvite",
    "token",
    "tokens",
    "unlock",
];

/// Absolute web URLs, paths, and anything with a query or fragment
/// (relative `cb?code=…`, app links `myapp://callback#access_token=…`).
pub(super) fn looks_like_url(value: &str) -> bool {
    let lower = value.get(..12).unwrap_or(value).to_ascii_lowercase();
    !value.contains(char::is_whitespace)
        && (SCHEMES.iter().any(|s| lower.starts_with(s))
            || value.starts_with('/')
            || value.contains(['?', '#']))
}

/// `data:`, `blob:` and `javascript:` URLs, which have no query to parse.
pub(super) fn has_opaque_scheme(url: &str) -> bool {
    let lower = url.get(..12).unwrap_or(url).to_ascii_lowercase();
    OPAQUE_SCHEMES.iter().any(|s| lower.starts_with(s))
}

impl Redactor {
    /// Redacts a URL: query and fragment parameters, a password in the
    /// authority, sensitive path parameters, and token shapes or remembered
    /// secrets anywhere in it. Absolute, relative (`/cb`, `cb?x`, `../cb?x`) and
    /// app-scheme (`myapp://cb#…`) URLs are all handled; `data:` and
    /// `javascript:` URLs are scanned as text.
    pub fn redact_url(&mut self, url: &str) -> String {
        if has_opaque_scheme(url) {
            return self.redact_opaque_url(url);
        }
        let (before_fragment, fragment) = match url.split_once('#') {
            Some((before, fragment)) => (before, Some(fragment)),
            None => (url, None),
        };
        let (base, query) = match before_fragment.split_once('?') {
            Some((base, query)) => (base, Some(query)),
            None => (before_fragment, None),
        };
        let base = if base.contains("://") {
            self.redact_authority_and_path(base)
        } else {
            self.redact_path(base)
        };
        // Tokens in the path or user name: webhook URLs, `ghp_…@github.com`.
        let mut out = self.mask_known_tokens(&base);
        if let Some(query) = query {
            out.push('?');
            out.push_str(&self.redact_query(query));
        }
        if let Some(fragment) = fragment {
            out.push('#');
            out.push_str(&self.redact_fragment(fragment));
        }
        out
    }

    /// Remembered secrets and token shapes, anywhere in a piece of a URL.
    fn mask_known_tokens(&mut self, text: &str) -> String {
        let (masked, hits) = self.memory.mask_in(text, MASK);
        self.count += hits;
        self.mask_token_shapes(&masked)
    }

    /// `data:text/html,…?token=…` and `javascript:` URLs are scanned as text.
    fn redact_opaque_url(&mut self, url: &str) -> String {
        let header = url.split(',').next().unwrap_or(url);
        let base64_data = header.to_ascii_lowercase().ends_with(";base64");
        if url.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("blob:")) || base64_data {
            url.to_string()
        } else {
            self.redact_text(url)
        }
    }

    /// Redacts a URL fragment, with or without its leading `#`:
    /// `access_token=…&state=1`, hash-router `/cb?token=…` and `/reset/<token>`,
    /// and a bare token (`#eyJ…`) all work.
    pub fn redact_fragment(&mut self, fragment: &str) -> String {
        let (hash, body) = match fragment.strip_prefix('#') {
            Some(rest) => ("#", rest),
            None => ("", fragment),
        };
        let body = match body.split_once('?') {
            // `#/cb?token=…` (hash router) or `#access_token=…?x=1`.
            Some((route, query)) => format!("{}?{}", self.redact_route(route), self.redact_query(query)),
            None => self.redact_route(body),
        };
        format!("{hash}{body}")
    }

    /// The part of a fragment before any `?`: a hash-router path (`/reset/<token>`)
    /// or parameters (`access_token=…`, a bare `#<token>`).
    fn redact_route(&mut self, route: &str) -> String {
        if route.starts_with('/') {
            let path = self.redact_path(route);
            self.mask_known_tokens(&path)
        } else {
            self.redact_query(route)
        }
    }

    /// Masks sensitive values in an `a=1&b=2` string (query strings, fragments and
    /// form bodies). A value is masked when its key is sensitive, the value
    /// itself looks like a token, or it holds a secret inside (an encoded URL,
    /// query or JSON, or text with a remembered secret in it). A stray `?`
    /// inside the string also separates pairs.
    pub fn redact_query(&mut self, query: &str) -> String {
        query
            .split_inclusive(['&', '?'])
            .map(|segment| {
                let (pair, separator) = match segment.strip_suffix(['&', '?']) {
                    Some(pair) => (pair, &segment[pair.len()..]),
                    None => (segment, ""),
                };
                format!("{}{separator}", self.redact_pair(pair))
            })
            .collect()
    }

    /// One `key=value` pair, or a bare value without a key (`?<token>`, `#eyJ…`).
    fn redact_pair(&mut self, pair: &str) -> String {
        let (key, value) = match pair.split_once('=') {
            Some((key, value)) => (Some(key), value),
            None => (None, pair),
        };
        if value.is_empty() || value == MASK {
            return pair.to_string();
        }
        let decoded = rules::percent_decode(value);
        let masked = if key.is_some_and(|key| rules::is_sensitive_key(key, KeyContext::Url))
            || self.looks_like_token(&decoded)
        {
            self.mask_key(key.unwrap_or_default(), &decoded)
        } else if self.holds_nested_secret(&decoded) {
            // The secret inside is remembered on its own; the whole value is masked.
            self.mask_only(&decoded)
        } else {
            return pair.to_string();
        };
        match key {
            Some(key) => format!("{key}={masked}"),
            None => masked,
        }
    }

    /// Whether a decoded value holds a secret inside: a URL, query string or
    /// JSON (`?next=%2Freset%3Ftoken%3D…`, `payload={"password":…}`), or text
    /// with a remembered secret, a token shape or a `password: …` pair in it.
    /// Secrets found are remembered but not counted.
    fn holds_nested_secret(&mut self, decoded: &str) -> bool {
        if self.nesting >= MAX_NESTING {
            return false;
        }
        let before = self.count;
        self.nesting += 1;
        let json = if decoded.trim_start().starts_with(['{', '[']) {
            serde_json::from_str::<Value>(decoded).ok()
        } else {
            None
        };
        if let Some(mut json) = json {
            self.redact_json(&mut json);
        } else if looks_like_url(decoded) || decoded.contains("://") {
            let _ = self.redact_url(decoded);
        } else if decoded.contains('=') && !decoded.contains(char::is_whitespace) {
            let _ = self.redact_query(decoded);
        } else {
            let _ = self.redact_text(decoded);
        }
        self.nesting -= 1;
        let found = self.count > before;
        self.count = before;
        found
    }

    /// `scheme://user:password@host/path;params` with the password and
    /// sensitive path parameters masked.
    fn redact_authority_and_path(&mut self, base: &str) -> String {
        let Some((scheme, rest)) = base.split_once("://") else {
            return base.to_string();
        };
        let (authority, path) = match rest.find('/') {
            Some(i) => rest.split_at(i),
            None => (rest, ""),
        };
        let authority = match authority.rsplit_once('@') {
            Some((userinfo, host)) => match userinfo.split_once(':') {
                Some((user, password)) if !password.is_empty() && password != MASK => {
                    let password = rules::percent_decode(password);
                    format!(
                        "{user}:{}@{host}",
                        self.mask_as(&password, Recall::IfPasswordLike)
                    )
                }
                _ => authority.to_string(),
            },
            None => authority.to_string(),
        };
        format!("{scheme}://{authority}{}", self.redact_path(path))
    }

    /// Sensitive path parameters (`;jsessionid=…`) and one-time tokens in the path.
    fn redact_path(&mut self, path: &str) -> String {
        let path = self.redact_path_params(path);
        self.redact_path_tokens(&path)
    }

    /// Masks random-looking segments that follow a reset, verification or
    /// invitation segment ([`TOKEN_PATH_WORDS`]). Plain words and numeric IDs
    /// are kept.
    fn redact_path_tokens(&mut self, path: &str) -> String {
        let mut after_token_word = false;
        let mut changed = false;
        let segments: Vec<String> = path
            .split('/')
            .map(|segment| {
                if after_token_word && segment != MASK && memory::looks_opaque(segment) {
                    changed = true;
                    return self.mask(segment);
                }
                let word: String = segment
                    .chars()
                    .filter(|c| !matches!(c, '-' | '_'))
                    .map(|c| c.to_ascii_lowercase())
                    .collect();
                after_token_word |= TOKEN_PATH_WORDS.contains(&word.as_str());
                segment.to_string()
            })
            .collect();
        if changed {
            segments.join("/")
        } else {
            path.to_string()
        }
    }

    fn redact_path_params(&mut self, path: &str) -> String {
        if !path.contains(';') {
            return path.to_string();
        }
        PATH_PARAM
            .replace_all(path, |caps: &regex::Captures| {
                let (key, value) = (&caps[1], &caps[2]);
                if !value.is_empty() && value != MASK && rules::is_sensitive_key(key, KeyContext::Url) {
                    format!(";{key}={}", self.mask_key(key, value))
                } else {
                    caps[0].to_string()
                }
            })
            .into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redact(url: &str) -> String {
        Redactor::new().redact_url(url)
    }

    #[test]
    fn query_parameters() {
        assert_eq!(
            redact("https://x.test/cb?code=abc&state=1#top"),
            "https://x.test/cb?code=[redacted]&state=1#top"
        );
        assert_eq!(redact("https://x.test/plain"), "https://x.test/plain");
        assert_eq!(
            redact("https://x.test/?country_code=IN"),
            "https://x.test/?country_code=IN"
        );
    }

    #[test]
    fn fragments() {
        assert_eq!(
            redact("https://app.test/cb#access_token=SECRET&token_type=bearer"),
            "https://app.test/cb#access_token=[redacted]&token_type=bearer"
        );
        assert_eq!(
            redact("https://app.test/cb?state=1#id_token=SECRET"),
            "https://app.test/cb?state=1#id_token=[redacted]"
        );
        assert_eq!(
            redact("https://app.test/#/callback?token=SECRET"),
            "https://app.test/#/callback?token=[redacted]"
        );
        assert_eq!(
            redact("https://app.test/docs#install"),
            "https://app.test/docs#install"
        );
    }

    #[test]
    fn token_shaped_values_under_any_key() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJlLXNpZw";
        assert_eq!(
            redact(&format!("https://x.test/?t={jwt}&page=2")),
            "https://x.test/?t=[redacted]&page=2"
        );
    }

    #[test]
    fn userinfo_and_path_params() {
        assert_eq!(
            redact("https://sam:SECRET@x.test/a"),
            "https://sam:[redacted]@x.test/a"
        );
        assert_eq!(
            redact("https://x.test/app;jsessionid=SECRET?x=1"),
            "https://x.test/app;jsessionid=[redacted]?x=1"
        );
    }

    #[test]
    fn encoded_keys_and_stray_question_marks() {
        assert_eq!(
            redact("https://x.test/?api%5Fkey=SECRET"),
            "https://x.test/?api%5Fkey=[redacted]"
        );
        assert_eq!(
            redact("https://x.test/?a=1?token=SECRET"),
            "https://x.test/?a=1?token=[redacted]"
        );
    }

    #[test]
    fn relative_and_other_schemes() {
        assert_eq!(redact("/cb?code=SECRET"), "/cb?code=[redacted]");
        assert_eq!(
            redact("data:text/plain;token=abc"),
            "data:text/plain;token=[redacted]"
        );
        assert_eq!(
            redact("data:image/png;base64,dG9rZW49YWJj"),
            "data:image/png;base64,dG9rZW49YWJj"
        );
        assert_eq!(
            redact("blob:https://x.test/1?token=a"),
            "blob:https://x.test/1?token=a"
        );
    }

    #[test]
    fn opaque_urls_with_slashes_in_text() {
        // `javascript://` is a common no-op link; its text is scanned, not re-parsed as a URL.
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_text("<a href=\"javascript://\">x</a> data://token=abc"),
            "<a href=\"javascript://\">x</a> data://token=[redacted]"
        );
        assert_eq!(redact("javascript://void(0)"), "javascript://void(0)");
    }

    #[test]
    fn fragment_field_on_its_own() {
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_fragment("#access_token=SECRET"),
            "#access_token=[redacted]"
        );
    }

    #[test]
    fn encoded_urls_inside_query_values() {
        assert_eq!(
            redact("https://a.test/login?next=%2Freset%3Ftoken%3DSECRET_NEXT&lang=en"),
            "https://a.test/login?next=[redacted]&lang=en"
        );
        assert_eq!(
            redact("https://a.test/login?redirect=https%3A%2F%2Fb.test%2Fcb%3Faccess_token%3DSECRET_RD"),
            "https://a.test/login?redirect=[redacted]"
        );
        assert_eq!(
            redact("https://a.test/login?next=%2Fdashboard%3Ftab%3D2"),
            "https://a.test/login?next=%2Fdashboard%3Ftab%3D2"
        );
    }

    #[test]
    fn nested_secrets_are_remembered_once_and_counted_once() {
        let mut r = Redactor::new();
        let out = r.redact_url("https://a.test/?next=%2Fcb%3Ftoken%3Dabc123def456ghi");
        assert_eq!(out, "https://a.test/?next=[redacted]");
        assert_eq!(r.count(), 1);
        assert_eq!(r.redact_text("then abc123def456ghi"), "then [redacted]");
    }

    #[test]
    fn already_masked_parts_are_not_counted_again() {
        let mut r = Redactor::new();
        for url in [
            "https://u:[redacted]@a.test/a;jsessionid=[redacted]?token=[redacted]",
            "https://a.test/a;jsessionid=[redacted]",
        ] {
            assert_eq!(r.redact_url(url), url);
        }
        assert_eq!(r.count(), 0);
    }

    #[test]
    fn one_time_tokens_in_the_path() {
        assert_eq!(
            redact("https://app.test/reset/MQ/c4g7xz-5f8a2b1e9d0c3f4a6b7e8d9c0a1b2c3d/"),
            "https://app.test/reset/MQ/[redacted]/"
        );
        assert_eq!(
            redact("https://app.test/reset-password/3f9a1c7e2b4d6f8091a3c5e7f9b1d3f5?email=a%40b.c"),
            "https://app.test/reset-password/[redacted]?email=a%40b.c"
        );
        assert_eq!(
            redact("https://app.test/#/invite/AbC123xYz789?ref=mail"),
            "https://app.test/#/invite/[redacted]?ref=mail"
        );
        // Ordinary paths, and IDs that are not random-looking, are kept.
        for url in [
            "https://app.test/settings/password/edit",
            "https://app.test/api/v1/verify/123456789012",
            "https://app.test/users/a1b2c3d4e5f6a7b8/profile",
            "https://app.test/docs/reset-your-password-in-three-steps",
            "https://github.com/huggingface/tokenizers/commit/9f86d081884c7d659a2feaa0c55ad015a3bf4f1b",
        ] {
            assert_eq!(redact(url), url);
        }
    }

    #[test]
    fn bare_tokens_in_queries_and_fragments() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJlLXNpZw";
        assert_eq!(
            redact(&format!("https://app.test/login?{jwt}")),
            "https://app.test/login?[redacted]"
        );
        assert_eq!(
            redact("https://app.test/cb#ghp_abcdefghijklmnopqrstuvwxyz0123"),
            "https://app.test/cb#[redacted]"
        );
        assert_eq!(
            redact("https://app.test/docs?debug#install"),
            "https://app.test/docs?debug#install"
        );
    }

    #[test]
    fn secrets_inside_ordinary_values() {
        let mut r = Redactor::new();
        let _ = r.redact_body(r#"{"password":"hunter2x"}"#, Some("application/json"));
        assert_eq!(
            r.redact_url("https://a.test/log?msg=login%20failed%20for%20hunter2x&u=sam:hunter2x&lang=en"),
            "https://a.test/log?msg=[redacted]&u=[redacted]&lang=en"
        );
        assert_eq!(
            r.redact_query(r#"payload={"password":"SECRET_RAW"}&theme={"dark":true}"#),
            r#"payload=[redacted]&theme={"dark":true}"#
        );
    }

    #[test]
    fn userinfo_passwords_are_remembered_like_passwords() {
        let mut r = Redactor::new();
        let _ = r.redact_url("https://sam:hunter2@x.test/");
        assert_eq!(r.redact_text("pw hunter2"), "pw [redacted]");
    }
}
