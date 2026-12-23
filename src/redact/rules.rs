//! What counts as sensitive. Kept apart from the redaction walk so the rules
//! are easy to read, extend and test.

use regex::Regex;
use std::sync::LazyLock;

/// HTTP headers that carry credentials or session state.
pub fn is_sensitive_header(name: &str) -> bool {
    const EXACT: [&str; 7] = [
        "authorization",
        "proxy-authorization",
        "cookie",
        "set-cookie",
        "x-api-key",
        "x-csrf-token",
        "x-xsrf-token",
    ];
    const CONTAINS: [&str; 5] = ["token", "secret", "api-key", "apikey", "session"];
    let name = name.to_ascii_lowercase();
    EXACT.contains(&name.as_str()) || CONTAINS.iter().any(|part| name.contains(part))
}

/// Keys in JSON bodies, form bodies and URL query strings whose values are secrets.
pub fn is_sensitive_key(name: &str) -> bool {
    // Substrings that mark a secret wherever they appear in the key.
    const CONTAINS: [&str; 10] = [
        "password",
        "passwd",
        "secret",
        "token",
        "apikey",
        "accesskey",
        "cardnumber",
        "sessionid",
        "signature",
        "privatekey",
    ];
    // Short words that are secrets only as the whole key: "code" yes, "postcode" no.
    const EXACT: [&str; 12] = [
        "pwd",
        "auth",
        "otp",
        "cvv",
        "cvc",
        "ssn",
        "pin",
        "sig",
        "code",
        "key",
        "session",
        "authorization",
    ];
    let key = name.to_ascii_lowercase().replace(['-', '_'], "");
    CONTAINS.iter().any(|part| key.contains(part)) || EXACT.contains(&key.as_str())
}

/// Token shapes found in free text such as console messages.
pub static TOKEN_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        // Authorization: Bearer <token>
        r"(?i)\bbearer\s+[a-z0-9._~+/=-]{8,}",
        // JSON Web Tokens
        r"\beyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{5,}",
        // Common API key prefixes (Stripe, GitHub, Slack)
        r"\b(?:sk|pk|ghp|gho|xox[abp])[-_][A-Za-z0-9_-]{16,}",
    ]
    .iter()
    .map(|p| Regex::new(p).expect("token pattern is valid"))
    .collect()
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers() {
        for h in [
            "Authorization",
            "cookie",
            "Set-Cookie",
            "X-Auth-Token",
            "x-session-id",
        ] {
            assert!(is_sensitive_header(h), "{h}");
        }
        for h in ["Accept", "Content-Type", "User-Agent", "Referer"] {
            assert!(!is_sensitive_header(h), "{h}");
        }
    }

    #[test]
    fn keys() {
        for k in [
            "password",
            "new_password",
            "accessToken",
            "api-key",
            "otp",
            "code",
            "cardNumber",
        ] {
            assert!(is_sensitive_key(k), "{k}");
        }
        for k in ["email", "postcode", "author", "keyboard", "page", "country_code"] {
            assert!(!is_sensitive_key(k), "{k}");
        }
    }
}
