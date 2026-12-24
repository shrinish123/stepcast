//! What counts as sensitive. Kept apart from the redaction walk so the rules
//! are easy to read, extend and test.
//!
//! Policy, in short:
//! - Credentials and session state are masked: passwords, PINs, one-time
//!   codes, tokens, API and encryption keys, signatures, session ids, CSRF
//!   tokens and payment card fields.
//! - So are personal identifiers that a shared report must not carry:
//!   national ids (SSN, Aadhaar, PAN), passport, bank account and IBAN numbers.
//! - Facts about a secret are kept: its type, length, strength, policy, mode,
//!   name, URL or expiry (`passwordStrength`, `secretName`, `token_expires_at`).
//! - Names are matched after normalizing (`api-Key`, `api_key`, `apiKey` are
//!   one name), as whole words, prefixes or suffixes chosen per word, so that
//!   ordinary words that contain a secret word (`footprint`, `bypass`,
//!   `pincode`, `keyboard`) stay readable.
//! - A generic "ends in `key`" rule is deliberately not used in data: it would
//!   mask `publicKey`, `queryKey`, `sortKey`, `issueKey`, `storageKey` and many
//!   other ordinary fields. Secret kinds of key are listed by name instead.

// Code from before the bump to Rust 1.88 (which rmcp needs), where clippy
// started to suggest let-chains and `is_multiple_of`. Remove once the stacked
// PRs have landed and this module is updated.
#![allow(clippy::manual_is_multiple_of)]

use super::memory::Recall;
use aho_corasick::AhoCorasick;
use regex::Regex;
use std::ops::Range;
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
    let decoded;
    let name = if name.contains('%') {
        decoded = percent_decode(name);
        decoded.as_str()
    } else {
        name
    };
    let is_separator = |c: char| matches!(c, '-' | '_' | '.' | ' ' | '[' | ']');
    let mut key = String::with_capacity(name.len());
    if name.is_ascii() {
        key.extend(
            name.chars()
                .filter(|&c| !is_separator(c))
                .map(|c| c.to_ascii_lowercase()),
        );
    } else {
        for c in name.chars().filter(|&c| !is_separator(c)) {
            key.extend(c.to_lowercase());
        }
    }
    key
}

/// Keys that look sensitive but hold counts, types, flags, settings, paging
/// cursors or ordinary words (`tokenizer`, `secretary`, `signatureAlgorithm`).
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
    // Facts about a secret rather than the secret: `passwordStrength`,
    // `password_mode`, `secretName`, `tokenUrl`, `token_expires_at`,
    // `access_token_expires_in`, `otpRequired`, `mfaType`, `tokenUsage`.
    const METADATA_SUFFIXES: [&str; 36] = [
        "usage",
        "length",
        "method",
        "algorithm",
        "count",
        "type",
        "status",
        "enabled",
        "required",
        "strength",
        "policy",
        "policies",
        "rules",
        "mode",
        "name",
        "url",
        "uri",
        "endpoint",
        "format",
        "expires",
        "expiry",
        "expiration",
        "expiresat",
        "expiresin",
        "expiredat",
        "issuedat",
        "createdat",
        "updatedat",
        "ttl",
        "lifetime",
        "seconds",
        "timeout",
        "maxage",
        "version",
        "scope",
        // CSS custom properties: `--secret-color`.
        "color",
    ];
    EXACT.contains(&key)
        || TOKEN_COUNTERS.iter().any(|counter| key.ends_with(counter))
        || WORDS.iter().any(|word| key.contains(word))
        || METADATA_SUFFIXES.iter().any(|suffix| key.ends_with(suffix))
}

/// Keys in JSON, form bodies and URLs whose values are secrets. Form keys
/// such as `card[cvc]` are also checked by their last bracketed part.
pub fn is_sensitive_key(name: &str, context: KeyContext) -> bool {
    has_sensitive_bracket(name, context) || is_sensitive_normalized(&normalize(name), context)
}

/// `card[cvc]`, `user[password]`: the last bracketed part of a form key.
fn has_sensitive_bracket(name: &str, context: KeyContext) -> bool {
    name.strip_suffix(']')
        .and_then(|n| n.rsplit_once('['))
        .is_some_and(|(_, inner)| is_sensitive_key(inner, context))
}

/// Whether a key in free text may hold a secret: a sensitive key, or one that
/// may hold a card number ([`may_hold_card_number`]). One normalization for both.
pub fn may_hold_secret(name: &str, context: KeyContext) -> bool {
    if name.len() < 2 {
        return false;
    }
    let key = normalize(name);
    is_card_key(&key) || is_sensitive_normalized(&key, context) || has_sensitive_bracket(name, context)
}

/// Substrings that mark a secret wherever they appear in a normalized key.
const SECRET_PARTS: [&str; 55] = [
    "password",
    "passwd",
    "passphrase",
    "passcode",
    // newPwd, confirmPwd, loginPwd: no ordinary word contains "pwd".
    "pwd",
    "secret",
    "token",
    "apikey",
    "accesskey",
    "privatekey",
    "sessionkey",
    "authkey",
    // Kinds of key that are secrets. A generic `*key` rule is not used: see the module docs.
    "accountkey",
    "encryptionkey",
    "decryptionkey",
    "masterkey",
    "licensekey",
    "signingkey",
    "hmackey",
    "sharedkey",
    "servicekey",
    "subscriptionkey",
    "productkey",
    "activationkey",
    "recoverykey",
    // Payment cards: cardNumber, card_num, ccnum, cardCvv, cvv2, cvvCode, ccvv, cardCvc.
    "cardnum",
    "ccnum",
    "cvv",
    "cvc",
    "cccsc",
    "securitycode",
    "sessionid",
    "signature",
    "credential",
    "verifier",
    "jwt",
    "samlresponse",
    "samlrequest",
    // SAML artifacts (`SAMLart`).
    "samlart",
    "onetimecode",
    // Firebase email-action codes, OAuth device flow codes.
    "oobcode",
    "devicecode",
    "csrf",
    "xsrf",
    // Clerk sign-in tickets (`__clerk_ticket`).
    "clerkticket",
    // Wallet recovery phrases.
    "seedphrase",
    "recoveryphrase",
    // Personal identifiers.
    "aadhaar",
    "aadhar",
    "pannumber",
    "accountnumber",
    "acctnumber",
    "passportnumber",
    "nationalid",
    "socialsecurity",
];

/// [`SECRET_PARTS`] in one automaton: keys are checked once per key in every
/// text, so one pass matters more than readable `contains` calls.
static SECRET_PARTS_MATCHER: LazyLock<AhoCorasick> =
    LazyLock::new(|| AhoCorasick::new(SECRET_PARTS).expect("secret parts form a valid automaton"));

fn is_sensitive_normalized(key: &str, context: KeyContext) -> bool {
    // Words that are secrets only as the whole key (a trailing digit allowed: `pin2`).
    const EXACT: [&str; 11] = [
        "pass",
        "pw",
        "auth",
        "authorization",
        "csc",
        "ssn",
        "session",
        "sid",
        "phpsessid",
        "relaystate",
        "clientassertion",
    ];
    // Words that are secrets at the end of a key: `_myapp_session`, `connect.sid`,
    // `card_no`, `account_no`, `iban`, `passport_no`.
    const SUFFIXES: [&str; 7] = [
        "session",
        "sid",
        "cardno",
        "accountno",
        "acctno",
        "iban",
        "passportno",
    ];
    // Words that are secrets as the whole key in a URL (`?ticket=ST-…` is a CAS
    // login ticket), but ordinary words in data (`{"ticket": {"subject": …}}`).
    const URL_ONLY: [&str; 5] = ["key", "code", "sig", "oauthverifier", "ticket"];
    // No secret word is shorter than `pw`.
    if key.len() < 2 {
        return false;
    }
    // `pass1`, `otp2`, `pin_1`: a trailing number does not change what a key holds.
    let base = key.trim_end_matches(|c: char| c.is_ascii_digit());
    let named_secret = SECRET_PARTS_MATCHER.is_match(key)
        || EXACT.contains(&base)
        || SUFFIXES.iter().any(|suffix| base.ends_with(suffix))
        || is_password_suffix(base)
        || is_pin_suffix(base)
        || is_one_time_code(base)
        || (context == KeyContext::Url && (URL_ONLY.contains(&base) || is_url_code(base)));
    // The exceptions last: most keys are not secret names at all.
    named_secret && !is_harmless(key)
}

/// `pass` at the end of a key is a password (`pass1`, `userPass`, `user_pass`),
/// except in words such as `bypass`, `compass` and `boardingPass`.
fn is_password_suffix(key: &str) -> bool {
    const WORDS: [&str; 23] = [
        "bypass",
        "compass",
        "overpass",
        "underpass",
        "trespass",
        "surpass",
        "impass",
        "boardingpass",
        "seasonpass",
        "buspass",
        "daypass",
        "hallpass",
        "backstagepass",
        "renderpass",
        "subpass",
        "multipass",
        "singlepass",
        "firstpass",
        "secondpass",
        "lowpass",
        "highpass",
        "bandpass",
        "allpass",
    ];
    key.ends_with("pass") && !WORDS.iter().any(|word| key.ends_with(word))
}

/// `pin` at the end of a key is a PIN (`mpin`, `upiPin`, `txnPin`,
/// `transactionPin`), except in words such as `spin`, `hairpin` and `mapPin`.
/// `pincode` (an Indian postal code) does not end in `pin` and stays readable.
fn is_pin_suffix(key: &str) -> bool {
    const WORDS: [&str; 11] = [
        "spin",
        "hairpin",
        "linchpin",
        "lynchpin",
        "kingpin",
        "pushpin",
        "tiepin",
        "mappin",
        "droppin",
        "locationpin",
        "unpin",
    ];
    key.ends_with("pin") && !WORDS.iter().any(|word| key.ends_with(word))
}

/// One-time codes: `otp`, `totp`, `mfa` or `2fa` at the start or end of a key
/// (`emailOtp`, `otpValue`, `mfa_code`, but not `footprint`), and codes named
/// for what they do (`verification_code`, `twoFactorCode`, `recovery_codes`,
/// but not `country_code`).
fn is_one_time_code(key: &str) -> bool {
    const WORDS: [&str; 4] = ["otp", "totp", "mfa", "2fa"];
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
    WORDS
        .iter()
        .any(|word| key.starts_with(word) || key.ends_with(word))
        || key
            .strip_suffix("codes")
            .or_else(|| key.strip_suffix("code"))
            .is_some_and(|prefix| CODE_PREFIXES.contains(&prefix))
}

/// In a URL any `…code` parameter is treated as secret (`oobCode`,
/// `device_code`, `user_code`, `auth_code`), except codes that are public by
/// nature: places, languages, currencies, statuses and errors, and marketing
/// codes such as promo and referral codes, which are shared on purpose.
fn is_url_code(key: &str) -> bool {
    const PUBLIC: [&str; 52] = [
        "country",
        "status",
        "post",
        "postal",
        "zip",
        "pin",
        "lang",
        "language",
        "locale",
        "currency",
        "error",
        "err",
        "response",
        "reason",
        "result",
        "return",
        "exit",
        "http",
        "area",
        "region",
        "state",
        "city",
        "dial",
        "phone",
        "airport",
        "iso",
        "timezone",
        "geo",
        "promo",
        "coupon",
        "discount",
        "voucher",
        "referral",
        "ref",
        "affiliate",
        "campaign",
        "tracking",
        "product",
        "item",
        "bar",
        "color",
        "colour",
        "source",
        "event",
        "type",
        "category",
        "class",
        "key",
        "char",
        "op",
        "bank",
        "branch",
    ];
    key.strip_suffix("code")
        .is_some_and(|prefix| !PUBLIC.contains(&prefix))
}

/// Keys that hold a payment card number without saying so: `{"card": {"number": …}}`,
/// `{"creditCard": …}`, `{"cc": …}`. Their values are masked only when they
/// pass [`is_card_number`].
pub fn may_hold_card_number(name: &str) -> bool {
    is_card_key(&normalize(name))
}

fn is_card_key(key: &str) -> bool {
    matches!(key, "number" | "pan") || key.contains("card") || key.starts_with("cc")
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
    const PASSWORD_LIKE: [&str; 5] = ["password", "passwd", "passphrase", "secret", "pwd"];
    let key = normalize(name);
    let base = key.trim_end_matches(|c: char| c.is_ascii_digit());
    if key.contains("signature") || key == "sig" {
        Recall::Never
    } else if PASSWORD_LIKE.iter().any(|part| key.contains(part)) || is_password_suffix(base) {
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
pub fn is_credential_after_scheme(value: &str) -> bool {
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
    // X-Api-Key, X-Auth-Key, Ocp-Apim-Subscription-Key, X-Signature,
    // Cf-Access-Jwt-Assertion, X-Custom-Auth, X-Firebase-AppCheck ...
    ["key", "signature", "jwt", "assertion", "session", "auth", "appcheck"]
        .iter()
        .any(|suffix| key.ends_with(suffix))
        || is_sensitive_normalized(&key, KeyContext::Data)
        // X-MFA-Code, X-TOTP, X-CSRF: the name without its `X-`.
        || key
            .strip_prefix('x')
            .is_some_and(|rest| is_sensitive_normalized(rest, KeyContext::Data))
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
    /// Only count matches that start where a token can start: see [`is_token_start`].
    pub at_token_start: bool,
}

impl TokenShape {
    /// The secrets (first capture groups) of the matches in `text`, in order.
    /// A match that does not start where a token can is skipped, and the
    /// search goes on from its next character, so a token right after it is
    /// still found.
    pub fn secrets(&self, text: &str) -> Vec<Range<usize>> {
        let mut found = Vec::new();
        // The cheapest search first: most texts hold no token at all.
        if !self.pattern.is_match(text) {
            return found;
        }
        let mut from = 0;
        while let Some(caps) = self.pattern.captures_at(text, from) {
            let whole = caps.get(0).expect("group 0 is the match");
            if self.at_token_start && !is_token_start(text, whole.start()) {
                from = whole.start() + text[whole.start()..].chars().next().map_or(1, char::len_utf8);
                continue;
            }
            if let Some(secret) = caps.get(1) {
                found.push(secret.range());
            }
            from = whole.end().max(whole.start() + 1);
            if from > text.len() {
                break;
            }
        }
        found
    }
}

/// Whether a token can start at `at`: at the start of the text, after a
/// character that is not an ASCII letter or digit, or after an escape (`%22`,
/// `%3D`, `%20`, `\u0022`), so tokens inside encoded or escaped JSON are found
/// too. Checked outside the patterns so they keep their literal prefixes,
/// which make the search fast.
fn is_token_start(text: &str, at: usize) -> bool {
    let b = text.as_bytes();
    let hex = |i: usize| b[i].is_ascii_hexdigit();
    at == 0
        || !b[at - 1].is_ascii_alphanumeric()
        || (at >= 3 && b[at - 3] == b'%' && hex(at - 2) && hex(at - 1))
        || (at >= 6 && &b[at - 6..at - 2] == b"\\u00" && hex(at - 2) && hex(at - 1))
}

pub static TOKEN_SHAPES: LazyLock<Vec<TokenShape>> = LazyLock::new(|| {
    let shape = |pattern: &str, needs_token_like_value, at_token_start| TokenShape {
        pattern: Regex::new(pattern).expect("token pattern is valid"),
        needs_token_like_value,
        at_token_start,
    };
    vec![
        // Authorization schemes: Bearer <token>, Basic <base64>, Token <token>,
        // also URL-encoded (`Bearer%20…`, `Bearer+…`).
        shape(
            r"(?:Bearer|bearer|BEARER|Basic|Token)(?:\s|%20|\+)+([A-Za-z0-9._~+/=-]{8,})",
            true,
            true,
        ),
        // JSON Web Tokens
        shape(
            r"(eyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{5,})",
            false,
            true,
        ),
        // Prefixed API keys: OpenAI, Anthropic, Stripe (keys and webhook secrets),
        // GitHub, Slack, GitLab, npm, SendGrid, Hugging Face, Shopify, Google OAuth
        // access tokens and client secrets, Supabase
        shape(
            r"(sk-(?:proj-|ant-)?[A-Za-z0-9_-]{20,}|ya29\.[A-Za-z0-9_-]{20,}|(?:sk|pk|rk)_(?:live|test)_[A-Za-z0-9]{10,}|whsec_[A-Za-z0-9+/=]{20,}|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[abpers]-[A-Za-z0-9-]{10,}|xapp-[A-Za-z0-9-]{10,}|glpat-[A-Za-z0-9_-]{16,}|npm_[A-Za-z0-9]{30,}|SG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}|hf_[A-Za-z0-9]{30,}|shp(?:at|ss|ca|pa)_[A-Fa-f0-9]{32}|GOCSPX-[A-Za-z0-9_-]{20,}|sbp_[A-Za-z0-9]{30,})",
            false,
            true,
        ),
        // Facebook access tokens: mixed case or digits, so a run of `EAAAA…` in
        // base64 data is not one.
        shape(r"(EAA[A-Za-z0-9]{20,})", true, true),
        // AWS access key IDs (long-term and STS) and Google API keys. The ASCII
        // word boundary keeps the search fast on non-ASCII text.
        shape(
            r"((?:AKIA|ASIA)[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{35})(?-u:\b)",
            false,
            true,
        ),
        // Telegram bot tokens, also inside `api.telegram.org/bot<token>/`.
        shape(r"(?:^|[^0-9])([0-9]{8,10}:AA[A-Za-z0-9_-]{30,})", false, false),
        // Kubernetes bearer tokens sent as a WebSocket subprotocol.
        shape(
            r"base64url\.bearer\.authorization\.k8s\.io\.([A-Za-z0-9_-]+)",
            false,
            false,
        ),
        // PEM private keys: the BEGIN line, then base64 lines (raw, escaped `\n` or
        // joined with spaces) and `Proc-Type:` headers, up to the END line. A key cut
        // off before its END line is masked as far as its base64 goes, not to the end
        // of the text.
        shape(
            r"(-----BEGIN [A-Z ]*PRIVATE KEY-----(?:[A-Za-z0-9+/=:, \t]|-[A-Za-z0-9]|\r?\n|\\+[nr])*(?:-----END [A-Z ]*PRIVATE KEY-----)?)",
            false,
            false,
        ),
    ]
});

/// A key followed by its separator in free text: `password=`, `auth_token: `,
/// `"otp":`, Ruby `"password" =>`, and keys of JSON escaped once or more
/// (`{\"password\":`). Any identifier is a candidate; whether it is sensitive
/// is decided by [`is_sensitive_key`], so there is no list here to drift.
/// Group 1 is the key. The match ends at the separator, so finding every
/// candidate in a text is linear however long the values are.
pub static KEY_IN_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"([A-Za-z0-9_.\[\]-]+)\\*["']?\s*(?:=>|[:=])"#).expect("key pattern is valid")
});

/// The value after a key found by [`KEY_IN_TEXT`], matched from the start of
/// the key. The value is group 2 (double-quoted, escapes allowed), 3
/// (single-quoted), 4 (inside escaped quotes) or 5 (the start of a bare
/// value; see [`bare_value_end`] for where it ends). A bare value never starts
/// with `{`, `<`, `>` or `\`, which open a structure or an escape, and starts
/// with `[` only for a bracketed word such as `[hunter2]` or an earlier mask,
/// not for an array.
pub static VALUE_AFTER_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"^([A-Za-z0-9_.\[\]-]+)\\*["']?\s*(?:=>|[:=])\s*(?:"((?:[^"\\]|\\.)*)"|'((?:[^'\\]|\\.)*)'|\\+"([^"\\]*)\\+"|(\[[^\s\[\]{}"',]*\]|[^\s,&)}"'`{\[<>\\]))"#,
    )
    .expect("value pattern is valid")
});

/// Whether `c` can be part of a key in [`KEY_IN_TEXT`].
pub fn is_key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '[' | ']' | '-')
}

/// Whether `c` ends a bare value in text: whitespace, a separator or a quote.
pub fn ends_bare_value(c: char) -> bool {
    c.is_whitespace() || matches!(c, ',' | '&' | ')' | '}' | '"' | '\'' | '`' | '<')
}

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

/// Whether `text` holds a `%XX` escape.
pub fn has_percent_escape(text: &str) -> bool {
    text.as_bytes()
        .windows(3)
        .any(|w| w[0] == b'%' && w[1].is_ascii_hexdigit() && w[2].is_ascii_hexdigit())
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
    fn card_fields_under_common_names() {
        for k in [
            "cardCvv",
            "card_cvv",
            "cvv2",
            "cvvCode",
            "cardCvc",
            "cvvNumber",
            "ccvv",
            "card_no",
            "cardNo",
            "ccnum",
            "card_num",
        ] {
            assert!(is_sensitive_key(k, KeyContext::Data), "{k}");
            assert!(is_sensitive_key(k, KeyContext::Url), "{k}");
        }
        for k in ["creditCard", "card", "cc", "pan", "number"] {
            assert!(may_hold_card_number(k), "{k}");
        }
        for k in ["ccname", "ccexpmon", "cardholder", "cardType"] {
            assert!(!is_sensitive_key(k, KeyContext::Data), "{k}");
        }
    }

    #[test]
    fn password_pin_and_one_time_code_spellings() {
        for k in [
            "pass1",
            "pass2",
            "newPwd",
            "oldPwd",
            "confirmPwd",
            "loginPwd",
            "userPass",
            "user_pass",
            "mpin",
            "upiPin",
            "txnPin",
            "transactionPin",
            "pin_1",
            "emailOtp",
            "mobile_otp",
            "otpValue",
            "enteredOtp",
            "otp1",
            "totpCode",
            "mfaToken",
            "2fa",
        ] {
            assert!(is_sensitive_key(k, KeyContext::Data), "{k}");
        }
        for k in [
            "bypass",
            "compass",
            "boardingPass",
            "renderPass",
            "pincode",
            "pin_code",
            "spin",
            "mapPin",
            "footprint",
            "otpEnabled",
            "mfaType",
            "mfaRequired",
            "otp_length",
        ] {
            assert!(!is_sensitive_key(k, KeyContext::Data), "{k}");
        }
        assert_eq!(recall_for("userPass"), Recall::IfPasswordLike);
        assert_eq!(recall_for("newPwd"), Recall::IfPasswordLike);
        assert_eq!(recall_for("bypass"), Recall::IfTokenLike);
    }

    #[test]
    fn metadata_about_secrets_is_harmless() {
        for k in [
            "passwordStrength",
            "password_mode",
            "secretName",
            "passwordPolicy",
            "password_rules",
            "tokenUrl",
            "token_endpoint",
            "token_expires_at",
            "access_token_expires_in",
            "refresh_token_expires_in",
            "tokenExpiry",
            "session_timeout",
            "csrfHeaderName",
            "otpRequired",
            "mfaStatus",
        ] {
            assert!(!is_sensitive_key(k, KeyContext::Data), "{k}");
        }
    }

    #[test]
    fn more_secret_and_personal_names() {
        for k in [
            "_csrf",
            "csrf",
            "csrfmiddlewaretoken",
            "encryptionKey",
            "masterKey",
            "license_key",
            "accountKey",
            "AccountKey",
            "SAMLart",
            "__clerk_ticket",
            "oobCode",
            "device_code",
            "aadhaar",
            "aadhaar_number",
            "pan_number",
            "account_number",
            "accountNumber",
            "account_no",
            "iban",
            "passportNumber",
            "passport_no",
            "ssn",
        ] {
            assert!(is_sensitive_key(k, KeyContext::Data), "{k}");
        }
        for k in [
            "keyboard",
            "publicKey",
            "queryKey",
            "sortKey",
            "primaryKey",
            "issueKey",
            "monkey",
            "ifsc",
            "accountNotifications",
            "caribbean",
        ] {
            assert!(!is_sensitive_key(k, KeyContext::Data), "{k}");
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
    fn url_codes() {
        for k in ["oobCode", "device_code", "user_code", "auth_code", "exchangeCode"] {
            assert!(is_sensitive_key(k, KeyContext::Url), "{k}");
        }
        for k in [
            "country_code",
            "statusCode",
            "zipcode",
            "pincode",
            "lang_code",
            "currencyCode",
            "error_code",
            "promo_code",
            "referralCode",
            "barcode",
        ] {
            assert!(!is_sensitive_key(k, KeyContext::Url), "{k}");
        }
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
            "X-GitHub-OTP",
            "X-MFA-Code",
            "X-TOTP",
            "x-csrf",
            "X-XSRF-TOKEN",
            "X-Firebase-AppCheck",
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
            "Content-Security-Policy",
            "X-Session-Count",
            "Sec-Fetch-Mode",
            "X-Goog-AuthUser",
        ] {
            assert!(!is_sensitive_header(h), "{h}");
        }
    }

    #[test]
    fn decoding() {
        assert_eq!(percent_decode("api%5Fkey"), "api_key");
        assert_eq!(percent_decode("a+b%2"), "a b%2");
        assert_eq!(percent_decode("100%"), "100%");
        assert!(has_percent_escape("%2Fx"));
        assert!(!has_percent_escape("100%"));
    }

    #[test]
    fn recall_by_key() {
        assert_eq!(recall_for("X-Amz-Signature"), Recall::Never);
        assert_eq!(recall_for("sig"), Recall::Never);
        assert_eq!(recall_for("new_password"), Recall::IfPasswordLike);
        assert_eq!(recall_for("client_secret"), Recall::IfPasswordLike);
        assert_eq!(recall_for("pwd"), Recall::IfPasswordLike);
        assert_eq!(recall_for("pass1"), Recall::IfPasswordLike);
        assert_eq!(recall_for("access_token"), Recall::IfTokenLike);
    }

    #[test]
    fn credentials_after_a_scheme() {
        for credential in ["dXNlcjpwYXNz", "abc123defg", "dXNlcjpTRUNSRVQ=", "a.b.c-d_e"] {
            assert!(is_credential_after_scheme(credential), "{credential}");
        }
        for prose in [
            "authentication",
            "Authentication",
            "realm=example.com",
            "validation",
        ] {
            assert!(!is_credential_after_scheme(prose), "{prose}");
        }
    }
}
