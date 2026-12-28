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

// Written before the bump to Rust 1.88 (which rmcp needs), from which clippy
// suggests let-chains. Remove once the stacked PRs have landed and this
// module is updated.
#![allow(clippy::collapsible_if)]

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
/// Values added since a tier's automaton was built are searched one by one
/// beside it, instead of rebuilding it, while that costs at most about this
/// much (values times bytes of the stretches read).
const PENDING_SEARCH_WORK: usize = 1 << 14;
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
            filter: EndFilter::default(),
            stretches: Vec::new(),
        }
    }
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
    versions: (u64, u64),
    /// Read every text whole, as before the filter, to compare with.
    #[cfg(test)]
    off: bool,
}

impl EndFilter {
    /// Sets the bits from the values of both tiers, if they changed since.
    fn update(&mut self, settled: &Tier, recent: &Tier) {
        if self.versions == (settled.version, recent.version) {
            return;
        }
        self.versions = (settled.version, recent.version);
        self.everywhere = false;
        if self.bits.is_empty() {
            self.bits = vec![0; 1 << (FILTER_BITS - 6)];
        } else {
            self.bits.fill(0);
        }
        for value in settled.values.iter().chain(&recent.values) {
            if !self.set(value) {
                return;
            }
        }
    }

    /// Sets the bit of one value; `false` when the value is too short for
    /// one, and could end anywhere.
    fn set(&mut self, value: &str) -> bool {
        let bytes = value.as_bytes();
        if bytes.len() < GRAM {
            self.everywhere = true;
            return false;
        }
        let slot = filter_slot(gram(&bytes[bytes.len() - GRAM..]));
        self.bits[slot >> 6] |= 1 << (slot & 63);
        true
    }

    /// Takes in a value just added to the tiers, which moved them from the
    /// versions `before` to `after`: if the bits were up to date, the new
    /// value's bit is set and they are again, as [`EndFilter::update`] would
    /// leave them (the bits of a set of values are those of its values, in
    /// any order). Otherwise they are set afresh at the next update.
    fn added(&mut self, value: &str, before: (u64, u64), after: (u64, u64)) {
        if self.versions != before || self.bits.is_empty() {
            return;
        }
        if !self.everywhere {
            self.set(value);
        }
        self.versions = after;
    }

    /// The tiers moved from `before` to `after` without their values
    /// changing as a set (the newest moved to the settled tier): the bits
    /// are as up to date as they were.
    fn moved(&mut self, before: (u64, u64), after: (u64, u64)) {
        if self.versions == before {
            self.versions = after;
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
    /// The automaton of `matched` values: values pushed since are searched
    /// beside it ([`Tier::search_beside`]) until it is rebuilt.
    matcher: Option<AhoCorasick>,
    matched: usize,
    /// How many of the automaton's first values were forgotten since it was
    /// built: its pattern `p` is the value at `p - forgotten`, and a match of
    /// a pattern below `forgotten` is passed over.
    forgotten: usize,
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
    /// Rebuild the automaton after every change, as before values were
    /// searched beside it, to compare with.
    #[cfg(test)]
    rebuild_always: bool,
    /// How many searches the values pushed since were searched beside the automaton.
    #[cfg(test)]
    searched_beside: usize,
    /// How many times the automaton was built.
    #[cfg(test)]
    builds: usize,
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
            matched: 0,
            forgotten: 0,
            built: false,
            version: 0,
            direct_search_work,
            direct_search_left: direct_search_work,
            #[cfg(test)]
            rebuild_always: false,
            #[cfg(test)]
            searched_beside: 0,
            #[cfg(test)]
            builds: 0,
        }
    }

    /// Adds a value. The automaton is kept: it still holds the values before.
    fn push(&mut self, value: String) {
        self.values.push_back(value);
        self.changed();
    }

    /// Adds values, as many pushes would.
    fn append(&mut self, values: &mut VecDeque<String>) {
        self.values.append(values);
        self.changed();
    }

    /// Forgets the oldest value. The automaton is kept while that value is
    /// in it: its pattern is passed over from then on.
    fn pop_front(&mut self) -> Option<String> {
        let oldest = self.values.pop_front()?;
        if self.matcher.is_some() && self.forgotten < self.matched {
            self.forgotten += 1;
            self.changed();
        } else {
            self.invalidate();
        }
        Some(oldest)
    }

    /// How many values the automaton holds that are still remembered.
    fn in_matcher(&self) -> usize {
        self.matched - self.forgotten
    }

    /// Drops the automaton after the values changed other than by a push;
    /// it is rebuilt when next needed.
    fn invalidate(&mut self) {
        self.matcher = None;
        self.matched = 0;
        self.forgotten = 0;
        self.changed();
    }

    /// Notes a change of the values: the choice between a direct search and
    /// the automaton starts again.
    fn changed(&mut self) {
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
        #[cfg(test)]
        if self.rebuild_always {
            self.matcher = None;
        }
        let pending = self.values.len() - self.in_matcher();
        // Once most of the automaton is forgotten values, it is rebuilt.
        let mostly_forgotten = self.forgotten * 2 > self.matched;
        if self.matcher.is_some() && pending > 0 && !mostly_forgotten {
            let read: usize = stretches.iter().map(ExactSizeIterator::len).sum();
            if pending.saturating_mul(read) <= PENDING_SEARCH_WORK {
                // The automaton and the values pushed since, one by one. If
                // the budget runs out, what was found before it did depends
                // on the order matches are read in, so the search is made
                // again with one automaton, as it always was.
                let (budget_before, found_before) = (*budget, found.spans.len());
                self.search_matcher(text, stretches, budget, found);
                self.search_beside(text, stretches, budget, found);
                if !found.exhausted {
                    #[cfg(test)]
                    {
                        self.searched_beside += 1;
                    }
                    return;
                }
                *budget = budget_before;
                found.spans.truncate(found_before);
                found.exhausted = false;
            }
        }
        if self.matcher.is_none() || pending > 0 || mostly_forgotten {
            self.matcher = Some(
                AhoCorasick::builder()
                    // Quick to build and to search; both tiers are rebuilt now and then.
                    .kind(Some(AhoCorasickKind::ContiguousNFA))
                    .build(self.values.iter().map(|value| indexed_suffix(value)))
                    .expect("remembered values form a valid automaton"),
            );
            self.matched = self.values.len();
            self.forgotten = 0;
            #[cfg(test)]
            {
                self.builds += 1;
            }
        }
        self.search_matcher(text, stretches, budget, found);
    }

    /// The automaton's part of [`Tier::search`]: the values in it that are
    /// still remembered. A forgotten one is passed over before it costs any
    /// budget, so this finds what an automaton of the others would, in the
    /// same order (which keeps the order of their patterns).
    fn search_matcher(&self, text: &str, stretches: &[Range<usize>], budget: &mut usize, found: &mut Found) {
        let Some(matcher) = &self.matcher else {
            return;
        };
        // Pattern IDs follow the order of `values`; a suffix match counts only
        // when the whole value comes before it and stands as a whole token.
        // A stretch starts at least as far before each place a value could
        // end as the longest suffix, so the automaton is in the same state
        // there as if it had read the text from its start, and reports the
        // same matches in the same order.
        for stretch in stretches {
            let offset = stretch.start;
            for m in matcher.find_overlapping_iter(&text.as_bytes()[stretch.clone()]) {
                let Some(index) = m.pattern().as_usize().checked_sub(self.forgotten) else {
                    continue;
                };
                if !take_suffix_match(&self.values[index], text, offset + m.end(), budget, found) {
                    return;
                }
            }
        }
    }

    /// The values pushed since the automaton was built, searched one by one
    /// the way it reads them: every place the indexed suffix of a value ends
    /// inside a stretch, overlaps included, costs one unit of the budget, as
    /// it would as a match of the automaton. So, with the budget left over,
    /// the two parts find what one automaton of every value finds, and spend
    /// as much.
    fn search_beside(&self, text: &str, stretches: &[Range<usize>], budget: &mut usize, found: &mut Found) {
        for value in self.values.range(self.in_matcher()..) {
            let suffix = indexed_suffix(value).as_bytes();
            for stretch in stretches {
                let read = &text.as_bytes()[stretch.clone()];
                let places = (read.len() + 1).saturating_sub(suffix.len());
                for start in (0..places).filter(|&i| read[i] == suffix[0] && read[i..].starts_with(suffix)) {
                    let end = stretch.start + start + suffix.len();
                    if !take_suffix_match(value, text, end, budget, found) {
                        return;
                    }
                }
            }
        }
    }

    /// The same search, value by value, for short texts.
    fn search_directly(&self, text: &str, budget: &mut usize, found: &mut Found) {
        let bytes = text.as_bytes();
        for value in self.values.iter().filter(|value| value.len() <= text.len()) {
            // One unit of the budget per place the value occurs; `false` once it is spent.
            let mut take = |start: usize| {
                if *budget == 0 {
                    found.exhausted = true;
                    return false;
                }
                *budget -= 1;
                if is_whole_token(bytes, start, start + value.len()) {
                    found.spans.push(start..start + value.len());
                }
                true
            };
            let spent = if text.len() <= BYTE_SCAN_MAX_LEN {
                !occurrences_by_byte(text, value).all(&mut take)
            } else {
                !occurrences_by_find(text, value).all(&mut take)
            };
            if spent {
                return;
            }
        }
    }
}

/// Spends one unit of `budget` on a place where the indexed suffix of
/// `value` ends in `text`, and adds the value's span to `found` if the whole
/// value is there as a whole token. `false` once the budget is spent.
fn take_suffix_match(value: &str, text: &str, end: usize, budget: &mut usize, found: &mut Found) -> bool {
    if *budget == 0 {
        found.exhausted = true;
        return false;
    }
    *budget -= 1;
    let Some(start) = end.checked_sub(value.len()) else {
        return true;
    };
    // The cheap boundary checks first; the comparison only for values longer
    // than the indexed suffix.
    if is_whole_token(text.as_bytes(), start, end)
        && (value.len() <= INDEXED_SUFFIX || text.get(start..end) == Some(value))
    {
        found.spans.push(start..end);
    }
    true
}

/// Texts up to this long are searched for a value by comparing at each
/// place its first byte matches ([`occurrences_by_byte`]); longer ones with
/// `str::find` ([`occurrences_by_find`]), whose cost does not grow with the
/// value's length.
const BYTE_SCAN_MAX_LEN: usize = 256;

/// Where `value` starts in `text`, overlaps included, in order, found by
/// comparing at each place the first byte matches. A direct search reads
/// short texts against a few dozen values, where setting up a substring
/// searcher per value (as `str::find` does) costs more than the search. It
/// finds what [`occurrences_by_find`] finds: a value is UTF-8, so its first
/// byte matches only where a character starts, and that search, starting
/// again from the next character after each match, finds every place.
fn occurrences_by_byte<'a>(text: &'a str, value: &'a str) -> impl Iterator<Item = usize> + 'a {
    let (text, value) = (text.as_bytes(), value.as_bytes());
    let places = (text.len() + 1).saturating_sub(value.len());
    (0..places).filter(move |&start| value.first() == Some(&text[start]) && text[start..].starts_with(value))
}

/// Where `value` starts in `text`, overlaps included, in order, found with `str::find`.
fn occurrences_by_find<'a>(text: &'a str, value: &'a str) -> impl Iterator<Item = usize> + 'a {
    let mut from = 0;
    std::iter::from_fn(move || {
        let start = from + text.get(from..)?.find(value)?;
        // Search again from the next character, so overlaps are found.
        from = start + text[start..].chars().next().map_or(1, char::len_utf8);
        Some(start)
    })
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
        if self.frozen || value.len() > MAX_VALUE_LEN || is_ordinary_value(value) {
            return false;
        }
        let worth_remembering = match recall {
            Recall::Never => false,
            Recall::IfOpaque => is_opaque_token(value),
            Recall::IfTokenLike => is_token_like(value),
            Recall::IfPasswordLike => is_token_like(value) || is_password_like(value),
        };
        if !worth_remembering || self.known.contains(value) {
            return false;
        }
        self.known.insert(value.to_string());
        self.generation += 1;
        let before = self.versions();
        self.recent.push(value.to_string());
        self.filter.added(value, before, self.versions());
        if self.recent.values.len() >= RECENT_BATCH {
            self.settle_recent();
        }
        true
    }

    /// Moves the newest values into the settled tier, forgetting the oldest
    /// values beyond the cap. Its automaton is kept: the moved values are
    /// searched beside it and the forgotten ones passed over, until a search
    /// rebuilds it ([`Tier::search`]). Rebuilding it for every batch cost
    /// about 50 µs per new value once the memory was full.
    fn settle_recent(&mut self) {
        let before = self.versions();
        self.settled.append(&mut self.recent.values);
        self.recent.invalidate();
        let mut forgot = false;
        while self.settled.values.len() > MAX_ENTRIES - RECENT_BATCH {
            if let Some(oldest) = self.settled.pop_front() {
                self.known.remove(&oldest);
                forgot = true;
            }
        }
        if !forgot {
            self.filter.moved(before, self.versions());
        }
    }

    /// The versions of both tiers, which the [`EndFilter`] follows.
    fn versions(&self) -> (u64, u64) {
        (self.settled.version, self.recent.version)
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
    pub(super) fn search_state(&self) -> [(bool, usize); 2] {
        [
            (self.settled.built, self.settled.direct_search_left),
            (self.recent.built, self.recent.direct_search_left),
        ]
    }

    pub(super) fn restore_search_state(&mut self, state: [(bool, usize); 2]) {
        [
            (self.settled.built, self.settled.direct_search_left),
            (self.recent.built, self.recent.direct_search_left),
        ] = state;
    }

    /// Changes whenever a value is remembered.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn contains(&self, value: &str) -> bool {
        self.known.contains(value.trim())
    }

    /// Replaces every remembered value in `text` with `mask`
    /// ([`SecretMemory::spans_in`]). Returns the new text, `None` when nothing
    /// was replaced, and how many masks were put in.
    pub fn mask_in(&mut self, text: &str, mask: &str) -> (Option<String>, usize) {
        let spans = self.spans(text, false);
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
        if self.known.is_empty() {
            return Vec::new();
        }
        let mut budget = text
            .len()
            .saturating_mul(BUDGET_PER_BYTE)
            .saturating_add(BUDGET_BASE);
        let mut found = Found::default();
        self.filter.update(&self.settled, &self.recent);
        let mut stretches = std::mem::take(&mut self.stretches);
        self.filter.stretches(text.as_bytes(), &mut stretches);
        self.settled.search(text, &stretches, &mut budget, &mut found);
        self.recent.search(text, &stretches, &mut budget, &mut found);
        self.stretches = stretches;
        if found.exhausted {
            self.find_whole_runs(text, &mut found.spans);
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
            } else if let Some((key, value)) = run.split_once('=') {
                if self.known.contains(value) {
                    let value_start = start + key.len() + 1;
                    found.push(value_start..value_start + value.len());
                }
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
    let ends_token = is_token_byte(text[end - 1]);
    if ends_token && text.get(end).is_some_and(|&b| is_token_byte(b)) {
        return false;
    }
    let starts_token = is_token_byte(text[start]);
    !starts_token || start == 0 || !is_token_byte(text[start - 1]) || follows_escape(text, start)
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
    fn the_end_filter_and_searches_beside_change_nothing_found() {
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
        // And one whose automatons are rebuilt after every change, against
        // `filtered`, whose recent tier searches new values beside its automaton.
        let mut rebuilt = SecretMemory::default();
        rebuilt.settled.rebuild_always = true;
        rebuilt.recent.rebuild_always = true;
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
                assert_eq!(rebuilt.remember(&value, Recall::IfPasswordLike), added);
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
            assert_eq!(rebuilt.mask_in(&text, "[m]"), expected, "{text:?}");
            for (a, b) in [
                (&plain.settled, &filtered.settled),
                (&plain.recent, &filtered.recent),
                (&rebuilt.settled, &filtered.settled),
                (&rebuilt.recent, &filtered.recent),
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
        assert_eq!(rebuilt.recent.searched_beside, 0);
        assert_eq!(rebuilt.settled.searched_beside, 0);
        assert!(
            filtered.settled.searched_beside > 5,
            "settled tier searched beside: {}",
            filtered.settled.searched_beside
        );
        assert!(
            filtered.recent.searched_beside > 100,
            "searched beside: {}",
            filtered.recent.searched_beside
        );
    }

    /// The end filter takes in each new value as it is remembered instead of
    /// being set afresh from every value: its bits must be those it would
    /// have been set to, through batches moving to the settled tier and the
    /// oldest values being forgotten at the cap.
    #[test]
    fn the_end_filter_kept_up_to_date_is_the_one_set_afresh() {
        let mut memory = SecretMemory::default();
        let mut rebuilds = 0;
        for i in 0..3 * MAX_ENTRIES {
            memory.remember(
                &format!("secret-{i:06}-{}", "x".repeat(i % 7)),
                Recall::IfTokenLike,
            );
            if i % 5 == 0 {
                // A search, which brings the filter up to date.
                let _ = memory.spans_in("some text");
            }
            let kept_up = memory.filter.versions == (memory.settled.version, memory.recent.version);
            rebuilds += usize::from(!kept_up);
            memory.filter.update(&memory.settled, &memory.recent);
            let mut afresh = EndFilter::default();
            afresh.update(&memory.settled, &memory.recent);
            assert_eq!(memory.filter.bits, afresh.bits, "after value {i}");
            assert_eq!(memory.filter.everywhere, afresh.everywhere, "after value {i}");
        }
        // Only forgetting values sets the filter afresh: once per batch past the cap.
        assert!(rebuilds <= 3 * MAX_ENTRIES / RECENT_BATCH, "{rebuilds} rebuilds");
    }

    /// The byte scan of short texts finds the places `str::find` finds, in
    /// non-ASCII text, with overlaps, and for values as long as the text.
    #[test]
    fn the_byte_scan_finds_what_str_find_finds() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        const PIECES: [&str; 8] = ["a", "aa", "b", "é", "日本", "a1", "\"", "ü"];
        let piece = |next: &mut dyn FnMut(usize) -> usize, count: usize| -> String {
            (0..count).map(|_| PIECES[next(PIECES.len())]).collect()
        };
        for _ in 0..20_000 {
            let len = next(40);
            let text = piece(&mut next, len);
            let len = 1 + next(4);
            let value = piece(&mut next, len);
            let by_byte: Vec<usize> = occurrences_by_byte(&text, &value).collect();
            let by_find: Vec<usize> = occurrences_by_find(&text, &value).collect();
            assert_eq!(by_byte, by_find, "{value:?} in {text:?}");
        }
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

    /// New values on every event once the memory is full, each searched for
    /// right after (distinct JWT-like values in one body; a token in
    /// every request): the settled automaton was rebuilt after every batch
    /// of new values, one build per 64 values. It is now rebuilt only when
    /// the values beside it are too many for the text read, or most of it
    /// is forgotten values. Counted, not timed, so a return to a build per
    /// batch fails here whatever the machine's load.
    #[test]
    fn new_values_past_the_cap_rarely_rebuild_the_settled_automaton() {
        let mut memory = SecretMemory::default();
        let values = 5_000;
        for i in 0..values {
            let value = format!(
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c2VyLXtpfSIsIm4iOj{i:08}.c2lnLXtpfS1hYmNkZWZn{i:08}"
            );
            let _ = memory.spans_in(&value);
            memory.remember(&value, Recall::IfTokenLike);
        }
        let batches = values / RECENT_BATCH;
        let builds = memory.settled.builds;
        eprintln!("settled builds: {builds} for {batches} batches");
        assert!(builds * 2 <= batches, "{builds} builds for {batches} batches");
        // And texts too long to search value by value, after every new value:
        // the recent tier's automaton was rebuilt after every insert.
        let mut memory = SecretMemory::default();
        let filler = "rendering the dashboard for user 42, ".repeat(100);
        for i in 0..2_000 {
            memory.remember(&format!("tok-{i:08}-abcdefXYZ"), Recall::IfTokenLike);
            let _ = memory.spans_in(&format!("{filler} retry tok-{:08}-abcdefXYZ", i / 2));
        }
        let builds = memory.recent.builds;
        eprintln!("recent builds: {builds} for 2,000 inserts");
        assert!(builds * 4 <= 2_000, "{builds} builds of the recent automaton");
    }

    /// The settled tier's automaton outlives batches and forgotten values:
    /// a forgotten value is not found through it, and what was settled
    /// since is.
    #[test]
    fn the_settled_automaton_passes_over_forgotten_values() {
        let mut memory = SecretMemory::default();
        let value = |i: usize| format!("token-value-{i:06}");
        for i in 0..MAX_ENTRIES {
            memory.remember(&value(i), Recall::IfTokenLike);
        }
        // Built once, then kept while one more batch settles and the oldest go.
        let _ = memory.spans_in(&value(500));
        assert!(memory.settled.matcher.is_some());
        let matched = memory.settled.matched;
        for i in MAX_ENTRIES..MAX_ENTRIES + RECENT_BATCH {
            memory.remember(&value(i), Recall::IfTokenLike);
        }
        assert!(memory.settled.forgotten > 0);
        let first_kept = MAX_ENTRIES + RECENT_BATCH - memory.len();
        let text = format!(
            "{} {} {} {}",
            value(0),
            value(first_kept - 1),
            value(first_kept),
            value(MAX_ENTRIES + 1)
        );
        let (out, hits) = masked(&mut memory, &text, "[m]");
        assert_eq!(out, format!("{} {} [m] [m]", value(0), value(first_kept - 1)));
        assert_eq!(hits, 2);
        assert_eq!(memory.settled.matched, matched, "not rebuilt");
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
