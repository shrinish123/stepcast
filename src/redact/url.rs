//! URL redaction: query parameters, fragments (including OAuth implicit-flow
//! tokens and hash-router queries), passwords in the authority, path
//! parameters such as `;jsessionid=`, and tokens in the path of reset,
//! verification and invitation links.
//!
//! Works on the text rather than through a URL parser so the rest of the URL
//! is kept exactly as recorded.

use super::graphql::Bindings;
use super::memory::{self, Recall};
use super::rules::{self, KeyContext};
use super::text::TextKind;
use super::{MASK, MAX_NESTING, Reading, Redactor};
use regex::Regex;
use serde_json::Value;
use std::borrow::Cow;
use std::ops::Range;
use std::sync::LazyLock;

static PATH_PARAM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r";([^=;/?#]+)=([^;/?#]*)").expect("path parameter pattern is valid"));

const SCHEMES: [&str; 4] = ["http://", "https://", "ws://", "wss://"];
/// Schemes whose URLs have no query to parse. Their text is still scanned,
/// except for `blob:` URLs and base64 `data:` URLs, which hold no secrets
/// worth the cost of scanning megabytes of encoded bytes.
const OPAQUE_SCHEMES: [&str; 3] = ["data:", "blob:", "javascript:"];
/// How many times a value is percent-decoded at most (`%252F` is `/` encoded twice).
const MAX_DECODES: usize = 3;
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
/// Words that sit between a marker word and its token without ending the
/// marker's effect: `/verify/email/<token>`, `/reset/password/<token>`.
const TOKEN_PATH_SUBJECTS: [&str; 9] = [
    "email", "account", "user", "users", "password", "phone", "mobile", "device", "login",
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
        self.guarded(|r| r.url_changed(url).unwrap_or_else(|| url.to_string()))
    }

    /// Whether the URL pass would change `url`, found out without counting or
    /// remembering anything: the pass itself runs, with what this redactor
    /// remembers (in any encoding it decodes), but what it masks is not
    /// remembered and the count is put back.
    pub(super) fn url_pass_changes(&mut self, url: &str) -> bool {
        let (count, dry_run) = (self.count, self.dry_run);
        self.dry_run = true;
        let changed = self.url_changed(url).is_some_and(|changed| changed != url);
        self.dry_run = dry_run;
        self.count = count;
        changed
    }

    /// [`Redactor::redact_url`], or `None` when the URL comes out as it went
    /// in (most do), so it need not be copied.
    pub(super) fn url_changed(&mut self, url: &str) -> Option<String> {
        if self.off {
            return None;
        }
        let entry = self.mode == Reading::Entry && !self.opened_inside();
        let out = self.entry(url, |r, url| r.url_changed_inner(url));
        if !entry {
            // The entry this URL is part of masks encoded secrets last.
            return out;
        }
        let current = out.as_deref().unwrap_or(url);
        if has_opaque_scheme(current) {
            return self.encoded_paths_in_text_changed(current).or(out);
        }
        if !current.contains('%') {
            return out;
        }
        let masked = self.encoded_url_paths_changed(current);
        self.with_aws_words(current, current, masked).or(out)
    }

    /// The remembered secrets and token shapes written percent-encoded in
    /// the path of `url`, and of a hash route in its fragment, masked
    /// ([`Redactor::encoded_path_secrets_changed`]); `None` when there is none.
    pub(super) fn encoded_url_paths_changed(&mut self, url: &str) -> Option<String> {
        if self.off || !url.contains('%') || has_opaque_scheme(url) {
            return None;
        }
        let (before_fragment, fragment) = match url.split_once('#') {
            Some((before, fragment)) => (before, Some(fragment)),
            None => (url, None),
        };
        let base_end = before_fragment.find('?').unwrap_or(before_fragment.len());
        let base = self.encoded_base_changed(&before_fragment[..base_end]);
        // `#/reset/<token>` and `#!/…`: a hash-router path.
        let route = fragment.and_then(|fragment| {
            let bang = usize::from(fragment.starts_with("!/"));
            let path = &fragment[bang..];
            if !path.starts_with('/') {
                return None;
            }
            let end = path.find('?').unwrap_or(path.len());
            let masked = self.encoded_path_secrets_changed(&path[..end])?;
            Some(format!("{}{masked}{}", &fragment[..bang], &path[end..]))
        });
        if base.is_none() && route.is_none() {
            return None;
        }
        let mut out = base.unwrap_or_else(|| before_fragment[..base_end].to_string());
        out.push_str(&before_fragment[base_end..]);
        if let Some(fragment) = fragment {
            out.push('#');
            out.push_str(route.as_deref().unwrap_or(fragment));
        }
        Some(out)
    }

    fn url_changed_inner(&mut self, url: &str) -> Option<String> {
        if has_opaque_scheme(url) {
            return self.opaque_url_changed(url);
        }
        if let Some(password) = odd_userinfo_password(url) {
            return Some(self.redact_url_with_odd_password(url, password));
        }
        self.url_parts_changed(url)
    }

    /// [`Redactor::redact_url`] once the authority is known to be ordinary.
    fn redact_url_parts(&mut self, url: &str) -> String {
        self.url_parts_changed(url).unwrap_or_else(|| url.to_string())
    }

    /// [`Redactor::redact_url_parts`], or `None` when nothing changed.
    fn url_parts_changed(&mut self, url: &str) -> Option<String> {
        let (before_fragment, fragment) = match url.split_once('#') {
            Some((before, fragment)) => (before, Some(fragment)),
            None => (url, None),
        };
        let (base, query) = match before_fragment.split_once('?') {
            Some((base, query)) => (base, Some(query)),
            None => (before_fragment, None),
        };
        let redacted_base = if base.contains("://") {
            self.authority_and_path_changed(base)
        } else {
            self.path_changed(base)
        };
        // Tokens in the path or user name: webhook URLs, `ghp_…@github.com`.
        let masked = self.known_tokens_changed(redacted_base.as_deref().unwrap_or(base));
        let redacted_base = masked.or(redacted_base);
        if query.is_none() && fragment.is_none() {
            return redacted_base;
        }
        let mut out = redacted_base.unwrap_or_else(|| base.to_string());
        if let Some(query) = query {
            out.push('?');
            out.push_str(&self.query_redacted(query));
        }
        if let Some(fragment) = fragment {
            out.push('#');
            out.push_str(&self.fragment_redacted(fragment));
        }
        Some(out)
    }

    /// `scheme://user:pa/ss@host/…`: a password holding `/`, `?` or `#` would
    /// otherwise be read as the start of the path, query or fragment.
    fn redact_url_with_odd_password(&mut self, url: &str, password: Range<usize>) -> String {
        let secret = rules::percent_decode(&url[password.clone()]);
        let masked = self.mask_as(&secret, Recall::IfPasswordLike);
        // The rest, from the host on, is an ordinary URL with the same scheme.
        // It is not searched for another password: a URL has one authority,
        // and `a:b/c@a:b/c@…` must not recurse once per `@`.
        let scheme_end = url.find("://").map_or(0, |i| i + 3);
        let rest = format!("{}{}", &url[..scheme_end], &url[password.end + 1..]);
        let rest = self.redact_url_parts(&rest);
        // The user name may be a token too: `s3://AKIA…:secret@bucket`.
        let user = self.mask_known_tokens(&url[..password.start]);
        let host_on = rest.strip_prefix(&url[..scheme_end]).unwrap_or(&rest);
        format!("{user}{masked}@{host_on}")
    }

    /// [`Redactor::encoded_path_secrets_changed`] on the path of `base`, the
    /// part of a URL before its query: after the authority, if it has one.
    fn encoded_base_changed(&mut self, base: &str) -> Option<String> {
        let path_start = match base.find("://") {
            Some(i) => base[i + 3..].find('/').map_or(base.len(), |j| i + 3 + j),
            None => 0,
        };
        let path = self.encoded_path_secrets_changed(&base[path_start..])?;
        Some(format!("{}{path}", &base[..path_start]))
    }

    /// Remembered secrets and token shapes, anywhere in a piece of a URL.
    fn mask_known_tokens(&mut self, text: &str) -> String {
        self.known_tokens_changed(text)
            .unwrap_or_else(|| text.to_string())
    }

    /// [`Redactor::mask_known_tokens`], or `None` when nothing was masked.
    fn known_tokens_changed(&mut self, text: &str) -> Option<String> {
        self.around_memory(text, |r, text| r.token_shapes_masked(text))
    }

    /// `data:text/html,…?token=…` and `javascript:` URLs are scanned as
    /// text; `None` when nothing in them changed.
    fn opaque_url_changed(&mut self, url: &str) -> Option<String> {
        let header = url.split(',').next().unwrap_or(url);
        let base64_data = header.to_ascii_lowercase().ends_with(";base64");
        if url.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("blob:")) || base64_data {
            None
        } else {
            self.redact_text_changed(url, TextKind::Free)
        }
    }

    /// Redacts a URL fragment, with or without its leading `#`:
    /// `access_token=…&state=1`, hash-router `/cb?token=…` and `/reset/<token>`,
    /// and a bare token (`#eyJ…`) all work.
    pub fn redact_fragment(&mut self, fragment: &str) -> String {
        if self.off {
            return fragment.to_string();
        }
        self.guarded(|r| r.fragment_redacted(fragment))
    }

    /// [`Redactor::redact_fragment`] inside its guard, for the passes that read one
    /// on the way.
    pub(super) fn fragment_redacted(&mut self, fragment: &str) -> String {
        let (hash, body) = match fragment.strip_prefix('#') {
            Some(rest) => ("#", rest),
            None => ("", fragment),
        };
        let body = match body.split_once('?') {
            // `#/cb?token=…` (hash router) or `#access_token=…?x=1`.
            Some((route, query)) => format!("{}?{}", self.redact_route(route), self.query_redacted(query)),
            None => self.redact_route(body),
        };
        format!("{hash}{body}")
    }

    /// The part of a fragment before any `?`: a hash-router path (`/reset/<token>`)
    /// or parameters (`access_token=…`, a bare `#<token>`).
    fn redact_route(&mut self, route: &str) -> String {
        // `#!/reset/<token>`: a hash-bang route is a path too.
        let (bang, path) = match route.strip_prefix('!') {
            Some(path) if path.starts_with('/') => ("!", path),
            _ => ("", route),
        };
        if path.starts_with('/') {
            let path = self.redact_path(path);
            format!("{bang}{}", self.mask_known_tokens(&path))
        } else {
            self.query_redacted(route)
        }
    }

    /// Masks sensitive values in an `a=1&b=2` string (query strings, fragments and
    /// form bodies). A value is masked when its key is sensitive, the value
    /// itself looks like a token, or it holds a secret inside (an encoded URL,
    /// query or JSON, or text with a remembered secret in it). A stray `?`
    /// inside the string also separates pairs.
    ///
    /// A `;` separates pairs too when another `name=` follows it, as in
    /// `password=hunter2;user=sam` (HTML 4 forms); a `;` inside a value
    /// (`password=ab;cd`) does not.
    pub fn redact_query(&mut self, query: &str) -> String {
        if self.off {
            return query.to_string();
        }
        self.guarded(|r| r.query_redacted(query))
    }

    /// [`Redactor::redact_query`] inside its guard, for the passes that read one
    /// on the way.
    pub(super) fn query_redacted(&mut self, query: &str) -> String {
        // A GraphQL request: `query=…(password: $p)…&variables={"p": …}`.
        let graphql = if may_be_graphql(query) {
            Self::query_string_bindings(&query_pairs(query))
        } else {
            None
        };
        let mut out = String::with_capacity(query.len());
        let mut start = 0;
        for (i, c) in query.char_indices() {
            if separates_pairs(query, i, c) {
                self.push_pair(&mut out, &query[start..i], graphql.as_ref());
                out.push(c);
                start = i + 1;
            }
        }
        self.push_pair(&mut out, &query[start..], graphql.as_ref());
        out
    }

    /// Appends one pair of a query, redacted.
    fn push_pair(&mut self, out: &mut String, pair: &str, graphql: Option<&Bindings>) {
        let redacted = self.pair_changed(pair);
        let redacted = match graphql {
            Some(bound) if self.may_add() => self.graphql_pair_changed(pair, redacted, bound),
            _ => redacted,
        };
        match redacted {
            Some(redacted) => out.push_str(&redacted),
            None => out.push_str(pair),
        }
    }

    /// One `key=value` pair, or a bare value without a key (`?<token>`,
    /// `#eyJ…`), redacted; `None` when it is kept as it is.
    fn pair_changed(&mut self, pair: &str) -> Option<String> {
        let (key, value) = match pair.split_once('=') {
            Some((key, value)) => (Some(key), value),
            None => (None, pair),
        };
        // Nothing to mask, or masked already (by the text pass, with the
        // punctuation that followed it: `Pwd=[redacted];`).
        if value.is_empty()
            || (value.starts_with(MASK) && !value[MASK.len()..].contains(char::is_alphanumeric))
        {
            return None;
        }
        let decoded = decode_repeatedly(value);
        let facts = key.map(|key| (key, self.query_key(key)));
        if facts.is_some_and(|(_, facts)| facts.is_ordinary_value(&decoded)) {
            return None;
        }
        // `holds_shaped_secret`, with the key's facts known.
        let named_secret = facts.is_some_and(|(key, facts)| {
            facts.sensitive || (facts.shaped && rules::is_shaped_secret(key, decoded.trim()))
        });
        let masked = if named_secret || self.is_known_or_token_shaped(&decoded) {
            self.mask_key(key.unwrap_or_default(), &decoded)
        } else if self.holds_nested_secret(&decoded) {
            // The secret inside is remembered on its own; the whole value is masked.
            self.mask_only(&decoded)
        } else {
            return None;
        };
        Some(match key {
            Some(key) => format!("{key}={masked}"),
            None => masked,
        })
    }

    /// Whether a decoded value holds a secret inside: a URL, query string or
    /// JSON (`?next=%2Freset%3Ftoken%3D…`, `payload={"password":…}`), or text
    /// with a remembered secret, a token shape or a `password: …` pair in it.
    /// Secrets found are remembered but not counted.
    fn holds_nested_secret(&mut self, decoded: &str) -> bool {
        if self.nesting >= MAX_NESTING {
            // Too deep to open: a value that still has a query in it is masked
            // rather than kept unread.
            let lower = decoded.to_ascii_lowercase();
            return decoded.contains(['?', '=']) || lower.contains("%3f") || lower.contains("%3d");
        }
        self.holds_secret_inside(|r| {
            let json = if decoded.trim_start().starts_with(['{', '[']) {
                serde_json::from_str::<Value>(decoded).ok()
            } else {
                None
            };
            if let Some(mut json) = json {
                r.redact_value(&mut json);
            } else if looks_like_url(decoded) || decoded.contains("://") {
                let _ = r.url_changed(decoded);
            } else if decoded.contains('=')
                && !decoded.contains(char::is_whitespace)
                && !looks_like_base64_json(decoded)
            {
                let _ = r.query_redacted(decoded);
            } else {
                // Free text, and base64 JSON (`state=eyJyZXR1cm5Ubz…`), which
                // the text passes open.
                let _ = r.redact_text_changed(decoded, TextKind::Free);
            }
        })
    }

    /// `scheme://user:password@host/path;params` with the password and
    /// sensitive path parameters masked; `None` when nothing was.
    fn authority_and_path_changed(&mut self, base: &str) -> Option<String> {
        let (scheme, rest) = base.split_once("://")?;
        let (authority, path) = match rest.find('/') {
            Some(i) => rest.split_at(i),
            None => (rest, ""),
        };
        let masked_authority = match authority.rsplit_once('@') {
            Some((userinfo, host)) => match userinfo.split_once(':') {
                Some((user, password)) if !password.is_empty() && password != MASK => {
                    let password = rules::percent_decode(password);
                    Some(format!(
                        "{user}:{}@{host}",
                        self.mask_as(&password, Recall::IfPasswordLike)
                    ))
                }
                _ => None,
            },
            None => None,
        };
        let redacted_path = self.path_changed(path);
        if masked_authority.is_none() && redacted_path.is_none() {
            return None;
        }
        Some(format!(
            "{scheme}://{}{}",
            masked_authority.as_deref().unwrap_or(authority),
            redacted_path.as_deref().unwrap_or(path)
        ))
    }

    /// Sensitive path parameters (`;jsessionid=…`) and one-time tokens in the path.
    pub(super) fn redact_path(&mut self, path: &str) -> String {
        self.path_changed(path).unwrap_or_else(|| path.to_string())
    }

    /// [`Redactor::redact_path`], or `None` when nothing was masked.
    pub(super) fn path_changed(&mut self, path: &str) -> Option<String> {
        let params = self.path_params_changed(path);
        self.path_tokens_changed(params.as_deref().unwrap_or(path))
            .or(params)
    }

    /// Masks the remembered secrets and token shapes a path holds
    /// percent-encoded (`/u/correct%20horse%20battery/a.png` once that
    /// password was seen), decoded as query values are; `None` when there
    /// is none. Only the escapes the secret is written in are masked
    /// (`/u/[redacted]/a.png`, `/a/[redacted]%2Fpassword=…`), so the URL
    /// stays a URL and what follows the secret is still read.
    ///
    /// It runs after the other passes over the path, on what they left, so
    /// what they mask and remember is as it always was.
    pub(super) fn encoded_path_secrets_changed(&mut self, path: &str) -> Option<String> {
        // Inside what an ordinary rule reads to decide, a mask would change
        // its decision.
        if self.off || !path.contains('%') || self.opened_inside() {
            return None;
        }
        self.adding(|r| r.encoded_secrets_masked(path))
    }

    fn encoded_secrets_masked(&mut self, path: &str) -> Option<String> {
        let (decoded, _) = decode_path(path, false)?;
        // Each span, and whether it is a remembered value.
        let mut spans: Vec<(Range<usize>, bool)> = self
            .memory
            .spans_in(&decoded)
            .into_iter()
            .map(|span| (span, true))
            .collect();
        spans.extend(
            self.token_shape_spans(&decoded)
                .into_iter()
                .map(|span| (span, false)),
        );
        if spans.is_empty() {
            return None;
        }
        spans.sort_by_key(|(span, _)| span.start);
        // Overlapping spans are masked as one, remembered unless every one
        // of them is remembered already.
        let mut merged: Vec<(Range<usize>, bool)> = Vec::with_capacity(spans.len());
        for (span, remembered) in spans {
            match merged.last_mut() {
                Some((last, known)) if span.start < last.end => {
                    last.end = last.end.max(span.end);
                    *known &= remembered;
                }
                _ => merged.push((span, remembered)),
            }
        }
        let (_, offsets) = decode_path(path, true)?;
        let mut out = String::with_capacity(path.len());
        let mut copied = 0;
        for (span, remembered) in merged {
            let raw = offsets[span.start] as usize..offsets[span.end] as usize;
            // Written as it is: the passes before read it there, and left it.
            if path[raw.clone()] == decoded[span.clone()] {
                continue;
            }
            let secret = &decoded[span];
            out.push_str(&path[copied..raw.start]);
            out.push_str(&if remembered {
                self.mask_only(secret)
            } else {
                self.mask(secret)
            });
            copied = raw.end;
        }
        if copied == 0 {
            return None;
        }
        // The AWS pass at the end of the event reads the path as it was.
        self.defer_aws_words(path);
        out.push_str(&path[copied..]);
        Some(out)
    }

    /// Where the token shapes are in `text`, as
    /// [`Redactor::token_shapes_masked`] finds them, without masking them.
    fn token_shape_spans(&self, text: &str) -> Vec<Range<usize>> {
        let candidates = rules::token_shape_candidates(text);
        let mut spans = Vec::new();
        for (index, shape) in rules::TOKEN_SHAPES.iter().enumerate() {
            if !candidates.may_match(index) {
                continue;
            }
            spans.extend(shape.secrets(text).into_iter().filter(|span| {
                let secret = &text[span.clone()];
                !secret.contains(MASK)
                    && (!shape.needs_token_like_value || rules::is_credential_after_scheme(secret))
            }));
        }
        spans
    }

    /// Masks random-looking segments that follow a reset, verification or
    /// invitation segment ([`TOKEN_PATH_WORDS`]). Plain words and numeric IDs
    /// are kept.
    ///
    /// The token may come a segment or two after the marker (`/reset/MQ/<token>`,
    /// `/email/verify/42/<token>`), but a plain lowercase word in between ends
    /// the marker's effect, so `/acme/confirm/blob/<commit>` keeps its commit.
    fn path_tokens_changed(&mut self, path: &str) -> Option<String> {
        let mut after_token_word = false;
        // Written only from the first masked segment on.
        let mut out: Option<String> = None;
        let mut offset = 0;
        for segment in path.split('/') {
            let segment_start = offset;
            offset += segment.len() + 1;
            let masked = if after_token_word && segment != MASK && is_path_token(segment) {
                Some(self.mask(segment))
            } else {
                if is_token_path_word(segment) {
                    after_token_word = true;
                } else if segment.len() >= 3
                    && segment.bytes().all(|b| b.is_ascii_lowercase())
                    && !TOKEN_PATH_SUBJECTS.contains(&segment)
                {
                    after_token_word = false;
                }
                None
            };
            match (&mut out, masked) {
                (None, None) => {}
                (None, Some(masked)) => out = Some(format!("{}{masked}", &path[..segment_start])),
                (Some(out), masked) => {
                    out.push('/');
                    out.push_str(masked.as_deref().unwrap_or(segment));
                }
            }
        }
        out
    }

    fn path_params_changed(&mut self, path: &str) -> Option<String> {
        if !path.contains(';') {
            return None;
        }
        let replaced = PATH_PARAM
            .replace_all(path, |caps: &regex::Captures| {
                let (key, value) = (&caps[1], &caps[2]);
                if !value.is_empty() && value != MASK && rules::is_sensitive_key(key, KeyContext::Url) {
                    format!(";{key}={}", self.mask_key(key, value))
                } else {
                    caps[0].to_string()
                }
            })
            .into_owned();
        Some(replaced)
    }
}

/// Whether a path segment, without its `-` and `_` and in lowercase, is one
/// of the [`TOKEN_PATH_WORDS`] (`reset`, `Verify-Email`).
fn is_token_path_word(segment: &str) -> bool {
    // Every word is ASCII and shorter than this, so a segment with more
    // letters, or a letter that is not ASCII, is none of them.
    let mut word = [0u8; 24];
    let mut len = 0;
    for b in segment.bytes().filter(|b| !matches!(b, b'-' | b'_')) {
        if len == word.len() || !b.is_ascii() {
            return false;
        }
        word[len] = b.to_ascii_lowercase();
        len += 1;
    }
    TOKEN_PATH_WORDS
        .iter()
        .any(|candidate| candidate.as_bytes() == &word[..len])
}

/// A random-looking path segment, also when made of `:`-separated parts
/// (django-allauth's `MQ:1rXyZa:AbCd…` email confirmation keys).
fn is_path_token(segment: &str) -> bool {
    memory::is_opaque_token(segment)
        || (segment.contains(':')
            && !segment.contains('@')
            && segment.split(':').any(memory::is_opaque_token))
}

/// Percent-decodes a value up to [`MAX_DECODES`] times while escapes remain,
/// so a value encoded twice (`%252Freset%253Ftoken%253D…`) is read as it was
/// meant. A value without `%` or `+` decodes to itself, and is not copied.
pub(super) fn decode_repeatedly(value: &str) -> Cow<'_, str> {
    if !value.contains(['%', '+']) {
        return Cow::Borrowed(value);
    }
    let mut decoded = rules::percent_decode(value);
    for _ in 1..MAX_DECODES {
        if !rules::has_percent_escape(&decoded) {
            break;
        }
        decoded = rules::percent_decode(&decoded);
    }
    Cow::Owned(decoded)
}

/// A path percent-decoded up to [`MAX_DECODES`] times while escapes
/// remain, and, when `offsets` is asked for, where in the path each byte of
/// it was written: `offsets[i]` is where byte `i` starts and `offsets[len]`
/// is the path's end, so a span of the decoded text covers whole escapes of
/// the path. Unlike a query value, a `+` in a path is a `+`, and an escape
/// that does not decode to text (`caf%E9`, Latin-1) is kept as it is, so
/// the rest of the path is still decoded. `None` when nothing decodes. The
/// offsets are only worked out for a path that holds a secret, and take 4
/// bytes per byte.
fn decode_path(path: &str, offsets: bool) -> Option<(String, Vec<u32>)> {
    let len = u32::try_from(path.len()).ok()?;
    let mut bytes = path.as_bytes().to_vec();
    let mut map: Vec<u32> = if offsets { (0..=len).collect() } else { Vec::new() };
    let mut changed = false;
    for _ in 0..MAX_DECODES {
        if !bytes.contains(&b'%') {
            break;
        }
        let mut next = Vec::with_capacity(bytes.len());
        let mut next_map = Vec::with_capacity(if offsets { bytes.len() + 1 } else { 0 });
        let mut i = 0;
        while i < bytes.len() {
            let mut char_bytes = [0u8; 4];
            match escaped_char(&bytes[i..], &mut char_bytes) {
                Some(width) => {
                    for (k, &byte) in char_bytes[..width].iter().enumerate() {
                        next.push(byte);
                        if offsets {
                            next_map.push(map[i + 3 * k]);
                        }
                    }
                    i += 3 * width;
                }
                None => {
                    next.push(bytes[i]);
                    if offsets {
                        next_map.push(map[i]);
                    }
                    i += 1;
                }
            }
        }
        if offsets {
            next_map.push(map[bytes.len()]);
        }
        if next.len() == bytes.len() {
            break;
        }
        (bytes, map, changed) = (next, next_map, true);
    }
    // Each round keeps the text whole: only whole characters are decoded.
    changed.then(|| (String::from_utf8(bytes).expect("whole characters"), map))
}

/// The character written as escapes at the start of `bytes` (`%41`, or
/// `%C3%A9` for `é`), put in `out`: how many bytes it takes, or `None` when
/// `bytes` does not start with one.
fn escaped_char(bytes: &[u8], out: &mut [u8; 4]) -> Option<usize> {
    let hex = |b: Option<&u8>| b.and_then(|&b| (b as char).to_digit(16)).map(|d| d as u8);
    let byte_at = |k: usize| {
        let at = 3 * k;
        (bytes.get(at) == Some(&b'%'))
            .then(|| hex(bytes.get(at + 1)).zip(hex(bytes.get(at + 2))))
            .flatten()
            .map(|(high, low)| high << 4 | low)
    };
    let lead = byte_at(0)?;
    let width = match lead {
        0x00..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return None,
    };
    out[0] = lead;
    for (k, slot) in out.iter_mut().enumerate().take(width).skip(1) {
        *slot = byte_at(k)?;
    }
    std::str::from_utf8(&out[..width]).ok()?;
    Some(width)
}

/// Whether the character `c` at `i` of a query separates two pairs
/// ([`Redactor::redact_query`]).
fn separates_pairs(query: &str, i: usize, c: char) -> bool {
    match c {
        '&' | '?' => true,
        ';' => starts_pair(&query[i + 1..]),
        _ => false,
    }
}

/// The pairs of a query, split as [`Redactor::redact_query`] splits them.
fn query_pairs(query: &str) -> Vec<&str> {
    let mut pairs = Vec::new();
    let mut start = 0;
    for (i, c) in query.char_indices() {
        if separates_pairs(query, i, c) {
            pairs.push(&query[start..i]);
            start = i + 1;
        }
    }
    pairs.push(&query[start..]);
    pairs
}

/// Whether a query names `variables`, `operationName` or `query=`
/// anywhere, in any case: the cheap look before it is read as a GraphQL
/// request (one with only a `query` is when that reads as an operation).
fn may_be_graphql(query: &str) -> bool {
    let mentions = |word: &[u8]| {
        query
            .as_bytes()
            .windows(word.len())
            .any(|w| w.eq_ignore_ascii_case(word))
    };
    mentions(b"variables") || mentions(b"operationName") || mentions(b"query=")
}

/// Whether text after a `;` starts another `name=` pair.
fn starts_pair(rest: &str) -> bool {
    let name_len = rest.find(|c: char| !rules::is_key_char(c)).unwrap_or(rest.len());
    name_len > 0 && rest[name_len..].starts_with('=')
}

/// Whether a value is base64 that may decode to JSON (`eyJ…`, `ew0K…`), padding included.
fn looks_like_base64_json(value: &str) -> bool {
    ["eyJ", "ew0K", "ewog", "W3si"]
        .iter()
        .any(|prefix| value.starts_with(prefix))
        && value
            .trim_end_matches('=')
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'-' | b'_'))
}

/// Where the password is in `scheme://user:pa/ss@host…`, a URL whose password
/// holds `/`, `?` or `#`, so the ordinary split would read it as path, query
/// or fragment: S3 secret keys hold `/`, other passwords `#` or `?`.
///
/// The rule, so that ordinary URLs with an `@` later on (`?email=a@b.c`,
/// `/@vite/client`, `/wiki/User:Sam/notes@2x.png`) are left to the ordinary
/// split:
/// - the authority, up to the first `/`, `?` or `#`, holds no `@` (else the
///   ordinary split finds the password) and is not an IPv6 host (`[::1]:8080`);
/// - the user name runs from the authority's start to its first `:` and holds
///   none of `/`, `?`, `#`, `[`, `]` or `@`;
/// - the password runs from that `:` to the first `@` after it, does not start
///   like a port (digits up to the first `/`, `?` or `#`), and holds no query
///   or fragment parameters (`=` or `&` after a `?` or `#`), which would make
///   `host:xyz/cb?email=a@b.c` a password;
/// - a host follows the `@`.
fn odd_userinfo_password(url: &str) -> Option<Range<usize>> {
    let scheme_end = url.find("://")? + 3;
    let rest = &url[scheme_end..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    if rest[..authority_end].contains('@') || rest.starts_with('[') {
        return None;
    }
    let colon = rest[..authority_end].find(':')?;
    let user = &rest[..colon];
    let at = colon + rest[colon..].find('@')?;
    let password = &rest[colon + 1..at];
    let first_part = password.split(['/', '?', '#']).next().unwrap_or_default();
    let parameters = password
        .find(['?', '#'])
        .is_some_and(|i| password[i..].contains(['=', '&']));
    let host = &rest[at + 1..];
    let plausible = !user.contains(['/', '?', '#', '[', ']', '@'])
        && !first_part.is_empty()
        && !first_part.bytes().all(|b| b.is_ascii_digit())
        && !parameters
        && !password.contains(char::is_whitespace)
        && host.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '[');
    plausible.then_some(scheme_end + colon + 1..scheme_end + at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redact(url: &str) -> String {
        Redactor::new().redact_url(url)
    }

    /// [`Redactor::redact_path_tokens`] as it was written before it stopped
    /// copying every segment.
    fn path_tokens_as_before(r: &mut Redactor, path: &str) -> String {
        let mut after_token_word = false;
        let mut changed = false;
        let segments: Vec<String> = path
            .split('/')
            .map(|segment| {
                if after_token_word && segment != MASK && is_path_token(segment) {
                    changed = true;
                    return r.mask(segment);
                }
                let word: String = segment
                    .chars()
                    .filter(|c| !matches!(c, '-' | '_'))
                    .map(|c| c.to_ascii_lowercase())
                    .collect();
                if TOKEN_PATH_WORDS.contains(&word.as_str()) {
                    after_token_word = true;
                } else if segment.len() >= 3
                    && segment.bytes().all(|b| b.is_ascii_lowercase())
                    && !TOKEN_PATH_SUBJECTS.contains(&segment)
                {
                    after_token_word = false;
                }
                segment.to_string()
            })
            .collect();
        if changed {
            segments.join("/")
        } else {
            path.to_string()
        }
    }

    #[test]
    fn path_words_fit_the_buffer() {
        assert!(
            TOKEN_PATH_WORDS
                .iter()
                .all(|word| word.len() < 24 && word.is_ascii())
        );
        for segment in ["Reset", "reset-password", "VERIFY_EMAIL", "tokens", "magic-link"] {
            assert!(is_token_path_word(segment), "{segment}");
        }
        for segment in ["resets", "tokenizers", "ресет", "", "-", "reset\u{301}"] {
            assert!(!is_token_path_word(segment), "{segment}");
        }
    }

    #[test]
    fn path_tokens_are_masked_as_before() {
        let segments = [
            "",
            "reset",
            "Reset-Password",
            "VERIFY_email",
            "verify",
            "confirm",
            "invite",
            "email",
            "user",
            "acme",
            "blob",
            "42",
            "MQ",
            "Qm9iMTIzNDU2Nzg5YWJj",
            "MQ:1rXyZa:AbCdEfGh123456789",
            "[redacted]",
            "a1b2c3d4e5f6a7b8c9d0",
            "ÄÖÜ",
            "résumé",
            "x@y:Abcdef123456789xyz",
        ];
        let (mut fast, mut slow) = (Redactor::new(), Redactor::new());
        let mut seed = 0x1234_5678_9ABC_DEF1u64;
        for _ in 0..5_000 {
            let mut path = String::new();
            for i in 0..1 + seed % 7 {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                if i > 0 || seed.is_multiple_of(2) {
                    path.push('/');
                }
                path.push_str(segments[(seed >> 33) as usize % segments.len()]);
            }
            let fast_out = fast.path_tokens_changed(&path).unwrap_or_else(|| path.clone());
            assert_eq!(fast_out, path_tokens_as_before(&mut slow, &path), "{path:?}");
            assert_eq!(fast.count(), slow.count(), "{path:?}");
        }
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
    fn remembered_secrets_percent_encoded_in_path_segments() {
        let mut r = Redactor::new();
        let _ = r.redact_body(
            r#"{"password":"correct horse battery"}"#,
            Some("application/json"),
        );
        for (url, masked) in [
            (
                "https://cdn.test/u/correct%20horse%20battery/a.png",
                "https://cdn.test/u/[redacted]/a.png",
            ),
            // Encoded twice, in a file name, relative, and in a hash route.
            (
                "https://cdn.test/u/correct%2520horse%2520battery/a.png?w=2",
                "https://cdn.test/u/[redacted]/a.png?w=2",
            ),
            (
                "https://cdn.test/u/correct%20horse%20battery.png",
                "https://cdn.test/u/[redacted].png",
            ),
            ("/u/correct%20horse%20battery/a.png", "/u/[redacted]/a.png"),
            (
                "https://app.test/#/u/correct%20horse%20battery",
                "https://app.test/#/u/[redacted]",
            ),
        ] {
            assert_eq!(r.redact_url(url), masked, "{url}");
            assert!(r.url_pass_changes(url), "{url}");
        }
        assert_eq!(
            r.redact_text("see /u/correct%20horse%20battery/a.png"),
            "see /u/[redacted]/a.png"
        );
        // Only the secret's own escapes are masked: a key after it, a path
        // parameter and what the other passes mask stay as they were.
        for (text, kept) in [
            (
                "/u/correct%20horse%20battery%2Fpassword=hunter22xyz",
                "%2Fpassword=[redacted]",
            ),
            (
                "/u/correct%20horse%20battery;jsessionid=Ab12Cd34Ef56Gh78",
                ";jsessionid=[redacted]",
            ),
            (
                "/a/ghp_abcdefghijklmnopqrstuvwxyz0123%2Fpassword=hunter22xyz",
                "password=[redacted]",
            ),
        ] {
            let out = r.redact_text(&format!("see {text} now"));
            assert!(
                out.contains(kept) && !out.contains("horse") && !out.contains("hunter22xyz"),
                "{out}"
            );
        }
        // A token met encoded is remembered itself, and masked where it
        // comes again.
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123";
        let out = Redactor::new().redact_url(&format!("https://a.test/{token}%2a?{token}="));
        assert!(!out.contains(token), "{out}");
        let mut fresh = Redactor::new();
        let _ = fresh.redact_url("https://a.test/u/%67hp_abcdefghijklmnopqrstuvwxyz0123/x");
        assert_eq!(fresh.redact_text(&format!("then {token}")), "then [redacted]");
        // A token shape written encoded is masked too.
        assert_eq!(
            redact("https://a.test/k/%67hp_abcdefghijklmnopqrstuvwxyz0123%2F/x"),
            "https://a.test/k/[redacted]%2F/x"
        );
        // Ordinary encoded segments, and a `+` that a path keeps, stay.
        for url in [
            "https://cdn.test/u/correct%20horse/a%20b.png",
            "https://cdn.test/files/100%25/a+b.png",
            "https://cdn.test/files/100%/x",
        ] {
            assert_eq!(r.redact_url(url), url);
        }
        let mut r = Redactor::new();
        let _ = r.redact_body(r#"{"password":"a+b c9d"}"#, Some("application/json"));
        assert_eq!(
            r.redact_url("https://a.test/a+b%20c9d"),
            "https://a.test/[redacted]"
        );
    }

    #[test]
    fn an_escape_that_is_not_text_does_not_hide_an_encoded_secret_after_it() {
        // `caf%E9` is Latin-1: it decodes to no text, and the whole path was
        // left undecoded.
        let mut r = Redactor::new();
        let _ = r.redact_body(
            r#"{"password":"correct horse battery"}"#,
            Some("application/json"),
        );
        for (url, masked) in [
            (
                "https://cdn.test/caf%E9/u/correct%20horse%20battery/a.png",
                "https://cdn.test/caf%E9/u/[redacted]/a.png",
            ),
            (
                "https://cdn.test/u/correct%20horse%20battery/%FF%C3.png",
                "https://cdn.test/u/[redacted]/%FF%C3.png",
            ),
            (
                "https://cdn.test/r%C3%A9sum%C3%A9/correct%2520horse%2520battery%E9",
                "https://cdn.test/r%C3%A9sum%C3%A9/[redacted]%E9",
            ),
        ] {
            assert_eq!(r.redact_url(url), masked, "{url}");
        }
        assert_eq!(
            r.redact_url("https://cdn.test/caf%E9/a%20b.png"),
            "https://cdn.test/caf%E9/a%20b.png"
        );
        assert_eq!(
            decode_path("/caf%E9/a%20%C3%A9", false)
                .map(|(d, _)| d)
                .as_deref(),
            Some("/caf%E9/a é")
        );
    }

    #[test]
    fn userinfo_passwords_are_remembered_like_passwords() {
        let mut r = Redactor::new();
        let _ = r.redact_url("https://sam:hunter2@x.test/");
        assert_eq!(r.redact_text("pw hunter2"), "pw [redacted]");
    }

    #[test]
    fn codes_in_urls() {
        assert_eq!(
            redact(
                "https://myapp.firebaseapp.com/__/auth/action?mode=resetPassword&oobCode=7tQ2Nqd5eJm-_aBc&lang=en"
            ),
            "https://myapp.firebaseapp.com/__/auth/action?mode=resetPassword&oobCode=[redacted]&lang=en"
        );
        assert_eq!(
            redact("https://auth.test/device?user_code=WDJB-MJHT&device_code=GmRhmhcxhwAzkoEq"),
            "https://auth.test/device?user_code=[redacted]&device_code=[redacted]"
        );
        for url in [
            "https://shop.test/?country_code=IN&currency_code=INR&promo_code=WINTER&pincode=560001",
            "https://app.test/err?error_code=E42&status_code=500",
        ] {
            assert_eq!(redact(url), url);
        }
        assert_eq!(
            redact("https://sp.test/acs?SAMLart=AAQAAMFbLinl%2BFIx&RelayState=x"),
            "https://sp.test/acs?SAMLart=[redacted]&RelayState=[redacted]"
        );
        assert_eq!(
            redact("https://app.test/sign-in?__clerk_ticket=eyQwerty123456"),
            "https://app.test/sign-in?__clerk_ticket=[redacted]"
        );
    }

    #[test]
    fn passwords_with_slashes_hashes_and_question_marks() {
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_url("postgres://admin:wJalr/K7MDENG@db.internal:5432/app?sslmode=require"),
            "postgres://admin:[redacted]@db.internal:5432/app?sslmode=require"
        );
        assert_eq!(
            r.redact_url("redis://default:pa#ss123@cache:6379"),
            "redis://default:[redacted]@cache:6379"
        );
        assert_eq!(
            r.redact_url("amqp://user:pa?ss123@mq:5672/vhost"),
            "amqp://user:[redacted]@mq:5672/vhost"
        );
        assert_eq!(
            r.redact_url("s3://AKIAIOSFODNN7EXAMPLE:wJalrXUtnFEMI/K7MDENG/bPxRfi@bucket/key"),
            "s3://[redacted]:[redacted]@bucket/key"
        );
        // The password is remembered like any other.
        assert_eq!(r.redact_text("retry with wJalr/K7MDENG"), "retry with [redacted]");
        // A port, or an `@` later in the URL, is not a password.
        for url in [
            "https://a.test:8080/p?email=a@b.c",
            "https://a.test/p?u=x:y@b.c",
            "https://docs.test/wiki/User:Sam/notes@2x.png",
            "https://sam:[redacted]@a.test/p?email=a@b.c",
        ] {
            assert_eq!(Redactor::new().redact_url(url), url);
        }
    }

    #[test]
    fn values_encoded_twice_and_too_deep_to_open() {
        assert_eq!(
            redact("https://a.test/login?next=%252Freset%253Ftoken%253DSECRET123abc&lang=en"),
            "https://a.test/login?next=[redacted]&lang=en"
        );
        assert_eq!(
            redact("https://a.test/?q=100%2525&lang=en"),
            "https://a.test/?q=100%2525&lang=en"
        );
        let encode = |s: &str| {
            s.replace('%', "%25")
                .replace(':', "%3A")
                .replace('/', "%2F")
                .replace('?', "%3F")
                .replace('=', "%3D")
        };
        let mut url = "https://c.test/cb?token=SECRETabc123".to_string();
        for _ in 0..7 {
            url = format!("https://b.test/r?next={}", encode(&url));
        }
        assert!(!redact(&url).contains("SECRETabc123"));
    }

    #[test]
    fn hash_bang_routes_and_colon_separated_keys() {
        assert_eq!(
            redact("https://a.test/#!/reset/abc123def456ghi789jkl"),
            "https://a.test/#!/reset/[redacted]"
        );
        assert_eq!(
            redact("https://a.test/accounts/confirm-email/MQ:1rXyZa:AbCdEfGh123456_ijklmnopqrstuv/"),
            "https://a.test/accounts/confirm-email/[redacted]/"
        );
        assert_eq!(
            redact("https://a.test/api/verify/email/abc123def456ghi789"),
            "https://a.test/api/verify/email/[redacted]"
        );
        // A plain word after the marker ends its effect.
        for url in [
            "https://github.com/acme/confirm/blob/9f86d081884c7d659a2feaa0c55ad015a3bf4f1b/README.md",
            "https://app.test/verify/order/ORD20261224ABC",
        ] {
            assert_eq!(redact(url), url);
        }
    }
}
