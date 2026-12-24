//! What counts as sensitive. Kept apart from the redaction walk so the rules
//! are easy to read, extend and test.

use super::memory::Recall;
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

/// Lowercases a key and drops separators and form brackets: `api-Key`,
/// `api_key` and `apiKey` all become `apikey`, and `card[number]` becomes `cardnumber`.
fn normalize(name: &str) -> String {
    percent_decode(name)
        .chars()
        .filter(|c| !matches!(c, '-' | '_' | '.' | ' ' | '[' | ']'))
        .flat_map(char::to_lowercase)
        .collect()
}

/// Keys that look sensitive but hold counts, types, flags, paging cursors or
/// ordinary words (`tokenizer`, `secretary`, `signatureAlgorithm`).
fn is_harmless(key: &str) -> bool {
    const EXACT: [&str; 9] = [
        "tokentype",
        "tokencount",
        "pagetoken",
        "nextpagetoken",
        "prevpagetoken",
        "previouspagetoken",
        "hastoken",
        "haspassword",
        // Chrome's Private State Token parameters: operation, refresh policy, issuers.
        "trusttokenparams",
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
    // Words that contain a secret-looking part: tokenizer, tokenization, secretary.
    const WORDS: [&str; 2] = ["tokeniz", "secretar"];
    EXACT.contains(&key)
        || TOKEN_COUNTERS.iter().any(|counter| key.ends_with(counter))
        // Usage reports: `tokenUsage: {promptTokens: 10}`.
        || key.ends_with("usage")
        || WORDS.iter().any(|word| key.contains(word))
        || key.ends_with("length")
        || key.ends_with("method")
        || key.ends_with("algorithm")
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
    const CONTAINS: [&str; 26] = [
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
        // Wallet recovery phrases.
        "seedphrase",
        "recoveryphrase",
    ];
    // Words that are secrets only as the whole key.
    const EXACT: [&str; 18] = [
        "pass",
        "pwd",
        "pw",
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
        "relaystate",
        "clientassertion",
    ];
    // Words that are secrets as the whole key in a URL (`?ticket=ST-…` is a CAS
    // login ticket), but ordinary words in data (`{"ticket": {"subject": …}}`).
    const URL_ONLY: [&str; 5] = ["key", "code", "sig", "oauthverifier", "ticket"];
    // One-time codes: otp_code, verification_code, twoFactorCode, recovery_codes ... but not country_code.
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
        // Session cookies: _myapp_session, laravel_session, connect.sid, JSESSIONID.
        || key.ends_with("session")
        || key.ends_with("sid")
        || (context == KeyContext::Url && URL_ONLY.contains(&key))
        || key
            .strip_suffix("codes")
            .or_else(|| key.strip_suffix("code"))
            .is_some_and(|prefix| CODE_PREFIXES.contains(&prefix))
}

/// Keys that hold a payment card number without saying so: `{"card": {"number": …}}`.
/// Their values are masked only when they pass [`is_card_number`].
pub fn may_hold_card_number(name: &str) -> bool {
    matches!(normalize(name).as_str(), "number" | "pan")
}

/// 13 to 19 digits, optionally grouped with spaces or dashes, that pass the Luhn check.
pub fn is_card_number(value: &str) -> bool {
    let digits: Vec<u32> = value
        .chars()
        .filter(|c| !matches!(c, ' ' | '-'))
        .map(|c| c.to_digit(10))
        .collect::<Option<_>>()
        .unwrap_or_default();
    let luhn_sum: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &d)| match (i % 2 == 1, d * 2) {
            (true, doubled) if doubled > 9 => doubled - 9,
            (true, doubled) => doubled,
            (false, _) => d,
        })
        .sum();
    (13..=19).contains(&digits.len()) && luhn_sum % 10 == 0
}

/// How a value masked under `name` is remembered for the by-value pass.
/// Request signatures are single-use and never remembered; values under
/// password-like keys are remembered even when short.
pub fn recall_for(name: &str) -> Recall {
    const PASSWORD_LIKE: [&str; 4] = ["password", "passwd", "passphrase", "secret"];
    let key = normalize(name);
    if key.contains("signature") || key == "sig" {
        Recall::Never
    } else if PASSWORD_LIKE.iter().any(|part| key.contains(part)) || key == "pwd" {
        Recall::IfPasswordLike
    } else {
        Recall::IfTokenLike
    }
}

/// Keys whose numbers are counts, not secrets: `tokens: 1500`, `refreshTokens: 3`.
pub fn is_counter_key(name: &str) -> bool {
    normalize(name).ends_with("tokens")
}

/// Keys whose values start with an auth scheme: `Authorization: Basic …`.
pub fn is_authorization_key(name: &str) -> bool {
    let key = normalize(name);
    key.ends_with("authorization") || key == "auth"
}

/// HTTP auth schemes, as written before a credential in free text.
pub fn is_auth_scheme(word: &str) -> bool {
    const SCHEMES: [&str; 11] = [
        "bearer",
        "basic",
        "token",
        "digest",
        "negotiate",
        "ntlm",
        "bot",
        "hawk",
        "dpop",
        "apikey",
        "aws4-hmac-sha256",
    ];
    SCHEMES.iter().any(|scheme| word.eq_ignore_ascii_case(scheme))
}

/// A word that could be an auth scheme in a header value (`Bearer`, `Custom-Scheme`).
pub fn is_scheme_word(word: &str) -> bool {
    (1..=20).contains(&word.len())
        && word.starts_with(|c: char| c.is_ascii_alphabetic())
        && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Ordinary words that follow a key in error messages, such as `must` in
/// "Invalid password: must be 8 characters". They are not the value.
pub fn is_prose_word(value: &str) -> bool {
    const WORDS: [&str; 31] = [
        "a",
        "an",
        "the",
        "it",
        "expected",
        "string",
        "provided",
        "must",
        "is",
        "are",
        "was",
        "were",
        "be",
        "should",
        "required",
        "missing",
        "invalid",
        "incorrect",
        "expired",
        "not",
        "cannot",
        "too",
        "does",
        "did",
        "has",
        "have",
        "needs",
        "mismatch",
        "wrong",
        "failed",
        "contains",
    ];
    WORDS.iter().any(|word| value.eq_ignore_ascii_case(word))
}

/// Whether the word after an auth scheme is a credential rather than prose:
/// `Bearer abc123…` or `Basic dXNlcjpwYXNz`, but not `Basic authentication` or
/// a challenge parameter such as `Bearer realm=example.com`.
pub fn looks_like_credential(value: &str) -> bool {
    let digits = value.chars().any(|c| c.is_ascii_digit());
    let symbols = value
        .chars()
        .any(|c| matches!(c, '-' | '_' | '.' | '~' | '+' | '/'));
    let padded = value.ends_with('=');
    let inner_upper = value.chars().skip(1).any(|c| c.is_ascii_uppercase());
    let lower = value.chars().any(|c| c.is_ascii_lowercase());
    let parameter = value.trim_end_matches('=').contains('=');
    !parameter && (digits || symbols || padded || (inner_upper && lower))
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
    if HARMLESS.contains(&key.as_str()) || lists_header_names(name) {
        return false;
    }
    // X-Api-Key, X-Auth-Key, Ocp-Apim-Subscription-Key, X-Signature, Cf-Access-Jwt-Assertion, X-Custom-Auth ...
    ["key", "signature", "jwt", "assertion", "session", "auth"]
        .iter()
        .any(|suffix| key.ends_with(suffix))
        || is_sensitive_normalized(&key, KeyContext::Data)
}

/// CORS and `Allow` headers name headers and methods, or say `true`:
/// `Access-Control-Allow-Credentials`, `Access-Control-Allow-Headers: Authorization`.
fn lists_header_names(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("access-control-") || lower.starts_with("allow") || lower.contains("-allow-")
}

/// Headers whose scheme is kept when the value is masked (`Bearer [redacted]`):
/// `Authorization`, `Proxy-Authorization`, `X-Custom-Auth`.
pub fn keeps_auth_scheme(name: &str) -> bool {
    let key = normalize(name);
    key.ends_with("authorization") || key.ends_with("auth")
}

/// Auth challenges (`WWW-Authenticate: Bearer realm="api"`) name a scheme and
/// its parameters, never a credential.
pub fn is_challenge_header(name: &str) -> bool {
    ["www-authenticate", "proxy-authenticate"].contains(&name.to_ascii_lowercase().as_str())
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
        // SendGrid, Hugging Face, Shopify, Google OAuth access tokens
        shape(
            r"\b(sk-(?:proj-|ant-)?[A-Za-z0-9_-]{20,}|ya29\.[A-Za-z0-9_-]{20,}|(?:sk|pk|rk)_(?:live|test)_[A-Za-z0-9]{10,}|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[abpers]-[A-Za-z0-9-]{10,}|xapp-[A-Za-z0-9-]{10,}|glpat-[A-Za-z0-9_-]{16,}|npm_[A-Za-z0-9]{30,}|SG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}|hf_[A-Za-z0-9]{30,}|shp(?:at|ss|ca|pa)_[A-Fa-f0-9]{32})",
            false,
        ),
        // AWS access key IDs (long-term and STS) and Google API keys
        shape(r"\b((?:AKIA|ASIA)[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{35})\b", false),
        // PEM private keys: the BEGIN line, then base64 lines (raw, escaped `\n` or
        // joined with spaces) and `Proc-Type:` headers, up to the END line. A key cut
        // off before its END line is masked as far as its base64 goes, not to the end
        // of the text.
        shape(
            r"(-----BEGIN [A-Z ]*PRIVATE KEY-----(?:[A-Za-z0-9+/=:, \t]|-[A-Za-z0-9]|\r?\n|\\+[nr])*(?:-----END [A-Z ]*PRIVATE KEY-----)?)",
            false,
        ),
    ]
});

/// `password=...`, `auth_token: "..."`, `"otp": "..."` or escaped JSON
/// (`{\"password\":\"...\"}`) inside free text, such as a GraphQL query or a
/// console message. Group 1 is the key; the value is group 2 (double-quoted),
/// 3 (single-quoted), 4 (escaped double-quoted) or 5 (bare). The key is then
/// checked with [`is_sensitive_key`].
pub static KEY_VALUE_IN_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)([a-z0-9_.\[\]-]*(?:pass|pwd|secret|token|key|otp|pin|auth|session|sid|signature|credential|verifier|cvv|cvc|code)[a-z0-9_\]]*)\\?["']?\s*[:=]\s*(?:"([^"]*)"|'([^']*)'|\\"([^"\\]*)\\"|([^\s,&)}"']+))"#,
    )
    .expect("key-value pattern is valid")
});

/// URLs inside free text, of any scheme: web URLs, and connection strings such
/// as `postgres://user:password@host` or `s3://key:secret@bucket`.
pub static URL_IN_TEXT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\b[A-Za-z][A-Za-z0-9+.-]*://[^\s"'<>`]+"#).expect("url pattern is valid"));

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
            "_myapp_session",
            "laravel_session",
            "connect.sid",
            "JSESSIONID",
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
            "tokenizer",
            "tokenization",
            "secretary",
            "signatureAlgorithm",
            "trustTokenParams",
            "sessionStorage",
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
            "X-Custom-Auth",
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
            "Access-Control-Allow-Credentials",
            "Access-Control-Allow-Headers",
            "Access-Control-Expose-Headers",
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

    #[test]
    fn recall_by_key() {
        assert_eq!(recall_for("X-Amz-Signature"), Recall::Never);
        assert_eq!(recall_for("sig"), Recall::Never);
        assert_eq!(recall_for("new_password"), Recall::IfPasswordLike);
        assert_eq!(recall_for("client_secret"), Recall::IfPasswordLike);
        assert_eq!(recall_for("pwd"), Recall::IfPasswordLike);
        assert_eq!(recall_for("access_token"), Recall::IfTokenLike);
    }

    #[test]
    fn credentials_after_a_scheme() {
        for credential in ["dXNlcjpwYXNz", "abc123defg", "dXNlcjpTRUNSRVQ=", "a.b.c-d_e"] {
            assert!(looks_like_credential(credential), "{credential}");
        }
        for prose in [
            "authentication",
            "Authentication",
            "realm=example.com",
            "validation",
        ] {
            assert!(!looks_like_credential(prose), "{prose}");
        }
    }
}
