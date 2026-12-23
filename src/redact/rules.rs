//! What counts as sensitive. Kept apart from the redaction walk so the rules
//! are easy to read, extend and test.

use regex::Regex;
use std::sync::LazyLock;

/// Where a key was found. URLs carry short secret names (`?key=`, `?code=`)
/// that are ordinary words inside JSON (`{"key": "Enter"}`, `{"code": "ERR_NETWORK"}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyContext {
    /// URL query strings, URL fragments and form bodies.
    Url,
    /// JSON bodies, console objects and other structured data.
    Data,
}

/// Lowercases a key and drops separators: `api-Key`, `api_key` and `apiKey` all become `apikey`.
fn normalize(name: &str) -> String {
    let decoded = percent_decode(name);
    decoded
        .chars()
        .filter(|c| !matches!(c, '-' | '_' | '.' | ' '))
        .flat_map(char::to_lowercase)
        .collect()
}

/// Keys that look sensitive but hold counts, types or paging cursors.
fn is_harmless(key: &str) -> bool {
    const EXACT: [&str; 8] = [
        "tokentype",
        "tokencount",
        "pagetoken",
        "nextpagetoken",
        "prevpagetoken",
        "previouspagetoken",
        "hastoken",
        "haspassword",
    ];
    // LLM usage counters: max_tokens, input_tokens, completion_tokens, ...
    let token_counter = key.len() > "tokens".len() && key.ends_with("tokens");
    EXACT.contains(&key) || token_counter || key.ends_with("length") || key.ends_with("method")
}

/// Keys in JSON, form bodies and URLs whose values are secrets.
pub fn is_sensitive_key(name: &str, context: KeyContext) -> bool {
    // Substrings that mark a secret wherever they appear in the key.
    const CONTAINS: [&str; 17] = [
        "password",
        "passwd",
        "passphrase",
        "passcode",
        "secret",
        "token",
        "apikey",
        "accesskey",
        "privatekey",
        "cardnumber",
        "securitycode",
        "sessionid",
        "signature",
        "credential",
        "jwt",
        "samlresponse",
        "samlrequest",
    ];
    // Words that are secrets only as the whole key.
    const EXACT: [&str; 13] = [
        "pass",
        "pwd",
        "auth",
        "authorization",
        "otp",
        "cvv",
        "cvc",
        "ssn",
        "pin",
        "session",
        "ticket",
        "relaystate",
        "clientassertion",
    ];
    // Words that are secrets as the whole key in a URL, but ordinary words in data.
    const URL_ONLY: [&str; 4] = ["key", "code", "sig", "oauthverifier"];
    // One-time codes: otp_code, mfa_code, verification_code ... but not country_code.
    const CODE_PREFIXES: [&str; 11] = [
        "otp",
        "mfa",
        "2fa",
        "sms",
        "auth",
        "verification",
        "totp",
        "reset",
        "recovery",
        "backup",
        "confirmation",
    ];

    let key = normalize(name);
    if is_harmless(&key) {
        return false;
    }
    CONTAINS.iter().any(|part| key.contains(part))
        || EXACT.contains(&key.as_str())
        || (context == KeyContext::Url && URL_ONLY.contains(&key.as_str()))
        || key
            .strip_suffix("code")
            .is_some_and(|prefix| CODE_PREFIXES.contains(&prefix))
}

/// Secrets that are usually digits, so numeric values under these keys are masked too.
pub fn is_numeric_secret(name: &str) -> bool {
    let key = normalize(name);
    ["pin", "cvv", "cvc", "otp", "securitycode", "passcode"].contains(&key.as_str())
        || key.ends_with("code") && is_sensitive_key(name, KeyContext::Data)
}

/// HTTP headers that carry credentials or session state.
pub fn is_sensitive_header(name: &str) -> bool {
    const EXACT: [&str; 4] = ["authorization", "proxy-authorization", "cookie", "set-cookie"];
    let lower = name.to_ascii_lowercase();
    if EXACT.contains(&lower.as_str()) {
        return true;
    }
    let key = normalize(name);
    // X-Api-Key, X-Auth-Key, Ocp-Apim-Subscription-Key, X-Signature, Cf-Access-Jwt-Assertion ...
    ["key", "signature", "jwt", "assertion", "session"]
        .iter()
        .any(|suffix| key.ends_with(suffix))
        || is_sensitive_key(name, KeyContext::Data)
}

/// Headers whose value is a URL, which can carry secrets in its query or fragment.
pub fn is_url_header(name: &str) -> bool {
    ["referer", "location", "content-location", "refresh", "origin"]
        .contains(&name.to_ascii_lowercase().as_str())
}

/// Cookie headers: their values are masked per cookie, keeping the names.
pub fn is_cookie_header(name: &str) -> bool {
    ["cookie", "set-cookie"].contains(&name.to_ascii_lowercase().as_str())
}

/// Token shapes found in free text, header values and query values. The first
/// capture group is the part replaced, so a scheme such as `Bearer ` is kept.
pub static TOKEN_SHAPES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        // Authorization schemes: Bearer <token>, Basic <base64>, Token <token>
        r"(?i)\b(?:bearer|basic|token)\s+([a-z0-9._~+/=-]{8,})",
        // JSON Web Tokens
        r"\b(eyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{5,})",
        // Prefixed API keys: Stripe, GitHub, Slack, GitLab, npm, SendGrid
        r"\b((?:sk|pk|rk)_(?:live|test)_[A-Za-z0-9]{10,}|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[abpers]-[A-Za-z0-9-]{10,}|xapp-[A-Za-z0-9-]{10,}|glpat-[A-Za-z0-9_-]{16,}|npm_[A-Za-z0-9]{30,}|SG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,})",
        // AWS access key IDs and Google API keys
        r"\b(AKIA[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{35})\b",
    ]
    .iter()
    .map(|p| Regex::new(p).expect("token pattern is valid"))
    .collect()
});

/// `password=...` or `"token": "..."` inside free text, such as a GraphQL query
/// or a console message. The capture group is the value.
pub static KEY_VALUE_IN_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\b(?:password|passwd|pass|pwd|secret|token|api[_-]?key|access[_-]?token|refresh[_-]?token|client[_-]?secret)["']?\s*[:=]\s*["']?([^\s"',;&)}\]]{3,})"#,
    )
    .expect("key-value pattern is valid")
});

/// URLs inside free text.
pub static URL_IN_TEXT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\b(?:https?|wss?)://[^\s"'<>`]+"#).expect("url pattern is valid"));

/// Decodes `%XX` escapes and `+`; invalid escapes are kept as they are.
pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(byte) => {
                        out.push(byte);
                        i += 3;
                        continue;
                    }
                    None => out.push(b'%'),
                }
            }
            b'+' => out.push(b' '),
            other => out.push(other),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_keys() {
        for k in [
            "password",
            "new_password",
            "pass",
            "passphrase",
            "accessToken",
            "api-key",
            "api%5Fkey",
            "otp",
            "mfa_code",
            "verification_code",
            "cardNumber",
            "security_code",
            "jwt",
            "SAMLResponse",
            "client_secret",
            "credentials",
        ] {
            assert!(is_sensitive_key(k, KeyContext::Data), "{k}");
        }
    }

    #[test]
    fn harmless_keys() {
        for k in [
            "email",
            "postcode",
            "country_code",
            "author",
            "keyboard",
            "max_tokens",
            "input_tokens",
            "token_type",
            "nextPageToken",
            "hasPassword",
            "password_min_length",
            "oauth_signature_method",
            "key",
            "code",
        ] {
            assert!(!is_sensitive_key(k, KeyContext::Data), "{k}");
        }
    }

    #[test]
    fn url_only_keys() {
        assert!(is_sensitive_key("code", KeyContext::Url));
        assert!(is_sensitive_key("key", KeyContext::Url));
        assert!(!is_sensitive_key("country_code", KeyContext::Url));
    }

    #[test]
    fn headers() {
        for h in [
            "Authorization",
            "cookie",
            "Set-Cookie",
            "X-Auth-Token",
            "X-Api-Key",
            "X-Auth-Key",
            "Ocp-Apim-Subscription-Key",
            "X-Signature",
            "Cf-Access-Jwt-Assertion",
            "x-session-id",
        ] {
            assert!(is_sensitive_header(h), "{h}");
        }
        for h in ["Accept", "Content-Type", "User-Agent", "Referer", "X-Request-Id"] {
            assert!(!is_sensitive_header(h), "{h}");
        }
    }

    #[test]
    fn decoding() {
        assert_eq!(percent_decode("api%5Fkey"), "api_key");
        assert_eq!(percent_decode("a+b%2"), "a b%2");
        assert_eq!(percent_decode("100%"), "100%");
    }
}
