//! URL redaction: query parameters, fragments (including OAuth implicit-flow
//! tokens and hash-router queries), passwords in the authority, and path
//! parameters such as `;jsessionid=`.
//!
//! Works on the text rather than through a URL parser so the rest of the URL
//! is kept exactly as recorded.

use super::rules::{self, KeyContext};
use super::{MASK, Redactor};
use regex::Regex;
use std::sync::LazyLock;

static PATH_PARAM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r";([^=;/?#]+)=([^;/?#]*)").expect("path parameter pattern is valid"));

const SCHEMES: [&str; 4] = ["http://", "https://", "ws://", "wss://"];
/// Schemes whose URLs carry no query secrets worth parsing, only opaque data.
const OPAQUE_SCHEMES: [&str; 3] = ["data:", "blob:", "javascript:"];

/// Absolute web URLs, paths, and anything with a query or fragment
/// (relative `cb?code=…`, app links `myapp://callback#access_token=…`).
pub(super) fn looks_like_url(value: &str) -> bool {
    let lower = value.get(..12).unwrap_or(value).to_ascii_lowercase();
    !value.contains(char::is_whitespace)
        && (SCHEMES.iter().any(|s| lower.starts_with(s))
            || value.starts_with('/')
            || value.contains(['?', '#']))
}

impl Redactor {
    /// Redacts a URL: query and fragment parameters, a password in the
    /// authority, sensitive path parameters, and token shapes or remembered
    /// secrets anywhere in it. Absolute, relative (`/cb`, `cb?x`, `../cb?x`) and
    /// app-scheme (`myapp://cb#…`) URLs are all handled; `data:` and `blob:`
    /// URLs are returned unchanged.
    pub fn redact_url(&mut self, url: &str) -> String {
        let lower = url.get(..12).unwrap_or(url).to_ascii_lowercase();
        if OPAQUE_SCHEMES.iter().any(|s| lower.starts_with(s)) {
            return url.to_string();
        }
        let (before_fragment, fragment) = match url.split_once('#') {
            Some((before, fragment)) => (before, Some(fragment)),
            None => (url, None),
        };
        let (base, query) = match before_fragment.split_once('?') {
            Some((base, query)) => (base, Some(query)),
            None => (before_fragment, None),
        };
        let mut out = if base.contains("://") {
            self.redact_authority_and_path(base)
        } else {
            self.redact_path_params(base)
        };
        // Tokens in the path or user name: magic links, webhook URLs, `ghp_…@github.com`.
        let (masked, hits) = self.memory.mask_in(&out, MASK);
        self.count += hits;
        out = self.mask_token_shapes(&masked);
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

    /// Redacts a URL fragment, with or without its leading `#`:
    /// `access_token=…&state=1` and hash-router `/cb?token=…` both work.
    pub fn redact_fragment(&mut self, fragment: &str) -> String {
        let (hash, body) = match fragment.strip_prefix('#') {
            Some(rest) => ("#", rest),
            None => ("", fragment),
        };
        let body = if let Some((route, query)) = body.split_once('?') {
            // `#/cb?token=…` (hash router) or `#access_token=…?x=1`.
            let route = if route.contains('=') {
                self.redact_query(route)
            } else {
                route.to_string()
            };
            format!("{route}?{}", self.redact_query(query))
        } else if body.contains('=') {
            self.redact_query(body)
        } else {
            body.to_string()
        };
        format!("{hash}{body}")
    }

    /// Masks sensitive values in an `a=1&b=2` string (query strings, fragments and
    /// form bodies). A value is masked when its key is sensitive or the value
    /// itself looks like a token. A stray `?` inside the string also separates pairs.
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

    fn redact_pair(&mut self, pair: &str) -> String {
        let Some((key, value)) = pair.split_once('=') else {
            return pair.to_string();
        };
        if value.is_empty() || value == MASK {
            return pair.to_string();
        }
        let decoded = rules::percent_decode(value);
        if rules::is_sensitive_key(key, KeyContext::Url) || self.looks_like_token(&decoded) {
            format!("{key}={}", self.mask(&decoded))
        } else {
            pair.to_string()
        }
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
                Some((user, password)) if !password.is_empty() => {
                    format!("{user}:{}@{host}", self.mask(&rules::percent_decode(password)))
                }
                _ => authority.to_string(),
            },
            None => authority.to_string(),
        };
        format!("{scheme}://{authority}{}", self.redact_path_params(path))
    }

    fn redact_path_params(&mut self, path: &str) -> String {
        if !path.contains(';') {
            return path.to_string();
        }
        PATH_PARAM
            .replace_all(path, |caps: &regex::Captures| {
                let (key, value) = (&caps[1], &caps[2]);
                if !value.is_empty() && rules::is_sensitive_key(key, KeyContext::Url) {
                    format!(";{key}={}", self.mask(value))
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
        assert_eq!(redact("data:text/plain;token=abc"), "data:text/plain;token=abc");
        assert_eq!(
            redact("blob:https://x.test/1?token=a"),
            "blob:https://x.test/1?token=a"
        );
    }

    #[test]
    fn fragment_field_on_its_own() {
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_fragment("#access_token=SECRET"),
            "#access_token=[redacted]"
        );
    }
}
