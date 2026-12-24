//! Cutting long text short, by characters, never inside one.

// Code from before the bump to Rust 1.88 (which rmcp needs), where clippy
// started to suggest let-chains and `is_multiple_of`. Remove once the stacked
// PRs have landed and this module is updated.
#![allow(clippy::manual_is_multiple_of)]

use std::borrow::Cow;

/// `text` cut to `max` characters with an ellipsis, borrowed when it fits.
pub fn clip(text: &str, max: usize) -> Cow<'_, str> {
    // A character takes at least a byte: short text needs no counting.
    if text.len() <= max {
        return Cow::Borrowed(text);
    }
    match text.char_indices().nth(max) {
        Some((cut, _)) => Cow::Owned(format!("{}…", &text[..cut])),
        None => Cow::Borrowed(text),
    }
}

pub fn truncate(text: &str, max: usize) -> String {
    clip(text, max).into_owned()
}

/// Cuts `text` in place, as [`clip`] does, and frees what was cut: a 5 MB
/// console message must not keep 5 MB once only 4,000 characters are kept.
/// Returns whether anything was cut.
pub fn cut(text: &mut String, max: usize) -> bool {
    if text.len() <= max {
        return false;
    }
    let Some((end, _)) = text.char_indices().nth(max) else {
        return false;
    };
    text.truncate(end);
    text.push('…');
    text.shrink_to_fit();
    true
}

/// `1,234,567`.
pub fn count(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuts_by_characters() {
        assert_eq!(truncate("héllo", 2), "hé…");
        assert_eq!(truncate("hi", 5), "hi");
        assert!(matches!(clip("hi", 2), Cow::Borrowed("hi")));
    }

    #[test]
    fn cutting_in_place_frees_the_rest() {
        let mut text = "नमस्ते".repeat(10_000);
        assert!(cut(&mut text, 3));
        assert_eq!(text, "नमस…");
        assert!(text.capacity() < 64);
        let mut short = String::from("ok");
        assert!(!cut(&mut short, 2));
        assert_eq!(short, "ok");
    }

    #[test]
    fn counts_have_thousands_separators() {
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        assert_eq!(count(1000), "1,000");
        assert_eq!(count(400_000), "400,000");
        assert_eq!(count(1_234_567), "1,234,567");
    }
}
