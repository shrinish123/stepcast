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
    percent_decode(name)
        .chars()
        .filter(|c| !matches!(c, '-' | '_' | '.' | ' '))
        .flat_map(char::to_lowercase)
        .collect()
}

/// Keys that look sensitive but hold counts, types, flags or paging cursors.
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
    // LLM usage counters.
    const TOKEN_COUNTERS: [&str; 8] = [
        "maxtokens",
        "inputtokens",
        "outputtokens",
        "completiontokens",
        "prompttokens",
        "totaltokens",
        "cachedtokens",
        "reasoningtokens",
    ];
    EXACT.contains(&key)
        || TOKEN_COUNTERS.iter().any(|counter| key.ends_with(counter))
        || key.ends_with("length")
        || key.ends_with("method")
}

/// Keys in JSON, form bodies and URLs whose values are secrets. Form keys
/// such as `card[cvc]` are also checked by their last bracketed part.
pub fn is_sensitive_key(name: &str, context: KeyContext) -> bool {
    let bracketed = name
        .strip_suffix(']')
        .and_then(|n| n.rsplit_once('['))
        .map(|(_, inner)| inner);
    if bracketed.is_some_and(|inner| is_sensitive_key(inner, context)) {
        return true;
    }
    is_sensitive_normalized(&normalize(name), context)
}

fn is_sensitive_normalized(key: &str, context: KeyContext) -> bool {
    // Substrings that mark a secret wherever they appear in the key.
    const CONTAINS: [&str; 24] = [
        "password",
        "passwd",
        "passphrase",
        "passcode",
        "secret",
        "token",
        "apikey",
        "accesskey",
        "privatekey",
        "sessionkey",
        "authkey",
        "cardnumber",
        "ccnumber",
        "cccsc",
        "cccvc",
        "securitycode",
        "sessionid",
        "signature",
        "credential",
        "verifier",
        "jwt",
        "samlresponse",
        "samlrequest",
        "onetimecode",
    ];
    // Words that are secrets only as the whole key.
    const EXACT: [&str; 18] = [
        "pass",
        "pwd",
        "auth",
        "authorization",
        "otp",
        "totp",
        "mfa",
        "cvv",
        "cvc",
        "csc",
        "ssn",
        "pin",
        "session",
        "sid",
        "phpsessid",
        "ticket",
        "relaystate",
        "clientassertion",
    ];
    // Words that are secrets as the whole key in a URL, but ordinary words in data.
    const URL_ONLY: [&str; 4] = ["key", "code", "sig", "oauthverifier"];
    // One-time codes: otp_code, verification_code, twoFactorCode ... but not country_code.
    const CODE_PREFIXES: [&str; 14] = [
        "otp",
        "mfa",
        "2fa",
        "sms",
        "auth",
        "authorization",
        "verification",
        "totp",
        "reset",
        "recovery",
        "backup",
        "confirmation",
        "twofactor",
        "login",
    ];
    if is_harmless(key) {
        return false;
    }
    CONTAINS.iter().any(|part| key.contains(part))
        || EXACT.contains(&key)
        || (context == KeyContext::Url && URL_ONLY.contains(&key))
        || key
            .strip_suffix("code")
            .is_some_and(|prefix| CODE_PREFIXES.contains(&prefix))
}

/// HTTP headers that carry credentials or session state.
pub fn is_sensitive_header(name: &str) -> bool {
    const EXACT: [&str; 5] = [
        "authorization",
        "proxy-authorization",
        "cookie",
        "set-cookie",
        "x-auth",
    ];
    // Header names that only look like keys.
    const HARMLESS: [&str; 3] = ["secwebsocketkey", "idempotencykey", "xidempotencykey"];
    if EXACT.contains(&name.to_ascii_lowercase().as_str()) {
        return true;
    }
    let key = normalize(name);
    if HARMLESS.contains(&key.as_str()) {
        return false;
    }
    // X-Api-Key, X-Auth-Key, Ocp-Apim-Subscription-Key, X-Signature, Cf-Access-Jwt-Assertion ...
    ["key", "signature", "jwt", "assertion", "session"]
        .iter()
        .any(|suffix| key.ends_with(suffix))
        || is_sensitive_normalized(&key, KeyContext::Data)
}

/// Headers whose scheme is kept when the value is masked (`Bearer [redacted]`).
pub fn keeps_auth_scheme(name: &str) -> bool {
    ["authorization", "proxy-authorization"].contains(&name.to_ascii_lowercase().as_str())
}

/// Headers whose value is a URL or path: `Referer`, `Location`, and HTTP/2's `:path`.
pub fn is_url_header(name: &str) -> bool {
    ["referer", "location", "content-location", "origin", ":path"]
        .contains(&name.to_ascii_lowercase().as_str())
}

/// Cookie headers: their values are masked per cookie, keeping the names.
pub fn is_cookie_header(name: &str) -> bool {
    ["cookie", "set-cookie"].contains(&name.to_ascii_lowercase().as_str())
}

/// A token shape found in free text, header values and URLs. The first capture
/// group is the part replaced, so a scheme such as `Bearer ` is kept.
pub struct TokenShape {
    pub pattern: Regex,
    /// Also require the captured value to look like a token, so prose such as
    /// "Basic authentication required" is left alone.
    pub needs_token_like_value: bool,
}

pub static TOKEN_SHAPES: LazyLock<Vec<TokenShape>> = LazyLock::new(|| {
    let shape = |pattern: &str, needs_token_like_value| TokenShape {
        pattern: Regex::new(pattern).expect("token pattern is valid"),
        needs_token_like_value,
    };
    vec![
        // Authorization schemes: Bearer <token>, Basic <base64>, Token <token>
        shape(
            r"\b(?:Bearer|bearer|BEARER|Basic|Token)\s+([A-Za-z0-9._~+/=-]{8,})",
            true,
        ),
        // JSON Web Tokens
        shape(
            r"\b(eyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{5,})",
            false,
        ),
        // Prefixed API keys: OpenAI, Anthropic, Stripe, GitHub, Slack, GitLab, npm,
        // SendGrid, Hugging Face, Shopify
        shape(
            r"\b(sk-(?:proj-|ant-)?[A-Za-z0-9_-]{20,}|(?:sk|pk|rk)_(?:live|test)_[A-Za-z0-9]{10,}|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[abpers]-[A-Za-z0-9-]{10,}|xapp-[A-Za-z0-9-]{10,}|glpat-[A-Za-z0-9_-]{16,}|npm_[A-Za-z0-9]{30,}|SG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}|hf_[A-Za-z0-9]{30,}|shp(?:at|ss|ca|pa)_[A-Fa-f0-9]{32})",
            false,
        ),
        // AWS access key IDs (long-term and STS) and Google API keys
        shape(r"\b((?:AKIA|ASIA)[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{35})\b", false),
        // PEM private keys
        shape(
            r"(-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----)",
            false,
        ),
    ]
});

/// `password=...`, `auth_token: "..."` or `"otp": "..."` inside free text,
/// such as a GraphQL query or a console message. Group 1 is the key; the value
/// is group 2 (double-quoted), 3 (single-quoted) or 4 (bare). The key is then
/// checked with [`is_sensitive_key`].
pub static KEY_VALUE_IN_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)([a-z0-9_.\[\]-]*(?:pass|pwd|secret|token|key|otp|pin|auth|session|sid|signature|credential|verifier|cvv|cvc|code)[a-z0-9_\]]*)["']?\s*[:=]\s*(?:"([^"]*)"|'([^']*)'|([^\s,&)}"']+))"#,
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
            "refreshTokens",
            "authTokens",
            "api-key",
            "api%5Fkey",
            "otp",
            "totp",
            "mfa",
            "mfa_code",
            "verification_code",
            "one_time_code",
            "twoFactorCode",
            "authorization_code",
            "code_verifier",
            "cardNumber",
            "cc-number",
            "cc-csc",
            "security_code",
            "card[cvc]",
            "user[pin]",
            "jwt",
            "SAMLResponse",
            "client_secret",
            "credentials",
            "sessionKey",
            "authKey",
            "PHPSESSID",
            "sid",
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
            "status_code",
            "author",
            "keyboard",
            "max_tokens",
            "input_tokens",
            "completion_tokens",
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
            "X-Auth",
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
        for h in [
            "Accept",
            "Content-Type",
            "User-Agent",
            "Referer",
            "X-Request-Id",
            "Sec-WebSocket-Key",
            "Idempotency-Key",
        ] {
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
