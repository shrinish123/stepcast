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
    /// Older values, oldest first, in the large automaton.
    settled: Tier,
    /// The newest values, in the small tier.
    recent: Tier,
    /// How many values were remembered so far.
    remembered: u64,
}

impl Default for SecretMemory {
    fn default() -> Self {
        Self {
            known: HashSet::new(),
            // Searched often and rebuilt rarely: always through its automaton.
            settled: Tier::new(0),
            // Changed on every insert: short texts are searched value by value,
            // and the automaton is built only for long ones.
            recent: Tier::new(DIRECT_SEARCH_WORK),
            remembered: 0,
        }
    }
}

/// A list of values and the automaton that finds them, built on first use.
/// See [`SecretMemory::search_state`].
#[derive(Debug, Clone, Copy)]
pub struct SearchState {
    tiers: [(bool, usize); 2],
    remembered: u64,
}

#[derive(Debug)]
struct Tier {
    values: VecDeque<String>,
    matcher: Option<AhoCorasick>,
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
        self.direct_search_left = self.direct_search_work;
    }

    /// Adds every whole-token place a value occurs in `text` to `found`,
    /// overlaps included, spending one unit of `budget` per candidate.
    fn search(&mut self, text: &str, budget: &mut usize, found: &mut Found) {
        if self.values.is_empty() || found.exhausted {
            return;
        }
        let direct_cost = self
            .values
            .len()
            .saturating_mul(text.len().max(DIRECT_SEARCH_MIN_COST));
        if self.matcher.is_none() && direct_cost <= self.direct_search_left {
            self.direct_search_left -= direct_cost;
            return self.search_directly(text, budget, found);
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
        for m in matcher.find_overlapping_iter(text) {
            if *budget == 0 {
                found.exhausted = true;
                return;
            }
            *budget -= 1;
            let value = &values[m.pattern().as_usize()];
            let Some(start) = m.end().checked_sub(value.len()) else {
                continue;
            };
            // The cheap boundary checks first; the comparison only for values
            // longer than the indexed suffix.
            if is_whole_token(text.as_bytes(), start, m.end())
                && (value.len() <= INDEXED_SUFFIX || text.get(start..m.end()) == Some(value.as_str()))
            {
                found.spans.push(start..m.end());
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
        if value.len() > MAX_VALUE_LEN || is_ordinary_value(value) {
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
        self.remembered += 1;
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

    /// How the tiers will search next: whether each has built its automaton,
    /// and how much direct searching each has left. Searching changes it,
    /// and with it how later searches run (and, in text that exhausts the
    /// budget, what they find), so a dry run puts it back.
    pub fn search_state(&self) -> SearchState {
        SearchState {
            tiers: [&self.settled, &self.recent]
                .map(|tier| (tier.matcher.is_some(), tier.direct_search_left)),
            remembered: self.remembered,
        }
    }

    /// Puts back a [`SecretMemory::search_state`] taken since which nothing
    /// was remembered: an automaton built since is dropped, to be built again
    /// when next needed, as it would have been.
    pub fn restore_search_state(&mut self, state: SearchState) {
        assert_eq!(self.remembered, state.remembered, "nothing was remembered since");
        for (tier, (had_matcher, left)) in [&mut self.settled, &mut self.recent].into_iter().zip(state.tiers)
        {
            if !had_matcher {
                tier.matcher = None;
            }
            tier.direct_search_left = left;
        }
    }

    pub fn contains(&self, value: &str) -> bool {
        self.known.contains(value.trim())
    }

    /// Replaces every remembered value in `text` with `mask`, longest match
    /// first. Returns the new text, `None` when nothing was replaced, and how
    /// many values were replaced.
    pub fn mask_in(&mut self, text: &str, mask: &str) -> (Option<String>, usize) {
        if self.known.is_empty() {
            return (None, 0);
        }
        let mut budget = text
            .len()
            .saturating_mul(BUDGET_PER_BYTE)
            .saturating_add(BUDGET_BASE);
        let mut found = Found::default();
        self.settled.search(text, &mut budget, &mut found);
        self.recent.search(text, &mut budget, &mut found);
        if found.exhausted {
            self.find_whole_runs(text, &mut found.spans);
        }
        let mut found = found.spans;
        if found.is_empty() {
            return (None, 0);
        }
        // Leftmost first, and the longest of those that start at the same place.
        found.sort_by_key(|span| (span.start, std::cmp::Reverse(span.end)));
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        let mut hits = 0;
        for span in found {
            if span.start < last {
                continue;
            }
            out.push_str(&text[last..span.start]);
            out.push_str(mask);
            last = span.end;
            hits += 1;
        }
        out.push_str(&text[last..]);
        (Some(out), hits)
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
    fn len(&self) -> usize {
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
