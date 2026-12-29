//! Secrets seen earlier in a session, masked wherever they appear again.
//!
//! What is remembered depends on where a value was found ([`Recall`]): values
//! under password-like keys are remembered from six characters, other values
//! only when they look like a token, so ordinary words such as "undefined" or
//! "authentication" never become masks. URLs, timestamps, paths and short
//! plain words are never remembered, whatever their key. A remembered value is
//! masked only as a whole token, never inside a longer one.
//!
//! At most [`MAX_ENTRIES`] values are kept; the oldest are forgotten first.
//! Values longer than [`MAX_VALUE_LEN`] are not kept: they are rarely repeated
//! verbatim.
//!
//! Values are found with Aho-Corasick automatons in two tiers: the newest
//! values sit in a small tier, searched value by value while that is cheaper
//! than building its automaton (a few short lookups between inserts) and
//! through the automaton otherwise, and are moved into the large tier in
//! batches, so a long session that keeps meeting new secrets
//! does not rebuild the large automaton each time. The automatons hold only
//! the last [`INDEXED_SUFFIX`] bytes of each value, and a match is confirmed
//! against the whole value, so long tokens do not make them costly to build.
//! Suffixes rather than prefixes, because tokens of one kind often share a
//! prefix (a JWT header, `sk_live_`) but end randomly.
//!
//! Before either tier is searched, one pass over the text looks up the last
//! [`GRAM`] bytes before every position in a bit table of the last bytes of
//! every value ([`EndFilter`]); the automatons then read only the stretches
//! before the positions where a value could end, which in ordinary text are
//! few. They find there the same matches, in the same order, as they would
//! reading the whole text.
//!
//! The work per text is bounded: every candidate match costs one unit of a
//! budget of [`BUDGET_PER_BYTE`] units per byte. Ordinary text spends almost
//! nothing; pathological text (megabytes of one repeated character that many
//! remembered values also consist of) can exhaust it, and then the rest is
//! checked by looking up each whitespace- or punctuation-delimited run whole,
//! which is linear but misses values with spaces or brackets inside.

use aho_corasick::{AhoCorasick, AhoCorasickKind};
use std::collections::{HashSet, VecDeque};
use std::ops::Range;

/// Values shorter than this are remembered only under password-like keys.
const MIN_TOKEN_LEN: usize = 12;
/// Values under password-like keys shorter than this are never remembered.
const MIN_PASSWORD_LEN: usize = 6;
/// Plain words of letters only, up to this long, are not remembered even
/// under password-like keys: `manual`, `strong` and `default` would otherwise
/// mask ordinary text everywhere.
const MAX_PLAIN_WORD_LEN: usize = 8;
/// At most this many values are remembered per session.
const MAX_ENTRIES: usize = 1024;
/// At most this many values are kept apart for the passes that mask more
/// than the ordinary rules ([`SecretMemory::remember_added`]).
const MAX_ADDED: usize = 1024;
/// Values remembered from WebSocket messages, apart from the others
/// ([`SecretMemory::remember_from_frames`]).
const MAX_FROM_FRAMES: usize = 1024;
/// At most this many IP addresses are remembered from client headers
/// ([`Recall::HeaderAddress`]), and as many again from data: client keys in
/// bodies, queries and WebSocket messages ([`Recall::Address`]), apart from
/// the other values. The person's own address mostly comes from the first
/// responses' client headers (`X-Client-IP`, `X-Forwarded-For`); its slots
/// are its own, so a page listing many client addresses in its data never
/// keeps it out, and no address ever pushes a secret out.
const MAX_ADDRESSES: usize = 16;
/// Longer values are not remembered. Large JSON Web Tokens are still found by shape.
const MAX_VALUE_LEN: usize = 4096;
/// How many new values wait in the small tier before a batch moves to the large one.
const RECENT_BATCH: usize = 64;
/// How many trailing bytes of each value the automatons hold.
const INDEXED_SUFFIX: usize = 64;
/// Candidate matches examined per byte of text before the scan falls back to
/// whole-run lookups.
const BUDGET_PER_BYTE: usize = 2;
/// Candidate matches every text may examine, however short.
const BUDGET_BASE: usize = 4096;
/// The small tier is searched value by value, without building an automaton,
/// until the searches since its last change have cost about this much (values
/// times text bytes): a few lookups between inserts stay cheap, and many
/// lookups in a row pay for one build.
const DIRECT_SEARCH_WORK: usize = 1 << 16;
/// What one value costs a direct search at least, however short the text.
const DIRECT_SEARCH_MIN_COST: usize = 64;
/// How many bytes at the end of each value the [`EndFilter`] holds.
const GRAM: usize = 6;
/// The [`EndFilter`] holds `2^FILTER_BITS` bits (32 KiB).
const FILTER_BITS: u32 = 18;

/// Placeholders and words that sit in password fields without being passwords.
const NOT_PASSWORDS: [&str; 16] = [
    "undefined",
    "null",
    "true",
    "false",
    "none",
    "empty",
    "password",
    "changeme",
    "[redacted]",
    "redacted",
    "hidden",
    "secret",
    "invalid",
    "required",
    "missing",
    "unknown",
];

/// Whether, and how readily, a masked value is remembered for the by-value pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recall {
    /// Single-use values, such as request signatures and most cookies.
    Never,
    /// Values found under a sensitive parent but not under a sensitive key of
    /// their own (`{"session": {"expires_at": …}}`): only random-looking ones.
    IfOpaque,
    /// The default: values that look like tokens.
    IfTokenLike,
    /// Values under password-like keys: anything that could be a password.
    IfPasswordLike,
    /// The IP address of the person's machine, from a client key in data
    /// (`client_ip`): remembered whatever its length, if it is one address.
    Address,
    /// The same, from a client header (`X-Real-IP`, `X-Forwarded-For`), with
    /// slots of its own ([`MAX_ADDRESSES`]).
    HeaderAddress,
}

#[derive(Debug)]
pub struct SecretMemory {
    /// Every remembered value, for exact lookups.
    known: HashSet<String>,
    /// How many values were remembered so far.
    generation: u64,
    /// While set, nothing more is remembered ([`SecretMemory::remember`]).
    pub(super) frozen: bool,
    /// Older values, oldest first, in the large automaton.
    settled: Tier,
    /// The newest values, in the small tier.
    recent: Tier,
    /// Values only the passes that mask more than the ordinary rules
    /// remembered, oldest first, with a budget of their own
    /// ([`SecretMemory::remember_added`]): they never push out a value the
    /// ordinary rules remembered, so those are kept exactly as long as
    /// without them.
    added: Tier,
    /// The values of `known` that only `added` holds: the ordinary rules
    /// remember one of them as they would a new value.
    added_only: HashSet<String>,
    /// Values only WebSocket messages gave, oldest first, with a budget of
    /// their own ([`SecretMemory::remember_from_frames`]): a chatty socket
    /// never pushes out a value the rest of the session gave.
    frames: Tier,
    /// The values of `known` that only `frames` holds.
    frames_only: HashSet<String>,
    /// IP addresses of the person's machine, with a budget of their own
    /// ([`SecretMemory::remember_address`]).
    addresses: Tier,
    /// How many of `addresses` came from headers, and how many from data.
    header_addresses: usize,
    data_addresses: usize,
    /// Where in a text a value of either tier could end.
    filter: EndFilter,
    /// The stretches of the last text the automatons read, kept for reuse.
    stretches: Vec<Range<usize>>,
}

impl Default for SecretMemory {
    fn default() -> Self {
        Self {
            known: HashSet::new(),
            generation: 0,
            frozen: false,
            // Searched often and rebuilt rarely: always through its automaton.
            settled: Tier::new(0),
            // Changed on every insert: short texts are searched value by value,
            // and the automaton is built only for long ones.
            recent: Tier::new(DIRECT_SEARCH_WORK),
            added: Tier::new(DIRECT_SEARCH_WORK),
            added_only: HashSet::new(),
            frames: Tier::new(DIRECT_SEARCH_WORK),
            frames_only: HashSet::new(),
            addresses: Tier::new(DIRECT_SEARCH_WORK),
            header_addresses: 0,
            data_addresses: 0,
            filter: EndFilter::default(),
            stretches: Vec::new(),
        }
    }
}

/// Which values a search finds: all but those only WebSocket messages
/// gave, or those only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tiers {
    Ordinary,
    Frames,
}

/// The last [`GRAM`] bytes of every value of both tiers, hashed into a bit
/// table: where the [`GRAM`] bytes before a position of a text are not in it,
/// no value ends there. Other bytes may share a bit (and cost a look), but a
/// value's own are never missing, so nothing is found that the automatons
/// would not find reading the whole text, and nothing is missed.
#[derive(Debug, Default)]
struct EndFilter {
    /// `2^FILTER_BITS` bits, allocated with the first value.
    bits: Vec<u64>,
    /// A value shorter than [`GRAM`] bytes is remembered: it could end anywhere.
    everywhere: bool,
    /// The tiers' versions the bits were set from.
    versions: (u64, u64, u64, u64, u64),
    /// Read every text whole, as before the filter, to compare with.
    #[cfg(test)]
    off: bool,
}

impl EndFilter {
    /// Sets the bits from the values of both tiers, if they changed since.
    fn update(&mut self, settled: &Tier, recent: &Tier, added: &Tier, frames: &Tier, addresses: &Tier) {
        let versions = (
            settled.version,
            recent.version,
            added.version,
            frames.version,
            addresses.version,
        );
        if self.versions == versions {
            return;
        }
        self.versions = versions;
        self.everywhere = false;
        if self.bits.is_empty() {
            self.bits = vec![0; 1 << (FILTER_BITS - 6)];
        } else {
            self.bits.fill(0);
        }
        for value in settled
            .values
            .iter()
            .chain(&recent.values)
            .chain(&added.values)
            .chain(&frames.values)
            .chain(&addresses.values)
        {
            let bytes = value.as_bytes();
            if bytes.len() < GRAM {
                self.everywhere = true;
                return;
            }
            let slot = filter_slot(gram(&bytes[bytes.len() - GRAM..]));
            self.bits[slot >> 6] |= 1 << (slot & 63);
        }
    }

    /// Sets `out` to the stretches of `text` an automaton must read to find
    /// every value that ends in it: from [`INDEXED_SUFFIX`] bytes before each
    /// position where a value could end up to that position, joined where
    /// they meet.
    fn stretches(&self, text: &[u8], out: &mut Vec<Range<usize>>) {
        out.clear();
        #[cfg(test)]
        if self.off {
            out.push(0..text.len());
            return;
        }
        if self.everywhere {
            out.push(0..text.len());
            return;
        }
        if self.bits.is_empty() || text.len() < GRAM {
            return;
        }
        let mut window = gram(&text[..GRAM - 1]);
        for (end, &byte) in text.iter().enumerate().skip(GRAM - 1).map(|(i, b)| (i + 1, b)) {
            window = ((window << 8) | u64::from(byte)) & GRAM_MASK;
            let slot = filter_slot(window);
            if self.bits[slot >> 6] & (1 << (slot & 63)) == 0 {
                continue;
            }
            let start = end.saturating_sub(INDEXED_SUFFIX);
            match out.last_mut() {
                Some(last) if start <= last.end => last.end = end,
                _ => out.push(start..end),
            }
        }
    }
}

/// The low [`GRAM`] bytes of a rolling window.
const GRAM_MASK: u64 = (1 << (8 * GRAM)) - 1;

/// Up to [`GRAM`] bytes as a number, first byte highest.
fn gram(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0, |window, &byte| (window << 8) | u64::from(byte))
}

/// The bit of the [`EndFilter`] a gram sets.
fn filter_slot(gram: u64) -> usize {
    (gram.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - FILTER_BITS)) as usize
}

/// A list of values and the automaton that finds them, built on first use.
#[derive(Debug)]
struct Tier {
    values: VecDeque<String>,
    matcher: Option<AhoCorasick>,
    /// Whether the automaton counts as built since the last change: it is
    /// built when first needed, but the choice between it and a direct
    /// search goes by when it was first called for, read or not.
    built: bool,
    /// Counts changes, for the [`EndFilter`].
    version: u64,
    /// How much direct searching is allowed between changes (0: never).
    direct_search_work: usize,
    /// How much of it is left since the last change.
    direct_search_left: usize,
}

/// What a search found, and whether it looked at the whole text.
#[derive(Default)]
struct Found {
    spans: Vec<Range<usize>>,
    /// The budget ran out before the whole text was searched.
    exhausted: bool,
}

impl Tier {
    fn new(direct_search_work: usize) -> Self {
        Self {
            values: VecDeque::new(),
            matcher: None,
            built: false,
            version: 0,
            direct_search_work,
            direct_search_left: direct_search_work,
        }
    }

    fn push(&mut self, value: String) {
        self.values.push_back(value);
        self.invalidate();
    }

    /// Drops the automaton after a change; it is rebuilt when next needed.
    fn invalidate(&mut self) {
        self.matcher = None;
        self.built = false;
        self.version += 1;
        self.direct_search_left = self.direct_search_work;
    }

    /// Adds every whole-token place a value occurs in `text` to `found`,
    /// overlaps included, spending one unit of `budget` per candidate. Only
    /// `stretches` of the text can hold one ([`EndFilter::stretches`]).
    fn search(&mut self, text: &str, stretches: &[Range<usize>], budget: &mut usize, found: &mut Found) {
        if self.values.is_empty() || found.exhausted {
            return;
        }
        let direct_cost = self
            .values
            .len()
            .saturating_mul(text.len().max(DIRECT_SEARCH_MIN_COST));
        if !self.built && direct_cost <= self.direct_search_left {
            self.direct_search_left -= direct_cost;
            if stretches.is_empty() {
                return;
            }
            return self.search_directly(text, budget, found);
        }
        self.built = true;
        if stretches.is_empty() {
            return;
        }
        let values = &self.values;
        let matcher = self.matcher.get_or_insert_with(|| {
            AhoCorasick::builder()
                // Quick to build and to search; both tiers are rebuilt now and then.
                .kind(Some(AhoCorasickKind::ContiguousNFA))
                .build(values.iter().map(|value| indexed_suffix(value)))
                .expect("remembered values form a valid automaton")
        });
        // Pattern IDs follow the order of `values`; a suffix match counts only
        // when the whole value comes before it and stands as a whole token.
        // A stretch starts at least as far before each place a value could
        // end as the longest suffix, so the automaton is in the same state
        // there as if it had read the text from its start, and reports the
        // same matches in the same order.
        for stretch in stretches {
            let offset = stretch.start;
            for m in matcher.find_overlapping_iter(&text.as_bytes()[stretch.clone()]) {
                if *budget == 0 {
                    found.exhausted = true;
                    return;
                }
                *budget -= 1;
                let end = offset + m.end();
                let value = &values[m.pattern().as_usize()];
                let Some(start) = end.checked_sub(value.len()) else {
                    continue;
                };
                // The cheap boundary checks first; the comparison only for
                // values longer than the indexed suffix.
                if is_whole_token(text.as_bytes(), start, end)
                    && (value.len() <= INDEXED_SUFFIX || text.get(start..end) == Some(value.as_str()))
                {
                    found.spans.push(start..end);
                }
            }
        }
    }

    /// The same search, value by value, for short texts.
    fn search_directly(&self, text: &str, budget: &mut usize, found: &mut Found) {
        for value in self.values.iter().filter(|value| value.len() <= text.len()) {
            let mut from = 0;
            while let Some(offset) = text[from..].find(value.as_str()) {
                if *budget == 0 {
                    found.exhausted = true;
                    return;
                }
                *budget -= 1;
                let start = from + offset;
                if is_whole_token(text.as_bytes(), start, start + value.len()) {
                    found.spans.push(start..start + value.len());
                }
                // Search again from the next character, so overlaps are found.
                from = start + text[start..].chars().next().map_or(1, char::len_utf8);
            }
        }
    }
}

/// Whether `value` (trimmed) is worth remembering as `recall` allows: not
/// too long, not an ordinary value, and shaped as `recall` asks.
fn worth_remembering(value: &str, recall: Recall) -> bool {
    if value.len() > MAX_VALUE_LEN || is_ordinary_value(value) {
        return false;
    }
    match recall {
        Recall::Never => false,
        Recall::IfOpaque => is_opaque_token(value),
        Recall::IfTokenLike => is_token_like(value),
        Recall::IfPasswordLike => is_token_like(value) || is_password_like(value),
        Recall::Address | Recall::HeaderAddress => value.parse::<std::net::IpAddr>().is_ok(),
    }
}

/// The last [`INDEXED_SUFFIX`] bytes of `value`, cut at a character boundary.
fn indexed_suffix(value: &str) -> &str {
    let mut start = value.len().saturating_sub(INDEXED_SUFFIX);
    while !value.is_char_boundary(start) {
        start += 1;
    }
    &value[start..]
}

impl SecretMemory {
    /// Remembers `value` if `recall` allows it. Returns whether it was added.
    pub fn remember(&mut self, value: &str, recall: Recall) -> bool {
        let value = value.trim();
        if matches!(recall, Recall::Address | Recall::HeaderAddress) {
            return self.remember_address(value, recall);
        }
        if self.frozen || !worth_remembering(value, recall) {
            return false;
        }
        // Known only from the added values: moved to the ordinary tiers, and
        // remembered as new, as without them; the added tier holds only
        // what they do not, so it never masks a value they have forgotten.
        if self.added_only.remove(value) {
            self.added.values.retain(|added| added != value);
            self.added.invalidate();
        } else if self.frames_only.remove(value) {
            self.frames.values.retain(|kept| kept != value);
            self.frames.invalidate();
        } else if !self.known.insert(value.to_string()) {
            return false;
        }
        self.generation += 1;
        self.recent.push(value.to_string());
        if self.recent.values.len() >= RECENT_BATCH {
            self.settle_recent();
        }
        true
    }

    /// Moves the newest values into the large automaton, forgetting the oldest
    /// values beyond the cap. The large automaton is rebuilt on its next use.
    fn settle_recent(&mut self) {
        self.settled.values.append(&mut self.recent.values);
        self.recent.invalidate();
        while self.settled.values.len() > MAX_ENTRIES - RECENT_BATCH {
            if let Some(oldest) = self.settled.values.pop_front() {
                self.known.remove(&oldest);
            }
        }
        self.settled.invalidate();
    }

    /// Remembers `value`, an IP address of the person's machine, in a tier
    /// of its own, with [`MAX_ADDRESSES`] slots for addresses from headers
    /// and as many for those from data: once a kind's slots are full, later
    /// addresses of that kind are not remembered, so neither the first ones
    /// nor any other value is ever pushed out by them.
    fn remember_address(&mut self, value: &str, recall: Recall) -> bool {
        let used = if recall == Recall::HeaderAddress {
            &mut self.header_addresses
        } else {
            &mut self.data_addresses
        };
        if self.frozen
            || *used >= MAX_ADDRESSES
            || !worth_remembering(value, recall)
            || !self.known.insert(value.to_string())
        {
            return false;
        }
        *used += 1;
        self.generation += 1;
        self.addresses.push(value.to_string());
        true
    }

    /// Whether `value` is remembered apart ([`SecretMemory::remember_added`]).
    #[cfg(test)]
    pub(super) fn is_added(&self, value: &str) -> bool {
        self.added_only.contains(value)
    }

    /// Every remembered value, sorted.
    #[cfg(test)]
    pub(super) fn known_values(&self) -> Vec<String> {
        let mut values: Vec<String> = self.known.iter().cloned().collect();
        values.sort();
        values
    }

    /// The tiers' choice between a direct search and the automaton, which
    /// every search moves on: a second reading puts it back, so the first
    /// readings after it choose as they always did.
    pub(super) fn search_state(&self) -> [(bool, usize); 5] {
        [
            (self.settled.built, self.settled.direct_search_left),
            (self.recent.built, self.recent.direct_search_left),
            (self.added.built, self.added.direct_search_left),
            (self.frames.built, self.frames.direct_search_left),
            (self.addresses.built, self.addresses.direct_search_left),
        ]
    }

    pub(super) fn restore_search_state(&mut self, state: [(bool, usize); 5]) {
        [
            (self.settled.built, self.settled.direct_search_left),
            (self.recent.built, self.recent.direct_search_left),
            (self.added.built, self.added.direct_search_left),
            (self.frames.built, self.frames.direct_search_left),
            (self.addresses.built, self.addresses.direct_search_left),
        ] = state;
    }

    /// Changes whenever a value is remembered.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Whether `value` is remembered, but from WebSocket messages only:
    /// the rules decide as they would without the messages.
    pub fn contains(&self, value: &str) -> bool {
        let value = value.trim();
        self.known.contains(value) && !self.frames_only.contains(value)
    }

    /// Remembers `value` as [`SecretMemory::remember`] does, for a pass
    /// that masks more than the ordinary rules: kept apart, with its own
    /// budget of [`MAX_ADDED`] values, so the values the ordinary rules
    /// remember are kept, and forgotten, exactly as without it.
    pub fn remember_added(&mut self, value: &str, recall: Recall) -> bool {
        let value = value.trim();
        if matches!(recall, Recall::Address | Recall::HeaderAddress) {
            return self.remember_address(value, recall);
        }
        if self.frozen || !worth_remembering(value, recall) {
            return false;
        }
        // Known only from WebSocket messages: moved here, as without them,
        // so their tier's turnover never forgets it.
        if self.frames_only.remove(value) {
            self.frames.values.retain(|kept| kept != value);
            self.frames.invalidate();
        } else if !self.known.insert(value.to_string()) {
            return false;
        }
        self.added_only.insert(value.to_string());
        self.generation += 1;
        self.added.push(value.to_string());
        while self.added.values.len() > MAX_ADDED {
            if let Some(oldest) = self.added.values.pop_front() {
                self.added_only.remove(&oldest);
                self.known.remove(&oldest);
            }
        }
        true
    }

    /// Remembers `value`, a secret found in a WebSocket message, as
    /// [`SecretMemory::remember`] does, but apart, with its own budget of
    /// [`MAX_FROM_FRAMES`] values: a socket that sends a new token every
    /// tick forgets its own older ones, never a value the rest of the
    /// session gave (which main, without messages, keeps). The exception is
    /// an IP address under a client key: it goes into the address slots
    /// ([`SecretMemory::remember_address`]) and is masked everywhere.
    pub fn remember_from_frames(&mut self, value: &str, recall: Recall) -> bool {
        let value = value.trim();
        if matches!(recall, Recall::Address | Recall::HeaderAddress) {
            return self.remember_address(value, recall);
        }
        if self.frozen || self.known.contains(value) || !worth_remembering(value, recall) {
            return false;
        }
        self.known.insert(value.to_string());
        self.frames_only.insert(value.to_string());
        self.generation += 1;
        self.frames.push(value.to_string());
        while self.frames.values.len() > MAX_FROM_FRAMES {
            if let Some(oldest) = self.frames.values.pop_front() {
                self.frames_only.remove(&oldest);
                self.known.remove(&oldest);
            }
        }
        true
    }

    /// Replaces every remembered value in `text` with `mask`
    /// ([`SecretMemory::spans_in`]). Returns the new text, `None` when nothing
    /// was replaced, and how many masks were put in.
    pub fn mask_in(&mut self, text: &str, mask: &str) -> (Option<String>, usize) {
        let spans = self.spans(text, false);
        Self::masked(text, mask, spans)
    }

    /// Where the values only WebSocket messages gave occur in `text`,
    /// overlapping ones as one (addresses from messages are in the address
    /// slots instead, found by [`SecretMemory::spans_in`]). The readings of the rules never see them
    /// ([`SecretMemory::spans_in`] leaves them out), so they read every text
    /// as they would without the messages; they are masked over what the
    /// rules made of an event, after ([`super::Redactor::redact_cdp_event`]).
    pub fn frames_spans_in(&mut self, text: &str) -> Vec<Range<usize>> {
        if self.frames.values.is_empty() {
            return Vec::new();
        }
        self.spans_of(text, true, Tiers::Frames)
    }

    fn masked(text: &str, mask: &str, spans: Vec<Range<usize>>) -> (Option<String>, usize) {
        if spans.is_empty() {
            return (None, 0);
        }
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for span in &spans {
            out.push_str(&text[last..span.start]);
            out.push_str(mask);
            last = span.end;
        }
        out.push_str(&text[last..]);
        (Some(out), spans.len())
    }

    /// Where remembered values occur in `text` as whole tokens, in order:
    /// values that overlap (a longer value holding part of another) are one
    /// span over both, so neither is left partly shown.
    pub fn spans_in(&mut self, text: &str) -> Vec<Range<usize>> {
        self.spans(text, true)
    }

    fn spans(&mut self, text: &str, merge: bool) -> Vec<Range<usize>> {
        self.spans_of(text, merge, Tiers::Ordinary)
    }

    fn spans_of(&mut self, text: &str, merge: bool, tiers: Tiers) -> Vec<Range<usize>> {
        if self.known.is_empty() {
            return Vec::new();
        }
        let mut budget = text
            .len()
            .saturating_mul(BUDGET_PER_BYTE)
            .saturating_add(BUDGET_BASE);
        let mut found = Found::default();
        self.filter.update(
            &self.settled,
            &self.recent,
            &self.added,
            &self.frames,
            &self.addresses,
        );
        let mut stretches = std::mem::take(&mut self.stretches);
        self.filter.stretches(text.as_bytes(), &mut stretches);
        if tiers != Tiers::Frames {
            self.settled.search(text, &stretches, &mut budget, &mut found);
            self.recent.search(text, &stretches, &mut budget, &mut found);
            self.added.search(text, &stretches, &mut budget, &mut found);
            self.addresses.search(text, &stretches, &mut budget, &mut found);
        }
        if tiers != Tiers::Ordinary {
            self.frames.search(text, &stretches, &mut budget, &mut found);
        }
        self.stretches = stretches;
        if found.exhausted {
            let mut runs = Vec::new();
            self.find_whole_runs(text, &mut runs);
            // Each run's value is of one tier or another.
            found.spans.extend(runs.into_iter().filter(|span| match tiers {
                Tiers::Ordinary => !self.frames_only.contains(&text[span.clone()]),
                Tiers::Frames => self.frames_only.contains(&text[span.clone()]),
            }));
        }
        let mut found = found.spans;
        // Leftmost first, and the longest of those that start at the same place.
        found.sort_by_key(|span| (span.start, std::cmp::Reverse(span.end)));
        let mut spans: Vec<Range<usize>> = Vec::with_capacity(found.len());
        for span in found {
            match spans.last_mut() {
                // Overlapping a value masked already: one mask covers both.
                Some(last) if span.start < last.end => {
                    if merge {
                        last.end = last.end.max(span.end)
                    }
                }
                _ => spans.push(span),
            }
        }
        spans
    }

    /// The fallback once the budget is spent: every run of characters between
    /// whitespace, quotes, brackets and separators is looked up whole, and so
    /// is what follows its first `=` (`token=abc…`).
    fn find_whole_runs(&self, text: &str, found: &mut Vec<Range<usize>>) {
        let is_delimiter = |c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\'' | '`' | '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '&' | '\\'
                )
        };
        let mut run_start = None;
        for (i, c) in text.char_indices().chain(std::iter::once((text.len(), ' '))) {
            if !is_delimiter(c) {
                run_start.get_or_insert(i);
                continue;
            }
            let Some(start) = run_start.take() else { continue };
            let run = text[start..i].trim_end_matches(['.', ':', '!', '?']);
            if self.known.contains(run) {
                found.push(start..start + run.len());
            } else if let Some((key, value)) = run.split_once('=')
                && self.known.contains(value)
            {
                let value_start = start + key.len() + 1;
                found.push(value_start..value_start + value.len());
            }
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.known.len()
    }
}

/// Bytes that continue a token: a match next to one is part of a longer value.
fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// Whether `text[start..end]` is a whole token, not the middle of a longer
/// one (`123456789012` inside `9123456789012345`). A preceding `%22` or `\"`
/// escape counts as a boundary. The byte after the match is checked first: in
/// a long run of token characters that rejects every match but the last.
fn is_whole_token(text: &[u8], start: usize, end: usize) -> bool {
    if continues_address(text, start, end) {
        return false;
    }
    let ends_token = is_token_byte(text[end - 1]);
    if ends_token
        && text
            .get(end)
            .is_some_and(|&b| is_token_byte(b) && !ends_address(&text[start..end], b))
    {
        return false;
    }
    let starts_token = is_token_byte(text[start]);
    !starts_token || start == 0 || !is_token_byte(text[start - 1]) || follows_escape(text, start)
}

/// Whether the address at `text[start..end]` goes on past the match: an
/// IPv6 address inside a longer one ([`longer_ipv6_around`]), an IPv4
/// address with `.` and a digit next to it (`49.36.17.201.5`,
/// `5.49.36.17.201`).
fn continues_address(text: &[u8], start: usize, end: usize) -> bool {
    let value = &text[start..end];
    if value.contains(&b':') {
        return std::str::from_utf8(value).is_ok_and(|v| v.parse::<std::net::Ipv6Addr>().is_ok())
            && longer_ipv6_around(text, start, end);
    }
    let before = start.checked_sub(1).map(|at| text[at]);
    let after = text.get(end).copied();
    let dotted_digit =
        |dot: Option<u8>, digit: Option<&u8>| dot == Some(b'.') && digit.is_some_and(u8::is_ascii_digit);
    (dotted_digit(after, text.get(end + 1))
        || dotted_digit(before, start.checked_sub(2).and_then(|at| text.get(at))))
        && std::str::from_utf8(value).is_ok_and(|v| v.parse::<std::net::Ipv4Addr>().is_ok())
}

/// Whether the run of hex digits, `:` and `.` around `text[start..end]` is
/// a longer IPv6 address than the match (`1:2405:…::1`, `2405:…::1:5`).
/// Hex letters that begin or end a word (`at:2405:…`, `…::1:dst`) and a
/// `:` or `.` at the run's ends (`…::1: refused`) are no part of it.
fn longer_ipv6_around(text: &[u8], start: usize, end: usize) -> bool {
    let in_run = |b: u8| b.is_ascii_hexdigit() || b == b':' || b == b'.';
    let is_separator = |b: u8| b == b':' || b == b'.';
    let mut from = start;
    while from > 0 && in_run(text[from - 1]) {
        from -= 1;
    }
    let mut to = end;
    while to < text.len() && in_run(text[to]) {
        to += 1;
    }
    // Glued to a word: the run starts after its first separator, or ends
    // at its last one.
    if from > 0 && text[from - 1].is_ascii_alphanumeric() {
        from = (from..start)
            .find(|&at| is_separator(text[at]))
            .map_or(start, |at| at + 1);
    }
    if to < text.len() && text[to].is_ascii_alphanumeric() {
        to = (end..to).rev().find(|&at| is_separator(text[at])).unwrap_or(end);
    }
    while to > end && is_separator(text[to - 1]) {
        to -= 1;
    }
    while from < start && is_separator(text[from]) {
        from += 1;
    }
    (from, to) != (start, end)
        && std::str::from_utf8(&text[from..to]).is_ok_and(|run| run.parse::<std::net::Ipv6Addr>().is_ok())
}

/// Whether `value`, an IPv4 address, ends where it is even with the byte
/// `next` after it: `next` is no digit, or no octet could take that digit
/// after the last one (`.201` then `1`, `.47` then `9`), as in binary data
/// that runs a remembered address into the next field. Only that one digit
/// is weighed: the digits after it are left as they are (`49.36.17.25`
/// is found in `49.36.17.2599`).
fn ends_address(value: &[u8], next: u8) -> bool {
    if !next.is_ascii_digit() || value.iter().filter(|&&b| b == b'.').count() != 3 {
        return false;
    }
    let Ok(text) = std::str::from_utf8(value) else {
        return false;
    };
    if text.parse::<std::net::Ipv4Addr>().is_err() {
        return false;
    }
    let last = text.rsplit('.').next().unwrap_or_default();
    last.len() == 3
        || last
            .parse::<u32>()
            .is_ok_and(|n| n * 10 + u32::from(next - b'0') > 255)
}

/// Whether the bytes just before `at` are a `%XX` or `\x` escape.
fn follows_escape(bytes: &[u8], at: usize) -> bool {
    let percent = at >= 3
        && bytes[at - 3] == b'%'
        && bytes[at - 2].is_ascii_hexdigit()
        && bytes[at - 1].is_ascii_hexdigit();
    let backslash = at >= 2 && bytes[at - 2] == b'\\';
    percent || backslash
}

/// Values never worth remembering, whatever key they were under: URLs,
/// timestamps (`2026-12-24T10:00:00Z`) and absolute paths. Masking them
/// everywhere would hide ordinary navigation and timing.
fn is_ordinary_value(value: &str) -> bool {
    let b = value.as_bytes();
    let digits = |range: Range<usize>| b.get(range).is_some_and(|d| d.iter().all(u8::is_ascii_digit));
    let date =
        digits(0..4) && b.get(4) == Some(&b'-') && digits(5..7) && b.get(7) == Some(&b'-') && digits(8..10);
    let path = value.starts_with('/') && value[1..].contains('/');
    value.contains("://") || date || path
}

/// Long, no whitespace, and not a plain word: it must contain a digit, or
/// letters with symbols such as `-`, `_`, `.`, `/`, `+` or `=` and either mixed
/// case or 20 characters or more.
pub fn is_token_like(value: &str) -> bool {
    if value.len() < MIN_TOKEN_LEN || value.chars().any(char::is_whitespace) {
        return false;
    }
    let digits = value.chars().any(|c| c.is_ascii_digit());
    let letters = value.chars().any(|c| c.is_ascii_alphabetic());
    let symbols = value
        .chars()
        .any(|c| matches!(c, '-' | '_' | '.' | '/' | '+' | '=' | '~'));
    let mixed_case =
        value.chars().any(|c| c.is_ascii_uppercase()) && value.chars().any(|c| c.is_ascii_lowercase());
    digits || (letters && symbols && (mixed_case || value.len() >= 20))
}

/// A token that is random-looking rather than a timestamp, number, email,
/// URL or path: letters and digits, and no `:`, `@` or leading `/`.
pub fn is_opaque_token(value: &str) -> bool {
    is_token_like(value)
        && value.chars().any(|c| c.is_ascii_alphabetic())
        && value.chars().any(|c| c.is_ascii_digit())
        && !value.contains([':', '@'])
        && !value.starts_with('/')
}

/// Six characters or more, not a placeholder, not one repeated character
/// (`********`), and not a short plain word (`manual`, `strong`).
fn is_password_like(value: &str) -> bool {
    let mut chars = value.chars();
    let first = chars.next();
    let repeated = chars.all(|c| Some(c) == first);
    let plain_word = value.len() <= MAX_PLAIN_WORD_LEN && value.chars().all(|c| c.is_ascii_alphabetic());
    value.chars().count() >= MIN_PASSWORD_LEN
        && !repeated
        && !plain_word
        && !NOT_PASSWORDS.iter().any(|word| value.eq_ignore_ascii_case(word))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`SecretMemory::mask_in`], with the text itself when nothing was masked.
    fn masked(memory: &mut SecretMemory, text: &str, mask: &str) -> (String, usize) {
        let (out, hits) = memory.mask_in(text, mask);
        (out.unwrap_or_else(|| text.to_string()), hits)
    }

    #[test]
    fn only_token_like_values_are_remembered() {
        let mut memory = SecretMemory::default();
        for word in [
            "undefined",
            "authentication",
            "accepted-all",
            "short1",
            "has space 123456",
        ] {
            assert!(!memory.remember(word, Recall::IfTokenLike), "{word}");
        }
        assert!(memory.remember("s3ss10nT0k3nValue", Recall::IfTokenLike));
        assert!(memory.remember("sk_live_abcdefghijklmnop", Recall::IfTokenLike));
        assert!(
            !memory.remember("s3ss10nT0k3nValue", Recall::IfTokenLike),
            "duplicates are ignored"
        );
        assert_eq!(memory.len(), 2);
    }

    #[test]
    fn passwords_are_remembered_from_six_characters() {
        let mut memory = SecretMemory::default();
        assert!(memory.remember("hunter2", Recall::IfPasswordLike));
        assert!(memory.remember("correct horse", Recall::IfPasswordLike));
        assert!(memory.remember("sunshine1", Recall::IfPasswordLike));
        for placeholder in ["undefined", "Password", "[redacted]", "********", "abc12"] {
            assert!(
                !memory.remember(placeholder, Recall::IfPasswordLike),
                "{placeholder}"
            );
        }
        assert!(!memory.remember("hunter3", Recall::IfTokenLike));
    }

    #[test]
    fn urls_timestamps_paths_and_plain_words_are_never_remembered() {
        let mut memory = SecretMemory::default();
        for recall in [Recall::IfTokenLike, Recall::IfPasswordLike] {
            for ordinary in [
                "https://auth.example.com/oauth/token",
                "2026-12-24T10:00:00.000Z",
                "2026-12-24 10:00:00",
                "/Users/sam/projects/app",
                "manual",
                "strong",
                "Default",
            ] {
                assert!(!memory.remember(ordinary, recall), "{ordinary}");
            }
        }
    }

    #[test]
    fn opaque_values_only() {
        let mut memory = SecretMemory::default();
        for ordinary in [
            "2026-12-24T10:00:00.000Z",
            "123456789012",
            "alice.smith@example.com",
            "https://app.example.com/dashboard",
            "/dashboard/2026/12",
        ] {
            assert!(!memory.remember(ordinary, Recall::IfOpaque), "{ordinary}");
        }
        assert!(memory.remember("sess-00000001-abcdef", Recall::IfOpaque));
    }

    #[test]
    fn long_values_sharing_a_suffix() {
        let mut memory = SecretMemory::default();
        let suffix = "s1".repeat(INDEXED_SUFFIX);
        let (first, second) = (format!("first-{suffix}"), format!("second-ü-{suffix}"));
        memory.remember(&first, Recall::IfTokenLike);
        memory.remember(&second, Recall::IfTokenLike);
        let text = format!("a {second} b {first} c third-{suffix}");
        // Through the automaton as well as directly.
        for direct_search_work in [DIRECT_SEARCH_WORK, 0] {
            memory.recent.direct_search_work = direct_search_work;
            memory.recent.invalidate();
            let (out, hits) = masked(&mut memory, &text, "[m]");
            assert_eq!(out, format!("a [m] b [m] c third-{suffix}"));
            assert_eq!(hits, 2);
        }
    }

    #[test]
    fn very_long_values_are_not_remembered() {
        let mut memory = SecretMemory::default();
        let long = format!("tok-{}", "a1".repeat(MAX_VALUE_LEN));
        assert!(!memory.remember(&long, Recall::IfTokenLike));
        assert!(memory.remember(&long[..MAX_VALUE_LEN], Recall::IfTokenLike));
    }

    #[test]
    fn signatures_are_never_remembered() {
        let mut memory = SecretMemory::default();
        assert!(!memory.remember("deadbeef00000001cafebabe", Recall::Never));
    }

    #[test]
    fn longest_match_wins() {
        let mut memory = SecretMemory::default();
        memory.remember("abcdefgh1234", Recall::IfTokenLike);
        memory.remember("abcdefgh1234SECRETTAIL", Recall::IfTokenLike);
        let (out, hits) = masked(&mut memory, "x abcdefgh1234SECRETTAIL y abcdefgh1234", "[m]");
        assert_eq!(out, "x [m] y [m]");
        assert_eq!(hits, 2);
    }

    #[test]
    fn longest_match_wins_across_tiers() {
        let mut memory = SecretMemory::default();
        memory.remember("abcdefgh1234SECRETTAIL", Recall::IfTokenLike);
        for i in 0..RECENT_BATCH {
            memory.remember(&format!("filler-value-{i:06}"), Recall::IfTokenLike);
        }
        memory.remember("abcdefgh1234", Recall::IfTokenLike);
        let (out, _) = masked(&mut memory, "x abcdefgh1234SECRETTAIL y", "[m]");
        assert_eq!(out, "x [m] y");
    }

    #[test]
    fn matches_whole_tokens_only() {
        let mut memory = SecretMemory::default();
        memory.remember("123456789012", Recall::IfTokenLike);
        memory.remember("hunter2", Recall::IfPasswordLike);
        for direct_search_work in [DIRECT_SEARCH_WORK, 0] {
            memory.recent.direct_search_work = direct_search_work;
            memory.recent.invalidate();
            let (out, hits) = masked(
                &mut memory,
                "id 9123456789012345 and xhunter2 and hunter2x",
                "[m]",
            );
            assert_eq!(out, "id 9123456789012345 and xhunter2 and hunter2x");
            assert_eq!(hits, 0);
            let (out, _) = masked(
                &mut memory,
                "user 123456789012, p=hunter2; \"hunter2\" %22hunter2%22 \\\"hunter2\\\"",
                "[m]",
            );
            assert_eq!(out, "user [m], p=[m]; \"[m]\" %22[m]%22 \\\"[m]\\\"");
        }
    }

    /// Texts and values that make the search work: values sharing suffixes,
    /// longer than the indexed suffix, inside and next to other tokens, after
    /// escapes, in non-ASCII text, and runs that exhaust the budget.
    #[test]
    fn the_end_filter_changes_nothing_found() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        const ALPHABET: &[u8] = b"abcXYZ0123456789_-.";
        let token = |next: &mut dyn FnMut(usize) -> usize, len: usize| -> String {
            (0..len).map(|_| ALPHABET[next(ALPHABET.len())] as char).collect()
        };
        let (mut plain, mut filtered) = (SecretMemory::default(), SecretMemory::default());
        plain.filter.off = true;
        let mut values: Vec<String> = Vec::new();
        let tail = "Zz9-shared-tail-0123456789abcdef0123456789abcdef0123456789abcdef";
        let mut texts = 0;
        for round in 0..4_000 {
            // New values now and then, faster at first.
            if next(if round < 300 { 2 } else { 3 }) == 0 {
                let value = match next(6) {
                    0 => format!("{}1", {
                        let len = 5 + next(5);
                        token(&mut next, len)
                    }),
                    1 => format!("{}{tail}", {
                        let len = 1 + next(20);
                        token(&mut next, len)
                    }),
                    2 => "a1".repeat(6 + next(8)),
                    3 => format!("ü{}9", {
                        let len = 10 + next(10);
                        token(&mut next, len)
                    }),
                    _ => format!("{}7", {
                        let len = 11 + next(60);
                        token(&mut next, len)
                    }),
                };
                let added = plain.remember(&value, Recall::IfPasswordLike);
                assert_eq!(filtered.remember(&value, Recall::IfPasswordLike), added);
                if added {
                    values.push(value);
                }
            }
            let mut text = String::new();
            let pieces = if next(100) == 0 { 1_000 } else { next(30) };
            for _ in 0..pieces {
                match next(12) {
                    0..=2 if !values.is_empty() => text.push_str(&values[next(values.len())]),
                    3 if !values.is_empty() => {
                        let value = &values[next(values.len())];
                        let mut cut = next(value.len());
                        while !value.is_char_boundary(cut) {
                            cut += 1;
                        }
                        text.push_str(&value[cut..]);
                    }
                    4 => text.push_str(["%22", "\\", "\"", " ", "=", "&", "日本", "\n"][next(8)]),
                    5 => text.push_str(&"a1".repeat(next(400))),
                    _ => text.push_str(&{
                        let len = next(12);
                        token(&mut next, len)
                    }),
                }
            }
            let expected = plain.mask_in(&text, "[m]");
            assert_eq!(filtered.mask_in(&text, "[m]"), expected, "{text:?}");
            for (a, b) in [
                (&plain.settled, &filtered.settled),
                (&plain.recent, &filtered.recent),
            ] {
                assert_eq!((a.built, a.direct_search_left), (b.built, b.direct_search_left));
            }
            texts += usize::from(expected.1 > 0);
        }
        assert!(
            values.len() > MAX_ENTRIES + RECENT_BATCH,
            "values remembered: {}",
            values.len()
        );
        assert!(texts > 800, "texts with a value: {texts}");
    }

    #[test]
    fn overlapping_values_are_masked_as_one() {
        // A composite value (`sid` and a path, remembered from a cookie)
        // ends inside another (a token): masked first and the other left
        // out, the rest of the token was shown.
        let mut memory = SecretMemory::default();
        assert!(memory.remember("ABCDEF0123456789/a1b2c3d4", Recall::IfTokenLike));
        assert!(memory.remember("a1b2c3d4.e5f6g7h8i9j0k", Recall::IfTokenLike));
        let text = "x ABCDEF0123456789/a1b2c3d4.e5f6g7h8i9j0k y";
        assert_eq!(memory.spans_in(text), vec![2..41]);
        // Masking first, as the redactor always did, leaves the overlapping
        // value out: the second reading's spans cover the rest.
        let (out, hits) = memory.mask_in(text, "[m]");
        assert_eq!(out.as_deref(), Some("x [m].e5f6g7h8i9j0k y"));
        assert_eq!(hits, 1);
    }

    #[test]
    fn a_frozen_memory_remembers_nothing() {
        let mut memory = SecretMemory {
            frozen: true,
            ..Default::default()
        };
        assert!(!memory.remember("abc123def456ghi", Recall::IfTokenLike));
        memory.frozen = false;
        assert!(memory.remember("abc123def456ghi", Recall::IfTokenLike));
    }

    #[test]
    fn oldest_values_are_forgotten_at_the_cap() {
        let mut memory = SecretMemory::default();
        for i in 0..MAX_ENTRIES + 200 {
            memory.remember(&format!("token-value-{i:06}"), Recall::IfTokenLike);
        }
        assert!(memory.len() <= MAX_ENTRIES);
        assert!(!memory.contains("token-value-000000"), "oldest forgotten");
        let newest = format!("token-value-{:06}", MAX_ENTRIES + 199);
        assert!(memory.contains(&newest), "newest kept");
        let (out, hits) = masked(&mut memory, &format!("x {newest} y token-value-000000"), "[m]");
        assert_eq!(out, "x [m] y token-value-000000");
        assert_eq!(hits, 1);
    }

    #[test]
    fn a_value_the_ordinary_rules_remember_leaves_the_added_tier() {
        // Then it lives as long as the ordinary rules keep it, as without
        // the added tier: once they forget it, nothing masks it any more,
        // and the memory says so.
        let mut memory = SecretMemory::default();
        let value = "token-added-000001";
        assert!(memory.remember_added(value, Recall::IfTokenLike));
        assert!(memory.remember(value, Recall::IfTokenLike));
        assert!(memory.added.values.is_empty());
        for i in 0..MAX_ENTRIES + RECENT_BATCH {
            memory.remember(&format!("token-value-{i:06}"), Recall::IfTokenLike);
        }
        assert!(!memory.contains(value));
        let text = format!("x {value} y");
        assert_eq!(masked(&mut memory, &text, "[m]"), (text.clone(), 0));
        // Remembered by the added passes again, it is masked again.
        assert!(memory.remember_added(value, Recall::IfTokenLike));
        assert_eq!(masked(&mut memory, &format!("x {value} y"), "[m]").1, 1);
    }

    #[test]
    fn large_inputs_are_fast() {
        let mut memory = SecretMemory::default();
        for i in 0..MAX_ENTRIES {
            memory.remember(&format!("cookie-value-{i:08}"), Recall::IfTokenLike);
        }
        let text = "ordinary text without secrets ".repeat(40_000); // about 1.2 MB
        let started = std::time::Instant::now();
        let (_, hits) = masked(&mut memory, &text, "[m]");
        assert_eq!(hits, 0);
        // A single automaton pass; debug builds included, this stays well under a second.
        assert!(
            started.elapsed().as_secs_f64() < 2.0,
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn runs_of_one_character_spend_a_bounded_budget() {
        let mut memory = SecretMemory::default();
        // 32 values that every position of a run of zeros ends.
        for len in 12..44 {
            memory.remember(&"0".repeat(len), Recall::IfTokenLike);
        }
        memory.remember("tok3n-in-the-tail", Recall::IfTokenLike);
        let text = format!(
            "{} then tok3n-in-the-tail and {}",
            "0".repeat(200_000),
            "0".repeat(20)
        );
        let (out, hits) = masked(&mut memory, &text, "[m]");
        // The run is longer than every value, so nothing in it is a whole token;
        // the fallback still finds what comes after it.
        assert!(out.ends_with(" then [m] and [m]"), "{}", &out[out.len() - 40..]);
        assert_eq!(hits, 2);
    }
}
