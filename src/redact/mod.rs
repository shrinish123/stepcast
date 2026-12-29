//! Redaction, applied before any recorded event is written to disk.
//!
//! Secrets are found in three ways:
//! - by name: header names, and keys in JSON, form bodies, URLs, XML and
//!   `key=value` text ([`rules`], which also states the policy);
//! - by shape: bearer tokens, JWTs, prefixed API keys and private keys in free
//!   text, header values and URLs;
//! - by value: a value masked by name or shape is remembered and masked
//!   wherever it appears again later in the session, in text, values and URLs
//!   ([`memory`]).
//!
//! Where each kind of input goes: [`url`] for URLs, [`body`] for request
//! bodies, [`text`] for free text, [`cookies`] for cookie headers and
//! strings, [`replay`] for the page replay's rrweb events, and the JSON and
//! header walks here. Event types the redactor does not know are dropped
//! rather than kept ([`Verdict::Drop`]), so adding a new event to the
//! recorder needs a matching rule in [`cdp`]; the replay is rebuilt from the
//! fields [`replay`] knows, so the same holds there.
//!
//! Conventions: methods that take `&str` return the redacted copy; methods that
//! take `&mut Value` redact in place.
//!
//! Known limitation: JSON in which something was masked (a body, or text that
//! is JSON) is written back through `serde_json`, so integers wider than 64
//! bits lose precision and whitespace is not kept there. JSON with nothing to
//! mask is returned exactly as recorded.

mod address;
mod body;
mod cdp;
mod cookies;
mod fields;
mod graphql;
mod html;
mod memory;
mod repair;
mod replay;
mod rules;
mod text;
mod url;

use memory::{Recall, SecretMemory};
pub use replay::{MAX_ASSET_BYTES, ReplayPage, asset_parts, asset_url};
use rules::KeyContext;
use serde_json::{Map, Value};
use std::collections::HashMap;

/// The text that replaces every redacted value.
pub const MASK: &str = "[redacted]";

/// How many layers of encoded or embedded values (`?next=%2Fcb%3Fnext%3D…`,
/// JSON in a string in JSON) are opened.
const MAX_NESTING: u8 = 4;

/// Whether a recorded event is kept (after redaction) or dropped.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Keep,
    Drop,
}

/// Keys each cache of what the rules say about a key keeps, at most (JSON
/// keys, query keys, header names): keys repeat (every element of an array
/// has the same ones, every request most of the last one's headers), so
/// most lookups find theirs.
const MAX_KNOWN_KEYS: usize = 4096;
/// Longer keys are not kept: they are rarely repeated (cache keys, URLs).
const MAX_KNOWN_KEY_LEN: usize = 64;

/// Redacts the events of one session and counts what it replaced.
#[derive(Debug, Default)]
pub struct Redactor {
    count: usize,
    memory: SecretMemory,
    /// How deep the redactor is inside encoded values (`?next=%2Fcb%3Ftoken%3D…`).
    nesting: u8,
    /// How many of those layers are parts of a multipart body, each read as
    /// a body of its own ([`Redactor::opened_inside`]).
    parts: u8,
    /// The URLs the replay event being redacted shows something from,
    /// redacted, by their hash (see `replay`): they let an asset of the page
    /// through.
    replay_urls: Vec<u64>,
    /// What the rules say about JSON keys met so far ([`Redactor::field_key`]).
    known_keys: HashMap<String, FieldKey>,
    /// The same for query and form keys ([`Redactor::query_key`]).
    known_query_keys: HashMap<String, rules::KeyFacts>,
    /// The same for header names ([`Redactor::header_rule`]).
    known_headers: HashMap<String, HeaderRule>,
    /// The event or JSON value being redacted holds an AWS access key ID
    /// ([`Redactor::redact_cdp_event`], [`Redactor::redact_json`]), so a
    /// JSON body parsed in it has its secret-shaped words masked before it is
    /// written back, and its entries are read once ([`Redactor::entry`]):
    /// that pass reads, and remembers from, the texts as they always were.
    aws_event: bool,
    /// Set while the inside of a cookie that churns is read
    /// ([`Redactor::remember_inside`]): the secrets found there are masked,
    /// and only those under a password-like name (`password=…`,
    /// `"secret": "…"`) are remembered. Tokens there, by name or by shape,
    /// are as likely to change on every request as the cookie itself.
    churning_inside: bool,
    /// Set while the URL pass only finds out whether it would change a URL
    /// ([`Redactor::url_pass_changes`]): nothing masked is remembered.
    dry_run: bool,
    /// Which reading is under way ([`Redactor::entry`]).
    mode: Reading,
    /// In the second reading of an entry, the remembered values its text
    /// holds: a piece of one is not remembered on its own ([`Self::mask_as`]).
    second_known: Vec<String>,
    /// Remembered values masked so far, as main reads them.
    hits_seen: usize,
    /// Make the first reading only ([`Redactor::entry`]), as before, to
    /// compare with.
    #[cfg(test)]
    memory_first_only: bool,
    /// Remember nothing the second reading of an entry masks, as before, to
    /// compare readings with the same memory.
    #[cfg(test)]
    second_reading_forgets: bool,
    /// Panic in this reading, in the middle of a pass, to test what a panic
    /// leaves.
    #[cfg(test)]
    panic_in: Option<Reading>,
    /// And only where this says so (inside a part, in a dry run).
    #[cfg(test)]
    panic_if: Option<fn(&Redactor) -> bool>,
    /// Panics caught in second readings ([`Redactor::entry`],
    /// [`Redactor::with_additions`]).
    caught_panics: usize,
    /// Masks nothing ([`Redactor::off`]).
    off: bool,
    /// Set while a pass that masks more than the ordinary rules runs
    /// ([`Redactor::adding`]): what it masks is remembered once the entry
    /// point the host called is done ([`Redactor::guarded`]), not at once,
    /// so the rest of the event is read with what the ordinary rules
    /// remember alone, as it always was. A value only such a pass finds is
    /// masked where that pass finds it; elsewhere in the same event it is
    /// shown, and from the next event on it is masked wherever it appears.
    adding: bool,
    /// What those passes masked, to remember, as what, and whether it is a
    /// word the AWS pass at the end of the event masks.
    deferred: Vec<(String, Recall, Kept)>,
    /// Set while [`Redactor::with_aws_words`] masks the AWS words of a text.
    aws_words: bool,
    /// How many entry points are under way ([`Redactor::guarded`]).
    guard_depth: u32,
    /// Set while an entry text is read whose passes read on after a URL or
    /// value inside it (a text, a CSS text, a form-like body): a pass of
    /// [`Self::adding`] there would change what they read, so it only
    /// notes that it would mask something ([`Self::additions_wanted`]).
    in_text_entry: bool,
    /// A pass of [`Self::adding`] found something it did not mask.
    additions_wanted: bool,
    /// Set during the reading that masks it ([`Redactor::with_additions`]).
    additions_now: bool,
    /// Reading a WebSocket message: what it masks is remembered apart
    /// ([`Redactor::reading_frame`]).
    in_frame: bool,
}

/// Where a value a pass of [`Redactor::adding`] masked is remembered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kept {
    /// Apart, with a budget of its own ([`SecretMemory::remember_added`]).
    Apart,
    /// With the ordinary rules' values: a word the AWS pass at the end of
    /// the event remembers there.
    AwsWord,
    /// Apart, with the other values of WebSocket messages
    /// ([`SecretMemory::remember_from_frames`]).
    Frames,
}

/// The flags of a [`Redactor`] its passes set and put back around what
/// they read ([`Redactor::guarded`]).
#[derive(Debug, Clone, Copy)]
struct Flags {
    aws_event: bool,
    nesting: u8,
    parts: u8,
    dry_run: bool,
    churning_inside: bool,
    adding: bool,
    aws_words: bool,
    in_text_entry: bool,
    additions_wanted: bool,
    additions_now: bool,
    in_frame: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Reading {
    #[default]
    Entry,
    Main,
    New,
}

/// How the values of a header are redacted, by its name: in this order,
/// auth challenges are kept, cookies masked per cookie, credentials keep
/// their scheme, other sensitive headers are masked whole, URL headers get
/// URL redaction, and the rest are read as text.
#[derive(Debug, Clone, Copy)]
enum HeaderRule {
    Kept,
    Cookies,
    Credential,
    Masked,
    Addresses,
    Url,
    Text,
}

/// What `cache` holds for `key`, or `find()` kept for the next time when the
/// key is short enough. A full cache is emptied, so it stays bounded.
fn known<V: Copy>(cache: &mut HashMap<String, V>, key: &str, find: impl FnOnce() -> V) -> V {
    if let Some(value) = cache.get(key) {
        return *value;
    }
    let value = find();
    if key.len() <= MAX_KNOWN_KEY_LEN {
        if cache.len() >= MAX_KNOWN_KEYS {
            cache.clear();
        }
        cache.insert(key.to_string(), value);
    }
    value
}

/// What [`Redactor::redact_field`] needs to know about a key. It depends on
/// the key alone, so it is worked out once per key and kept.
#[derive(Debug, Clone, Copy)]
struct FieldKey {
    facts: rules::KeyFacts,
    /// [`is_url_key`].
    url: bool,
}

impl Redactor {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A redactor that masks nothing, for a session recorded with redaction
    /// off: every entry point hands back what it was given (an event type
    /// the redactor does not know is still dropped, and the replay is still
    /// rebuilt from the fields it knows, which keeps page scripts and event
    /// handlers out of the report), without reading it for secrets. Its
    /// count stays 0.
    #[must_use]
    pub fn off() -> Self {
        Self {
            off: true,
            ..Self::default()
        }
    }

    /// Whether this redactor masks nothing ([`Redactor::off`]).
    pub fn is_off(&self) -> bool {
        self.off
    }

    /// How many values have been masked so far. A value masked in several
    /// places counts once per place, so this is approximate.
    pub fn count(&self) -> usize {
        self.count
    }

    /// Masks one secret found by shape, remembering it if it looks like a token.
    fn mask(&mut self, secret: &str) -> String {
        self.mask_as(secret, Recall::IfTokenLike)
    }

    /// Masks the value of a sensitive key, remembering it as the key allows
    /// (passwords even when short, signatures never).
    fn mask_key(&mut self, key: &str, secret: &str) -> String {
        self.mask_as(secret, rules::recall_for(key))
    }

    /// Masks a value without remembering it, for values that are rarely reused
    /// elsewhere and churn a lot (most cookies).
    fn mask_only(&mut self, value: &str) -> String {
        self.mask_as(value, Recall::Never)
    }

    /// Counts one masked value and remembers it as `recall` allows.
    fn mask_as(&mut self, secret: &str, recall: Recall) -> String {
        if self.off {
            return secret.to_string();
        }
        let recall = if self.churning_inside
            && !matches!(
                recall,
                Recall::IfPasswordLike | Recall::Address | Recall::HeaderAddress
            ) {
            Recall::Never
        } else {
            recall
        };
        if self.dry_run {
            // Only finding out: counted (and the count put back), not remembered.
        } else if self.adding {
            if !self.memory.frozen || self.additions_now {
                self.defer_aws_words(secret);
                let kept = if self.in_frame {
                    Kept::Frames
                } else if self.aws_words {
                    Kept::AwsWord
                } else {
                    Kept::Apart
                };
                for piece in secret.split(MASK) {
                    let piece = piece.trim_matches(|c: char| !c.is_alphanumeric());
                    self.deferred.push((piece.to_string(), recall, kept));
                }
            }
        } else if self.mode == Reading::New && self.second_reading_remembers() {
            // The second reading of an entry reads the text as it came. A
            // remembered value masked first in the first reading can hide
            // what a rule masks here (`/[redacted]?Passwd=…` is no longer a
            // URL): remembered too, apart, so the memory the first reading
            // gave is not changed and the value is still masked where it
            // comes back alone. Not a piece of a value remembered whole
            // (`sid=<a>/<b>` cut at the `/`): masked first, the piece would
            // split that value where it comes again, and show the rest.
            let pieces: Vec<&str> = if secret.contains(MASK) {
                secret
                    .split(MASK)
                    .map(|piece| piece.trim_matches(|c: char| !c.is_alphanumeric()))
                    .collect()
            } else {
                vec![secret]
            };
            for piece in pieces {
                let inside_known = self
                    .second_known
                    .iter()
                    .any(|known| known.len() > piece.len() && known.contains(piece));
                if !inside_known {
                    let kept = if self.in_frame { Kept::Frames } else { Kept::Apart };
                    self.deferred.push((piece.to_string(), recall, kept));
                }
            }
        } else if secret.contains(MASK) {
            // Part of the value was masked by an earlier rule (`AKIA…:[redacted]`);
            // remember the rest on its own.
            for piece in secret.split(MASK) {
                self.remember(piece.trim_matches(|c: char| !c.is_alphanumeric()), recall);
            }
        } else {
            self.remember(secret, recall);
        }
        self.count += 1;
        MASK.to_string()
    }

    /// Whether what the second reading of an entry masks is remembered
    /// ([`Self::mask_as`]): always, but in tests that compare readings.
    #[cfg(not(test))]
    fn second_reading_remembers(&self) -> bool {
        true
    }

    #[cfg(test)]
    fn second_reading_remembers(&self) -> bool {
        !self.second_reading_forgets
    }

    /// Remembers a value the ordinary rules masked: with the others, or
    /// apart while a WebSocket event is read ([`Self::reading_frame`]).
    fn remember(&mut self, value: &str, recall: Recall) {
        if self.in_frame {
            self.memory.remember_from_frames(value, recall);
        } else {
            self.memory.remember(value, recall);
        }
    }

    /// Runs `read` on a WebSocket message: what it masks is remembered apart,
    /// with a budget of its own ([`SecretMemory::remember_from_frames`]), so
    /// the messages of a chatty socket never push out what the rest of the
    /// session made remembered.
    pub(super) fn reading_frame<T>(&mut self, read: impl FnOnce(&mut Self) -> T) -> T {
        let was = std::mem::replace(&mut self.in_frame, true);
        self.restoring(read, |r| r.in_frame = was)
    }

    /// Runs `pass`, one that masks more than the ordinary rules do and
    /// runs after them, with what it masks remembered later ([`Self::adding`]).
    fn adding<T>(&mut self, pass: impl FnOnce(&mut Self) -> T) -> T {
        let was = std::mem::replace(&mut self.adding, true);
        // Put back also when `pass` panics: a caught panic
        // ([`Self::with_additions`]) must not leave the rest of the event
        // read as such a pass.
        self.restoring(pass, |r| r.adding = was)
    }

    /// `masked`, what a pass of [`Self::adding`] made of `text` (a whole
    /// entry or URL) on top of `base`, what the ordinary rules made of it,
    /// with the secret-key-shaped words masked too in an event with an AWS
    /// access key ID, as the AWS pass at the end of the event masks them: a
    /// mask put in the middle of one would leave it too short to be found.
    /// The words are read in `base`, as that pass reads the entry.
    /// Remembered as that pass's are.
    fn with_aws_words(&mut self, text: &str, base: &str, masked: Option<String>) -> Option<String> {
        let masked = masked?;
        if !self.aws_event {
            return Some(masked);
        }
        let words = self.aws_words_masked(base);
        let out = match text::masked_ranges(text, &masked)
            .and_then(|extra| text::with_masks(text, &words, extra))
        {
            Some(both) => both,
            // Not aligned: the words alone, which keep what the ordinary
            // rules and the AWS pass mask (the pass's own masks are lost).
            None => words,
        };
        Some(out)
    }

    /// `text` with its secret-key-shaped words masked, as the AWS pass at the
    /// end of an event masks them, remembered as that pass's are.
    fn aws_words_masked(&mut self, text: &str) -> String {
        let mut value = Value::String(text.to_string());
        let was = std::mem::replace(&mut self.aws_words, true);
        self.restoring(
            |r| r.adding(|r| r.mask_aws_secrets(&mut value)),
            |r| r.aws_words = was,
        );
        match value {
            Value::String(words) => words,
            _ => text.to_string(),
        }
    }

    /// Whether a pass of [`Self::adding`] that changes what later passes of
    /// the same entry read may mask now; when not, it notes that it would.
    fn may_add(&mut self) -> bool {
        // The second reading of an entry is the ordinary one: its masks are
        // aligned to the first's ([`Self::entry`]).
        if self.mode == Reading::New {
            return false;
        }
        // Inside what an ordinary rule reads to decide (a value opened to
        // see whether a secret is inside), a mask would change its decision.
        if self.opened_inside() {
            return false;
        }
        if self.in_text_entry && !self.additions_now {
            self.additions_wanted = true;
            return false;
        }
        true
    }

    /// Whether the redactor is inside a value opened from another: one an
    /// ordinary rule reads to decide whether a secret is inside
    /// (`?next=%2Fcb%3Ftoken%3D…`), or JSON in a text. The parts of a
    /// multipart body are not: each is redacted as a body of its own, and
    /// what that makes of it is what the body shows, so the passes of
    /// [`Self::adding`] read them as they read a body (a GraphQL
    /// `operations` part, a URL with an encoded path).
    fn opened_inside(&self) -> bool {
        self.nesting > self.parts
    }

    /// Reads an entry text with `stages` as [`Self::entry`] does, as one
    /// whose later passes read what earlier ones made of it: the passes of
    /// [`Self::adding`] inside it only note what they would mask, so the
    /// reading is the ordinary one. If they noted something, the text is
    /// read once more with them masking, and nothing remembered but what
    /// they mask; the masks that reading adds are kept too.
    pub(super) fn with_additions(
        &mut self,
        text: &str,
        mut stages: impl FnMut(&mut Self, &str) -> Option<String>,
    ) -> Option<String> {
        let (in_text, wanted) = (self.in_text_entry, self.additions_wanted);
        self.in_text_entry = true;
        self.additions_wanted = false;
        let out = self.entry(text, &mut stages);
        let found = std::mem::replace(&mut self.additions_wanted, wanted);
        self.in_text_entry = in_text;
        if !found {
            return out;
        }
        let (count, hits) = (self.count, self.hits_seen);
        let search = self.memory.search_state();
        let frozen = std::mem::replace(&mut self.memory.frozen, true);
        let flags = self.flags();
        self.additions_now = true;
        // A panic in this reading is caught, as in an entry's second one:
        // the entry is the ordinary reading then.
        let added = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.entry(text, &mut stages)));
        self.set_flags(flags);
        self.memory.frozen = frozen;
        self.memory.restore_search_state(search);
        (self.count, self.hits_seen) = (count, hits);
        let added = match added {
            Ok(Some(added)) => added,
            Ok(None) => return out,
            Err(_) => {
                self.caught_panics += 1;
                return out;
            }
        };
        let base = out.clone().unwrap_or_else(|| text.to_string());
        let merged = text::masked_ranges(text, &added)
            .and_then(|extra| text::with_masks(text, &base, extra))
            .filter(|merged| *merged != base);
        // In an event with an AWS key ID, its key words are masked over the
        // text as it came, so the masks added do not cut one short.
        match self.with_aws_words(text, &base, merged) {
            Some(merged) if merged != base => {
                self.count += merged
                    .matches(MASK)
                    .count()
                    .saturating_sub(base.matches(MASK).count());
                Some(merged)
            }
            _ => out,
        }
    }

    /// In an event with an AWS access key ID, the secret-key-shaped words of
    /// a text a pass of [`Self::adding`] is about to hide, which the AWS
    /// pass at the end of the event would have masked and remembered.
    fn defer_aws_words(&mut self, text: &str) {
        if !self.aws_event || self.dry_run || (self.memory.frozen && !self.additions_now) {
            return;
        }
        // The AWS pass reads a body's JSON as text too, where a string's
        // escapes are escaped again (`\\Zx81…` is a `\\` and a word there):
        // the text as it reads one and two levels deep as well.
        let once = serde_json::to_string(text).unwrap_or_default();
        let twice = serde_json::to_string(&once).unwrap_or_default();
        for variant in [text, once.as_str(), twice.as_str()] {
            for (start, end) in aws_secret_spans(variant) {
                let word = joined_literals(&variant[start..end]).into_owned();
                let kept = if self.in_frame {
                    Kept::Frames
                } else {
                    Kept::AwsWord
                };
                self.deferred
                    .push((word, rules::recall_for("aws_secret_access_key"), kept));
            }
        }
    }

    /// In an event with an AWS key ID, the secret-key-shaped words of every
    /// string of `value` as it came, and of a JSON body in one as it is
    /// written back, remembered once the event is done: what the AWS pass
    /// at its end remembers is so remembered too, whatever the passes of
    /// [`Self::adding`] masked before it.
    fn defer_event_aws_words(&mut self, value: &Value, depth: u8) {
        match value {
            Value::String(text) => {
                self.defer_aws_words(text);
                let trimmed = text.trim_start();
                if depth < MAX_NESTING
                    && trimmed.starts_with(['{', '['])
                    && let Some(parsed) = serde_json::from_str::<Value>(trimmed).ok().or_else(|| {
                        let (closed, _) = repair::close_json(trimmed)?;
                        serde_json::from_str(&closed).ok()
                    })
                {
                    self.defer_aws_words(&parsed.to_string());
                    self.defer_event_aws_words(&parsed, depth + 1);
                }
            }
            Value::Array(items) => items
                .iter()
                .for_each(|item| self.defer_event_aws_words(item, depth)),
            Value::Object(map) => map
                .values()
                .for_each(|item| self.defer_event_aws_words(item, depth)),
            _ => {}
        }
    }

    /// Whether a value is a remembered secret or has a token shape, whatever
    /// key it is stored under.
    fn is_known_or_token_shaped(&self, value: &str) -> bool {
        if self.memory.contains(value) {
            return true;
        }
        let candidates = rules::token_shape_candidates(value);
        rules::TOKEN_SHAPES.iter().enumerate().any(|(index, shape)| {
            !shape.needs_token_like_value && candidates.may_match(index) && !shape.secrets(value).is_empty()
        })
    }

    /// Redacts a header map (`{"Authorization": "..."}`) in place.
    ///
    /// `Authorization` keeps its scheme (`Bearer [redacted]`), cookies keep
    /// their names (`sid=[redacted]; theme=[redacted]`), URL headers such as
    /// `Referer`, `Location` and `:path` get URL redaction, auth challenges
    /// (`WWW-Authenticate`) are kept, and every other value is scanned as free
    /// text, except that `name=value; name=value` parameters in it
    /// (`Keep-Alive: timeout=5; max=100`) are not read as cookies. A header
    /// whose value is an array of strings has each one redacted.
    pub fn redact_headers(&mut self, headers: &mut Value) {
        if self.off {
            return;
        }
        self.guarded(|r| r.headers_redacted(headers));
    }

    /// [`Redactor::redact_headers`] inside its guard, for the passes that read one
    /// on the way.
    pub(super) fn headers_redacted(&mut self, headers: &mut Value) {
        let Value::Object(map) = headers else { return };
        for (name, value) in map.iter_mut() {
            match value {
                Value::String(text) => self.redact_header_in_place(name, text),
                Value::Array(items) => {
                    for item in items {
                        if let Value::String(text) = item {
                            self.redact_header_in_place(name, text);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// One header value, replaced only when its redaction differs.
    fn redact_header_in_place(&mut self, name: &str, text: &mut String) {
        if let Some(redacted) = self.header_value_changed(name, text) {
            *text = redacted;
        }
    }

    /// A header value redacted by its header's rule, or `None` when it comes
    /// out as it went in.
    fn header_value_changed(&mut self, name: &str, text: &str) -> Option<String> {
        if text.is_empty() {
            return None;
        }
        match self.header_rule(name) {
            HeaderRule::Kept => None,
            HeaderRule::Cookies => Some(self.redact_cookies(name, text)),
            HeaderRule::Credential => Some(self.redact_credential(name, text)),
            HeaderRule::Masked => Some(self.mask_key(name, text)),
            // The text pass too, as for any header: nothing else is kept that was masked.
            HeaderRule::Addresses => {
                let masked = self.public_addresses_masked(name, text);
                let current = masked.as_deref().unwrap_or(text);
                self.redact_text_changed(current, text::TextKind::HeaderValue)
                    .or(masked)
            }
            HeaderRule::Url => self.url_changed(text),
            HeaderRule::Text => self.redact_text_changed(text, text::TextKind::HeaderValue),
        }
    }

    /// The public IP addresses in a header that passes on where a request
    /// came from (`X-Forwarded-For: [redacted], 10.0.0.2`), masked, and the
    /// first remembered if the header names the client
    /// ([`rules::remembers_address_header`]); the rest, private and local
    /// addresses among it, kept. In `Forwarded`, only the `for=` values.
    /// `None` when it holds none.
    fn public_addresses_masked(&mut self, name: &str, text: &str) -> Option<String> {
        let spans = if name.eq_ignore_ascii_case("forwarded") {
            address::forwarded_for_spans(text)
        } else {
            address::public_address_spans(text)
        };
        if spans.is_empty() {
            return None;
        }
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        // Only the first address is the client's: the hops after it in
        // `X-Forwarded-For` are proxies'.
        for (index, span) in spans.into_iter().enumerate() {
            out.push_str(&text[last..span.start]);
            let address = &text[span.clone()];
            out.push_str(&if index == 0 && rules::remembers_address_header(name) {
                self.mask_as(address, Recall::HeaderAddress)
            } else {
                self.mask_only(address)
            });
            last = span.end;
        }
        out.push_str(&text[last..]);
        Some(out)
    }

    /// Masks each string under the address key `key`, at any depth, that
    /// holds a public address.
    fn mask_addresses_under(&mut self, key: &str, value: &mut Value) {
        match value {
            Value::String(text) if address::holds_public_address(text) => *text = self.mask_key(key, text),
            Value::Array(items) => items
                .iter_mut()
                .for_each(|item| self.mask_addresses_under(key, item)),
            Value::Object(fields) => fields
                .values_mut()
                .for_each(|item| self.mask_addresses_under(key, item)),
            _ => {}
        }
    }

    /// `Bearer abc` becomes `Bearer [redacted]`; a bare value becomes `[redacted]`.
    fn redact_credential(&mut self, header: &str, value: &str) -> String {
        if is_masked(value) {
            return value.to_string();
        }
        match value.split_once(' ') {
            Some((scheme, secret)) if rules::is_scheme_word(scheme) => {
                format!("{scheme} {}", self.mask_key(header, secret))
            }
            _ => self.mask_key(header, value),
        }
    }

    /// Redacts a JSON value in place: values under sensitive keys, URLs in
    /// URL-valued fields, secrets in every string, and secrets in object keys
    /// (`{"/api/me?access_token=…": …}`). Name and value pairs are read as one
    /// key: `{"key": "smtp_password", "value": …}`, `["password", "hunter2"]`
    /// (FormData and `Object.entries`), and their console previews.
    ///
    /// A value that holds an AWS access key ID anywhere has every
    /// 40-character base64 word in it masked too (see [`Self::redact_cdp_event`]).
    pub fn redact_json(&mut self, value: &mut Value) {
        if self.off {
            return;
        }
        self.guarded(|r| {
            let aws = holds_aws_key_id(value);
            // Read as an event with an AWS key ID is ([`Redactor::entry`]).
            let was = r.aws_event;
            r.aws_event = was || aws;
            if aws {
                r.defer_event_aws_words(value, 0);
            }
            r.redact_value(value);
            r.aws_event = was;
            if aws {
                r.mask_aws_secrets(value);
            }
        });
    }

    /// How many panics were caught in second readings ([`Redactor::entry`],
    /// [`Redactor::with_additions`]), whose entries came out as their first
    /// reading: none, unless a pass is broken. For tests and fuzzing.
    #[doc(hidden)]
    pub fn caught_panics(&self) -> usize {
        self.caught_panics
    }

    /// Runs `run` (the work of an entry point the host calls) and puts back
    /// the flags passes set and clear around what they read (an AWS event,
    /// nesting, a dry run, a churning cookie), also when `run` panics: the
    /// host catches a panic in one event and goes on with the same redactor,
    /// and a pass that panicked did not get to clear its flag.
    ///
    /// When `run` panics, the count is put back too: the host loses that
    /// event. The outermost one then remembers what the passes of
    /// [`Self::adding`] masked.
    fn guarded<T>(&mut self, run: impl FnOnce(&mut Self) -> T) -> T {
        let flags = self.flags();
        let count = self.count;
        self.guard_depth += 1;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&mut *self)));
        self.set_flags(flags);
        self.guard_depth -= 1;
        if result.is_err() {
            // The event is lost: what was masked in it is not counted.
            self.count = count;
        }
        if self.guard_depth == 0 {
            for (value, recall, kept) in std::mem::take(&mut self.deferred) {
                match kept {
                    Kept::AwsWord => self.memory.remember(&value, recall),
                    Kept::Apart => self.memory.remember_added(&value, recall),
                    Kept::Frames => self.memory.remember_from_frames(&value, recall),
                };
            }
        }
        match result {
            Ok(value) => value,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    /// The flags passes set and put back around what they read
    /// ([`Self::guarded`]).
    fn flags(&self) -> Flags {
        Flags {
            aws_event: self.aws_event,
            nesting: self.nesting,
            parts: self.parts,
            dry_run: self.dry_run,
            churning_inside: self.churning_inside,
            adding: self.adding,
            aws_words: self.aws_words,
            in_text_entry: self.in_text_entry,
            additions_wanted: self.additions_wanted,
            additions_now: self.additions_now,
            in_frame: self.in_frame,
        }
    }

    fn set_flags(&mut self, flags: Flags) {
        Flags {
            aws_event: self.aws_event,
            nesting: self.nesting,
            parts: self.parts,
            dry_run: self.dry_run,
            churning_inside: self.churning_inside,
            adding: self.adding,
            aws_words: self.aws_words,
            in_text_entry: self.in_text_entry,
            additions_wanted: self.additions_wanted,
            additions_now: self.additions_now,
            in_frame: self.in_frame,
        } = flags;
    }

    /// [`Self::redact_json`] without the look for AWS keys, which the
    /// caller makes once for the whole event.
    pub(super) fn redact_value(&mut self, value: &mut Value) {
        if self.off {
            return;
        }
        match value {
            Value::Object(map) => self.redact_object(map),
            Value::Array(items) => {
                if let Some(name) = secret_name_of_pair(items) {
                    self.mask_all(&mut items[1], rules::recall_for(&name));
                } else {
                    items.iter_mut().for_each(|item| self.redact_value(item));
                }
            }
            Value::String(text) => self.redact_string(text),
            Value::Number(n) if is_card_number_value(n) => self.mask_leaf(value, Recall::IfTokenLike),
            _ => {}
        }
    }

    fn redact_object(&mut self, map: &mut Map<String, Value>) {
        let secret_name = secret_name_of_field(map);
        let secret_code = holds_secret_code(map);
        // An LLM's log probabilities: `{"token": "Hello", "logprob": -0.1}`.
        let logprob = map.contains_key("logprob");
        // An AWS access key ID beside it: a secret access key's shape is a secret.
        let aws_pair = map
            .values()
            .any(|v| v.as_str().is_some_and(|v| is_aws_key_id(v.trim())));
        // A GraphQL request: `login(password: $p)` makes `variables.p` a
        // secret. Its bound values are kept as they came, to be remembered
        // as the argument's name allows after the ordinary rules read them.
        let graphql = graphql::bindings_of(map);
        let bound = if graphql.is_empty() {
            Vec::new()
        } else {
            graphql::bound_values(map.get("variables"), &graphql)
        };
        self.mask_preview_of_pair(map);
        for (key, child) in map.iter_mut() {
            if let Value::String(text) = child
                && is_aws_secret_shape(text)
                && (aws_pair || key.to_ascii_lowercase().contains("aws"))
            {
                *text = self.mask_key("aws_secret_access_key", text);
                continue;
            }
            if let (Some(name), "value" | "valuePreview") = (secret_name.as_deref(), key.as_str()) {
                self.mask_preview(child, rules::recall_for(name));
                continue;
            }
            if logprob && key == "token" {
                self.redact_value(child);
                continue;
            }
            if secret_code && key == "code" {
                self.mask_all(child, rules::recall_for(key));
                continue;
            }
            self.redact_field(key, child);
        }
        self.redact_keys(map);
        if !graphql.is_empty() && self.may_add() {
            self.adding(|r| r.mask_graphql_request(map, &graphql, bound));
        }
    }

    /// What the rules say about `key`, kept for the keys met again.
    fn field_key(&mut self, key: &str) -> FieldKey {
        known(&mut self.known_keys, key, || FieldKey {
            facts: rules::KeyFacts::of(key, KeyContext::Data),
            url: is_url_key(key),
        })
    }

    /// What the rules say about `key` in a query string or form, kept for
    /// the keys met again (`page`, `limit`, `utm_source`, ...).
    fn query_key(&mut self, key: &str) -> rules::KeyFacts {
        known(&mut self.known_query_keys, key, || {
            rules::KeyFacts::of(key, KeyContext::Url)
        })
    }

    /// Which rule redacts the values of the header `name`, kept for the
    /// names met again: each request repeats most of the last one's.
    fn header_rule(&mut self, name: &str) -> HeaderRule {
        known(&mut self.known_headers, name, || {
            if rules::is_challenge_header(name) {
                HeaderRule::Kept
            } else if rules::is_cookie_header(name) {
                HeaderRule::Cookies
            } else if rules::keeps_auth_scheme(name) {
                HeaderRule::Credential
            } else if rules::is_sensitive_header(name) {
                HeaderRule::Masked
            } else if rules::is_address_header(name) {
                HeaderRule::Addresses
            } else if rules::is_url_header(name) {
                HeaderRule::Url
            } else {
                HeaderRule::Text
            }
        })
    }

    /// Redacts the value of one field of an object by its key.
    fn redact_field(&mut self, key: &str, child: &mut Value) {
        if self.off {
            return;
        }
        let FieldKey { facts, url } = self.field_key(key);
        match child {
            Value::Number(n) if is_card_number_value(n) => self.mask_leaf(child, Recall::IfTokenLike),
            Value::Number(_) if facts.counter => {}
            // `{"Authorization": "Bearer …"}` keeps its scheme, as the header does.
            Value::String(text) if facts.authorization && starts_with_auth_scheme(text) => {
                *text = self.redact_credential(key, text)
            }
            Value::String(text) if facts.is_ordinary_value(text) => {}
            Value::Object(fields) if facts.sensitive && is_schema(fields) => self.redact_schema(fields),
            _ if facts.sensitive => self.mask_all(child, rules::recall_for(key)),
            Value::String(text) if url => {
                if let Some(redacted) = self.url_or_text_changed(text) {
                    *text = redacted;
                }
            }
            Value::String(text) if facts.shaped && rules::is_shaped_secret(key, text) => {
                *text = self.mask_key(key, text)
            }
            // `{"ip": ["49.36.17.201", "10.0.0.1"]}`, `{"client_ip": {"v": …}}`.
            Value::Array(_) | Value::Object(_) if facts.shaped && rules::is_address_key_name(key) => {
                self.redact_value(child);
                self.mask_addresses_under(key, child);
            }
            Value::Number(n) if facts.shaped && rules::is_shaped_secret(key, &n.to_string()) => {
                self.mask_leaf(child, Recall::IfTokenLike)
            }
            _ => self.redact_value(child),
        }
    }

    /// Redacts object keys that may hold secrets: cache keys with inline
    /// arguments (Apollo's `verifyOtp({"otp":"482913"})`), URLs used as keys
    /// (SWR's `/api/me?access_token=…`), and tokens used as keys. Only keys
    /// that are long or hold `(`, `=`, `:`, `?`, `/`, `@`, `%` or a space are
    /// read, so ordinary field names cost a byte scan. The map is rebuilt, in
    /// its order, only when a key changes; keys that become equal are told
    /// apart with a number: the second is `[redacted] #2`, the third
    /// `[redacted] #3`, and so on, skipping a number some key already holds.
    /// The next number to try is kept per key, so many equal keys cost one
    /// lookup each.
    fn redact_keys(&mut self, map: &mut Map<String, Value>) {
        if !map.keys().any(|key| may_hide_a_secret(key)) {
            return;
        }
        let renamed: Vec<Option<String>> = map
            .keys()
            .map(|key| {
                if !may_hide_a_secret(key) {
                    return None;
                }
                let redacted = if url::looks_like_url(key) || key.contains("://") {
                    self.redact_url(key)
                } else {
                    self.redact_text(key)
                };
                (redacted != *key).then_some(redacted)
            })
            .collect();
        if renamed.iter().all(Option::is_none) {
            return;
        }
        let old = std::mem::take(map);
        let mut next_number: HashMap<String, usize> = HashMap::new();
        for ((key, value), new_key) in old.into_iter().zip(renamed) {
            let mut key = new_key.unwrap_or(key);
            if map.contains_key(&key) {
                let n = next_number.entry(key.clone()).or_insert(2);
                let mut candidate = format!("{key} #{n}");
                while map.contains_key(&candidate) {
                    *n += 1;
                    candidate = format!("{key} #{n}");
                }
                *n += 1;
                key = candidate;
            }
            map.insert(key, value);
        }
    }

    /// A JSON Schema of a sensitive field (`"password": {"type": "string",
    /// "minLength": 8}`), as LLM tool definitions and form libraries send:
    /// its descriptive keywords are kept, and the values it may give as
    /// examples (`default`, `example`, `examples`, `const`, `enum`) are masked.
    fn redact_schema(&mut self, schema: &mut Map<String, Value>) {
        for (keyword, child) in schema.iter_mut() {
            match keyword.as_str() {
                "default" | "example" | "examples" | "const" | "enum" => {
                    self.mask_all(child, Recall::IfOpaque)
                }
                _ => self.redact_value(child),
            }
        }
    }

    /// A console preview of a two-element array whose first element names a
    /// secret, `["password", "hunter2"]`: its properties are named `0` and `1`.
    fn mask_preview_of_pair(&mut self, map: &mut Map<String, Value>) {
        let Some(Value::Array(properties)) = map.get_mut("properties") else {
            return;
        };
        let named = |property: &Value, name: &str| property.get("name").and_then(Value::as_str) == Some(name);
        if properties.len() != 2 || !named(&properties[0], "0") || !named(&properties[1], "1") {
            return;
        }
        let Some(name) = properties[0]
            .get("value")
            .and_then(Value::as_str)
            .filter(|name| rules::is_sensitive_key(name, KeyContext::Data))
        else {
            return;
        };
        let recall = rules::recall_for(name);
        if let Value::Object(second) = &mut properties[1] {
            for field in ["value", "valuePreview"] {
                if let Some(value) = second.get_mut(field) {
                    self.mask_preview(value, recall);
                }
            }
        }
    }

    /// Masks what a console preview of a sensitive name shows: a property's
    /// `value`, a Map entry's `value` preview, and the properties inside an
    /// object or array preview (`valuePreview`). Property names and types are
    /// kept, so the report still shows the shape of what was logged.
    fn mask_preview(&mut self, preview: &mut Value, recall: Recall) {
        match preview {
            Value::Object(fields) => {
                for (field, child) in fields.iter_mut() {
                    match field.as_str() {
                        "name" | "type" | "subtype" | "className" | "overflow" => {}
                        _ => self.mask_preview(child, recall),
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.mask_preview(item, recall)),
            leaf => self.mask_leaf(leaf, recall),
        }
    }

    /// Runs `passes` (rules that read the structure of a text) with the
    /// remembered values in `text` masked, as the reading under way says
    /// ([`Redactor::entry`]). Outside any reading, `text` is an entry itself.
    fn around_memory(
        &mut self,
        text: &str,
        mut passes: impl FnMut(&mut Self, &str) -> Option<String>,
    ) -> Option<String> {
        if self.mode != Reading::Entry {
            return self.memory_reading(text, &mut passes);
        }
        self.entry(text, |r, t| r.memory_reading(t, &mut passes))
    }

    /// One reading of `text` by `passes`, as the reading under way says:
    /// the first (remembered values masked first, as they always were), or
    /// the second (the passes on the text as it is, then the spans of the
    /// remembered values in it masked too, overlapping ones as one).
    fn memory_reading(
        &mut self,
        text: &str,
        passes: &mut dyn FnMut(&mut Self, &str) -> Option<String>,
    ) -> Option<String> {
        #[cfg(test)]
        if self.panic_in == Some(self.mode) && self.panic_if.is_none_or(|when| when(self)) {
            // As a pass that set its flags and did not get to put them back.
            self.nesting += 1;
            self.dry_run = true;
            self.churning_inside = true;
            panic!("a pass panics");
        }
        if self.mode == Reading::New {
            let out = passes(self, text);
            let spans = self.memory.spans_in(text);
            if spans.is_empty() {
                return out;
            }
            let cur = out.clone().unwrap_or_else(|| text.to_string());
            if let Some(joined) = text::with_masks(text, &cur, spans) {
                return Some(joined);
            }
            let (last, _) = self.memory.mask_in(&cur, MASK);
            return Some(last.unwrap_or(cur));
        }
        let (first, hits) = self.memory.mask_in(text, MASK);
        self.count += hits;
        self.hits_seen += hits;
        let out = passes(self, first.as_deref().unwrap_or(text));
        out.or(first)
    }

    /// Redacts one entry text (a text, a URL, a CSS text) with `stages`,
    /// read twice when a remembered value is met, keeping the masks of both.
    ///
    /// Masked first, a remembered value can be a piece of what a pass reads
    /// (a key's name, a JSON Web Token's header, part of a percent-encoded
    /// run) and keep it from reading the rest; masked last, it can no longer
    /// be found where a pass cut through it, or lend a pass the shape it
    /// needs (`Bearer [redacted]`). So:
    ///
    /// - The first reading is the one the redactor always made: remembered
    ///   values masked first, at every depth. It alone remembers.
    /// - If it met a remembered value or remembered a new one, a second
    ///   reading runs the passes on the texts as they are, then masks the
    ///   remembered values found in them, with nothing remembered.
    /// - The result masks the ranges either reading masks; if the second
    ///   cannot be aligned to the text, the first reading is the result.
    ///
    /// Inside an event or JSON value that holds an AWS access key ID, their
    /// texts are masked again after ([`Redactor::mask_aws_secrets`]),
    /// remembering what that finds: the masks the second reading adds there
    /// come with the secret-key-shaped words of the first reading's output
    /// masked whole ([`Self::with_aws_words`]), so none is cut short.
    ///
    /// So an entry never shows what the first reading hides, and the memory
    /// learns what it always did. Texts met without a remembered value, most
    /// of them, are read once.
    pub(super) fn entry(
        &mut self,
        text: &str,
        mut stages: impl FnMut(&mut Self, &str) -> Option<String>,
    ) -> Option<String> {
        if self.off {
            return None;
        }
        if self.mode != Reading::Entry {
            return stages(self, text);
        }
        let (generation, hits) = (self.memory.generation(), self.hits_seen);
        // Flags the passes set and put back around what they read; a panic
        // in a pass skips the putting back.
        let flags = (self.nesting, self.parts, self.dry_run, self.churning_inside);
        self.mode = Reading::Main;
        let first = self.restoring(
            |r| stages(r, text),
            |r| {
                r.mode = Reading::Entry;
                (r.nesting, r.parts, r.dry_run, r.churning_inside) = flags;
            },
        );
        #[cfg(test)]
        if self.memory_first_only {
            return first;
        }
        if self.hits_seen == hits && self.memory.generation() == generation {
            return first;
        }
        let search = self.memory.search_state();
        let count = self.count;
        let frozen = std::mem::replace(&mut self.memory.frozen, true);
        self.second_known = self
            .memory
            .spans_in(text)
            .into_iter()
            .filter_map(|span| text.get(span).map(str::to_string))
            .collect();
        self.mode = Reading::New;
        // A panic in the second reading is caught: the first reading is the
        // entry's result then, and the event is not lost.
        let second = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let r = &mut *self;
            let second = stages(r, text);
            let mut extra = r.memory.spans_in(text);
            if let Some(second) = second
                && let Some(ranges) = text::masked_ranges(text, &second)
            {
                extra.extend(ranges);
            }
            extra
        }));
        // What the first reading left, so the readings after this one are
        // made as before.
        self.mode = Reading::Entry;
        self.memory.frozen = frozen;
        self.count = count;
        self.second_known.clear();
        self.memory.restore_search_state(search);
        (self.nesting, self.parts, self.dry_run, self.churning_inside) = flags;
        let Ok(extra) = second else {
            self.caught_panics += 1;
            return first;
        };
        let base = first.clone().unwrap_or_else(|| text.to_string());
        let merged = text::with_masks(text, &base, extra);
        // An event with an AWS key ID is masked again after its texts
        // (`mask_aws_secrets`), remembering what that finds: a mask the
        // second reading adds in the middle of a secret-key-shaped word
        // would leave it too short to be found there, so those words are
        // masked whole, as read in the first reading's output.
        let merged = match self.aws_event {
            true => self.with_aws_words(text, &base, merged.filter(|out| *out != base)),
            false => merged,
        };
        match merged {
            Some(out) if out != base => {
                // The masks the second reading added count too.
                let added = out
                    .matches(MASK)
                    .count()
                    .saturating_sub(base.matches(MASK).count());
                self.count += added;
                Some(out)
            }
            _ => first,
        }
    }

    /// Runs `run`, then `restore`, also when `run` panics (the panic then
    /// goes on): the host catches a panic in one event and goes on with the
    /// same redactor, which must not stay in the middle of a reading.
    fn restoring<T>(&mut self, run: impl FnOnce(&mut Self) -> T, restore: impl FnOnce(&mut Self)) -> T {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&mut *self)));
        restore(self);
        match result {
            Ok(value) => value,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    /// A field named like a URL may still hold something else, such as a
    /// curl command. `None` when it comes out as it went in.
    fn url_or_text_changed(&mut self, value: &str) -> Option<String> {
        if url::looks_like_url(value) {
            self.url_changed(value)
        } else {
            self.redact_text_changed(value, text::TextKind::Free)
        }
    }

    /// Masks every string and number under a sensitive key, at any depth.
    /// Booleans, nulls and counts (`{"tokens_details": {"cached_tokens": 0}}`)
    /// say nothing secret and are kept, and so are fields that describe the
    /// secret ([`rules::is_metadata_key`]). Nested leaves are remembered as their
    /// own key allows, or only if they look random when their key is ordinary
    /// (`{"session": {"expires_at": …}}`).
    fn mask_all(&mut self, value: &mut Value, recall: Recall) {
        match value {
            Value::Object(map) => {
                for (key, child) in map.iter_mut() {
                    if child.is_number() && rules::is_counter_key(key) {
                        continue;
                    }
                    // Facts about the secret (`type`, `status`, `expires_at`,
                    // `username`) are redacted as ordinary fields, not masked.
                    if rules::is_metadata_key(key) {
                        self.redact_field(key, child);
                        continue;
                    }
                    let recall = if rules::is_sensitive_key(key, KeyContext::Data) {
                        rules::recall_for(key)
                    } else {
                        Recall::IfOpaque
                    };
                    self.mask_all(child, recall);
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|child| self.mask_all(child, recall)),
            leaf => self.mask_leaf(leaf, recall),
        }
    }

    /// Masks one string or number, unless it is already masked.
    fn mask_leaf(&mut self, value: &mut Value, recall: Recall) {
        match value {
            Value::String(text) if !text.is_empty() && !is_masked(text) => {
                *text = self.mask_as(text, recall);
            }
            Value::Number(n) => {
                let n = n.to_string();
                *value = Value::String(self.mask_as(&n, recall));
            }
            _ => {}
        }
    }

    /// Redacts one Chrome DevTools Protocol event in place, or says to drop it.
    ///
    /// An event that holds an AWS access key ID anywhere (`AKIA…`, `ASIA…`)
    /// has every 40-character base64 word in it masked too, as the secret
    /// access key it travels with: nested apart from the ID, in an array, a
    /// console argument or preview, or CSV or other text.
    pub fn redact_cdp_event(&mut self, method: &str, params: &mut Value) -> Verdict {
        if self.off {
            // Kept as it came, but only an event the redactor knows, as always.
            return if params.is_object() && cdp::is_known(method) {
                Verdict::Keep
            } else {
                Verdict::Drop
            };
        }
        self.guarded(|r| {
            // What a socket's events make remembered is kept apart, with a
            // budget of its own, so a chatty socket never pushes out the rest's.
            r.in_frame = cdp::is_websocket(method);
            let aws = holds_aws_key_id(params) || cut_in_aws_key_id(method, params);
            let was = r.aws_event;
            r.aws_event = was || aws;
            if aws {
                r.defer_event_aws_words(params, 0);
            }
            let verdict = cdp::redact(r, method, params);
            r.aws_event = was;
            if aws && verdict == Verdict::Keep {
                r.mask_aws_secrets(params);
            }
            // Last, so it hides nothing from the passes that remember: the
            // AWS pass remembers the secret access key in a worker's text.
            if method == "Log.entryAdded" && verdict == Verdict::Keep {
                cdp::worker_console_entry(r, params);
            }
            // The values only WebSocket messages gave, over the finished
            // event: no pass ever reads them, so every pass reads it as it
            // would without the messages (a `password:` a message gave
            // would hide the label the worker pass reads).
            if verdict == Verdict::Keep {
                r.mask_from_frames(params);
            }
            verdict
        })
    }

    /// Masks, in every string of `value`, the values only WebSocket
    /// messages gave ([`SecretMemory::frames_spans_in`]).
    fn mask_from_frames(&mut self, value: &mut Value) {
        match value {
            Value::String(text) => {
                let spans = self.memory.frames_spans_in(text);
                if spans.is_empty() {
                    return;
                }
                let mut out = String::with_capacity(text.len());
                let mut at = 0;
                for span in spans {
                    out.push_str(&text[at..span.start]);
                    out.push_str(MASK);
                    at = span.end;
                    self.count += 1;
                }
                out.push_str(&text[at..]);
                *text = out;
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.mask_from_frames(item)),
            Value::Object(map) => map.values_mut().for_each(|item| self.mask_from_frames(item)),
            _ => {}
        }
    }

    /// Masks the 40-character base64 words in every string of `value`.
    pub(super) fn mask_aws_secrets(&mut self, value: &mut Value) {
        if self.off {
            return;
        }
        match value {
            Value::String(text) => {
                let spans = aws_secret_spans(text);
                if spans.is_empty() {
                    return;
                }
                let mut out = String::with_capacity(text.len());
                let mut copied = 0;
                for (start, end) in spans {
                    out.push_str(&text[copied..start]);
                    let secret = joined_literals(&text[start..end]);
                    out.push_str(&self.mask_key("aws_secret_access_key", &secret));
                    copied = end;
                }
                out.push_str(&text[copied..]);
                *text = out;
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.mask_aws_secrets(item)),
            Value::Object(map) => map.values_mut().for_each(|item| self.mask_aws_secrets(item)),
            _ => {}
        }
    }
}

/// A card number written as a JSON number (`{"n": 4111111111111111}`), as
/// the text passes find one in text: 13 to 19 digits that pass the Luhn
/// check and start as a card network's do.
/// A sign or a fraction of zeros does not hide one (`-4111…`, `4111….0`).
fn is_card_number_value(n: &serde_json::Number) -> bool {
    let whole = n
        .as_u64()
        .or_else(|| n.as_i64().map(i64::unsigned_abs))
        .or_else(|| {
            // A float holds whole numbers exactly up to 2^53, past every 16-digit card.
            n.as_f64()
                .filter(|f| f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0)
                .map(|f| f.abs() as u64)
        });
    let Some(n) = whole.filter(|&n| n >= 1_000_000_000_000) else {
        return false;
    };
    text::is_card_number_text(&n.to_string())
}

/// `AKIA…` or `ASIA…`: an AWS access key ID (20 characters).
fn is_aws_key_id(value: &str) -> bool {
    value.len() == 20
        && (value.starts_with("AKIA") || value.starts_with("ASIA"))
        && value
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// Whether a string of `value` holds an AWS access key ID as a word of its own.
fn holds_aws_key_id(value: &Value) -> bool {
    match value {
        Value::String(text) => text_holds_aws_key_id(text),
        Value::Array(items) => items.iter().any(holds_aws_key_id),
        Value::Object(map) => map
            .iter()
            .any(|(key, item)| text_holds_aws_key_id(key) || holds_aws_key_id(item)),
        _ => false,
    }
}

/// Whether a response body sent only in part ends inside an AWS access key
/// ID (`…"id":"AKIAIOSF`): the cut drops the piece, but the key it travels
/// with may come before it.
fn cut_in_aws_key_id(method: &str, params: &Value) -> bool {
    if method != "Network.responseBody" || params["truncated"] != true {
        return false;
    }
    let Some(body) = params["body"].as_str() else {
        return false;
    };
    let bytes = body.as_bytes();
    let tail = bytes
        .iter()
        .rev()
        .take(21)
        .take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        .count();
    let word = &bytes[bytes.len() - tail..];
    (4..20).contains(&tail)
        && (word.starts_with(b"AKIA") || word.starts_with(b"ASIA"))
        && (bytes.len() == tail || !bytes[bytes.len() - tail - 1].is_ascii_alphanumeric())
}

fn text_holds_aws_key_id(text: &str) -> bool {
    let bytes = text.as_bytes();
    ["AKIA", "ASIA"].iter().any(|prefix| {
        text.match_indices(prefix).any(|(at, _)| {
            word_starts(bytes, at)
                && bytes
                    .get(at..at + 20)
                    .is_some_and(|id| id.iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()))
                && bytes.get(at + 20).is_none_or(|b| !b.is_ascii_alphanumeric())
        })
    })
}

/// Whether a word starts at `at`: after no letter or digit, or after an
/// escape of a string (`\n`, `\t`, `\u000a`), whose last letter is not the
/// word's.
fn word_starts(bytes: &[u8], at: usize) -> bool {
    let Some(&before) = at.checked_sub(1).and_then(|i| bytes.get(i)) else {
        return true;
    };
    !before.is_ascii_alphanumeric()
        || (at >= 2 && bytes[at - 2] == b'\\' && matches!(before, b'n' | b't' | b'r' | b'b' | b'f'))
        || (at >= 6
            && &bytes[at - 6..at - 4] == b"\\u"
            && bytes[at - 4..at].iter().all(u8::is_ascii_hexdigit))
}

/// How many bytes the escape at `at` (a `\`) takes, and whether it stands for
/// `/` (`\/`, `\u002f`, `\x2f`), which is part of a base64 word.
fn escape_at(bytes: &[u8], at: usize) -> (usize, bool) {
    let hex = |from: usize, n: usize| {
        bytes
            .get(from..from + n)
            .filter(|h| h.iter().all(u8::is_ascii_hexdigit))
    };
    match bytes.get(at + 1) {
        Some(b'/') => (2, true),
        Some(b'u') if hex(at + 2, 4).is_some() => (6, bytes[at + 2..at + 6].eq_ignore_ascii_case(b"002f")),
        Some(b'x') if hex(at + 2, 2).is_some() => (4, bytes[at + 2..at + 4].eq_ignore_ascii_case(b"2f")),
        Some(_) => (2, false),
        None => (1, false),
    }
}

/// The spans of `text` that are shaped like an AWS secret access key: a
/// word of exactly 40 characters of base64 with a lower-case letter and a
/// digit or capital in it (not a word of letters only). Text may be written
/// escaped (a script, a JSON body): an escape ends a word (`\n`, `\t`, `\"`)
/// but `\/` and `\u002f` are a `/` inside it, as `%2F`, `%2B` and `%3D`
/// are `/`, `+` and `=` in a URL-encoded one.
///
/// A word may also be split across string literals joined in a script
/// (`"wJalrXUtnFEMI/K7MDENG" + "/bPxRfiCYEXAMPLEKEY"`): the span then runs
/// over the `" + "` between them.
fn aws_secret_spans(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    if bytes.len() < 40 {
        return spans;
    }
    // The words of string literals joined by `" + "`, in order.
    let mut chain: Vec<Word> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += escape_at(bytes, i).0;
            continue;
        }
        if !is_base64_byte(bytes[i]) {
            i += 1;
            continue;
        }
        let (word, padded) = base64_word(bytes, i);
        i = word.end;
        chain.push(word);
        let glue = if padded { 0 } else { concatenation_at(bytes, i) };
        if glue > 0 && bytes.get(i + glue).is_some_and(|&b| is_base64_byte(b)) {
            // `" + "`: the word may go on in the next literal.
            i += glue;
        } else {
            push_aws_spans(&chain, &mut spans);
            chain.clear();
        }
    }
    push_aws_spans(&chain, &mut spans);
    spans
}

/// A byte of a base64 word. `=` is only padding, at the end: `b=wJalr…` is
/// a key and a value.
fn is_base64_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'/' | b'+')
}

/// One word of [`aws_secret_spans`]: where it is, how many characters of
/// base64 it holds, and whether it has a lower-case letter and a digit or
/// capital.
struct Word {
    start: usize,
    end: usize,
    chars: usize,
    lower: bool,
    other: bool,
}

/// The base64 word that starts at `start`, and whether it ended in padding.
fn base64_word(bytes: &[u8], start: usize) -> (Word, bool) {
    let mut word = Word {
        start,
        end: start,
        chars: 0,
        lower: false,
        other: false,
    };
    let mut i = start;
    let mut padded = false;
    while i < bytes.len() {
        let b = bytes[i];
        if is_base64_byte(b) {
            word.lower |= b.is_ascii_lowercase();
            word.other |= b.is_ascii_uppercase() || b.is_ascii_digit();
            word.chars += 1;
            i += 1;
        } else if b == b'=' {
            // Padding ends the word; an `=` the word goes on after
            // splits it (`key=value`).
            let run = bytes[i..].iter().take_while(|&&c| c == b'=').count();
            if bytes.get(i + run).is_some_and(|&c| is_base64_byte(c)) {
                break;
            }
            word.chars += run;
            i += run;
            padded = true;
            break;
        } else if b == b'\\' && escape_at(bytes, i).1 {
            word.chars += 1;
            i += escape_at(bytes, i).0;
        } else if b == b'%'
            && bytes
                .get(i + 1..i + 3)
                .is_some_and(|h| matches!(h, b"2F" | b"2f" | b"2B" | b"2b" | b"3D" | b"3d"))
        {
            // URL-encoded `/`, `+` or `=` (a form or query value).
            word.chars += 1;
            i += 3;
        } else {
            break;
        }
    }
    word.end = i;
    (word, padded)
}

/// The runs of whole words of `chain` (one word, or literals joined) that
/// hold exactly 40 characters with a lower-case letter and a digit or
/// capital in them, read in one pass: a run that comes to more starts one
/// word later (`"x" + "<the key>"`).
fn push_aws_spans(chain: &[Word], spans: &mut Vec<(usize, usize)>) {
    let (mut first, mut chars, mut lower, mut other) = (0, 0, 0, 0);
    for (last, word) in chain.iter().enumerate() {
        chars += word.chars;
        lower += usize::from(word.lower);
        other += usize::from(word.other);
        while chars > 40 {
            chars -= chain[first].chars;
            lower -= usize::from(chain[first].lower);
            other -= usize::from(chain[first].other);
            first += 1;
        }
        if chars == 40 && lower > 0 && other > 0 {
            spans.push((chain[first].start, word.end));
            (first, chars, lower, other) = (last + 1, 0, 0, 0);
        }
    }
}

/// The length of what joins two string literals at `at` in a script: a
/// closing quote, `+` and an opening quote, white space around the `+`
/// (`" + "`, `'+'`, and `\" + \"` in a script written in a string); 0
/// when there is none at `at`.
fn concatenation_at(bytes: &[u8], at: usize) -> usize {
    let quote = |i: usize| match bytes.get(i) {
        Some(b'"' | b'\'' | b'`') => 1,
        Some(b'\\') if matches!(bytes.get(i + 1), Some(b'"' | b'\'')) => 2,
        _ => 0,
    };
    let spaces = |mut i: usize| {
        while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        i
    };
    let closing = quote(at);
    if closing == 0 {
        return 0;
    }
    let plus = spaces(at + closing);
    if bytes.get(plus) != Some(&b'+') {
        return 0;
    }
    let opening = spaces(plus + 1);
    match quote(opening) {
        0 => 0,
        n => opening + n - at,
    }
}

/// A span of [`aws_secret_spans`] without what joins its string literals:
/// the secret itself, to remember.
fn joined_literals(span: &str) -> std::borrow::Cow<'_, str> {
    let bytes = span.as_bytes();
    if !bytes.iter().any(|b| matches!(b, b'"' | b'\'' | b'`')) {
        return std::borrow::Cow::Borrowed(span);
    }
    let mut out = String::with_capacity(span.len());
    let (mut i, mut copied) = (0, 0);
    while i < bytes.len() {
        match concatenation_at(bytes, i) {
            0 => i += 1,
            glue => {
                out.push_str(&span[copied..i]);
                i += glue;
                copied = i;
            }
        }
    }
    out.push_str(&span[copied..]);
    std::borrow::Cow::Owned(out)
}

/// The shape of an AWS secret access key: 40 characters of base64.
fn is_aws_secret_shape(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'+' | b'='))
}

/// Whether a value is exactly what this module writes in place of a secret:
/// the mask, or an auth scheme followed by it (`Bearer [redacted]`).
pub(super) fn is_masked(value: &str) -> bool {
    value == MASK
        || value
            .split_once(' ')
            .is_some_and(|(scheme, rest)| rest == MASK && rules::is_scheme_word(scheme))
}

/// The sensitive name of an object that holds a name and a value, whose
/// `value` is then the secret: a settings entry `{"key": "smtp_password",
/// "value": …}`, a form field `{"field": "otp", "value": …}`, a Chrome
/// console property `{"name": "password", "value": "hunter2"}`, or a console
/// Map entry `{"key": {"description": "password"}, "value": {…}}`.
fn secret_name_of_field(map: &Map<String, Value>) -> Option<String> {
    if !map.contains_key("value") && !map.contains_key("valuePreview") {
        return None;
    }
    let name = NAME_FIELDS
        .iter()
        .find_map(|field| map.get(*field)?.as_str())
        .or_else(|| map.get("key")?.get("description")?.as_str())?;
    rules::is_sensitive_key(name, KeyContext::Data).then(|| name.to_string())
}

/// The fields that name the `value` beside them ([`secret_name_of_field`]).
const NAME_FIELDS: [&str; 7] = [
    "name",
    "key",
    "field",
    "param",
    "parameter",
    "fieldName",
    "paramName",
];

/// Whether an object has a field that names its `value`
/// ([`secret_name_of_field`]), sensitive or not.
fn names_a_field(map: &Map<String, Value>) -> bool {
    NAME_FIELDS.iter().any(|field| map.contains_key(*field))
}

/// The sensitive name of a two-element array `[name, value]`, as FormData,
/// URLSearchParams and `Object.entries` list their pairs.
fn secret_name_of_pair(items: &[Value]) -> Option<String> {
    let [Value::String(name), value] = items else {
        return None;
    };
    let holds_value = !matches!(value, Value::Null | Value::Bool(_));
    (holds_value && rules::is_sensitive_key(name, KeyContext::Data)).then(|| name.clone())
}

/// Whether `code` in this object is a secret code. An OAuth authorization
/// code sits next to `grant_type`, `redirect_uri` or `code_verifier`, or next
/// to `state` and looks like a token (`{"code": "ERR_NETWORK", "state":
/// "failed"}` does not). A one-time code is 4 to 8 digits, as a string or a
/// number, next to the session or the phone number or email it verifies
/// (Firebase's `{"sessionInfo": …, "code": "482913"}`, Stytch's `method_id`);
/// `{"code": 404, "message": …}` and a `code` alone are not.
fn holds_secret_code(map: &Map<String, Value>) -> bool {
    const OAUTH_FIELDS: [&str; 5] = [
        "grant_type",
        "redirect_uri",
        "redirectUri",
        "code_verifier",
        "codeVerifier",
    ];
    const OTP_FIELDS: [&str; 8] = [
        "sessionInfo",
        "verificationId",
        "phone",
        "phoneNumber",
        "phone_number",
        "mobile",
        "email",
        "method_id",
    ];
    let Some(code) = map.get("code") else {
        return false;
    };
    let digits = match code {
        Value::String(text) => Some(text.clone()),
        Value::Number(n) => n.as_u64().map(|n| n.to_string()),
        _ => None,
    };
    let one_time_code =
        digits.is_some_and(|d| (4..=8).contains(&d.len()) && d.bytes().all(|b| b.is_ascii_digit()));
    OAUTH_FIELDS.iter().any(|field| map.contains_key(*field))
        || (map.contains_key("state") && code.as_str().is_some_and(memory::is_token_like))
        || (one_time_code && OTP_FIELDS.iter().any(|field| map.contains_key(*field)))
}

/// Whether a value starts with a known auth scheme and a space: `Bearer …`, `Basic …`.
fn starts_with_auth_scheme(value: &str) -> bool {
    value
        .split_once(' ')
        .is_some_and(|(scheme, _)| rules::is_auth_scheme(scheme))
}

/// Whether an object is a JSON Schema: a `type` that names a JSON type (or a
/// list of them), and only schema keywords besides, so a settings entry such
/// as `{"type": "string", "value": "hunter2"}` is not one.
fn is_schema(map: &Map<String, Value>) -> bool {
    const TYPES: [&str; 7] = [
        "string", "number", "integer", "boolean", "object", "array", "null",
    ];
    const KEYWORDS: [&str; 30] = [
        "type",
        "title",
        "description",
        "format",
        "pattern",
        "minLength",
        "maxLength",
        "minimum",
        "maximum",
        "exclusiveMinimum",
        "exclusiveMaximum",
        "multipleOf",
        "minItems",
        "maxItems",
        "uniqueItems",
        "items",
        "properties",
        "required",
        "additionalProperties",
        "nullable",
        "deprecated",
        "readOnly",
        "writeOnly",
        "default",
        "example",
        "examples",
        "const",
        "enum",
        "$ref",
        "$id",
    ];
    let is_type = |value: &Value| value.as_str().is_some_and(|name| TYPES.contains(&name));
    let typed = match map.get("type") {
        Some(Value::Array(names)) => !names.is_empty() && names.iter().all(is_type),
        Some(name) => is_type(name),
        None => false,
    };
    typed
        && map
            .keys()
            .all(|key| KEYWORDS.contains(&key.as_str()) || key.starts_with("x-"))
}

/// Whether an object key may hold a secret worth a scan: see [`Redactor::redact_keys`].
fn may_hide_a_secret(key: &str) -> bool {
    key.len() >= 16 || key.contains(['(', '=', ':', '?', '/', '@', '%', ' '])
}

/// Keys whose string values are URLs: `url`, `documentURL`, `redirectUri`, `href`, ...
fn is_url_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.ends_with("url")
        || lower.ends_with("uri")
        || ["href", "referrer", "referer"].contains(&lower.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn aws_secret_keys_anywhere_in_an_event_with_an_access_key_id() {
        let secret = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        let id = "AKIAIOSFODNN7EXAMPLE";
        let events = [
            (
                "Runtime.consoleAPICalled",
                json!({"type": "log", "args": [{"type": "string", "value": id}, {"type": "string", "value": secret}]}),
            ),
            (
                "Runtime.consoleAPICalled",
                json!({"type": "log", "args": [{"type": "object", "preview": {"properties": [
                {"name": "k", "type": "string", "value": format!(" {id} ")}, {"name": "v", "type": "string", "value": secret}]}}]}),
            ),
            (
                "Network.responseBody",
                json!({"requestId": "1", "mimeType": "text/csv", "base64Encoded": false, "body": format!("id,secret\n{id},{secret}\n")}),
            ),
            (
                "Network.responseBody",
                json!({"requestId": "1", "mimeType": "application/json", "base64Encoded": false,
                "body": format!(r#"{{"k":"{id}","inner":{{"v":"{secret}"}},"keys":["{id}","{secret}"]}}"#)}),
            ),
        ];
        for (method, mut params) in events {
            let mut r = Redactor::new();
            let _ = r.redact_cdp_event(method, &mut params);
            assert!(!params.to_string().contains("wJalrXUtnFEMI"), "{params}");
        }
        // The ID cut short at the end of a body sent in part.
        let mut r = Redactor::new();
        let mut params = json!({"requestId": "1", "mimeType": "application/json", "base64Encoded": false, "truncated": true,
            "body": format!(r#"{{"list":[{{"v":"{secret}","id":"AKIAIOSF"#)});
        let _ = r.redact_cdp_event("Network.responseBody", &mut params);
        assert!(!params.to_string().contains("wJalrXUtnFEMI"), "{params}");
        // Written escaped: `\n` and `\t` end a word, `\/` and `\u002f` are inside it.
        let escaped = secret.replace('/', r"\/");
        for body in [
            format!(r#"{{"csv":"id,secret\n{id},{secret}\n"}}"#),
            format!(r#"{{"log":"k={id}\t{secret}"}}"#),
            format!("a={id}&b={}", secret.replace('/', "%2F")),
            format!(r#"var k="ids\n{id}\u000a", log="{secret}";"#),
            format!(r#"{{"k":"x\n{id}","log":"line1\n{secret}"}}"#),
            format!(
                r#"var k="{id}", log="line1\n{secret}", e="{escaped}", u="{}";"#,
                secret.replace('/', r"\u002f")
            ),
        ] {
            let mut r = Redactor::new();
            let mut params = json!({"requestId": "1", "mimeType": "application/javascript", "base64Encoded": false, "body": body});
            let _ = r.redact_cdp_event("Network.responseBody", &mut params);
            let out = params["body"].as_str().unwrap();
            assert!(
                !out.contains("wJalrXUtnFEMI") && !out.contains("bPxRfiCYEXAMPLEKEY"),
                "{out}"
            );
        }
        // Without an ID in the event, a 40-character word stays (a hash, a nonce).
        let mut r = Redactor::new();
        let mut params = json!({"type": "log", "args": [{"type": "string", "value": secret}]});
        let _ = r.redact_cdp_event("Runtime.consoleAPICalled", &mut params);
        assert!(params.to_string().contains(secret));
    }

    #[test]
    fn aws_secret_keys_split_across_concatenated_strings() {
        let id = "AKIAIOSFODNN7EXAMPLE";
        let (left, right) = ("wJalrXUtnFEMI/K7MDENG", "/bPxRfiCYEXAMPLEKEY");
        for (body, masked) in [
            (
                format!(r#"var id="{id}", k="{left}" + "{right}";"#),
                r#"k="[redacted]";"#,
            ),
            (
                format!("const k = '{left}'+\n  '{right}'; // {id}"),
                "k = '[redacted]';",
            ),
            // Three literals, and a script written in a string.
            (
                format!(r#"{{"src":"k=\"wJalr\" + \"XUtnFEMI/K7MDENG\" + \"{right}\"; id=\"{id}\""}}"#),
                r#"k=\"[redacted]\";"#,
            ),
        ] {
            let mut r = Redactor::new();
            let mut params = json!({"requestId": "1", "mimeType": "application/javascript", "base64Encoded": false, "body": body});
            let _ = r.redact_cdp_event("Network.responseBody", &mut params);
            let out = params["body"].as_str().unwrap();
            assert!(
                !out.contains("wJalr") && !out.contains("bPxRfiCYEXAMPLEKEY"),
                "{out}"
            );
            assert!(out.contains(masked), "{out}");
            // The key is remembered whole, without the quotes and the `+`.
            assert_eq!(
                r.redact_text(&format!("later {left}{right}")),
                "later [redacted]",
                "{body}"
            );
        }
        // A key in a literal after a short one is still found, and literals
        // that only join to 40 characters without an ID in the event stay.
        let secret = format!("{left}{right}");
        let mut r = Redactor::new();
        let mut params = json!({"requestId": "1", "mimeType": "application/javascript", "base64Encoded": false,
            "body": format!(r#"var id="{id}", k="x" + "{secret}" + "y";"#)});
        let _ = r.redact_cdp_event("Network.responseBody", &mut params);
        assert!(!params["body"].as_str().unwrap().contains("wJalr"), "{params}");
        // A long chain of short literals is read in one pass.
        let chain = format!(r#"var id="{id}"; k="{}{secret}";"#, "a\" + \"".repeat(200_000));
        let start = std::time::Instant::now();
        let mut r = Redactor::new();
        let mut params = json!({"requestId": "1", "mimeType": "application/javascript", "base64Encoded": false, "body": chain});
        let _ = r.redact_cdp_event("Network.responseBody", &mut params);
        assert!(!params["body"].as_str().unwrap().contains("wJalr"));
        let limit = if cfg!(debug_assertions) { 10.0 } else { 1.0 };
        assert!(start.elapsed().as_secs_f64() < limit, "{:?}", start.elapsed());
        let mut r = Redactor::new();
        let body = format!(r#"var k="{left}" + "{right}";"#);
        let mut params = json!({"requestId": "1", "mimeType": "application/javascript", "base64Encoded": false, "body": body});
        let _ = r.redact_cdp_event("Network.responseBody", &mut params);
        assert_eq!(params["body"], body);
    }

    #[test]
    fn card_numbers_stored_as_json_numbers_are_masked() {
        let mut r = Redactor::new();
        let mut signed: Value = serde_json::from_str(
            r#"{"a": -4111111111111111, "b": 4111111111111111.0, "c": 4.111111111111111e15}"#,
        )
        .unwrap();
        r.redact_json(&mut signed);
        assert_eq!(signed, json!({"a": MASK, "b": MASK, "c": MASK}));
        let mut v = json!({"n": 4111111111111111u64, "tokens": 5555555555554444u64, "list": [4242424242424242u64, 7],
            "ts": 1700000000000u64, "id": 4111111111111112u64, "big": 12345678901234567u64});
        r.redact_json(&mut v);
        assert_eq!(v["n"], MASK);
        assert_eq!(v["tokens"], MASK);
        assert_eq!(v["list"], json!([MASK, 7]));
        // A timestamp, a number failing the Luhn check, one no network starts with: kept.
        assert_eq!(v["ts"], 1700000000000u64);
        assert_eq!(v["id"], 4111111111111112u64);
        assert_eq!(v["big"], 12345678901234567u64);
    }

    #[test]
    fn aws_secret_keys_beside_their_id_or_under_an_aws_name() {
        let mut r = Redactor::new();
        let mut v = json!({"k": "AKIAIOSFODNN7EXAMPLE", "v": "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY", "n": "plain"});
        r.redact_json(&mut v);
        assert!(!v.to_string().contains("wJalrXUtnFEMI"), "{v}");
        assert_eq!(v["n"], "plain");
        let mut named = json!({"awsKey": "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"});
        r.redact_json(&mut named);
        assert!(!named.to_string().contains("wJalrXUtnFEMI"), "{named}");
        // Forty characters alone, under an ordinary name, are left: a hash, an ID.
        let mut alone = json!({"sha": "0123456789abcdef0123456789abcdef01234567"});
        r.redact_json(&mut alone);
        assert_eq!(alone["sha"], "0123456789abcdef0123456789abcdef01234567");
    }

    #[test]
    fn json_masks_nested_secret_objects() {
        let mut r = Redactor::new();
        let mut v = json!({"tokens": {"access": "SECRET_A", "refresh": "SECRET_R"}, "auth": {"user": "x", "pass": "SECRET_P"}});
        r.redact_json(&mut v);
        let out = v.to_string();
        assert!(!out.contains("SECRET"), "{out}");
    }

    #[test]
    fn json_keeps_counts_flags_and_order() {
        let mut r = Redactor::new();
        let mut v = json!({"z": 1, "max_tokens": 1024, "hasPassword": false, "password_min_length": 8,
            "key": "Enter", "code": "ERR_NETWORK", "a": 2});
        let before = v.to_string();
        r.redact_json(&mut v);
        assert_eq!(v.to_string(), before);
        assert_eq!(r.count(), 0);
    }

    #[test]
    fn json_masks_numbers_under_sensitive_keys() {
        let mut r = Redactor::new();
        let mut v = json!({"pin": 1234, "password": 12345678, "otp_code": 456789, "remember": true});
        r.redact_json(&mut v);
        assert_eq!(
            v,
            json!({"pin": MASK, "password": MASK, "otp_code": MASK, "remember": true})
        );
    }

    #[test]
    fn console_property_previews() {
        let mut r = Redactor::new();
        let mut v = json!({"type": "object", "preview": {"properties": [
            {"name": "password", "type": "string", "value": "SECRET_CON"},
            {"name": "email", "type": "string", "value": "a@b.c"}
        ]}});
        r.redact_json(&mut v);
        assert_eq!(v["preview"]["properties"][0]["value"], MASK);
        assert_eq!(v["preview"]["properties"][1]["value"], "a@b.c");
    }

    #[test]
    fn url_fields_inside_json() {
        let mut r = Redactor::new();
        let mut v = json!({
            "documentURL": "https://app.test/reset?token=SECRET_DOC",
            "initiator": {"url": "https://app.test/?jwt=x"},
            "redirectUrl": "reset?token=SECRET_REL",
            "curl": "curl -H 'Authorization: Bearer SECRET_CURL1234'"
        });
        r.redact_json(&mut v);
        assert!(!v.to_string().contains("SECRET"), "{v}");
        assert_eq!(v["initiator"]["url"], "https://app.test/?jwt=[redacted]");
    }

    #[test]
    fn text_masks_secrets_and_keeps_prose() {
        let mut r = Redactor::new();
        let out = r.redact_text(
            "auth Bearer SECRET_BEARER1 and Basic dXNlcjpTRUNSRVQ= then fetch https://api.test/x?token=SECRET_URL password=SECRET_PW",
        );
        assert!(!out.contains("SECRET"), "{out}");
        assert!(!out.contains("dXNlcjpTRUNSRVQ"), "{out}");
        assert!(out.starts_with("auth Bearer [redacted] and Basic [redacted] then fetch https://api.test/x?token=[redacted] password=[redacted]"), "{out}");
    }

    #[test]
    fn prose_is_not_redacted_or_remembered() {
        let mut r = Redactor::new();
        let prose = "Basic authentication required. Invalid token provided. token: undefined";
        assert_eq!(
            r.redact_text(prose),
            "Basic authentication required. Invalid token provided. token: [redacted]"
        );
        assert_eq!(
            r.redact_text("authentication failed for user"),
            "authentication failed for user"
        );
        assert_eq!(r.redact_text("value was undefined"), "value was undefined");
    }

    #[test]
    fn key_values_in_text() {
        let mut r = Redactor::new();
        let out = r.redact_text(
            r#"auth_token=S1 csrf_token: "S2" newPassword=abc;def&next=1 user_password: 'ab cdefgh' otp=123456 status code: 404"#,
        );
        assert_eq!(
            out,
            r#"auth_token=[redacted] csrf_token: "[redacted]" newPassword=[redacted]&next=1 user_password: '[redacted]' otp=[redacted] status code: 404"#
        );
    }

    #[test]
    fn text_leaves_timestamps_alone() {
        let mut r = Redactor::new();
        assert_eq!(r.redact_text("row 1798062486761-0"), "row 1798062486761-0");
        assert_eq!(r.count(), 0);
    }

    #[test]
    fn remembered_values_are_masked_elsewhere() {
        let mut r = Redactor::new();
        let mut h = json!({"X-Api-Key": "k-1234567890abc"});
        r.redact_headers(&mut h);
        assert_eq!(
            r.redact_text("calling with k-1234567890abc"),
            "calling with [redacted]"
        );
        assert_eq!(
            r.redact_url("https://a.test/api/k-1234567890abc/info"),
            "https://a.test/api/[redacted]/info"
        );
    }

    /// Whether `masked` shows nothing `other` does not: every piece of it
    /// between masks is found in `other`, in order.
    fn shows_no_more(masked: &str, other: &str) -> bool {
        let mut at = 0;
        masked
            .split(MASK)
            .filter(|piece| !piece.is_empty())
            .all(|piece| other[at..].find(piece).map(|i| at += i + piece.len()).is_some())
    }

    #[test]
    fn remembered_values_do_not_break_the_rules_after_them() {
        // A remembered value can be a piece of what a rule reads: a key's
        // name (`Passwd: access_token`), a value with a separator in it, a
        // token's header, a run of escapes. The rules read the text before
        // it is masked too, so these show nothing a fresh redactor hides.
        let cases: [(&[&str], &str, &str); 5] = [
            (
                &["Passwd: access_token"],
                "access_token=abcd1234efgh",
                "abcd1234efgh",
            ),
            (
                &["password=PaSsWoRd:"],
                "PaSsWoRd:GOCSPX-abcdefgh",
                "GOCSPX-abcdefgh",
            ),
            (
                &["password=hunter22"],
                "curl -u user:hunter22 https://x.test",
                "hunter22",
            ),
            (
                &["password=hunter22"],
                "%7B%22password%3A%22hunter22%22%7DAbc123xyz789QRS456tuv.GhIjKl.ASIAc1",
                "hunter22",
            ),
            (
                &["token=eyJhbGciOiJIUzI1NiJ9"],
                "x eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig_abcdEFGH12",
                "sig_abcdEFGH12",
            ),
        ];
        for (seen, text, secret) in cases {
            let mut r = Redactor::new();
            for earlier in seen {
                let _ = r.redact_text(earlier);
            }
            let out = r.redact_text(text);
            let fresh = Redactor::new().redact_text(text);
            assert!(!out.contains(secret), "{text:?} -> {out:?}");
            assert!(
                shows_no_more(&out, &fresh),
                "{text:?} -> {out:?}, fresh {fresh:?}"
            );
        }
        // A JSON Web Token's header alone, remembered from a nameless cookie.
        let mut r = Redactor::new();
        let mut headers = json!({"Set-Cookie": "eyJhbGciOiJIUzI1NiJ9"});
        r.redact_headers(&mut headers);
        assert_eq!(
            r.redact_text("x eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig_abcdEFGH12"),
            "x [redacted]"
        );
    }

    /// Everything `old` remembers, `new` does too.
    fn assert_known_by(new: &Redactor, old: &Redactor) {
        let known = new.memory.known_values();
        for value in old.memory.known_values() {
            assert!(known.contains(&value), "{value:?} forgotten");
        }
    }

    /// A new redactor and one that makes the first reading only (as
    /// before), with the same texts read.
    fn new_and_old(seen: &[&str]) -> (Redactor, Redactor) {
        let (mut new, mut old) = (Redactor::new(), Redactor::new());
        old.memory_first_only = true;
        for r in [&mut new, &mut old] {
            for text in seen {
                let _ = r.redact_text(text);
            }
        }
        (new, old)
    }

    #[test]
    fn an_event_with_an_aws_key_id_shows_no_more_than_before() {
        // Its texts are masked again after (40-character base64 words, as
        // the secret key that goes with the ID), remembering what that
        // finds: a mask from the second reading cutting such a word kept it
        // from being masked and remembered.
        let word = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        let cases: [(&[&str], Value, String); 3] = [
            // The review's A1: a key name remembered.
            (
                &["Passwd: access_token"],
                json!({"type": "log", "args": [{"type": "string", "value": format!("access_token={word} id AKIAIOSFODNN7EXAMPLE")}]}),
                format!("secret {word} again"),
            ),
            // A3: overlapping remembered values before the word.
            (
                &[
                    "password=ABCDEF0123456789/a1b2c3d4",
                    "password=a1b2c3d4.e5f6g7h8i9j0k",
                ],
                json!({"type": "log", "args": [{"type": "string", "value": "x ABCDEF0123456789/a1b2c3d4.e5f6g7h8i9j0k/wJalrXUtnFEMIK7MDENGbPxRfi y AKIAIOSFODNN7EXAMPLE"}]}),
                "z e5f6g7h8i9j0k/wJalrXUtnFEMIK7MDENGbPxRfi z".to_string(),
            ),
            // The review's fuzz case, minimised (fresh redactor).
            (
                &[],
                json!({"type": "PasS=/VERIFY_EMAIL/1rXyZaaXcac8&+0123456789abcdef0123456789abcdef/VERIFY_EMAIL", "args": [{"value": "AKIAIOSFODNN7EXAMPLE"}]}),
                "later +0123456789abcdef0123456789abcdef/ text".to_string(),
            ),
        ];
        for (seen, event, later) in cases {
            let (mut new, mut old) = new_and_old(seen);
            let (mut a, mut b) = (event.clone(), event.clone());
            let verdicts = (
                new.redact_cdp_event("Runtime.consoleAPICalled", &mut a),
                old.redact_cdp_event("Runtime.consoleAPICalled", &mut b),
            );
            assert_eq!(verdicts.0, verdicts.1);
            // The second reading may mask more there now, never less, and
            // remembers apart what a remembered value hid.
            assert!(shows_no_more(&a.to_string(), &b.to_string()), "{event}: {a} {b}");
            assert_known_by(&new, &old);
            assert!(
                shows_no_more(&new.redact_text(&later), &old.redact_text(&later)),
                "{later}"
            );
        }
    }

    #[test]
    fn a_json_value_with_an_aws_key_id_shows_no_more_than_before() {
        // redact_json masks the base64 words of such a value after it, as
        // an event does: its entries must be read as they always were.
        let word = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        let later = format!("secret {word} again");
        let fuzzed: Value = serde_json::from_str(include_str!("../../tests/fixtures/aws_json_value.json"))
            .expect("fixture is JSON");
        let cases: [(&[&str], Value, String); 5] = [
            // The review's J1-J4: the event cases, through redact_json.
            (
                &["Passwd: access_token"],
                json!({"type": "log", "args": [{"type": "string", "value": format!("access_token={word} id AKIAIOSFODNN7EXAMPLE")}]}),
                later.clone(),
            ),
            (
                &[
                    "password=ABCDEF0123456789/a1b2c3d4",
                    "password=a1b2c3d4.e5f6g7h8i9j0k",
                ],
                json!({"m": "x ABCDEF0123456789/a1b2c3d4.e5f6g7h8i9j0k/wJalrXUtnFEMIK7MDENGbPxRfi y AKIAIOSFODNN7EXAMPLE"}),
                "z e5f6g7h8i9j0k/wJalrXUtnFEMIK7MDENGbPxRfi z".to_string(),
            ),
            (
                &[],
                json!({"type": "PasS=/VERIFY_EMAIL/1rXyZaaXcac8&+0123456789abcdef0123456789abcdef/VERIFY_EMAIL", "args": [{"value": "AKIAIOSFODNN7EXAMPLE"}]}),
                "later +0123456789abcdef0123456789abcdef/ text".to_string(),
            ),
            (
                &["Passwd: access_token"],
                json!({"note": format!("access_token={word}"), "id": "AKIAIOSFODNN7EXAMPLE"}),
                later,
            ),
            // The review's fuzz case (session seed 424242), the value whose
            // reading left the memory unlike before.
            (
                &[],
                fuzzed,
                "AAAAAaaaAAAaaAAaaAaAaaAaAaAaAAaaaaaAaaAa".to_string(),
            ),
        ];
        for (seen, value, later) in cases {
            let (mut new, mut old) = new_and_old(seen);
            let (mut a, mut b) = (value.clone(), value.clone());
            new.redact_json(&mut a);
            old.redact_json(&mut b);
            assert!(shows_no_more(&a.to_string(), &b.to_string()), "{value}: {a} {b}");
            assert_known_by(&new, &old);
            assert!(
                shows_no_more(&new.redact_text(&later), &old.redact_text(&later)),
                "{later}"
            );
        }
    }

    #[test]
    fn a_panic_in_a_reading_leaves_the_redactor_as_it_was() {
        // The host catches a panic in one event and goes on with the same
        // redactor: one stuck in the second reading would read every entry
        // after it that way only, and remember nothing; flags a pass set
        // (nesting, a dry run, a churning cookie, an AWS event) would stay
        // set for every event after it.
        let text = "x hunter22 y";
        for panic_in in [Reading::Main, Reading::New] {
            let (mut r, mut old) = new_and_old(&["password=hunter22"]);
            let expected = old.redact_text(text);
            r.panic_in = Some(panic_in);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| r.redact_text(text)));
            match panic_in {
                // The redactor's own reading: the panic goes on, to the host.
                Reading::Main => assert!(result.is_err()),
                // Only the second reading: the entry is the first reading.
                _ => assert_eq!(result.ok().as_deref(), Some(expected.as_str())),
            }
            assert_eq!(r.caught_panics(), usize::from(panic_in == Reading::New));
            // In events and JSON values with an AWS key ID: only the first
            // reading, so only a panic there.
            if panic_in == Reading::Main {
                let mut value = json!({"m": "x hunter22 y AKIAIOSFODNN7EXAMPLE"});
                let mut event = json!({"type": "log", "args": [{"type": "string", "value": "x hunter22 y AKIAIOSFODNN7EXAMPLE"}]});
                assert!(
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| r.redact_json(&mut value)))
                        .is_err()
                );
                assert!(!r.aws_event);
                assert!(
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        r.redact_cdp_event("Runtime.consoleAPICalled", &mut event)
                    }))
                    .is_err()
                );
                assert!(!r.aws_event);
            }
            r.panic_in = None;
            assert_eq!(r.mode, Reading::Entry);
            assert!(!r.memory.frozen);
            assert_eq!((r.nesting, r.dry_run, r.churning_inside), (0, false, false));
            if panic_in == Reading::New {
                assert_eq!(r.memory.search_state(), old.memory.search_state());
            }
            // It still learns, and masks what it learnt.
            let _ = r.redact_text("token=abcdef123456ghij");
            assert_eq!(r.redact_text("see abcdef123456ghij"), "see [redacted]");
        }
    }

    #[test]
    fn a_redactor_that_masks_nothing_runs_none_of_the_added_passes() {
        // GraphQL variables, encoded path secrets, cut name and value pairs
        // and split AWS keys: all kept as they came, nothing counted, and
        // nothing remembered when the event is done.
        let mut r = Redactor::off();
        let graphql = r#"{"query":"mutation($p: String = \"d3fault-pass\") { login(password: $p) }","variables":{"p":"hunter2"}}"#;
        assert_eq!(r.redact_body(graphql, Some("application/json")), graphql);
        let query =
            "query=mutation%20%7B%20login(password%3A%20%24p)%20%7D&variables=%7B%22p%22%3A%22hunter2%22%7D";
        assert_eq!(r.redact_query(query), query);
        let url = format!("https://api.test/graphql?{query}");
        assert_eq!(r.redact_url(&url), url);
        let encoded = "https://a.test/k/%67hp_abcdefghijklmnopqrstuvwxyz0123%2F/x#/r/%67hp_abcdefghijklmnopqrstuvwxyz0123";
        assert_eq!(r.redact_url(encoded), encoded);
        let text = format!("see {encoded} and /u/%67hp_abcdefghijklmnopqrstuvwxyz0123/a.png");
        assert_eq!(r.redact_text(&text), text);
        let form = "a=1&next=/u/%67hp_abcdefghijklmnopqrstuvwxyz0123/a.png";
        assert_eq!(r.redact_body(form, None), form);
        let events = [
            json!({"requestId": "1", "mimeType": "application/json", "base64Encoded": false,
                "truncated": true, "body": r#"[{"value":"Zz9Yy8Xx7Ww6","na"#}),
            json!({"requestId": "1", "mimeType": "application/javascript", "base64Encoded": false,
                "body": r#"var id = "AKIAIOSFODNN7EXAMPLE"; var k = "wJalrXUtnFEMI/K7MDENG" + "/bPxRfiCYEXAMPLEKEY";"#}),
        ];
        for event in events {
            let mut params = event.clone();
            assert_eq!(
                r.redact_cdp_event("Network.responseBody", &mut params),
                Verdict::Keep
            );
            assert_eq!(params, event);
        }
        let mut request = json!({"requestId": "1", "request": {"url": url, "method": "POST",
            "headers": {"Content-Type": "application/json"}, "postData": graphql}});
        let expected = request.clone();
        let _ = r.redact_cdp_event("Network.requestWillBeSent", &mut request);
        assert_eq!(request, expected);
        assert_eq!(r.count(), 0);
        assert!(r.memory.known_values().is_empty());
        assert!(r.deferred.is_empty());
    }

    #[test]
    fn a_panic_inside_a_multipart_part_leaves_its_flags_and_count_as_before() {
        // A part is read one layer deeper (`push_part_value`): a panic there
        // skipped putting the nesting back.
        let mut r = Redactor::new();
        let _ = r.redact_text("password=hunter22");
        let count = r.count();
        let body = "--b\r\nContent-Disposition: form-data; name=\"note\"\r\n\r\nx hunter22 y\r\n--b--\r\n";
        let event = || {
            json!({"requestId": "1", "request": {"url": "https://a.test/up", "method": "POST",
                "headers": {"Content-Type": "multipart/form-data; boundary=b"}, "postData": body}})
        };
        r.panic_in = Some(Reading::Main);
        r.panic_if = Some(|r| r.nesting > 0);
        let mut lost = event();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            r.redact_cdp_event("Network.requestWillBeSent", &mut lost)
        }));
        assert!(panicked.is_err());
        assert_eq!(
            (r.nesting, r.dry_run, r.churning_inside, r.aws_event),
            (0, false, false, false)
        );
        assert_eq!(r.count(), count);
        (r.panic_in, r.panic_if) = (None, None);
        let mut kept = event();
        assert_eq!(
            r.redact_cdp_event("Network.requestWillBeSent", &mut kept),
            Verdict::Keep
        );
        assert!(
            kept["request"]["postData"]
                .as_str()
                .unwrap()
                .contains("x [redacted] y"),
            "{kept}"
        );
    }

    #[test]
    fn a_panic_in_the_reading_with_additions_is_caught_and_leaves_no_flag() {
        // The first reading only notes that an added pass would mask; the
        // second, with it masking, panics inside that pass. The entry is the
        // first reading, the panic is counted, and the rest of the event is
        // not read as an added pass.
        let mut r = Redactor::new();
        let out = r.guarded(|r| {
            let out = r.with_additions("x y", |r, text| {
                if r.additions_now {
                    r.adding(|r| {
                        r.nesting += 1;
                        r.dry_run = true;
                        panic!("an added pass panics")
                    })
                } else {
                    assert!(!r.may_add());
                    Some(text.replace('y', MASK))
                }
            });
            assert!(!r.adding && !r.additions_now && !r.aws_words);
            assert_eq!((r.nesting, r.dry_run), (0, false));
            out
        });
        assert_eq!(out.as_deref(), Some("x [redacted]"));
        assert_eq!(r.caught_panics(), 1);
    }

    #[test]
    fn a_panic_in_an_event_puts_back_every_flag_and_the_count() {
        let mut r = Redactor::new();
        let _ = r.redact_text("password=hunter22");
        let count = r.count();
        let lost = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            r.guarded(|r| {
                r.count += 3;
                (r.aws_words, r.additions_wanted, r.adding, r.in_text_entry) = (true, true, true, true);
                panic!("a pass panics")
            })
        }));
        assert!(lost.is_err());
        // The host loses the event: what was masked in it is not counted.
        assert_eq!(r.count(), count);
        assert!(!r.aws_words && !r.additions_wanted && !r.adding && !r.in_text_entry);
        // A value an added pass finds is remembered apart, as before.
        r.guarded(|r| r.adding(|r| r.mask("ghp_abcdefghijklmnopqrstuvwxyz0123")));
        assert!(r.memory.is_added("ghp_abcdefghijklmnopqrstuvwxyz0123"));
    }

    #[test]
    fn a_panic_under_a_pass_outside_the_entry_leaves_its_flags_as_before() {
        // Passes outside an entry raise flags around the entries they read
        // (JSON in a text: nesting; an ordinary cookie: churning_inside);
        // a panic in the first reading of such an entry skipped putting
        // them back, and the entry only puts back what it found.
        let mut r = Redactor::new();
        let _ = r.redact_text("password=hunter22");
        r.panic_in = Some(Reading::Main);
        let flags = |r: &Redactor| (r.aws_event, r.nesting, r.dry_run, r.churning_inside);
        let json_in_text = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            r.redact_text(r#"{"a": "x hunter22 y"}"#)
        }));
        assert!(json_in_text.is_err());
        assert_eq!(flags(&r), (false, 0, false, false));
        let mut event = json!({"requestId": "1", "request": {"headers": {"Cookie": "pref=a=x hunter22 y"}}});
        let cookie = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            r.redact_cdp_event("Network.requestWillBeSent", &mut event)
        }));
        assert!(cookie.is_err());
        assert_eq!(flags(&r), (false, 0, false, false));
        r.panic_in = None;
        assert_eq!(r.caught_panics(), 0);
        // It reads as before: JSON in a text, a cookie, and learns.
        assert_eq!(
            r.redact_text(r#"{"a": "x hunter22 y"}"#),
            r#"{"a":"x [redacted] y"}"#
        );
        let _ = r.redact_text("token=abcdef123456ghij");
        assert_eq!(r.redact_text("see abcdef123456ghij"), "see [redacted]");
    }

    #[test]
    fn a_second_reading_leaves_the_search_budget_as_it_was() {
        // Every search moves the choice between a direct search and the
        // automaton on; extra searches in a second reading made later first
        // readings choose otherwise, and spend the budget in another order.
        for (passwords, repeats) in [(13, 700), (13, 650), (14, 600), (20, 400)] {
            let (mut new, mut old) = new_and_old(&["password=hunter22x"]);
            for r in [&mut new, &mut old] {
                for k in 2..2 + passwords {
                    let _ = r.redact_text(&format!("password={}", "xQ7".repeat(k)));
                }
            }
            let text = format!("{} /hunter22x/ ok", "xQ7".repeat(repeats));
            for _ in 0..4 {
                let (a, b) = (new.redact_text(&text), old.redact_text(&text));
                assert_eq!(
                    a.contains("hunter22x"),
                    b.contains("hunter22x"),
                    "{passwords} {repeats}"
                );
                assert!(shows_no_more(&a, &b));
            }
        }
    }

    #[test]
    fn a_form_body_is_read_as_one_entry() {
        // The text passes, then the form rules: read as two entries, the
        // second reading's masks (`ToKeN=` masked) kept the form rules from
        // masking and remembering the value after them.
        let body = "ACCESS_TOKEN=ToKeN=<AcCESS_ToKeN";
        let (mut new, mut old) = (Redactor::new(), Redactor::new());
        old.memory_first_only = true;
        for r in [&mut new, &mut old] {
            let _ = r.redact_text("password:ACCESS_TOKEN");
        }
        let (a, b) = (new.redact_body(body, None), old.redact_body(body, None));
        assert_eq!(a, "[redacted]=[redacted]");
        assert!(shows_no_more(&a, &b), "{a:?} {b:?}");
        assert_eq!(new.memory.known_values(), old.memory.known_values());
    }

    #[test]
    fn masks_of_two_readings_are_joined() {
        let union = |original, a, b| text::union_of_masks(original, a, b);
        let t = "access_token=abcd1234efgh";
        assert_eq!(
            union(t, "[redacted]=abcd1234efgh", "access_token=[redacted]").as_deref(),
            Some("[redacted]=[redacted]")
        );
        // Overlapping masks become one, and so do masks side by side, which
        // say nothing about where one ends; masks the other reading adds
        // nothing to are kept as they are.
        assert_eq!(
            union("a bc d", "a [redacted] d", "a b[redacted]").as_deref(),
            Some("a [redacted]")
        );
        assert_eq!(
            union("ab", "[redacted][redacted]", "ab").as_deref(),
            Some("[redacted][redacted]")
        );
        assert_eq!(
            union("abc", "[redacted][redacted]c", "a[redacted]").as_deref(),
            Some("[redacted]")
        );
        assert_eq!(
            union("abc", "a[redacted]c", "[redacted]bc").as_deref(),
            Some("[redacted][redacted]c")
        );
        assert_eq!(union("ab", "a[redacted]", "ab").as_deref(), Some("a[redacted]"));
        // Text that is not the original with masks in it.
        assert_eq!(union("abc", "x[redacted]", "abc"), None);
        assert_eq!(union("abc", "ab", "a[redacted]"), None);
        assert_eq!(text::masked_ranges("abc", "ab"), None);
        assert_eq!(text::masked_ranges("abc", "abc"), Some(vec![]));
        assert_eq!(union("abc", "abcd", "abc"), None);
    }

    /// Texts read with the remembered values masked first and last show
    /// nothing that masking them first only (as before) hides, whatever was
    /// remembered before.
    #[test]
    fn reading_twice_shows_no_more_than_masking_first() {
        const PIECES: &[&str] = &[
            "password=hunter22",
            "hunter22",
            "Passwd: access_token",
            "access_token",
            "=",
            ": ",
            " ",
            "abcd1234efgh",
            "curl -u user:hunter22",
            "Bearer ",
            "abcdefgh12345678",
            "%22",
            "%7B%22password%3A%22",
            "eyJhbGciOiJIUzI1NiJ9",
            ".eyJzdWIiOiIxIn0",
            ".sig_abcdEFGH12",
            "token=",
            "&",
            "?",
            "https://x.test/cb",
            "4111111111111111",
            "PaSsWoRd:",
            "GOCSPX-abcdefgh",
            "Cookie: sid=",
            "; theme=dark",
            "\"",
            "'",
            "xapp-BeArEr curl -u user:pa55",
            "password:ACCESS_TOKEN",
            "ACCESS_TOKEN=",
            "ToKeN=",
            "<AcCESS_ToKeN",
            "/reset/",
            "Zk3jd8sK2mQp",
            "<password>",
            "</password>",
            "日本",
            "\n",
        ];
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let (mut changed, mut caught) = (0, 0);
        for _ in 0..300 {
            let (mut new, mut old) = (Redactor::new(), Redactor::new());
            old.memory_first_only = true;
            for _ in 0..12 {
                let text: String = (0..1 + next(10)).map(|_| PIECES[next(PIECES.len())]).collect();
                // As text, or as a body (a form body is read by two stages).
                let (a, b) = if next(2) == 0 {
                    (new.redact_text(&text), old.redact_text(&text))
                } else {
                    (new.redact_body(&text, None), old.redact_body(&text, None))
                };
                assert!(shows_no_more(&a, &b), "{text:?}: {a:?} shows more than {b:?}");
                // The second reading remembers apart what it masks: the new
                // redactor knows all the old one does, and later texts are
                // read with as much memory or more.
                let known = new.memory.known_values();
                for value in old.memory.known_values() {
                    assert!(known.contains(&value), "{text:?}: {value:?} forgotten");
                }
                changed += usize::from(a != b);
            }
            caught += new.caught_panics();
        }
        assert!(changed > 20, "texts read differently: {changed}");
        assert_eq!(caught, 0, "panics caught in second readings");
    }

    #[test]
    fn ordinary_cookie_values_are_not_remembered() {
        let mut r = Redactor::new();
        let mut h = json!({"Cookie": "consent=accepted-all-2026; theme=dark-mode-v2"});
        r.redact_headers(&mut h);
        assert_eq!(
            r.redact_text("consent accepted-all-2026"),
            "consent accepted-all-2026"
        );
    }

    #[test]
    fn headers() {
        let mut r = Redactor::new();
        let mut h = json!({
            "Authorization": "Bearer SECRET_AUTH",
            "Cookie": "sid=SECRET_SID; theme=dark; SECRET_NAMELESS",
            "Set-Cookie": "sid=SECRET_NEW; Path=/; HttpOnly\nlang=en; Path=/",
            "Referer": "https://app.test/reset?token=SECRET_REF",
            "Location": "https://app.test/cb?code=SECRET_CODE#id_token=SECRET_LOC",
            ":path": "/cb?code=SECRET_PATH&state=1",
            "Refresh": "5; url=https://a.test/?token=SECRET_REFRESH",
            "X-Api-Key": "abc defghijk",
            "X-Custom": "Bearer SECRET_CUSTOM1",
            "Accept": "application/json",
            "X-Empty-Token": ""
        });
        r.redact_headers(&mut h);
        assert!(!h.to_string().contains("SECRET"), "{h}");
        assert_eq!(h["Authorization"], "Bearer [redacted]");
        assert_eq!(h["Cookie"], "sid=[redacted]; theme=[redacted]; [redacted]");
        assert_eq!(
            h["Set-Cookie"],
            "sid=[redacted]; Path=/; HttpOnly\nlang=[redacted]; Path=/"
        );
        assert_eq!(h[":path"], "/cb?code=[redacted]&state=1");
        assert_eq!(h["X-Api-Key"], MASK);
        assert_eq!(h["Accept"], "application/json");
        assert_eq!(h["X-Empty-Token"], "");
    }

    #[test]
    fn public_addresses_of_the_machine_are_masked() {
        let mut r = Redactor::new();
        let mut h = json!({
            "X-Forwarded-For": "49.36.17.201, 10.0.0.2",
            "x-real-ip": "49.36.17.201",
            "X-Client-IP": "2401:4900:1c2a:8f3e::12",
            "True-Client-IP": "49.36.17.201",
            "CF-Connecting-IP": "49.36.17.201",
            "Forwarded": "for=49.36.17.201;proto=https;by=49.36.17.9;host=1.2.3.4.nip.io",
            "x-proxy-origin": "49.36.17.77; 431.lb.ewr1.prod.cdn.test",
            "X-Originating-IP": "[49.36.17.201]",
            "X-Cluster-Client-IP": "49.36.17.201:52144",
            "Via": "1.1 49.36.17.9 (squid), 1.1 varnish",
            "X-Forwarded-Proto": "https",
            "X-Forwarded-Host": "151.101.1.69:8443",
        });
        r.redact_headers(&mut h);
        assert_eq!(h["X-Forwarded-For"], "[redacted], 10.0.0.2");
        assert_eq!(
            h["Forwarded"],
            "for=[redacted];proto=https;by=49.36.17.9;host=1.2.3.4.nip.io"
        );
        assert_eq!(h["x-proxy-origin"], "[redacted]; 431.lb.ewr1.prod.cdn.test");
        assert_eq!(h["X-Cluster-Client-IP"], "[redacted]:52144");
        assert_eq!(h["X-Originating-IP"], "[[redacted]]");
        for name in ["x-real-ip", "X-Client-IP", "True-Client-IP", "CF-Connecting-IP"] {
            assert_eq!(h[name], MASK, "{name}");
        }
        // A proxy's hops and the server's own address are kept.
        assert_eq!(h["Via"], "1.1 49.36.17.9 (squid), 1.1 varnish");
        assert_eq!(h["X-Forwarded-Proto"], "https");
        assert_eq!(h["X-Forwarded-Host"], "151.101.1.69:8443");
        let private = "10.0.0.2, 127.0.0.1, 192.168.1.5, ::1, fd12::7, 203.0.113.9";
        let mut h = json!({"X-Forwarded-For": private});
        r.redact_headers(&mut h);
        assert_eq!(h["X-Forwarded-For"], private);
        // The client's address is remembered, wherever it comes back
        // (`X-Proxy-Origin` names the client too); a proxy's in `Forwarded:
        // by=` or `Via` is not.
        let mut h = json!({"X-Request-Id": "49.36.17.201", "X-Note": "49.36.17.77", "X-Hop": "49.36.17.9"});
        r.redact_headers(&mut h);
        assert_eq!(
            h,
            json!({"X-Request-Id": MASK, "X-Note": MASK, "X-Hop": "49.36.17.9"})
        );

        // The server's address, which the report shows as the remote address.
        let mut event = json!({"requestId": "1", "type": "Document", "response": {"url": "https://a.test/", "status": 200, "headers": {"server": "nginx"}, "remoteIPAddress": "151.101.1.69", "remotePort": 443, "mimeType": "text/html", "protocol": "h2"}});
        assert_eq!(
            r.redact_cdp_event("Network.responseReceived", &mut event),
            Verdict::Keep
        );
        assert_eq!(event["response"]["remoteIPAddress"], "151.101.1.69");
        assert_eq!(
            r.redact_text("connected to 151.101.1.69 ok"),
            "connected to 151.101.1.69 ok"
        );

        let url = r.redact_url(
            "https://rr3.video.test/play?expire=1767000000&ip=49.36.17.201&id=o-AB&clientip=2401%3A4900%3A1c2a%3A8f3e%3A%3A12&user_ip=10.0.0.1&userIp=49.36.17.201",
        );
        assert_eq!(
            url,
            "https://rr3.video.test/play?expire=1767000000&ip=[redacted]&id=o-AB&clientip=[redacted]&user_ip=10.0.0.1&userIp=[redacted]"
        );
        assert_eq!(
            r.redact_text("client_ip=49.36.17.201 ok"),
            "client_ip=[redacted] ok"
        );
        assert_eq!(r.redact_text("ip: 10.0.0.1"), "ip: 10.0.0.1");

        // Data: lists and objects under address keys too; server keys kept.
        let mut r = Redactor::new();
        let mut v = json!({
            "ip": ["49.36.17.55", "10.0.0.1"],
            "client_ip": {"v": "49.36.17.54"},
            "visitor_ip": "49.36.17.56",
            "ip_address": "49.36.17.57:1234",
            "geo": {"ipAddress": "2401:4900:1c2a:8f3e::12"},
            "userIp": "n/a",
            "ipv4": true,
            "server_ip": "151.101.1.69",
            "hostIp": "1.1.1.1",
            "peerIp": "9.9.9.9",
            "tip": "49.36.17.58",
        });
        r.redact_json(&mut v);
        assert_eq!(
            v,
            json!({
                "ip": [MASK, "10.0.0.1"],
                "client_ip": {"v": MASK},
                "visitor_ip": MASK,
                "ip_address": MASK,
                "geo": {"ipAddress": MASK},
                "userIp": "n/a",
                "ipv4": true,
                "server_ip": "151.101.1.69",
                "hostIp": "1.1.1.1",
                "peerIp": "9.9.9.9",
                "tip": "49.36.17.58",
            })
        );
        // Remembered from `visitor_ip`, short as it is; not from `ip`,
        // which may name any machine.
        assert_eq!(r.redact_text("seen 49.36.17.56"), "seen [redacted]");
        assert_eq!(r.redact_text("seen 49.36.17.55"), "seen 49.36.17.55");

        // A short address from a client header is remembered too, and found
        // where binary data runs it into a digit no octet could take.
        let mut r = Redactor::new();
        let mut h = json!({"X-Real-IP": "49.36.1.2", "X-Forwarded-For": "49.36.17.201"});
        r.redact_headers(&mut h);
        assert_eq!(r.redact_text("from 49.36.1.2 ok"), "from [redacted] ok");
        assert_eq!(r.redact_text("\u{e}49.36.17.2011\t"), "\u{e}[redacted]1\t");
        // `49.36.1.2` then `5` may be `49.36.1.25`, another address.
        assert_eq!(r.redact_text("x 49.36.1.25 y"), "x 49.36.1.25 y");
    }

    #[test]
    fn many_addresses_never_push_a_secret_out_of_memory() {
        let mut r = Redactor::new();
        let mut login = json!({"requestId": "1", "request": {"url": "https://a.test/login", "method": "POST", "headers": {"Content-Type": "application/json"}, "postData": "{\"password\": \"tangerine-otter-42\"}"}});
        let _ = r.redact_cdp_event("Network.requestWillBeSent", &mut login);
        let mut first = json!({"X-Real-IP": "49.36.17.201"});
        r.redact_headers(&mut first);
        // A body that lists many clients, and many requests that name others.
        let rows: Vec<Value> = (0..1500)
            .map(|i| json!({"client_ip": format!("49.36.{}.{}", i / 250, i % 250 + 1)}))
            .collect();
        let mut body = json!({"requestId": "2", "body": json!({"rows": rows}).to_string(), "base64Encoded": false, "mimeType": "application/json"});
        let _ = r.redact_cdp_event("Network.responseBody", &mut body);
        for i in 0..1100 {
            let mut h = json!({"X-Real-IP": format!("49.37.{}.{}", i / 250, i % 250 + 1)});
            r.redact_headers(&mut h);
        }
        assert_eq!(r.redact_text("after tangerine-otter-42"), "after [redacted]");
        assert_eq!(r.redact_text("from 49.36.17.201"), "from [redacted]");
    }

    #[test]
    fn only_the_client_address_is_remembered_and_only_whole() {
        let mut r = Redactor::new();
        // A response that echoes X-Forwarded-For with the server's own hop.
        let mut h = json!({"X-Forwarded-For": "49.36.17.201, 151.101.1.69"});
        r.redact_headers(&mut h);
        assert_eq!(h["X-Forwarded-For"], "[redacted], [redacted]");
        assert_eq!(r.redact_text("served by 151.101.1.69"), "served by 151.101.1.69");
        assert_eq!(r.redact_text("from 49.36.17.201"), "from [redacted]");
        // A longer address that only starts or ends like a remembered one.
        assert_eq!(r.redact_text("v 49.36.17.201.5"), "v 49.36.17.201.5");
        assert_eq!(r.redact_text("v 5.49.36.17.201"), "v 5.49.36.17.201");
        let mut h = json!({"X-Client-IP": "2401:4900:1c2a:8f3e::12"});
        r.redact_headers(&mut h);
        assert_eq!(r.redact_text("at 2401:4900:1c2a:8f3e::12 ok"), "at [redacted] ok");
        assert_eq!(
            r.redact_text("at 2401:4900:1c2a:8f3e::12:5 ok"),
            "at 2401:4900:1c2a:8f3e::12:5 ok"
        );
        assert_eq!(
            r.redact_text("at 12:2401:4900:1c2a:8f3e::12 ok"),
            "at 12:2401:4900:1c2a:8f3e::12 ok"
        );
        // A `:` or a word next to it is not a longer address.
        for (text, out) in [
            (
                "2401:4900:1c2a:8f3e::12: connection refused",
                "[redacted]: connection refused",
            ),
            ("peer=2401:4900:1c2a:8f3e::12:", "peer=[redacted]:"),
            ("seen at:2401:4900:1c2a:8f3e::12", "seen at:[redacted]"),
            ("src 2401:4900:1c2a:8f3e::12:dst", "src [redacted]:dst"),
        ] {
            assert_eq!(r.redact_text(text), out, "{text}");
        }
    }

    #[test]
    fn a_forwarded_for_in_a_response_is_remembered_as_in_a_request() {
        // On real pages a response's `X-Forwarded-For` echoes the person's
        // address; one that holds only a server's masks that one elsewhere.
        let mut r = Redactor::new();
        let mut event = json!({"requestId": "1", "type": "XHR", "response": {"url": "https://a.test/", "status": 200, "headers": {"X-Forwarded-For": "151.101.1.69, 151.101.1.70"}, "mimeType": "text/html", "protocol": "h2"}});
        assert_eq!(
            r.redact_cdp_event("Network.responseReceived", &mut event),
            Verdict::Keep
        );
        assert_eq!(
            event["response"]["headers"]["X-Forwarded-For"],
            "[redacted], [redacted]"
        );
        assert_eq!(
            r.redact_text("server 151.101.1.69 and 151.101.1.70 ok"),
            "server [redacted] and 151.101.1.70 ok"
        );
    }

    #[test]
    fn addresses_in_data_never_take_the_slots_of_header_addresses() {
        let mut r = Redactor::new();
        let rows: Vec<Value> = (1..=40)
            .map(|i| json!({"client_ip": format!("49.36.2.{i}")}))
            .collect();
        let mut body = json!({"requestId": "1", "body": json!({"rows": rows}).to_string(), "base64Encoded": false, "mimeType": "application/json"});
        let _ = r.redact_cdp_event("Network.responseBody", &mut body);
        let mut event = json!({"requestId": "2", "type": "XHR", "response": {"url": "https://a.test/", "status": 200, "headers": {"X-Client-IP": "49.36.17.201"}, "mimeType": "text/html", "protocol": "h2"}});
        assert_eq!(
            r.redact_cdp_event("Network.responseReceived", &mut event),
            Verdict::Keep
        );
        assert_eq!(r.redact_text("from 49.36.17.201"), "from [redacted]");
    }

    #[test]
    fn token_shapes() {
        let mut r = Redactor::new();
        for secret in [
            "sk-proj-abcdefghijklmnopqrstuvwx",
            "sk-ant-api03-abcdefghijklmnopqrstu",
            "ASIAABCDEFGHIJKLMNOP",
            "hf_abcdefghijklmnopqrstuvwxyzABCDEF",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEow\n-----END RSA PRIVATE KEY-----",
        ] {
            let out = r.redact_text(&format!("key is {secret} ok"));
            assert_eq!(out, "key is [redacted] ok", "{secret}");
        }
    }

    #[test]
    fn already_masked_check_is_exact() {
        let mut r = Redactor::new();
        assert_eq!(r.redact_text("password=[hunter2]"), "password=[redacted]");
    }

    #[test]
    fn authorization_in_text_keeps_its_scheme() {
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_text("curl -H 'Authorization: Basic dXNlcjpwYXNz' https://a.test/"),
            "curl -H 'Authorization: Basic [redacted]' https://a.test/"
        );
        assert_eq!(
            r.redact_text("Authorization: Bearer abcdefghijklmnopqrstuvwxyz"),
            "Authorization: Bearer [redacted]"
        );
        assert_eq!(
            r.redact_text(r#"{"Authorization": "Bearer abcdefghijklmnop"}"#),
            r#"{"Authorization":"Bearer [redacted]"}"#
        );
        assert_eq!(
            r.redact_text("Authorization: Bearer [redacted]"),
            "Authorization: Bearer [redacted]"
        );
    }

    #[test]
    fn partly_masked_values_are_masked_whole() {
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_text("credentials=AKIAIOSFODNN7EXAMPLE:wJalrXUtnFEMIK7MDENGbPxRfiCYEXAMPLEKEY"),
            "credentials=[redacted]"
        );
        // The part not caught by shape is remembered on its own.
        assert_eq!(
            r.redact_text("secret wJalrXUtnFEMIK7MDENGbPxRfiCYEXAMPLEKEY again"),
            "secret [redacted] again"
        );
        assert_eq!(r.redact_text("password=[redacted]tail"), "password=[redacted]");
        let mut v = json!({"password": "[redacted]tail", "token": "Bearer [redacted]", "pin": MASK});
        r.redact_json(&mut v);
        assert_eq!(
            v,
            json!({"password": MASK, "token": "Bearer [redacted]", "pin": MASK})
        );
    }

    #[test]
    fn ordinary_leaves_under_a_sensitive_parent_are_not_remembered() {
        let mut r = Redactor::new();
        let mut v = json!({"session": {"expires_at": "2026-12-24T10:00:00.000Z", "user_id": 123456789012i64,
            "home": "https://app.example.com/dashboard", "id": "sess-00000001-abcdef", "token": "short1"}});
        r.redact_json(&mut v);
        // A fact about the session is kept; its id and token are masked.
        assert_eq!(v["session"]["expires_at"], "2026-12-24T10:00:00.000Z");
        assert_eq!(v["session"]["token"], MASK);
        assert_eq!(
            r.redact_text("at 2026-12-24T10:00:00.000Z user 123456789012 https://app.example.com/dashboard"),
            "at 2026-12-24T10:00:00.000Z user 123456789012 https://app.example.com/dashboard"
        );
        assert_eq!(r.redact_text("id sess-00000001-abcdef"), "id [redacted]");
    }

    #[test]
    fn remembered_values_match_whole_tokens_only() {
        let mut r = Redactor::new();
        let mut v = json!({"token": "123456789012"});
        r.redact_json(&mut v);
        assert_eq!(r.redact_text("id 9123456789012345"), "id 9123456789012345");
        assert_eq!(r.redact_text("id 123456789012."), "id [redacted].");
    }

    #[test]
    fn short_passwords_are_remembered() {
        let mut r = Redactor::new();
        let _ = r.redact_body(
            r#"{"email":"a@b.c","password":"hunter2"}"#,
            Some("application/json"),
        );
        assert_eq!(
            r.redact_text("debug login a@b.c hunter2 / hunter22"),
            "debug login a@b.c [redacted] / hunter22"
        );
        assert_eq!(
            r.redact_url("https://a.test/api?u=a&p=hunter2"),
            "https://a.test/api?u=a&p=[redacted]"
        );
        // Placeholders in password fields are not.
        let _ = r.redact_body(r#"{"password":"undefined"}"#, Some("application/json"));
        assert_eq!(r.redact_text("value was undefined"), "value was undefined");
    }

    #[test]
    fn signatures_are_not_remembered_and_the_cap_forgets_oldest() {
        let mut r = Redactor::new();
        for i in 0..1100 {
            let _ = r.redact_url(&format!(
                "https://bucket.s3.amazonaws.com/img{i}.png?X-Amz-Signature=deadbeef{i:08}cafebabe"
            ));
        }
        assert_eq!(
            r.redact_text("sig deadbeef00000001cafebabe"),
            "sig deadbeef00000001cafebabe"
        );
        for i in 0..1100 {
            let mut h = json!({"X-Api-Key": format!("key-{i:08}-abcdef")});
            r.redact_headers(&mut h);
        }
        let mut h = json!({"Authorization": "Bearer NEWTOKEN_abc123def456ghi789"});
        r.redact_headers(&mut h);
        assert_eq!(
            r.redact_text(r#"{"note": "NEWTOKEN_abc123def456ghi789"}"#),
            r#"{"note":"[redacted]"}"#
        );
    }

    #[test]
    fn ordinary_keys_and_prose_in_text() {
        let mut r = Redactor::new();
        for text in [
            "tokenizer: bert-base",
            "tokens: 1500",
            "secretary: Bob",
            "signatureAlgorithm: RS256",
            "Invalid password: must be 8 characters",
            "password: required",
            "https://a.test/x?q=1&tokenizer=bert",
        ] {
            assert_eq!(r.redact_text(text), text);
        }
        assert_eq!(r.count(), 0);
        let mut v = json!({"tokens": 1500, "refreshTokens": 3});
        r.redact_json(&mut v);
        assert_eq!(v, json!({"tokens": 1500, "refreshTokens": 3}));
    }

    #[test]
    fn session_cookies_and_escaped_json_in_text() {
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_text("document.cookie: _myapp_session=abcDEF123ghiJKL456--deadbeef; theme=dark"),
            "document.cookie: _myapp_session=[redacted]; theme=dark"
        );
        assert_eq!(
            r.redact_text("cookie connect.sid=s%3Aabc123def456.ghi; laravel_session=eyJpdiI6IkFCQyJ9"),
            "cookie connect.sid=[redacted]; laravel_session=[redacted]"
        );
        assert_eq!(
            r.redact_text(r#"body {\"password\":\"SECRET_ESC\",\"x\":1}"#),
            r#"body {\"password\":\"[redacted]\",\"x\":1}"#
        );
        let mut h = json!({"Cookie": "_myapp_session=abcDEF123ghiJKL456--deadbeef"});
        r.redact_headers(&mut h);
        assert_eq!(
            r.redact_text("again abcDEF123ghiJKL456--deadbeef"),
            "again [redacted]"
        );
    }

    #[test]
    fn connection_strings_in_text() {
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_text("connect ECONNREFUSED postgres://admin:S3cretPass@db:5432/app"),
            "connect ECONNREFUSED postgres://admin:[redacted]@db:5432/app"
        );
        assert_eq!(
            r.redact_text("mongodb+srv://app:pw-123456@cluster0.x.net/db and redis://:hunter22@cache:6379"),
            "mongodb+srv://app:[redacted]@cluster0.x.net/db and redis://:[redacted]@cache:6379"
        );
        assert_eq!(
            r.redact_text("s3://AKIAIOSFODNN7EXAMPLE:wJalrXUtnFEMIK7MDENG@bucket/key"),
            "s3://[redacted]:[redacted]@bucket/key"
        );
    }

    #[test]
    fn console_map_entries() {
        let mut r = Redactor::new();
        let mut v = json!({"type": "object", "subtype": "map", "preview": {"entries": [
            {"key": {"type": "string", "description": "password"}, "value": {"type": "string", "description": "hunter2"}},
            {"key": {"type": "string", "description": "theme"}, "value": {"type": "string", "description": "dark"}}
        ]}});
        r.redact_json(&mut v);
        let entries = &v["preview"]["entries"];
        assert_eq!(entries[0]["value"]["description"], MASK);
        assert_eq!(entries[0]["value"]["type"], "string");
        assert_eq!(entries[1]["value"]["description"], "dark");
    }

    #[test]
    fn auth_challenges_cors_and_custom_auth_headers() {
        let mut r = Redactor::new();
        let mut h = json!({
            "Access-Control-Allow-Credentials": "true",
            "Access-Control-Allow-Headers": "Authorization, X-Api-Key",
            "WWW-Authenticate": "Bearer realm=\"example.com\", error=\"invalid_token\"",
            "X-Custom-Auth": "Bearer SECRET12345",
            "X-Foo": "Bearer SECRET12345"
        });
        r.redact_headers(&mut h);
        assert_eq!(h["Access-Control-Allow-Credentials"], "true");
        assert_eq!(h["Access-Control-Allow-Headers"], "Authorization, X-Api-Key");
        assert_eq!(
            h["WWW-Authenticate"],
            "Bearer realm=\"example.com\", error=\"invalid_token\""
        );
        assert_eq!(h["X-Custom-Auth"], "Bearer [redacted]");
        assert_eq!(h["X-Foo"], "Bearer [redacted]");
        assert_eq!(
            r.redact_text("Bearer realm=example.com"),
            "Bearer realm=example.com"
        );
    }

    #[test]
    fn more_token_shapes() {
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_text("using ya29.a0AfH6SMBx3abcdefGHIJKLmnopQRSTuv for drive"),
            "using [redacted] for drive"
        );
        assert_eq!(
            r.redact_text("key: -----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC"),
            "key: [redacted]"
        );
    }

    #[test]
    fn console_previews_of_secret_objects_and_arrays() {
        let mut r = Redactor::new();
        let mut v = json!({"type": "object", "preview": {"type": "object", "properties": [
            {"name": "password", "type": "object", "subtype": "array", "value": "Array(1)",
                "valuePreview": {"type": "object", "subtype": "array", "properties": [
                    {"name": "0", "type": "string", "value": "SECRET_ARR"}]}},
            {"name": "session", "type": "object", "value": "Object",
                "valuePreview": {"type": "object", "properties": [
                    {"name": "id", "type": "string", "value": "SECRET_SESS"}]}}
        ]}});
        r.redact_json(&mut v);
        assert!(!v.to_string().contains("SECRET"), "{v}");
        let session = &v["preview"]["properties"][1]["valuePreview"]["properties"][0];
        assert_eq!(session["name"], "id");
        assert_eq!(session["type"], "string");
    }

    #[test]
    fn ordinary_data_named_like_secrets() {
        let mut r = Redactor::new();
        let mut v = json!({
            "ticket": {"subject": "Printer broken", "priority": "urgent"},
            "tokenUsage": {"promptTokens": 10, "completionTokens": 20},
            "prompt_tokens_details": {"cached_tokens": 0}
        });
        r.redact_json(&mut v);
        assert_eq!(v["ticket"]["subject"], "Printer broken");
        assert_eq!(v["tokenUsage"]["promptTokens"], 10);
        assert_eq!(v["prompt_tokens_details"]["cached_tokens"], 0);
    }

    #[test]
    fn card_numbers_and_recovery_codes() {
        let mut r = Redactor::new();
        let mut v = json!({"card": {"number": "4111 1111 1111 1111", "cvc": "737"},
            "pan": 5555555555554444u64, "recovery_codes": ["abcd-1234", "efgh-5678"],
            "order": {"number": "1234567890123"}, "page": {"number": 2}});
        r.redact_json(&mut v);
        assert_eq!(
            v,
            json!({"card": {"number": MASK, "cvc": MASK}, "pan": MASK, "recovery_codes": [MASK, MASK],
                "order": {"number": "1234567890123"}, "page": {"number": 2}})
        );
        assert_eq!(
            r.redact_body("card[number]=4242424242424242&card[exp_month]=12", None),
            "card[number]=[redacted]&card[exp_month]=12"
        );
    }

    #[test]
    fn graphql_variables_are_kept() {
        let mut r = Redactor::new();
        let query = "mutation Login($password: String!, $otp: String) { login(password: $password, otp: $otp) { token } }";
        assert_eq!(r.redact_text(query), query);
        assert_eq!(r.redact_text("$password = 'hunter2'"), "$password = '[redacted]'");
        assert_eq!(
            r.redact_text(r#"login(password: "hunter2")"#),
            r#"login(password: "[redacted]")"#
        );
    }

    #[test]
    fn a_private_key_without_its_end_line_does_not_mask_the_rest() {
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_text("config:\n-----BEGIN PRIVATE KEY-----\n(paste yours here)\n\nThen run setup."),
            "config:\n[redacted](paste yours here)\n\nThen run setup."
        );
        assert_eq!(
            r.redact_text(
                "PRIVATE_KEY=\"-----BEGIN PRIVATE KEY----- MIIEvQIB ADANBgkq -----END PRIVATE KEY-----\" ok"
            ),
            "PRIVATE_KEY=\"[redacted]\" ok"
        );
        assert_eq!(
            r.redact_text("{\\\"key\\\":\\\"-----BEGIN EC PRIVATE KEY-----\\\\nMHcCAQEE\\\\nIDx9\\\\n-----END EC PRIVATE KEY-----\\\\n\\\"}"),
            "{\\\"key\\\":\\\"[redacted]\\\\n\\\"}"
        );
    }

    #[test]
    fn prose_after_a_key_and_text_after_a_mask() {
        let mut r = Redactor::new();
        for text in [
            "password: String must contain at least 8 character(s)",
            "Error: token: expected string, received undefined",
            "The token: it must be random.",
        ] {
            assert_eq!(r.redact_text(text), text);
        }
        let mut h = json!({"Link": "<https://cdn.test/a.js?token=SECRET_L>; rel=preload"});
        r.redact_headers(&mut h);
        assert_eq!(h["Link"], "<https://cdn.test/a.js?token=[redacted]>; rel=preload");
        assert_eq!(r.count(), 1);
    }

    #[test]
    fn url_keys_include_referer_and_data_urls() {
        let mut r = Redactor::new();
        let mut v = json!({"referer": "https://a.test/?code=SECRET_REF",
            "url": "data:text/html,<a href='?token=SECRET_DATA'>"});
        r.redact_json(&mut v);
        assert!(!v.to_string().contains("SECRET"), "{v}");
        assert_eq!(v["referer"], "https://a.test/?code=[redacted]");
    }

    #[test]
    fn card_fields_under_common_names() {
        let mut r = Redactor::new();
        let mut v = json!({"cardCvv": "123", "card_cvv": "456", "cvv2": "789", "cvvCode": "321",
            "cardCvc": "654", "cvvNumber": "111", "card_no": "4111111111111111", "cardNo": 4111111111111111u64,
            "ccnum": "4111111111111111", "creditCard": "4111111111111111", "card": "4242 4242 4242 4242",
            "cardType": "visa", "ccname": "Sam", "card_last4": "4242"});
        r.redact_json(&mut v);
        for key in [
            "cardCvv",
            "card_cvv",
            "cvv2",
            "cvvCode",
            "cardCvc",
            "cvvNumber",
            "card_no",
            "cardNo",
            "ccnum",
            "creditCard",
            "card",
        ] {
            assert_eq!(v[key], MASK, "{key}");
        }
        assert_eq!(v["cardType"], "visa");
        assert_eq!(v["ccname"], "Sam");
        assert_eq!(v["card_last4"], "4242");
        assert_eq!(
            r.redact_body(
                "txnid=t1&ccnum=5555555555554444&ccname=Sam&ccvv=123&ccexpmon=05",
                None
            ),
            "txnid=t1&ccnum=[redacted]&ccname=Sam&ccvv=[redacted]&ccexpmon=05"
        );
    }

    #[test]
    fn password_pin_and_otp_spellings_in_json() {
        let mut r = Redactor::new();
        let mut v = json!({"pass1": "a", "pass2": "b", "newPwd": "c", "confirmPwd": "d", "user_pass": "e",
            "mpin": "1234", "upiPin": "123456", "transactionPin": "2222", "emailOtp": "1", "mobile_otp": "2",
            "otpValue": "3", "otp1": "4", "pincode": "560001", "footprint": "keep", "bypass": "on"});
        r.redact_json(&mut v);
        assert_eq!(
            v,
            json!({"pass1": MASK, "pass2": MASK, "newPwd": MASK, "confirmPwd": MASK, "user_pass": MASK,
                "mpin": MASK, "upiPin": MASK, "transactionPin": MASK, "emailOtp": MASK, "mobile_otp": MASK,
                "otpValue": MASK, "otp1": MASK, "pincode": "560001", "footprint": "keep", "bypass": "on"})
        );
        let mut h = json!({"X-GitHub-OTP": "123456", "X-MFA-Code": "654321", "X-TOTP": "111222"});
        r.redact_headers(&mut h);
        assert_eq!(
            h,
            json!({"X-GitHub-OTP": MASK, "X-MFA-Code": MASK, "X-TOTP": MASK})
        );
    }

    #[test]
    fn metadata_about_secrets_is_kept_and_not_remembered() {
        let mut r = Redactor::new();
        let mut v = json!({"passwordStrength": "strong", "passwordPolicy": {"minLength": 8},
            "secretName": "prod/db/creds", "password_mode": "manual",
            "tokenUrl": "https://auth.example.com/oauth/token", "token_expires_at": "2026-12-24T10:00:00.000Z",
            "access_token_expires_in": 3600});
        let before = v.clone();
        r.redact_json(&mut v);
        assert_eq!(v, before);
        assert_eq!(r.count(), 0);
        // Under a sensitive key, URLs, timestamps and plain words are masked
        // there but not remembered elsewhere.
        let mut v = json!({"password": "manual", "token": "https://auth.example.com/oauth/token",
            "secret": "2026-12-24T10:00:00.000Z"});
        r.redact_json(&mut v);
        assert_eq!(v, json!({"password": MASK, "token": MASK, "secret": MASK}));
        let text =
            "<strong>see the manual</strong> https://auth.example.com/oauth/token 2026-12-24T10:00:00.000Z";
        assert_eq!(r.redact_text(text), text);
    }

    #[test]
    fn name_and_value_pairs() {
        let mut r = Redactor::new();
        let mut v = json!({"settings": [{"key": "smtp_password", "value": "hunter2"}, {"key": "theme", "value": "dark"},
                {"field": "otp", "value": 123456}, {"param": "api_key", "value": "k-123"}],
            "entries": [["email", "a@b.c"], ["password", "hunter2"], ["remember", true]],
            "headers": [["Authorization", "Bearer abcdefgh1234"], ["Accept", "*/*"]]});
        r.redact_json(&mut v);
        assert_eq!(
            v,
            json!({"settings": [{"key": "smtp_password", "value": MASK}, {"key": "theme", "value": "dark"},
                    {"field": "otp", "value": MASK}, {"param": "api_key", "value": MASK}],
                "entries": [["email", "a@b.c"], ["password", MASK], ["remember", true]],
                "headers": [["Authorization", MASK], ["Accept", "*/*"]]})
        );
    }

    #[test]
    fn console_preview_of_a_name_and_value_array() {
        let mut r = Redactor::new();
        let pair = |name: &str, value: &str| {
            json!({"type": "object", "subtype": "array", "properties": [
                {"name": "0", "type": "string", "value": name}, {"name": "1", "type": "string", "value": value}]})
        };
        let mut v = json!({"type": "object", "subtype": "array", "preview": {"type": "object", "subtype": "array",
            "properties": [
                {"name": "0", "type": "object", "value": "Array(2)", "valuePreview": pair("email", "a@b.c")},
                {"name": "1", "type": "object", "value": "Array(2)", "valuePreview": pair("password", "hunter2!")}]}});
        r.redact_json(&mut v);
        let properties = &v["preview"]["properties"];
        assert_eq!(properties[0]["valuePreview"]["properties"][1]["value"], "a@b.c");
        assert_eq!(
            properties[1]["valuePreview"]["properties"][0]["value"],
            "password"
        );
        assert_eq!(properties[1]["valuePreview"]["properties"][1]["value"], MASK);
    }

    #[test]
    fn oauth_codes_in_json_bodies() {
        let mut r = Redactor::new();
        for mut v in [
            json!({"grant_type": "authorization_code", "code": "4/0AX4XfWhabc", "redirect_uri": "https://a.test/cb"}),
            json!({"code": "4/0AeanS0aBcDeFgHiJ", "redirectUri": "https://app.test/cb"}),
            json!({"code": "SplxlOBeZQQYbYS6WxSbIA1", "state": "af0ifjsldkj"}),
        ] {
            r.redact_json(&mut v);
            assert_eq!(v["code"], MASK, "{v}");
        }
        let mut v = json!({"error": {"code": "ERR_NETWORK", "state": "failed"}, "code": 404});
        r.redact_json(&mut v);
        assert_eq!(
            v,
            json!({"error": {"code": "ERR_NETWORK", "state": "failed"}, "code": 404})
        );
    }

    #[test]
    fn more_secret_and_personal_names_in_json() {
        let mut r = Redactor::new();
        let mut v = json!({"_csrf": "a", "csrf": "b", "encryptionKey": "c", "masterKey": "d", "license_key": "e",
            "accountKey": "f", "aadhaar": "1234 5678 9012", "pan_number": "ABCDE1234F", "account_number": "5010",
            "accountNumber": "5011", "iban": "DE89370400440532013000", "passportNumber": "K1234567",
            "ifsc": "HDFC0001234", "publicKey": "pk", "queryKey": ["todos"], "keyboard": "us"});
        r.redact_json(&mut v);
        for key in [
            "_csrf",
            "csrf",
            "encryptionKey",
            "masterKey",
            "license_key",
            "accountKey",
            "aadhaar",
            "pan_number",
            "account_number",
            "accountNumber",
            "iban",
            "passportNumber",
        ] {
            assert_eq!(v[key], MASK, "{key}");
        }
        assert_eq!(v["ifsc"], "HDFC0001234");
        assert_eq!(v["publicKey"], "pk");
        assert_eq!(v["queryKey"], json!(["todos"]));
        assert_eq!(v["keyboard"], "us");
    }

    #[test]
    fn authorization_in_json_keeps_its_scheme() {
        let mut r = Redactor::new();
        let mut v = json!({"headers": {"Authorization": "Bearer abcdefgh1234", "auth": "hunter2 words"}});
        r.redact_json(&mut v);
        assert_eq!(
            v,
            json!({"headers": {"Authorization": "Bearer [redacted]", "auth": MASK}})
        );
    }

    #[test]
    fn keys_that_redact_alike_are_numbered_in_order() {
        let mut r = Redactor::new();
        let mut v = json!({
            "sk_live_abcdefghij1234567890": 1,
            "[redacted] #3": 2,
            "sk_live_zyxwvutsrq0987654321": 3,
            "sk_live_qwertyuiop1122334455": 4,
            "sk_live_asdfghjklz5566778899": 5
        });
        r.redact_json(&mut v);
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "[redacted]",
                "[redacted] #3",
                "[redacted] #2",
                "[redacted] #4",
                "[redacted] #5"
            ]
        );
        assert_eq!(v["[redacted] #3"], 2, "{v}");
    }
}
