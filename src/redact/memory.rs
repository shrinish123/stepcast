//! Secrets seen earlier in a session, masked wherever they appear again.
//!
//! Only token-like values are remembered (long, no spaces, digits or mixed
//! symbols), so ordinary words such as "undefined" or "authentication" never
//! become masks. The set is capped, and one Aho-Corasick automaton matches all
//! of it in a single pass, longest match first.

use aho_corasick::{AhoCorasick, MatchKind};

/// Values shorter than this are never remembered.
const MIN_LEN: usize = 12;
/// At most this many values are remembered per session; later ones are ignored.
const MAX_ENTRIES: usize = 1024;

#[derive(Debug, Default)]
pub struct SecretMemory {
    values: Vec<String>,
    /// Rebuilt lazily after `values` changes.
    matcher: Option<AhoCorasick>,
}

impl SecretMemory {
    /// Remembers `value` if it looks like a token. Returns whether it was added.
    pub fn remember(&mut self, value: &str) -> bool {
        let value = value.trim();
        if !looks_like_token(value) || self.values.len() >= MAX_ENTRIES || self.contains(value) {
            return false;
        }
        self.values.push(value.to_string());
        self.matcher = None;
        true
    }

    pub fn contains(&self, value: &str) -> bool {
        self.values.iter().any(|v| v == value.trim())
    }

    /// Replaces every remembered value in `text` with `mask`. Returns the new
    /// text and how many values were replaced.
    pub fn mask_in(&mut self, text: &str, mask: &str) -> (String, usize) {
        if self.values.is_empty() {
            return (text.to_string(), 0);
        }
        let matcher = self.matcher.get_or_insert_with(|| {
            AhoCorasick::builder()
                .match_kind(MatchKind::LeftmostLongest)
                .build(&self.values)
                .expect("remembered values form a valid automaton")
        });
        let hits = matcher.find_iter(text).count();
        if hits == 0 {
            return (text.to_string(), 0);
        }
        let masks = vec![mask; self.values.len()];
        (matcher.replace_all(text, &masks), hits)
    }
}

/// Long, no whitespace, and not a plain word: it must contain a digit, or
/// letters with symbols such as `-`, `_`, `.`, `/`, `+` or `=` and either mixed
/// case or 20 characters or more.
pub fn looks_like_token(value: &str) -> bool {
    if value.len() < MIN_LEN || value.chars().any(char::is_whitespace) {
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
            assert!(!memory.remember(word), "{word}");
        }
        assert!(memory.remember("s3ss10nT0k3nValue"));
        assert!(memory.remember("sk_live_abcdefghijklmnop"));
        assert!(!memory.remember("s3ss10nT0k3nValue"), "duplicates are ignored");
        assert_eq!(memory.values.len(), 2);
    }

    #[test]
    fn longest_match_wins() {
        let mut memory = SecretMemory::default();
        memory.remember("abcdefgh1234");
        memory.remember("abcdefgh1234SECRETTAIL");
        let (out, hits) = memory.mask_in("x abcdefgh1234SECRETTAIL y abcdefgh1234", "[m]");
        assert_eq!(out, "x [m] y [m]");
        assert_eq!(hits, 2);
    }

    #[test]
    fn capped() {
        let mut memory = SecretMemory::default();
        for i in 0..MAX_ENTRIES + 10 {
            memory.remember(&format!("token-value-{i:06}"));
        }
        assert_eq!(memory.values.len(), MAX_ENTRIES);
    }

    #[test]
    fn large_inputs_are_fast() {
        let mut memory = SecretMemory::default();
        for i in 0..MAX_ENTRIES {
            memory.remember(&format!("cookie-value-{i:08}"));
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
