//! Parsing JSON that nests deeper than `serde_json` allows by default.
//!
//! The replay carries the page's DOM as rrweb serializes it: each element is
//! an object whose `childNodes` array holds its children, so every level of
//! the page is two levels of JSON. `serde_json` stops at 128 levels, which a
//! page whose elements nest about 60 deep already reaches. Here the depth is
//! measured first, without parsing, and JSON nested deeper than [`MAX_DEPTH`]
//! is refused, so neither the parser nor the code that walks, writes or drops
//! the result can run out of stack.

use serde::de::{DeserializeOwned, Error as _};

/// The deepest JSON read, in levels of arrays and objects: a page whose
/// elements nest about 250 deep, far beyond real pages. Reading a replay
/// batch this deep, redacting and writing it takes less than 2 MiB of stack
/// in a debug build, and the host reads on its main thread, which has 8 MiB.
pub const MAX_DEPTH: usize = 512;

/// The levels serde_json reads with its default limit.
/// (serde_json's limit of 128 counts the levels it may still open, so it
/// refuses the 128th.)
pub(crate) const SERDE_DEPTH: usize = 127;

/// How deeply the arrays and objects in `bytes` nest, ignoring brackets
/// inside strings. Reads JSON that is not valid too, which then fails to parse.
pub fn depth(bytes: &[u8]) -> usize {
    let (mut depth, mut deepest) = (0usize, 0usize);
    let (mut in_string, mut escaped) = (false, false);
    for &b in bytes {
        if in_string {
            match b {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'[' | b'{' => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

/// Parses `bytes` as `T`, nested up to [`MAX_DEPTH`] levels deep.
pub fn from_slice<T: DeserializeOwned>(bytes: &[u8]) -> serde_json::Result<T> {
    let depth = depth(bytes);
    if depth <= SERDE_DEPTH {
        return serde_json::from_slice(bytes);
    }
    if depth > MAX_DEPTH {
        return Err(serde_json::Error::custom(format!(
            "nested {depth} levels deep, more than the {MAX_DEPTH} read"
        )));
    }
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    // Safe: the depth was measured above.
    deserializer.disable_recursion_limit();
    let value = T::deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(value)
}

/// The value of `"type"` when it is the first key of the object in `bytes`,
/// as the extension and the host write every message and record, and holds
/// no escape: `{"type":"cdp",…}` is `cdp`. `None` otherwise, which is no
/// error: the caller then reads the type wherever it is.
pub fn leading_type(bytes: &[u8]) -> Option<&str> {
    fn skip_space(bytes: &[u8]) -> &[u8] {
        let start = bytes
            .iter()
            .position(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
            .unwrap_or(bytes.len());
        &bytes[start..]
    }
    let rest = skip_space(bytes).strip_prefix(b"{")?;
    let rest = skip_space(rest).strip_prefix(b"\"type\"")?;
    let rest = skip_space(rest).strip_prefix(b":")?;
    let rest = skip_space(rest).strip_prefix(b"\"")?;
    let end = rest.iter().position(|&b| b == b'"' || b == b'\\')?;
    if rest[end] != b'"' {
        return None;
    }
    std::str::from_utf8(&rest[..end]).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn nested(levels: usize) -> String {
        format!("{}{}", "[".repeat(levels), "]".repeat(levels))
    }

    #[test]
    fn measures_nesting_outside_strings() {
        assert_eq!(depth(b"1"), 0);
        assert_eq!(depth(br#"{"a": [1, {"b": []}]}"#), 4);
        assert_eq!(
            depth(br#"["[[[", "\"[[", {}]"#),
            2,
            "brackets in strings do not count"
        );
        assert_eq!(depth(br#"["\\", []]"#), 2, "an escaped backslash ends the escape");
    }

    #[test]
    fn reads_json_deeper_than_serde_alone() {
        let deep = nested(SERDE_DEPTH + 50);
        assert!(serde_json::from_str::<Value>(&deep).is_err());
        // In a thread with room to spare: tests run on small stacks in debug builds.
        let value = std::thread::Builder::new()
            .stack_size(32 << 20)
            .spawn(move || from_slice::<Value>(deep.as_bytes()).map(|v| v.is_array()))
            .unwrap()
            .join()
            .unwrap();
        assert!(value.unwrap());
        assert!(from_slice::<Value>(b"[1, 2]").is_ok());
    }

    #[test]
    fn finds_a_leading_type() {
        assert_eq!(leading_type(br#"{"type":"cdp","t":1}"#), Some("cdp"));
        assert_eq!(
            leading_type(b" {\n \"type\" :\t\"video-chunk\" }"),
            Some("video-chunk")
        );
        assert_eq!(
            leading_type(br#"{"t":1,"type":"cdp"}"#),
            None,
            "not the first key"
        );
        assert_eq!(leading_type(br#"{"type":"c\u0064p"}"#), None, "an escape");
        assert_eq!(leading_type(br#"{"type":1}"#), None);
        assert_eq!(leading_type(br#"{"type":"cdp"#), None);
        assert_eq!(leading_type(br#"{"types":"cdp"}"#), None);
        assert_eq!(leading_type(b""), None);
    }

    #[test]
    fn reads_json_at_and_around_serde_depth() {
        // On a thread with room to spare, as above.
        let read = std::thread::Builder::new()
            .stack_size(32 << 20)
            .spawn(|| {
                [127, 128, 129, 200]
                    .map(|levels| (levels, from_slice::<Value>(nested(levels).as_bytes()).is_ok()))
            })
            .unwrap()
            .join()
            .unwrap();
        for (levels, ok) in read {
            assert!(ok, "{levels} levels");
        }
        assert!(serde_json::from_str::<Value>(&nested(SERDE_DEPTH)).is_ok());
        assert!(serde_json::from_str::<Value>(&nested(SERDE_DEPTH + 1)).is_err());
    }

    #[test]
    fn refuses_json_deeper_than_the_limit() {
        let err = from_slice::<Value>(nested(MAX_DEPTH + 1).as_bytes()).unwrap_err();
        assert!(err.to_string().contains("more than the 512 read"), "{err}");
        assert!(from_slice::<Value>(b"[[1]] trailing").is_err());
        let deep_and_broken = format!("{} x", nested(SERDE_DEPTH + 1));
        assert!(from_slice::<Value>(deep_and_broken.as_bytes()).is_err());
    }
}
