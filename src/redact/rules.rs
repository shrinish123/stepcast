//! What counts as sensitive. Kept apart from the redaction walk so the rules
//! are easy to read, extend and test.
//!
//! Policy, in short:
//! - Credentials and session state are masked: passwords, PINs, one-time
//!   codes, tokens, API and encryption keys, signatures, session ids, CSRF
//!   tokens and payment card fields.
//! - So are personal identifiers that a shared report must not carry:
//!   national ids (SSN, Aadhaar and its virtual id, PAN), passport, voter id,
//!   driving licence, bank account and IBAN numbers, and wallet seed phrases.
//! - Some keys hold a secret only when the value has its shape: card numbers
//!   (Luhn) under `card` or `number`, PANs under `pan…`, Aadhaar virtual ids
//!   under `vid` and Aadhaar numbers under `uid` (Verhoeff) ([`may_hold_shaped_secret`]).
//! - Facts about a secret are kept: its type, length, strength, policy, mode,
//!   name, URL or expiry (`passwordStrength`, `secretName`, `token_expires_at`),
//!   and so are labels that name it (`"password": "Password"`) and states of a
//!   session or sign-in (`auth: ok`, `?session=new`).
//! - Names are matched after normalizing (`api-Key`, `api_key`, `apiKey` are
//!   one name), as whole words, prefixes or suffixes chosen per word, so that
//!   ordinary words that contain a secret word (`footprint`, `bypass`,
//!   `pincode`, `keyboard`) stay readable.
//! - A generic "ends in `key`" rule is deliberately not used in data: it would
//!   mask `publicKey`, `queryKey`, `sortKey`, `issueKey`, `storageKey` and many
//!   other ordinary fields. Secret kinds of key are listed by name instead.

// Written before the bump to Rust 1.88 (which rmcp needs), from which clippy
// suggests `is_multiple_of`. Remove once the stacked PRs have landed and this
// module is updated.
#![allow(clippy::manual_is_multiple_of)]

use super::memory::Recall;
use aho_corasick::AhoCorasick;
use regex::{Regex, RegexSet, SetMatches};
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
    const METADATA_SUFFIXES: [&str; 37] = [
        "usage",
        "provider",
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
        // `bankAccount` ends in `count` but is not one.
        || METADATA_SUFFIXES
            .iter()
            .any(|suffix| key.ends_with(suffix) && !(*suffix == "count" && key.ends_with("account")))
}

/// Keys in JSON, form bodies and URLs whose values are secrets. Form keys
/// such as `card[cvc]` are also checked by their last bracketed part.
pub fn is_sensitive_key(name: &str, context: KeyContext) -> bool {
    has_sensitive_bracket(name, context)
        || is_sensitive_normalized(&normalize(name), context)
        || ends_in_account_abbreviation(name)
}

/// `card[cvc]`, `user[password]`: the last bracketed part of a form key.
fn has_sensitive_bracket(name: &str, context: KeyContext) -> bool {
    name.strip_suffix(']')
        .and_then(|n| n.rsplit_once('['))
        .is_some_and(|(_, inner)| is_sensitive_key(inner, context))
}

/// Whether a key in free text may hold a secret: a sensitive key, or one that
/// may hold a secret of a known shape ([`may_hold_shaped_secret`]). One
/// normalization for both.
pub fn may_hold_secret(name: &str, context: KeyContext) -> bool {
    if name.len() < 2 {
        return false;
    }
    let key = normalize(name);
    is_shaped_key(&key)
        || is_sensitive_normalized(&key, context)
        || has_sensitive_bracket(name, context)
        || ends_in_account_abbreviation(name)
}

/// Substrings that mark a secret wherever they appear in a normalized key.
const SECRET_PARTS: [&str; 66] = [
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
    // Phone sign-in sessions (Firebase `sessionInfo`, `verificationId`).
    "sessioninfo",
    "verificationid",
    "csrf",
    "xsrf",
    // Clerk sign-in tickets (`__clerk_ticket`).
    "clerkticket",
    // Okta Identity Engine's sign-in state (`stateHandle`, as `stateToken` is).
    "statehandle",
    // Wallet recovery phrases.
    "seedphrase",
    "recoveryphrase",
    "mnemonic",
    // Personal identifiers.
    // Aadhaar, also as it is often misspelt: `adhaar`, `adhar`, `adharNumber`.
    "aadhaar",
    "aadhar",
    "adhaar",
    "adhar",
    "pannumber",
    // `accountNumber`, `accountNum`, `acctNum`.
    "accountnum",
    "acctnum",
    "bankaccount",
    "beneficiaryaccount",
    "passportnumber",
    "voterid",
    "drivinglicence",
    "drivinglicense",
    "nationalid",
    "socialsecurity",
];

/// [`SECRET_PARTS`] in one automaton: keys are checked once per key in every
/// text, so one pass matters more than readable `contains` calls.
static SECRET_PARTS_MATCHER: LazyLock<AhoCorasick> =
    LazyLock::new(|| AhoCorasick::new(SECRET_PARTS).expect("secret parts form a valid automaton"));

fn is_sensitive_normalized(key: &str, context: KeyContext) -> bool {
    // Words that are secrets only as the whole key (a trailing digit allowed: `pin2`).
    const EXACT: [&str; 12] = [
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
        "passport",
    ];
    // Words that are secrets at the end of a key: `_myapp_session`, `connect.sid`,
    // `card_no`, `account_no`, `acc_no`, `iban`, `passport_no`, `panNo`,
    // `panCard`, and driving licence numbers (`dl_number`, `dlNo`). `ac_no`
    // needs its word boundaries: see [`ends_in_account_abbreviation`].
    const SUFFIXES: [&str; 14] = [
        "session",
        "sid",
        "cardno",
        "accountno",
        "acctno",
        "accno",
        "iban",
        "passportno",
        "panno",
        "pancard",
        "pancardno",
        "dlno",
        "dlnum",
        "dlnumber",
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

/// Keys that end in the words `ac no`, `ac num` or `ac number`, a bank
/// account number (`ac_no`, `bank_ac_no`, `fromAcNo`, `beneficiaryAcNumber`,
/// `ACNO`). The words are read from the key as written, since `macNo` and
/// `MAC_NO` (a MAC address number) end in the same letters.
fn ends_in_account_abbreviation(name: &str) -> bool {
    const NUMBERS: [&str; 3] = ["no", "num", "number"];
    let is_number = |word: &str| NUMBERS.iter().any(|number| word.eq_ignore_ascii_case(number));
    // Almost every key ends otherwise, which its last bytes tell without
    // splitting it into words: it is asked of every key in every text.
    let ends_in = |suffix: &str| {
        name.len() >= suffix.len()
            && name.as_bytes()[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
    };
    if !NUMBERS.iter().any(|number| ends_in(number)) {
        return false;
    }
    let words = key_words(name);
    match words.as_slice() {
        [.., ac, number] if ac.eq_ignore_ascii_case("ac") && is_number(number) => true,
        [.., word] => {
            word.get(..2).is_some_and(|ac| ac.eq_ignore_ascii_case("ac"))
                && word.get(2..).is_some_and(is_number)
        }
        [] => false,
    }
}

/// The words of a key as written: split at separators, at a lowercase letter
/// or digit followed by a capital (`fromAcNo`), and before the last capital
/// of a run followed by a lowercase letter (`ACNo` is `AC`, `No`).
fn key_words(name: &str) -> Vec<&str> {
    let bytes = name.as_bytes();
    // Separators are ASCII, so every cut is at a character boundary.
    let separates = |b: u8| b.is_ascii() && !b.is_ascii_alphanumeric();
    let mut words = Vec::new();
    let mut start = 0;
    for i in 0..=bytes.len() {
        let boundary = i == bytes.len()
            || separates(bytes[i])
            || (i > start
                && bytes[i].is_ascii_uppercase()
                && (!bytes[i - 1].is_ascii_uppercase()
                    || bytes.get(i + 1).is_some_and(u8::is_ascii_lowercase)));
        if boundary {
            if i > start {
                words.push(&name[start..i]);
            }
            start = if i < bytes.len() && separates(bytes[i]) {
                i + 1
            } else {
                i
            };
        }
    }
    words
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
/// (`emailOtp`, `otpValue`, `mfa_code`, but not `footprint`) or anywhere before
/// a closing `code` (Cognito's `SMS_MFA_CODE`, `EMAIL_OTP_CODE`), and codes
/// named for what they do (`verification_code`, `twoFactorCode`,
/// `recovery_codes`, but not `country_code`).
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
    let code_prefix = key.strip_suffix("codes").or_else(|| key.strip_suffix("code"));
    WORDS
        .iter()
        .any(|word| key.starts_with(word) || key.ends_with(word))
        || code_prefix.is_some_and(|prefix| {
            CODE_PREFIXES.contains(&prefix)
                || (!prefix.contains("footprint") && WORDS.iter().any(|word| prefix.contains(word)))
        })
}

/// In a URL any `…code` parameter is treated as secret (`oobCode`,
/// `device_code`, `user_code`, `auth_code`), except codes that are public by
/// nature: places, languages, currencies, statuses and errors, and marketing
/// codes such as promo and referral codes, which are shared on purpose, and
/// the codes of banks and their branches (`ifsc_code`, `swift_code`,
/// `sort_code`), which are printed on every cheque.
fn is_url_code(key: &str) -> bool {
    const PUBLIC: [&str; 57] = [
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
        "ifsc",
        "swift",
        "bic",
        "routing",
        "sort",
    ];
    key.strip_suffix("code")
        .is_some_and(|prefix| !PUBLIC.contains(&prefix))
}

/// Keys that hold a payment card number without saying so: `{"card": {"number": …}}`,
/// `{"creditCard": …}`, `{"cc": …}`. Their values are masked only when they
/// pass [`is_card_number`].
fn is_card_key(key: &str) -> bool {
    matches!(key, "number" | "pan") || key.contains("card") || key.starts_with("cc")
}

/// Keys whose values are secrets only when they have the right shape: card
/// numbers under card keys (`card`, `number`, `cc…`; Luhn), Indian PANs under
/// `pan…` keys (`pan`, `PAN`, `pan_id`), Aadhaar virtual ids under `vid`
/// (16 digits; a `vid` is more often a video id), and Aadhaar numbers under
/// `uid` (12 digits that pass the Verhoeff check UIDAI uses; a `uid` is more
/// often a user id). See [`is_shaped_secret`].
pub fn may_hold_shaped_secret(name: &str) -> bool {
    is_shaped_key(&normalize(name))
}

/// [`may_hold_shaped_secret`] for a normalized key.
fn is_shaped_key(key: &str) -> bool {
    is_card_key(key) || key.starts_with("pan") || key == "vid" || key == "uid"
}

/// Whether `value` is a secret of the shape its key may hold ([`may_hold_shaped_secret`]).
/// Under a card key, a value of `|`-separated pieces with a card number among
/// them is one too: Paytm's `cardInfo` is `|<number>|<cvv>|<expiry>`.
pub fn is_shaped_secret(name: &str, value: &str) -> bool {
    let key = normalize(name);
    (is_card_key(&key) && (is_card_number(value) || is_piped_card(value)))
        || (key.starts_with("pan") && (is_pan(value) || is_card_number(value)))
        || (key == "vid" && digits_in_groups(value).is_some_and(|digits| digits == 16))
        || (key == "uid" && is_aadhaar_number(value))
}

/// Longest value searched for a card number between `|` separators. Paytm's
/// `cardInfo` (`|4111111111111111|123|122032`) is about 30 bytes. In free text
/// a bare value runs to the next space or comma, so without this bound every
/// card key in a long run without spaces (`cc=1;cc=1;…`) would scan the rest
/// of the run, which is quadratic.
const MAX_PIPED_CARD_LEN: usize = 64;

/// Whether a short value holds a card number between `|` separators, as
/// Paytm's `cardInfo` does (`|number|cvv|expiry`).
fn is_piped_card(value: &str) -> bool {
    value.len() <= MAX_PIPED_CARD_LEN && value.contains('|') && value.split('|').any(is_card_number)
}

/// Whether a form, query or multipart field holds a secret of the shape its
/// key may hold (`pan=ABCDE1234F`, `number=4111111111111111`), as JSON fields
/// and `key: value` text are read. Surrounding whitespace is ignored.
pub fn holds_shaped_secret(name: &str, value: &str) -> bool {
    may_hold_shaped_secret(name) && is_shaped_secret(name, value.trim())
}

/// Keys whose values are long numbers often written in groups of digits:
/// card numbers (`4111 1111 1111 1111`), Aadhaar numbers (`2345 6789 0123`)
/// and Aadhaar virtual ids. In free text such a value goes on across single
/// spaces or dashes between groups of digits.
pub fn may_hold_grouped_number(name: &str) -> bool {
    let key = normalize(name);
    is_card_key(&key)
        || key == "vid"
        || key == "uid"
        || ["cardnum", "ccnum", "aadhaar", "aadhar", "adhaar", "adhar"]
            .iter()
            .any(|part| key.contains(part))
}

/// 13 to 19 digits, optionally grouped with spaces or dashes, that pass the Luhn check.
pub fn is_card_number(value: &str) -> bool {
    let Some(len) = digits_in_groups(value) else {
        return false;
    };
    let luhn_sum: u32 = value
        .bytes()
        .filter(u8::is_ascii_digit)
        .rev()
        .enumerate()
        .map(|(i, b)| {
            let d = u32::from(b - b'0');
            match (i % 2 == 1, d * 2) {
                (true, doubled) if doubled > 9 => doubled - 9,
                (true, doubled) => doubled,
                (false, _) => d,
            }
        })
        .sum();
    (13..=19).contains(&len) && luhn_sum % 10 == 0
}

/// How many digits `value` has if it is nothing but digits, optionally
/// grouped with spaces or dashes.
fn digits_in_groups(value: &str) -> Option<usize> {
    let mut digits = 0;
    for b in value.bytes() {
        match b {
            b'0'..=b'9' => digits += 1,
            b' ' | b'-' => {}
            _ => return None,
        }
    }
    (digits > 0).then_some(digits)
}

/// An Aadhaar number: 12 digits, optionally in groups (`2345 6789 0124`),
/// that do not start with 0 or 1 and pass the Verhoeff check, as UIDAI
/// issues them. One in ten 12-digit numbers passes the check by chance.
pub fn is_aadhaar_number(value: &str) -> bool {
    // The Verhoeff tables: multiplication in the dihedral group D5, and the
    // permutation applied to a digit by its place from the right.
    const D: [[u8; 10]; 10] = [
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
        [1, 2, 3, 4, 0, 6, 7, 8, 9, 5],
        [2, 3, 4, 0, 1, 7, 8, 9, 5, 6],
        [3, 4, 0, 1, 2, 8, 9, 5, 6, 7],
        [4, 0, 1, 2, 3, 9, 5, 6, 7, 8],
        [5, 9, 8, 7, 6, 0, 4, 3, 2, 1],
        [6, 5, 9, 8, 7, 1, 0, 4, 3, 2],
        [7, 6, 5, 9, 8, 2, 1, 0, 4, 3],
        [8, 7, 6, 5, 9, 3, 2, 1, 0, 4],
        [9, 8, 7, 6, 5, 4, 3, 2, 1, 0],
    ];
    const P: [[u8; 10]; 8] = [
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
        [1, 5, 7, 6, 2, 8, 3, 0, 9, 4],
        [5, 8, 0, 3, 7, 9, 6, 1, 4, 2],
        [8, 9, 1, 6, 0, 4, 3, 5, 2, 7],
        [9, 4, 5, 3, 1, 2, 6, 8, 7, 0],
        [4, 2, 8, 6, 5, 7, 3, 9, 0, 1],
        [2, 7, 9, 3, 8, 0, 6, 4, 1, 5],
        [7, 0, 4, 6, 9, 1, 3, 2, 5, 8],
    ];
    let value = value.trim();
    if digits_in_groups(value) != Some(12) || value.starts_with(['0', '1']) {
        return false;
    }
    let check = value
        .bytes()
        .filter(u8::is_ascii_digit)
        .rev()
        .enumerate()
        .fold(0u8, |c, (i, b)| {
            D[usize::from(c)][usize::from(P[i % 8][usize::from(b - b'0')])]
        });
    check == 0
}

/// An Indian Permanent Account Number: five letters, four digits, a letter
/// (`ABCDE1234F`), in one case.
pub fn is_pan(value: &str) -> bool {
    let b = value.as_bytes();
    let letters = |range: std::ops::Range<usize>| b[range].iter().all(u8::is_ascii_alphabetic);
    b.len() == 10
        && letters(0..5)
        && b[5..9].iter().all(u8::is_ascii_digit)
        && letters(9..10)
        && (value.bytes().all(|c| !c.is_ascii_lowercase()) || value.bytes().all(|c| !c.is_ascii_uppercase()))
}

/// Keys whose values are phrases of ordinary words: wallet seed and recovery
/// phrases, mnemonics and passphrases. In free text their value runs to the
/// end of the line, and it is never read as prose.
pub fn is_phrase_key(name: &str) -> bool {
    let key = normalize(name);
    ["seedphrase", "recoveryphrase", "passphrase", "mnemonic"]
        .iter()
        .any(|part| key.contains(part))
        && !is_harmless(&key)
}

/// How a bare value after a key in free text may be read as the start of a
/// sentence rather than as the value (`password: required`, `session: 3
/// updates`). The order of precedence: the key decides first, so a secret
/// that is short or wordy by nature is never mistaken for prose because of
/// what follows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProseRule {
    /// Ordinary words (`required`, `must`), a small count, or a plain word
    /// that a sentence goes on after: tokens, sessions, keys.
    Any,
    /// Only ordinary words (`otp: not received`). A small count or a plain
    /// word is the secret: passwords, PINs, one-time codes, card security
    /// codes and personal identifiers (`cvv: 123 entered`, `otp: 482 sent`).
    ProseWordsOnly,
    /// Never: phrases of ordinary words ([`is_phrase_key`]).
    Never,
}

pub fn prose_rule(name: &str) -> ProseRule {
    const SHORT_SECRETS: [&str; 18] = [
        "cvv",
        "cvc",
        "cccsc",
        "securitycode",
        "cardnum",
        "ccnum",
        "aadhaar",
        "aadhar",
        "adhaar",
        "adhar",
        "pannumber",
        "panno",
        "accountnum",
        "acctnum",
        "bankaccount",
        "passport",
        "voterid",
        "socialsecurity",
    ];
    let key = normalize(name);
    let base = key.trim_end_matches(|c: char| c.is_ascii_digit());
    if is_phrase_key(name) {
        ProseRule::Never
    } else if recall_for_normalized(&key) == Recall::IfPasswordLike
        || is_pin_suffix(base)
        || is_one_time_code(base)
        || matches!(base, "csc" | "ssn" | "pan")
        || is_card_key(&key)
        || SHORT_SECRETS.iter().any(|part| key.contains(part))
    {
        ProseRule::ProseWordsOnly
    } else {
        ProseRule::Any
    }
}

/// Values that are ordinary whatever their key says: the working directory
/// under `pwd` (`pwd: /home/sam`) and a Unix time under `sid` (Google
/// Analytics sends its session start as `sid=1735000000`).
pub fn is_ordinary_value_for(name: &str, value: &str) -> bool {
    is_ordinary_value_for_normalized(&normalize(name), value)
}

/// A state under `session` or `auth` (`auth: ok`, `?session=new`), which
/// hold a session or a credential otherwise. Unlike an ordinary value, it
/// is found as a secret is, and shown only once the pass reading it is done
/// (see `text::key_value_spans`), so what is read around it, and what is
/// remembered, stays as it was before these were kept.
pub fn is_state_value_for(name: &str, value: &str) -> bool {
    matches!(normalize(name).as_str(), "session" | "auth") && is_state_word(value)
}

/// The keys [`is_ordinary_value_for`] may keep a value of.
const KEYS_WITH_ORDINARY_VALUES: [&str; 4] = ["pwd", "sid", "session", "auth"];

fn is_ordinary_value_for_normalized(key: &str, value: &str) -> bool {
    let unix_seconds = value.len() == 10
        && value.bytes().all(|b| b.is_ascii_digit())
        && ("1000000000".."2100000000").contains(&value);
    (key == "pwd" && (value.starts_with('/') || value.starts_with("~/"))) || (key == "sid" && unix_seconds)
}

/// Words that say what state a session or a sign-in is in, rather than
/// hold one: `ok`, `new`, `expired`, `true`, `1`.
fn is_state_word(value: &str) -> bool {
    const WORDS: [&str; 32] = [
        "ok",
        "okay",
        "new",
        "none",
        "null",
        "undefined",
        "true",
        "false",
        "yes",
        "no",
        "on",
        "off",
        "0",
        "1",
        "valid",
        "invalid",
        "expired",
        "active",
        "inactive",
        "pending",
        "success",
        "succeeded",
        "failed",
        "failure",
        "error",
        "start",
        "started",
        "end",
        "ended",
        "required",
        "optional",
        "timeout",
    ];
    value.len() <= 9 && WORDS.iter().any(|word| value.eq_ignore_ascii_case(word))
}

/// What the rules say about a key of JSON data, from one normalization of
/// it: each field is the answer of the function it names, so a walk that
/// meets the same key in every element of an array can ask once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyFacts {
    /// [`is_counter_key`].
    pub counter: bool,
    /// [`is_authorization_key`].
    pub authorization: bool,
    /// [`is_sensitive_key`] in the context the facts are for.
    pub sensitive: bool,
    /// [`may_hold_shaped_secret`].
    pub shaped: bool,
    /// Whether the key normalizes to one of the only keys whose values
    /// [`is_ordinary_value_for`] may keep ([`KEYS_WITH_ORDINARY_VALUES`]).
    ordinary: Option<&'static str>,
}

impl KeyFacts {
    /// The facts about `name` as a key in `context`.
    pub fn of(name: &str, context: KeyContext) -> Self {
        let key = normalize(name);
        Self {
            counter: key.ends_with("tokens"),
            authorization: key.ends_with("authorization") || key == "auth",
            sensitive: has_sensitive_bracket(name, context)
                || is_sensitive_normalized(&key, context)
                || ends_in_account_abbreviation(name),
            shaped: is_shaped_key(&key),
            ordinary: KEYS_WITH_ORDINARY_VALUES
                .into_iter()
                .find(|ordinary| key == *ordinary),
        }
    }

    /// [`is_ordinary_value_for`] this key.
    pub fn is_ordinary_value(&self, value: &str) -> bool {
        self.ordinary
            .is_some_and(|key| is_ordinary_value_for_normalized(key, value))
    }

    /// [`is_state_value_for`] this key.
    pub fn is_state_value(&self, value: &str) -> bool {
        self.ordinary
            .is_some_and(|key| matches!(key, "session" | "auth") && is_state_word(value))
    }
}

/// Keys that describe a value rather than hold it: types, statuses, names,
/// URLs, lengths, expiry times (see [`is_harmless`]). Under a sensitive parent
/// (`{"auth": {"status": …, "provider": …}}`) their values are kept.
pub fn is_metadata_key(name: &str) -> bool {
    is_harmless(&normalize(name))
}

/// How a value masked under `name` is remembered for the by-value pass.
/// Request signatures are single-use and never remembered; values under
/// password-like keys are remembered even when short.
pub fn recall_for(name: &str) -> Recall {
    recall_for_normalized(&normalize(name))
}

fn recall_for_normalized(key: &str) -> Recall {
    const PASSWORD_LIKE: [&str; 6] = ["password", "passwd", "passphrase", "secret", "pwd", "mnemonic"];
    let base = key.trim_end_matches(|c: char| c.is_ascii_digit());
    // PhonePe's `X-VERIFY` checksum is a signature too.
    if key.contains("signature") || key == "sig" || key == "xverify" {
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

/// Words that start a sentence rather than hold a value, such as `This` in
/// "password: This field is required.": a value is one of them only when
/// another word follows it, so a lone `password: this` is still masked.
pub fn is_sentence_start(value: &str) -> bool {
    const WORDS: [&str; 18] = [
        "this", "that", "these", "those", "your", "you", "please", "enter", "choose", "use", "field",
        "value", "at", "only", "minimum", "maximum", "min", "max",
    ];
    WORDS.iter().any(|word| value.eq_ignore_ascii_case(word))
}

/// Whether `value` is the name of its key written as a label, as UI
/// strings and translation files hold them: `Password` under `password`,
/// `Confirm password` under `confirmPassword` or `auth.login.confirm_password`,
/// `PIN:` under `pin`. A label starts with a capital letter, and each of its
/// words is capitalized, in lowercase or in capitals; `password` and
/// `PaSsWoRd` may be the password itself and stay secrets.
pub fn is_label_of(name: &str, value: &str) -> bool {
    let label = value.trim().trim_end_matches([':', '*']).trim_end();
    let is_label_word = |word: &str| {
        let rest = word.get(1..).unwrap_or_default();
        !word.is_empty()
            && word.bytes().all(|b| b.is_ascii_alphabetic())
            && (rest.bytes().all(|b| b.is_ascii_lowercase()) || word.bytes().all(|b| b.is_ascii_uppercase()))
    };
    if label.len() > 64
        || !label.starts_with(|c: char| c.is_ascii_uppercase())
        || !label.split(' ').all(is_label_word)
    {
        return false;
    }
    let label = normalize(label);
    // The last part of a dotted or slashed path (`auth.login.password`).
    let last = name.rsplit(['.', '/', ':']).next().unwrap_or(name);
    label == normalize(name) || label == normalize(last)
}

/// Keys whose bare values in text may be passphrases of several words
/// (`password: correct horse battery staple`): the password-like keys,
/// whose values are remembered as passwords.
pub fn may_hold_passphrase(name: &str) -> bool {
    recall_for(name) == Recall::IfPasswordLike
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

/// Whether the word after "password is" is a password rather than a word of
/// the sentence: six characters at least (the pattern asks for them), not an
/// ordinary word, and letters with digits or symbols, or digits alone
/// (`hunter22`, `p@ssword`, `482913`). Words joined by `-` or `/`, each
/// plain letters or plain digits, and words in brackets are prose:
/// `case-sensitive`, `10-128`, `6-digit`, `weak/strong`, `null/undefined`,
/// `(optional`.
pub fn is_password_in_prose(value: &str) -> bool {
    let value = value.trim_start_matches(['(', '[']);
    let plain_parts = value.split(['-', '/']).all(|part| {
        part.bytes().all(|b| b.is_ascii_alphabetic()) || part.bytes().all(|b| b.is_ascii_digit())
    });
    let digits = value.bytes().any(|b| b.is_ascii_digit());
    let letters = value.bytes().any(|b| b.is_ascii_alphabetic());
    let symbols = value.bytes().any(|b| !b.is_ascii_alphanumeric());
    let only_digits = value.len() >= 6 && value.bytes().all(|b| b.is_ascii_digit());
    !is_prose_word(value) && (only_digits || (!plain_parts && letters && (digits || symbols)))
}

/// HTTP headers that carry credentials or session state.
pub fn is_sensitive_header(name: &str) -> bool {
    const EXACT: [&str; 6] = [
        "authorization",
        "proxy-authorization",
        "cookie",
        "set-cookie",
        "x-auth",
        // PhonePe's request checksum: a signature of the payload with the merchant's salt key.
        "x-verify",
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
    /// The pattern without its [`TOKEN_START`] prefix: its literal prefix
    /// (`eyJ`, `Bearer`) lets the regex engine skip ordinary text quickly, so
    /// it is the first, cheap check.
    prefilter: Option<Regex>,
    /// Also require the captured value to look like a token, so prose such as
    /// "Basic authentication required" is left alone.
    pub needs_token_like_value: bool,
}

impl TokenShape {
    /// The secrets (first capture groups) of the matches in `text`, in order.
    ///
    /// Where a token may start is part of each pattern ([`TOKEN_START`]), not
    /// checked after a match: a check outside the pattern has to restart the
    /// search one character after every rejected match, which is quadratic in
    /// a long run of token characters (`aeyJeyJeyJ…`, `ask-ask-…`, base64 of
    /// sparse binary data). Inside the pattern the regex engine's search stays
    /// linear, and each search starts where the last match ended.
    pub fn secrets(&self, text: &str) -> Vec<Range<usize>> {
        // The cheapest search first: most texts hold no token at all.
        if !self.first_check().is_match(text) {
            return Vec::new();
        }
        self.pattern
            .captures_iter(text)
            .filter_map(|caps| caps.get(1).map(|secret| secret.range()))
            .collect()
    }

    /// The search [`TokenShape::secrets`] makes first: a text it does not
    /// match holds no secret of this shape.
    fn first_check(&self) -> &Regex {
        self.prefilter.as_ref().unwrap_or(&self.pattern)
    }
}

/// Texts up to this long are checked against every token shape in one
/// search ([`TOKEN_SHAPE_CHECKS`]) instead of one search per shape. Longer
/// texts are searched shape by shape, where each shape's literal prefix lets
/// the regex engine skip most of the text faster than one combined search.
pub const SHAPE_SET_MAX_LEN: usize = 256;

/// The first checks of every [`TOKEN_SHAPES`] entry, in order, as one set:
/// a shape the set does not match in a text has no secret in it, exactly as
/// its own first check says, so the shapes left out need no search of their
/// own. Most short texts (ids, words, numbers, URLs) match none.
pub static TOKEN_SHAPE_CHECKS: LazyLock<Option<RegexSet>> =
    LazyLock::new(|| RegexSet::new(TOKEN_SHAPES.iter().map(|shape| shape.first_check().as_str())).ok());

/// Which of the [`TOKEN_SHAPES`] may hold a secret in a text.
pub enum ShapeCandidates {
    /// Any of them: the text is long, so each shape checks for itself.
    Any,
    /// These.
    Only(SetMatches),
    /// None: most texts.
    No,
}

impl ShapeCandidates {
    /// Whether the shape at `index` in [`TOKEN_SHAPES`] may hold a secret.
    pub fn may_match(&self, index: usize) -> bool {
        match self {
            Self::Any => true,
            Self::Only(matches) => matches.matched(index),
            Self::No => false,
        }
    }
}

/// Which of the [`TOKEN_SHAPES`] may hold a secret in `text`. Most texts
/// match none, which one search that stops at the first match tells; only
/// a text that matches one is searched for which.
pub fn token_shape_candidates(text: &str) -> ShapeCandidates {
    match TOKEN_SHAPE_CHECKS.as_ref() {
        Some(set) if text.len() <= SHAPE_SET_MAX_LEN => {
            if set.is_match(text) {
                ShapeCandidates::Only(set.matches(text))
            } else {
                ShapeCandidates::No
            }
        }
        _ => ShapeCandidates::Any,
    }
}

/// Where a token can start, as a pattern prefix that is not captured: at the
/// start of the text, after a character that is not an ASCII letter or digit,
/// or after an escape (`%22`, `%3D`, `%0A`, `\u0022`), so tokens inside
/// encoded or escaped JSON are found too, but not inside a longer word.
pub const TOKEN_START: &str = r"(?:^|[^A-Za-z0-9]|%[0-9A-Fa-f]{2}|\\u00[0-9A-Fa-f]{2})";

pub static TOKEN_SHAPES: LazyLock<Vec<TokenShape>> = LazyLock::new(|| {
    let regex = |pattern: &str| Regex::new(pattern).expect("token pattern is valid");
    let shape = |pattern: &str, needs_token_like_value| TokenShape {
        pattern: regex(pattern),
        prefilter: None,
        needs_token_like_value,
    };
    // A shape that only matches where a token can start.
    let at_start = |pattern: &str, needs_token_like_value| TokenShape {
        pattern: regex(&format!("{TOKEN_START}{pattern}")),
        prefilter: Some(regex(pattern)),
        needs_token_like_value,
    };
    vec![
        // Authorization schemes: Bearer <token>, Basic <base64>, Token <token>,
        // Discord's Bot <token>, also URL-encoded (`Bearer%20…`, `Bearer+…`).
        at_start(
            r"(?:Bearer|bearer|BEARER|Basic|Token|Bot)(?:\s|%20|\+)+([A-Za-z0-9._~+/=-]{8,})",
            true,
        ),
        // JSON Web Tokens, and JWEs: an empty encrypted key (`eyJ….. …`) and five parts.
        at_start(
            r"(eyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]*\.[A-Za-z0-9_-]{5,}(?:\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+)?)",
            false,
        ),
        // Prefixed API keys: OpenAI, Anthropic, Stripe (keys and webhook secrets),
        // GitHub, Slack, GitLab, npm, SendGrid, Hugging Face, Shopify, Google OAuth
        // access tokens and client secrets, Supabase, Mapbox secret and temporary tokens
        at_start(
            r"(sk-(?:proj-|ant-)?[A-Za-z0-9_-]{20,}|ya29\.[A-Za-z0-9_-]{20,}|(?:sk|pk|rk)_(?:live|test)_[A-Za-z0-9]{10,}|whsec_[A-Za-z0-9+/=]{20,}|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[abpers]-[A-Za-z0-9-]{10,}|xapp-[A-Za-z0-9-]{10,}|glpat-[A-Za-z0-9_-]{16,}|npm_[A-Za-z0-9]{30,}|SG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}|hf_[A-Za-z0-9]{30,}|shp(?:at|ss|ca|pa)_[A-Fa-f0-9]{32}|GOCSPX-[A-Za-z0-9_-]{20,}|sbp_[A-Za-z0-9]{30,}|(?:sk|tk)\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,})",
            false,
        ),
        // Discord bot and user tokens: a base64 user id, a timestamp and an HMAC.
        at_start(
            r"([MNO][A-Za-z0-9_-]{23,27}\.[A-Za-z0-9_-]{6}\.[A-Za-z0-9_-]{27,40})(?-u:\b)",
            false,
        ),
        // Facebook access tokens: mixed case or digits, so a run of `EAAAA…` in
        // base64 data is not one.
        at_start(r"(EAA[A-Za-z0-9]{20,})", true),
        // AWS access key IDs (long-term and STS) and Google API keys. The ASCII
        // word boundary keeps the search fast on non-ASCII text.
        at_start(
            r"((?:AKIA|ASIA)[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{35})(?-u:\b)",
            false,
        ),
        // Telegram bot tokens, also inside `api.telegram.org/bot<token>/`.
        shape(r"(?:^|[^0-9])([0-9]{8,10}:AA[A-Za-z0-9_-]{30,})", false),
        // Kubernetes bearer tokens sent as a WebSocket subprotocol.
        shape(
            r"base64url\.bearer\.authorization\.k8s\.io\.([A-Za-z0-9_-]+)",
            false,
        ),
        // PEM and PGP private keys: the BEGIN line, then base64 lines (raw, escaped
        // `\n` or joined with spaces) and `Proc-Type:` or `Version:` headers, up to
        // the END line. A key cut off before its END line is masked as far as its
        // base64 goes, not to the end of the text.
        shape(
            r"(-----BEGIN [A-Z ]*PRIVATE KEY(?: BLOCK)?-----(?:[A-Za-z0-9+/=:, \t]|-[A-Za-z0-9]|\r?\n|\\+[nr])*(?:-----END [A-Z ]*PRIVATE KEY(?: BLOCK)?-----)?)",
            false,
        ),
        // Twilio auth tokens, which are plain hex: only right after their name.
        shape(
            r#"(?-u:\b)(?i:auth[ _-]?token)["']?\s*[:=]?\s*["']?([0-9a-f]{32})(?-u:\b)"#,
            false,
        ),
        // Command lines: `curl -u user:password`, `mysql -pPASSWORD`.
        shape(
            r#"(?-u:\b)curl(?:\s[^\n]*?)?\s(?:-u|--user)(?:\s+|=)['"]?[^\s:'"]*:([^\s'"]+)"#,
            false,
        ),
        shape(
            r#"(?-u:\b)mysql(?:dump|admin|sh)?\s(?:[^\n]*?\s)?-p([^\s'"-][^\s'"]*)"#,
            false,
        ),
        // One-time codes and PINs in messages: "Your OTP is 482913", "UPI PIN 1234".
        // A bare `PIN 560001` is an Indian postal code and is left alone.
        shape(
            r"(?-u:\b)(?i:otp|one[- ]time (?:password|passcode|code|pin)|verification code|security code|login code|auth(?:entication)? code|upi pin|m-?pin)(?:\s+(?:is|was))?\s*[:=#-]?\s*(\d{4,8})(?-u:\b)",
            false,
        ),
        // Aadhaar and PAN numbers right after their name, without a `key:`.
        // Aadhaar as it is often misspelt too (`Adhaar 2345 6789 0123`, `adhar
        // no 2345…`): one alternation of literals keeps the prefix the regex
        // engine skips ordinary text by, where a shape of its own cost a
        // search per text (about 9,000 allocations more over the bench).
        shape(
            r"(?-u:\b)(?i:aadhaa?r|adhaa?r)(?:\s+(?i:no|number|num|card|uid))?\.?\s*[:#-]?\s*(\d{4}[ -]?\d{4}[ -]?\d{4})(?-u:\b)",
            false,
        ),
        shape(
            r"(?-u:\b)(?:PAN|Pan|pan)(?:\s+(?i:no|number|card))?\.?\s*[:#-]?\s*([A-Z]{5}[0-9]{4}[A-Z])(?-u:\b)",
            false,
        ),
    ]
});

/// A password told in a message, without a `key:`: "Your password is
/// hunter22", "Your passcode was 482913". Group 1 is the candidate, which is
/// the password only if [`is_password_in_prose`] says so, so "password is
/// incorrect" and "password was changed" are left alone. Kept apart from
/// [`TOKEN_SHAPES`], which every short text is checked against at once: few
/// texts name a password, and the pattern's literal finds those quickly.
pub static PASSWORD_IN_PROSE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?-u:\b)(?i:pass(?:word|wd|code))\s+(?i:is|was)\s*:?\s*([^\s"'<>]{5,}[^\s"'<>.,;:!?)])"#)
        .expect("password pattern is valid")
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
/// as `postgres://user:password@host` or `s3://key:secret@bucket`. Group 1 is
/// the URL. A URL starts where a token can ([`TOKEN_START`]), so one glued to
/// an escape (`%0Ahttps://…`, `\u0022https://…`) or a word (`url_https://…`)
/// is found too.
pub static URL_IN_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"{TOKEN_START}([A-Za-z][A-Za-z0-9+.-]*://[^\s"'<>`]+)"#
    ))
    .expect("url pattern is valid")
});

/// Relative URLs inside free text: a path with a query or fragment
/// (`/login?next=…`, `/cb#access_token=…`), or a path under a reset,
/// verification or invitation segment (`/reset-password/<token>`). Group 1 is
/// the URL. It starts at the start of the text or after whitespace, a quote, a
/// bracket or `=`, so the paths inside an absolute URL are not found again,
/// and ends before a backslash, so an escaped quote after it is kept whole.
pub static RELATIVE_URL_IN_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:^|[\s"'(\[=,])(/[A-Za-z0-9._~!$*+,;:@%/-]*(?:[?#][^\s"'<>`)\]\\]*)?)"#)
        .expect("relative url pattern is valid")
});

/// Hash-router routes inside free text (`navigate #/reset/<token>`,
/// `#!/cb?token=…`), found as [`RELATIVE_URL_IN_TEXT`] finds paths. Group 1
/// is the route, with its `#`.
pub static HASH_ROUTE_IN_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:^|[\s"'(\[=,])(#!?/[A-Za-z0-9._~!$*+,;:@%/-]*(?:[?#][^\s"'<>`)\]\\]*)?)"#)
        .expect("hash route pattern is valid")
});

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
    #[test]
    fn key_facts_agree_with_each_rule() {
        use super::*;

        let parts = [
            "",
            "a",
            "x",
            "pwd",
            "sid",
            "SID",
            "Pwd",
            "auth",
            "Authorization",
            "proxy_authorization",
            "tokens",
            "max_tokens",
            "cached-tokens",
            "token",
            "access_token",
            "password",
            "pass",
            "pass1",
            "bypass",
            "card",
            "cardNumber",
            "cc",
            "ccv",
            "pan",
            "panNo",
            "PAN_id",
            "vid",
            "VID",
            "key",
            "api.key",
            "user[password]",
            "card[cvc]",
            "x[y]",
            "secretary",
            "tokenizer",
            "session",
            "_myapp_session",
            "connect.sid",
            "otp",
            "pin",
            "pin2",
            "upi_pin",
            "aadhaar",
            "%70assword",
            "näme",
            "ÄUTH",
            "id",
            "name",
            "status",
            "url",
            "documentURL",
            "signature",
            "hasPassword",
            "trustTokenParams",
            "code",
            "sig",
            "ticket",
            "oauth_verifier",
            "page",
            "limit",
        ];
        for a in parts {
            for b in ["", "_", "-", ".", "X", "2", "[pin]"] {
                let name = format!("{a}{b}");
                let facts = KeyFacts::of(&name, KeyContext::Data);
                let in_url = KeyFacts::of(&name, KeyContext::Url);
                assert_eq!(facts.counter, is_counter_key(&name), "{name:?}");
                assert_eq!(facts.authorization, is_authorization_key(&name), "{name:?}");
                assert_eq!(
                    facts.sensitive,
                    is_sensitive_key(&name, KeyContext::Data),
                    "{name:?}"
                );
                assert_eq!(
                    in_url.sensitive,
                    is_sensitive_key(&name, KeyContext::Url),
                    "{name:?}"
                );
                assert_eq!(in_url.shaped, facts.shaped, "{name:?}");
                assert_eq!(facts.shaped, may_hold_shaped_secret(&name), "{name:?}");
                for value in [
                    "/home/sam",
                    "~/x",
                    "x/y",
                    "1735000000",
                    "2200000000",
                    "173500000",
                    "",
                ] {
                    assert_eq!(
                        facts.is_ordinary_value(value),
                        is_ordinary_value_for(&name, value),
                        "{name:?} {value:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_combined_check_agrees_with_each_shape() {
        let set = TOKEN_SHAPE_CHECKS
            .as_ref()
            .expect("the token shapes form one set");
        assert_eq!(set.len(), TOKEN_SHAPES.len());
        for text in crate::redact::text::tests::shape_texts(4_000) {
            let matches = set.matches(&text);
            for (index, shape) in TOKEN_SHAPES.iter().enumerate() {
                assert_eq!(
                    matches.matched(index),
                    shape.first_check().is_match(&text),
                    "shape {index} on {text:?}"
                );
            }
            let candidates = token_shape_candidates(&text);
            if text.len() > SHAPE_SET_MAX_LEN {
                assert!(matches!(candidates, ShapeCandidates::Any));
            }
            for index in 0..TOKEN_SHAPES.len() {
                assert!(
                    candidates.may_match(index) || !matches.matched(index),
                    "shape {index} on {text:?}"
                );
                if text.len() <= SHAPE_SET_MAX_LEN {
                    assert_eq!(
                        candidates.may_match(index),
                        matches.matched(index),
                        "shape {index} on {text:?}"
                    );
                }
            }
        }
    }

    use super::*;
    /// The account abbreviation check, as it was before it looked at a key's
    /// end first, to compare with.
    fn ends_in_account_abbreviation_by_words(name: &str) -> bool {
        const NUMBERS: [&str; 3] = ["no", "num", "number"];
        let words = key_words(name);
        let last = |n: usize| words.len().checked_sub(n).map(|i| words[i].to_ascii_lowercase());
        match (last(2), last(1)) {
            (Some(ac), Some(number)) if ac == "ac" && NUMBERS.contains(&number.as_str()) => true,
            (_, Some(word)) => word
                .strip_prefix("ac")
                .is_some_and(|number| NUMBERS.contains(&number)),
            _ => false,
        }
    }

    #[test]
    fn the_account_abbreviation_check_reads_keys_as_before() {
        let parts = [
            "", "ac", "AC", "Ac", "acc", "from", "bank_", "mac", "é", "日本", "_", ".", "-",
        ];
        let ends = [
            "no", "No", "NO", "num", "Num", "number", "Number", "NUMBER", "n", "o", "acno", "AcNo", "x",
        ];
        let mut checked = 0;
        for a in parts {
            for b in parts {
                for end in ends {
                    for name in [
                        format!("{a}{b}{end}"),
                        format!("{a}_{b}_{end}"),
                        format!("{a}{b}.{end}"),
                    ] {
                        assert_eq!(
                            ends_in_account_abbreviation(&name),
                            ends_in_account_abbreviation_by_words(&name),
                            "{name:?}"
                        );
                        checked += 1;
                    }
                }
            }
        }
        assert!(checked > 6_000);
    }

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
            assert!(may_hold_shaped_secret(k), "{k}");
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
