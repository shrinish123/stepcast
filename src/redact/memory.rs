//! Secrets seen earlier in a session, masked wherever they appear again.
//!
//! What is remembered depends on where a value was found ([`Recall`]): values
//! under password-like keys are remembered from six characters, other values
//! only when they look like a token, so ordinary words such as "undefined" or
//! "authentication" never become masks. A remembered value is masked only as a
//! whole token, never inside a longer one.
//!
//! At most [`MAX_ENTRIES`] values are kept; the oldest are forgotten first.
//! Values longer than [`MAX_VALUE_LEN`] are not kept: they are rarely repeated
//! verbatim.
//!
//! Values are found with Aho-Corasick automatons in two tiers: the newest
//! values sit in a small automaton that is cheap to rebuild after every
//! insert, and are moved into the large one in batches, so a long session that
//! keeps meeting new secrets does not rebuild the large automaton each time.
//! The automatons hold only the last [`INDEXED_SUFFIX`] bytes of each value,
//! and a match is confirmed against the whole value, so long tokens do not
//! make them costly to build. Suffixes rather than prefixes, because tokens of
//! one kind often share a prefix (a JWT header, `sk_live_`) but end randomly.

use aho_corasick::{AhoCorasick, AhoCorasickKind};
use std::collections::{HashSet, VecDeque};
use std::ops::Range;

/// Values shorter than this are remembered only under password-like keys.
const MIN_TOKEN_LEN: usize = 12;
/// Values under password-like keys shorter than this are never remembered.
const MIN_PASSWORD_LEN: usize = 6;
/// At most this many values are remembered per session.
const MAX_ENTRIES: usize = 1024;
/// Longer values are not remembered. Large JSON Web Tokens are still found by shape.
const MAX_VALUE_LEN: usize = 4096;
/// How many new values wait in the small automaton before a batch moves to the large one.
const RECENT_BATCH: usize = 64;
/// How many trailing bytes of each value the automatons hold.
const INDEXED_SUFFIX: usize = 64;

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
    /// The newest values, in the small automaton.
    recent: Tier,
}

impl Default for SecretMemory {
    fn default() -> Self {
        Self {
            known: HashSet::new(),
            // Searched often and rebuilt rarely: let the crate pick the fastest search.
            settled: Tier::new(None),
            // Rebuilt after every insert: cheap to build and still quick to search.
            recent: Tier::new(Some(AhoCorasickKind::ContiguousNFA)),
        }
    }
}

/// A list of values and the automaton that finds them, built on first use.
#[derive(Debug)]
struct Tier {
    values: VecDeque<String>,
    kind: Option<AhoCorasickKind>,
    matcher: Option<AhoCorasick>,
}

impl Tier {
    fn new(kind: Option<AhoCorasickKind>) -> Self {
        Self {
            values: VecDeque::new(),
            kind,
            matcher: None,
        }
    }

    fn push(&mut self, value: String) {
        self.values.push_back(value);
        self.matcher = None;
    }

    /// Every place a value occurs in `text`, overlaps included.
    fn matches(&mut self, text: &str) -> Vec<Range<usize>> {
        if self.values.is_empty() {
            return Vec::new();
        }
        let (values, kind) = (&self.values, self.kind);
        let matcher = self.matcher.get_or_insert_with(|| {
            AhoCorasick::builder()
                .kind(kind)
                .build(values.iter().map(|value| indexed_suffix(value)))
                .expect("remembered values form a valid automaton")
        });
        // Pattern IDs follow the order of `values`; a suffix match counts only
        // when the whole value comes before it.
        matcher
            .find_overlapping_iter(text)
            .filter_map(|m| {
                let value = &values[m.pattern().as_usize()];
                text[..m.end()]
                    .ends_with(value.as_str())
                    .then(|| m.end() - value.len()..m.end())
            })
            .collect()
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
        if value.len() > MAX_VALUE_LEN {
            return false;
        }
        let worth_remembering = match recall {
            Recall::Never => false,
            Recall::IfOpaque => looks_opaque(value),
            Recall::IfTokenLike => looks_like_token(value),
            Recall::IfPasswordLike => looks_like_token(value) || looks_like_password(value),
        };
        if !worth_remembering || self.known.contains(value) {
            return false;
        }
        self.known.insert(value.to_string());
        self.recent.push(value.to_string());
        if self.recent.values.len() >= RECENT_BATCH {
            self.settle_recent();
        }
        true
    }

    /// Moves the newest values into the large automaton, forgetting the oldest
    /// values beyond the cap. The large automaton is rebuilt on its next use.
    fn settle_recent(&mut self) {
        self.settled.values.extend(self.recent.values.drain(..));
        self.recent.matcher = None;
        while self.settled.values.len() > MAX_ENTRIES - RECENT_BATCH {
            if let Some(oldest) = self.settled.values.pop_front() {
                self.known.remove(&oldest);
            }
        }
        self.settled.matcher = None;
    }

    pub fn contains(&self, value: &str) -> bool {
        self.known.contains(value.trim())
    }

    /// Replaces every remembered value in `text` with `mask`, longest match
    /// first. Returns the new text and how many values were replaced.
    pub fn mask_in(&mut self, text: &str, mask: &str) -> (String, usize) {
        if self.known.is_empty() {
            return (text.to_string(), 0);
        }
        let mut found: Vec<Range<usize>> = self.settled.matches(text);
        found.extend(self.recent.matches(text));
        found.retain(|span| is_whole_token(text, span));
        if found.is_empty() {
            return (text.to_string(), 0);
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
        (out, hits)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.known.len()
    }
}

/// Characters that continue a token: a match next to one is part of a longer value.
fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Whether `span` is a whole token in `text`, not the middle of a longer one
/// (`123456789012` inside `9123456789012345`). A preceding `%22` or `\"`
/// escape counts as a boundary.
fn is_whole_token(text: &str, span: &Range<usize>) -> bool {
    let value = &text[span.clone()];
    let starts_token = value.chars().next().is_some_and(is_token_char);
    let ends_token = value.chars().next_back().is_some_and(is_token_char);
    let before = text[..span.start].chars().next_back();
    let after = text[span.end..].chars().next();
    let open_before =
        !starts_token || !before.is_some_and(is_token_char) || follows_escape(text.as_bytes(), span.start);
    let open_after = !ends_token || !after.is_some_and(is_token_char);
    open_before && open_after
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

/// Long, no whitespace, and not a plain word: it must contain a digit, or
/// letters with symbols such as `-`, `_`, `.`, `/`, `+` or `=` and either mixed
/// case or 20 characters or more.
pub fn looks_like_token(value: &str) -> bool {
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
pub fn looks_opaque(value: &str) -> bool {
    looks_like_token(value)
        && value.chars().any(|c| c.is_ascii_alphabetic())
        && value.chars().any(|c| c.is_ascii_digit())
        && !value.contains([':', '@'])
        && !value.starts_with('/')
}

/// Six characters or more, not a placeholder, and not one repeated character
/// (`********`).
fn looks_like_password(value: &str) -> bool {
    let mut chars = value.chars();
    let first = chars.next();
    let repeated = chars.all(|c| Some(c) == first);
    value.chars().count() >= MIN_PASSWORD_LEN
        && !repeated
        && !NOT_PASSWORDS.iter().any(|word| value.eq_ignore_ascii_case(word))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        for placeholder in ["undefined", "Password", "[redacted]", "********", "abc12"] {
            assert!(
                !memory.remember(placeholder, Recall::IfPasswordLike),
                "{placeholder}"
            );
        }
        assert!(!memory.remember("hunter3", Recall::IfTokenLike));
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
        let (out, hits) = memory.mask_in(&format!("a {second} b {first} c third-{suffix}"), "[m]");
        assert_eq!(out, format!("a [m] b [m] c third-{suffix}"));
        assert_eq!(hits, 2);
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
        let (out, hits) = memory.mask_in("x abcdefgh1234SECRETTAIL y abcdefgh1234", "[m]");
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
        let (out, _) = memory.mask_in("x abcdefgh1234SECRETTAIL y", "[m]");
        assert_eq!(out, "x [m] y");
    }

    #[test]
    fn matches_whole_tokens_only() {
        let mut memory = SecretMemory::default();
        memory.remember("123456789012", Recall::IfTokenLike);
        memory.remember("hunter2", Recall::IfPasswordLike);
        let (out, hits) = memory.mask_in("id 9123456789012345 and xhunter2 and hunter2x", "[m]");
        assert_eq!(out, "id 9123456789012345 and xhunter2 and hunter2x");
        assert_eq!(hits, 0);
        let (out, _) = memory.mask_in(
            "user 123456789012, p=hunter2; \"hunter2\" %22hunter2%22 \\\"hunter2\\\"",
            "[m]",
        );
        assert_eq!(out, "user [m], p=[m]; \"[m]\" %22[m]%22 \\\"[m]\\\"");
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
        let (out, hits) = memory.mask_in(&format!("x {newest} y token-value-000000"), "[m]");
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
        let (_, hits) = memory.mask_in(&text, "[m]");
        assert_eq!(hits, 0);
        // A single automaton pass; debug builds included, this stays well under a second.
        assert!(
            started.elapsed().as_secs_f64() < 2.0,
            "took {:?}",
            started.elapsed()
        );
    }
}
