//! A JSON body the extension sent only the start of, made whole again so
//! the JSON rules can read it: nested keys, `{"name": "api_key", "value":
//! …}` pairs and the rest only work on parsed JSON, and a big API list cut
//! at 256 KiB is otherwise left to the text passes.
//!
//! The text is cut back to the end of the last complete value (or the last
//! opened container), which drops a dangling key, a key without its value
//! and a partial number or literal. A string value the cut lands in is
//! closed where it was cut (the caller has already dropped its last partial
//! word), so a long `{"html": "<p>…"}` keeps what came. Then the containers
//! still open are closed. One pass over the text, no backtracking; text that
//! breaks the grammar before its end, or nests past the parser's limit, is
//! left as it came.

use crate::json::SERDE_DEPTH;

/// What the scan expects next inside a container.
#[derive(Clone, Copy, PartialEq)]
enum Want {
    /// In an object: a key, or its end.
    Key,
    /// In an object: the `:` after a key.
    Colon,
    /// A value (in an array, after a `:`, or at the top).
    Value,
    /// A `,` or the container's end.
    Next,
}

/// `text`, a JSON document cut short, closed into one that parses, and how
/// many containers the cut left open (the last value of each holds the next
/// one, so they are the chain of last values from the top): `None` when it
/// holds no complete value to keep, or is not JSON.
pub(super) fn close_json(text: &str) -> Option<(String, usize)> {
    let cut = scan(text)?;
    // Past the JSON parser's depth limit the closed text would not parse
    // either; the text passes read it as it came.
    if cut.open.len() > SERDE_DEPTH {
        return None;
    }
    let mut out = String::with_capacity(cut.keep + cut.open.len() + 1);
    out.push_str(&text[..cut.keep]);
    if cut.in_string {
        out.push('"');
    }
    for &container in cut.open.iter().rev() {
        out.push(if container == b'{' { '}' } else { ']' });
    }
    Some((out, cut.open.len()))
}

/// Where a cut document is kept to, and what is left open there.
struct Cut {
    /// The length of the prefix kept.
    keep: usize,
    /// The prefix ends inside a string value, which needs its closing quote.
    in_string: bool,
    /// The containers open at the end of the prefix, innermost last.
    open: Vec<u8>,
}

/// The longest prefix of `text` that ends after a complete value inside its
/// containers, right after one was opened, or inside a string value: `None`
/// when the text breaks the grammar before its end (it is not JSON that was
/// cut, and keeping only its start would lose the rest).
fn scan(text: &str) -> Option<Cut> {
    let bytes = text.as_bytes();
    // The containers open, and what each expects next.
    let mut stack: Vec<(u8, Want)> = Vec::new();
    // The top level wants one value.
    let mut top = Want::Value;
    let mut keep = 0;
    let mut in_string = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let want = stack.last().map_or(top, |&(_, w)| w);
        // What a container wants once one of its values ended at `end`.
        let mut ended = |stack: &mut Vec<(u8, Want)>, end: usize| {
            match stack.last_mut() {
                Some((_, w)) => *w = Want::Next,
                None => top = Want::Next,
            }
            keep = end;
        };
        match b {
            b'"' => {
                let Some(end) = string_end(bytes, i + 1) else {
                    // Cut inside: a value is closed where it was cut; a key
                    // is dropped with what led to it.
                    if want == Want::Value {
                        keep = complete_escapes(bytes, i + 1);
                        in_string = true;
                    }
                    break;
                };
                match want {
                    Want::Key => stack.last_mut()?.1 = Want::Colon,
                    Want::Value => ended(&mut stack, end),
                    _ => return None,
                }
                i = end;
            }
            b'{' | b'[' if want == Want::Value => {
                stack.push((b, if b == b'{' { Want::Key } else { Want::Value }));
                keep = i + 1;
                i += 1;
            }
            b'}' | b']' => {
                let &(open, inner) = stack.last()?;
                let matches = (open == b'{' && b == b'}') || (open == b'[' && b == b']');
                // An empty container, or one after a complete value.
                let empty = (open == b'{' && inner == Want::Key) || (open == b'[' && inner == Want::Value);
                if !matches || !(inner == Want::Next || empty) {
                    return None;
                }
                stack.pop();
                ended(&mut stack, i + 1);
                i += 1;
            }
            b':' if want == Want::Colon => {
                stack.last_mut()?.1 = Want::Value;
                i += 1;
            }
            b',' if want == Want::Next && !stack.is_empty() => {
                let (open, w) = stack.last_mut()?;
                *w = if *open == b'{' { Want::Key } else { Want::Value };
                i += 1;
            }
            _ if want == Want::Value => {
                // A number or a literal, to the next delimiter; one at the
                // very end may be cut (12 of 1234, tr of true).
                let end = bytes[i..]
                    .iter()
                    .position(|&c| matches!(c, b',' | b'}' | b']' | b':') || c.is_ascii_whitespace())
                    .map_or(bytes.len(), |n| i + n);
                if end == bytes.len() {
                    break;
                }
                let token = &text[i..end];
                let literal = matches!(token, "true" | "false" | "null");
                let number = token
                    .bytes()
                    .next()
                    .is_some_and(|c| c == b'-' || c.is_ascii_digit())
                    && token.parse::<f64>().is_ok();
                if !literal && !number {
                    return None;
                }
                ended(&mut stack, end);
                i = end;
            }
            _ => return None,
        }
    }
    (keep > 0).then(|| Cut {
        keep,
        in_string,
        open: stack.into_iter().map(|(open, _)| open).collect(),
    })
}

/// The index after the quote that closes the string whose text starts at
/// `from`, or `None` when the text ends first.
fn string_end(bytes: &[u8], from: usize) -> Option<usize> {
    let mut escaped = false;
    for (n, &b) in bytes[from..].iter().enumerate() {
        match b {
            _ if escaped => escaped = false,
            b'\\' => escaped = true,
            b'"' => return Some(from + n + 1),
            _ => {}
        }
    }
    None
}

/// The end of the text of a string cut short (it starts at `from` and runs
/// to the end of `bytes`), without an escape the cut broke: a lone `\`, a
/// `\u` with fewer than four digits, or half a surrogate pair (`\ud83d`
/// whose `\ude00` was cut, or a lone one left before it), none of which
/// parse.
fn complete_escapes(bytes: &[u8], from: usize) -> usize {
    let mut escaped = false;
    // Where each escape starts.
    let mut escapes = Vec::new();
    for (n, &b) in bytes[from..].iter().enumerate() {
        match b {
            _ if escaped => escaped = false,
            b'\\' => {
                escaped = true;
                escapes.push(from + n);
            }
            _ => {}
        }
    }
    // The code unit of a complete `\uXXXX` at `at`.
    let unit = |at: usize| {
        let hex = bytes.get(at + 2..at + 6)?;
        (bytes.get(at + 1) == Some(&b'u') && hex.iter().all(u8::is_ascii_hexdigit))
            .then(|| u32::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok())
            .flatten()
    };
    let mut end = bytes.len();
    while let Some(at) = escapes.pop() {
        let broken = if at + 1 == end {
            // A lone `\`.
            true
        } else if bytes[at + 1] == b'u' {
            match unit(at).filter(|_| at + 6 <= end) {
                // Fewer than four digits.
                None => true,
                // The first half of a pair, with nothing after it to pair it.
                Some(0xd800..=0xdbff) => true,
                // The second half, paired only by a first half just before it.
                Some(0xdc00..=0xdfff) => {
                    !(escapes.last() == Some(&(at.wrapping_sub(6)))
                        && unit(at - 6).is_some_and(|u| (0xd800..0xdc00).contains(&u)))
                }
                Some(_) => false,
            }
        } else {
            false
        };
        if !broken {
            break;
        }
        end = at;
    }
    end
}

#[cfg(test)]
mod tests {
    use super::close_json;
    use serde_json::Value;

    fn closed(text: &str) -> Value {
        let (repaired, _) = close_json(text).unwrap_or_else(|| panic!("no repair for {text}"));
        serde_json::from_str(&repaired).unwrap_or_else(|e| panic!("{repaired}: {e}"))
    }

    #[test]
    fn cut_documents_close_at_their_last_complete_value() {
        assert_eq!(
            closed(r#"[{"a":1},{"b":2},{"c""#),
            serde_json::json!([{"a": 1}, {"b": 2}, {}])
        );
        assert_eq!(
            closed(r#"{"x":{"y":[1,2,"#),
            serde_json::json!({"x": {"y": [1, 2]}})
        );
        assert_eq!(
            closed(r#"{"x":{"y":"a\"b"#),
            serde_json::json!({"x": {"y": "a\"b"}})
        );
        assert_eq!(
            closed(r#"{"html":"<p>Hello, "#),
            serde_json::json!({"html": "<p>Hello, "})
        );
        assert_eq!(closed(r#"{"s":"a\"#), serde_json::json!({"s": "a"}));
        assert_eq!(closed(r#"{"s":"a\u00"#), serde_json::json!({"s": "a"}));
        assert_eq!(closed(r#"{"s":"a\u0041"#), serde_json::json!({"s": "aA"}));
        assert_eq!(closed(r#"{"s":"a\ud83d"#), serde_json::json!({"s": "a"}));
        assert_eq!(closed(r#"{"s":"a \ud83d "#), serde_json::json!({"s": "a "}));
        assert_eq!(closed(r#"{"s":"a\ud800\ud800"#), serde_json::json!({"s": "a"}));
        assert_eq!(closed(r#"{"s":"a\udc00"#), serde_json::json!({"s": "a"}));
        assert_eq!(closed(r#"{"s":"a\ud83d\ude0"#), serde_json::json!({"s": "a"}));
        assert_eq!(
            closed(r#"{"s":"a\ud83d\ude00"#),
            serde_json::json!({"s": "a\u{1f600}"})
        );
        assert_eq!(closed(r#"{"s":"a\\"#), serde_json::json!({"s": "a\\"}));
        assert_eq!(closed(r#"["a","b"#), serde_json::json!(["a", "b"]));
        assert_eq!(closed(r#""cut"#), serde_json::json!("cut"));
        assert_eq!(closed(r#"{"n":[1,2,123"#), serde_json::json!({"n": [1, 2]}));
        assert_eq!(closed(r#"{"k":"v","k2":"#), serde_json::json!({"k": "v"}));
        assert_eq!(closed(r#"{"k":"v","k2""#), serde_json::json!({"k": "v"}));
        assert_eq!(closed(r#"{"t":tr"#), serde_json::json!({}));
        assert_eq!(closed(r#"{"s":"a]}\\","#), serde_json::json!({"s": "a]}\\"}));
        assert!(close_json("not json").is_none());
        assert!(
            close_json(&"[1,".repeat(200)).is_none(),
            "too deep to parse once closed"
        );
        assert!(
            close_json("[INFO] started\n[INFO] ready, then").is_none(),
            "a log is not cut JSON"
        );
        assert!(close_json(r#"{"a":1}{"b":"#).is_none());
    }
}
