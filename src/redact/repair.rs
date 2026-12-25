//! A JSON body the extension sent only the start of, made whole again so
//! the JSON rules can read it: nested keys, `{"name": "api_key", "value":
//! …}` pairs and the rest only work on parsed JSON, and a big API list cut
//! at 256 KiB is otherwise left to the text passes.
//!
//! The text is cut back to the end of the last complete value (or the last
//! opened container), which drops a dangling key, a key without its value
//! and a partial string, number or literal, and the containers still open
//! there are closed. Two passes over the text, no backtracking; text that
//! breaks the grammar before its end, or nests past the parser's limit, is
//! left as it came.

/// serde_json's nesting limit.
const MAX_DEPTH: usize = 128;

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

/// `text`, a JSON document cut short, closed into one that parses: `None`
/// when it holds no complete value to keep, or is not JSON.
pub(super) fn close_json(text: &str) -> Option<String> {
    let keep = complete_prefix(text)?;
    let prefix = &text[..keep];
    let mut out = String::with_capacity(keep + 16);
    out.push_str(prefix);
    // The containers still open at `keep`, innermost last.
    let mut open = Vec::new();
    let mut in_string = false;
    let mut escaped = false;
    for &b in prefix.as_bytes() {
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
            b'{' | b'[' => open.push(b),
            b'}' | b']' => {
                open.pop();
            }
            _ => {}
        }
    }
    // Past the JSON parser's depth limit the closed text would not parse
    // either; the text passes read it as it came.
    if open.len() > MAX_DEPTH {
        return None;
    }
    for &container in open.iter().rev() {
        out.push(if container == b'{' { '}' } else { ']' });
    }
    Some(out)
}

/// The length of the longest prefix of `text` that ends after a complete
/// value inside its containers, or right after one was opened: `None` when
/// the text breaks the grammar before its end (it is not JSON that was cut,
/// and keeping only its start would lose the rest).
fn complete_prefix(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut stack: Vec<(u8, Want)> = Vec::new();
    // The top level wants one value.
    let mut top = Want::Value;
    let mut keep = None;
    let mut i = 0;
    let want = |stack: &Vec<(u8, Want)>, top: Want| stack.last().map_or(top, |&(_, w)| w);
    // A value ended at `end`: the container now wants a comma or its end.
    let ended = |stack: &mut Vec<(u8, Want)>, top: &mut Want, keep: &mut Option<usize>, end: usize| {
        match stack.last_mut() {
            Some((_, w)) => *w = Want::Next,
            None => *top = Want::Next,
        }
        *keep = Some(end);
    };
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let w = want(&stack, top);
        match b {
            b'"' => {
                // A string, to its closing quote; a cut one ends the scan.
                let mut j = i + 1;
                let mut escaped = false;
                let mut closed = false;
                while j < bytes.len() {
                    match bytes[j] {
                        _ if escaped => escaped = false,
                        b'\\' => escaped = true,
                        b'"' => {
                            closed = true;
                            break;
                        }
                        _ => {}
                    }
                    j += 1;
                }
                if !closed {
                    break;
                }
                match w {
                    Want::Key => {
                        if let Some((_, w)) = stack.last_mut() {
                            *w = Want::Colon;
                        }
                    }
                    Want::Value => ended(&mut stack, &mut top, &mut keep, j + 1),
                    _ => return None,
                }
                i = j + 1;
            }
            b'{' | b'[' if w == Want::Value => {
                stack.push((b, if b == b'{' { Want::Key } else { Want::Value }));
                keep = Some(i + 1);
                i += 1;
            }
            b'}' | b']' => {
                let &(open, inner) = stack.last()?;
                let matches = (open == b'{' && b == b'}') || (open == b'[' && b == b']');
                // An empty container, or one after a complete value.
                let empty_ok = (open == b'{' && inner == Want::Key) || (open == b'[' && inner == Want::Value);
                if !matches || !(inner == Want::Next || empty_ok) {
                    return None;
                }
                stack.pop();
                ended(&mut stack, &mut top, &mut keep, i + 1);
                i += 1;
            }
            b':' if w == Want::Colon => {
                if let Some((_, w)) = stack.last_mut() {
                    *w = Want::Value;
                }
                i += 1;
            }
            b',' if w == Want::Next && !stack.is_empty() => {
                if let Some((open, w)) = stack.last_mut() {
                    *w = if *open == b'{' { Want::Key } else { Want::Value };
                }
                i += 1;
            }
            _ if w == Want::Value => {
                // A number or a literal, to the next delimiter; one at the
                // very end may be cut (12 of 1234, tr of true).
                let mut j = i;
                while j < bytes.len()
                    && !matches!(bytes[j], b',' | b'}' | b']' | b':')
                    && !bytes[j].is_ascii_whitespace()
                {
                    j += 1;
                }
                if j == bytes.len() {
                    break;
                }
                let token = &text[i..j];
                let literal = matches!(token, "true" | "false" | "null");
                let number = token.parse::<f64>().is_ok()
                    && token
                        .bytes()
                        .next()
                        .is_some_and(|c| c == b'-' || c.is_ascii_digit());
                if !literal && !number {
                    return None;
                }
                ended(&mut stack, &mut top, &mut keep, j);
                i = j;
            }
            _ => return None,
        }
    }
    keep_or_none(keep)
}

fn keep_or_none(keep: Option<usize>) -> Option<usize> {
    keep.filter(|&k| k > 0)
}

#[cfg(test)]
mod tests {
    use super::close_json;
    use serde_json::Value;

    fn closed(text: &str) -> Value {
        let repaired = close_json(text).unwrap_or_else(|| panic!("no repair for {text}"));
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
        assert_eq!(closed(r#"{"x":{"y":"a\"b"#), serde_json::json!({"x": {}}));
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
        assert!(close_json(r#""cut"#).is_none());
    }
}
