//! Console text the way DevTools shows it, from the `Runtime.RemoteObject`
//! arguments and exception details Chrome sends.

// Written before the bump to Rust 1.88 (which rmcp needs), from which clippy
// suggests let-chains. Remove once the stacked PRs have landed and this
// module is updated.
#![allow(clippy::collapsible_if)]

use serde_json::Value;

/// Properties shown in an object preview before it is cut short.
const MAX_PREVIEW_PROPERTIES: usize = 5;

/// `console.log("%s failed after %d ms", "save", 30, extra)` becomes
/// `save failed after 30 ms extra`: format specifiers in a leading string
/// take the arguments after it, and the rest are joined with spaces.
pub fn format_args(args: &[Value]) -> String {
    let mut rest = args.iter();
    let mut parts = Vec::new();
    if let Some(first) = args.first() {
        if let Some(format) = first.get("value").and_then(Value::as_str) {
            rest.next();
            parts.push(substitute(format, &mut rest));
        }
    }
    parts.extend(rest.map(object_text));
    parts.join(" ")
}

fn substitute<'a>(format: &str, args: &mut impl Iterator<Item = &'a Value>) -> String {
    let mut out = String::with_capacity(format.len());
    let mut chars = format.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let Some(&spec) = chars.peek() else {
            out.push(c);
            break;
        };
        match spec {
            '%' => out.push('%'),
            's' | 'o' | 'O' | 'd' | 'i' | 'f' | 'c' => match args.next() {
                Some(arg) => match spec {
                    'd' | 'i' => out.push_str(&number_text(arg, true)),
                    'f' => out.push_str(&number_text(arg, false)),
                    // Styles only change how DevTools draws the text.
                    'c' => {}
                    // `%o` shows a string as a value, quoted.
                    'o' if arg["type"] == "string" => {
                        out.push_str(&quoted(arg["value"].as_str().unwrap_or_default()));
                    }
                    _ => out.push_str(&object_text(arg)),
                },
                // Not enough arguments: DevTools leaves the specifier as typed.
                None => {
                    out.push(c);
                    out.push(spec);
                }
            },
            _ => {
                out.push(c);
                continue;
            }
        }
        chars.next();
    }
    out
}

/// `%d` and `%f` convert their argument the way DevTools does, so `"42"` is
/// 42 and a BigInt stays `12n`.
fn number_text(arg: &Value, integer: bool) -> String {
    if arg["type"] == "bigint" {
        if let Some(value) = arg["unserializableValue"].as_str() {
            return value.to_string();
        }
    }
    let number = match arg.get("value") {
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(value) => value.as_f64(),
        // `Infinity`, `-Infinity`, `NaN` and `-0` do not fit in JSON.
        None => arg["unserializableValue"]
            .as_str()
            .and_then(|v| v.parse::<f64>().ok()),
    };
    match number {
        Some(n) if n.is_nan() || (integer && n.is_infinite()) => "NaN".into(),
        Some(n) if n.is_infinite() => if n > 0.0 { "Infinity" } else { "-Infinity" }.into(),
        // Adding zero turns -0 into 0, as `parseInt` does.
        Some(n) if integer => format!("{}", n.trunc() + 0.0),
        Some(n) => n.to_string(),
        None => "NaN".into(),
    }
}

/// A string the way DevTools quotes it inside a value: `'it\'s'`.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// One `Runtime.RemoteObject` as text.
pub fn object_text(arg: &Value) -> String {
    match arg.get("value") {
        Some(Value::String(s)) => return s.clone(),
        Some(other) if !other.is_object() && !other.is_array() => return other.to_string(),
        _ => {}
    }
    if let Some(value) = arg["unserializableValue"].as_str() {
        return value.to_string();
    }
    if arg["type"] == "undefined" {
        return "undefined".into();
    }
    // Errors and functions describe themselves; plain objects and arrays read
    // better as their preview.
    let plain = arg["type"] == "object" && (arg["subtype"].is_null() || arg["subtype"] == "array");
    if plain {
        if let Some(preview) = preview_text(&arg["preview"]) {
            return preview;
        }
    }
    arg["description"]
        .as_str()
        .or(arg["type"].as_str())
        .unwrap_or_default()
        .to_string()
}

/// `{id: 3, name: "x"}`, `[1, 2, …]`.
fn preview_text(preview: &Value) -> Option<String> {
    let properties = preview["properties"].as_array()?;
    let array = preview["subtype"] == "array";
    let mut items: Vec<String> = properties
        .iter()
        .take(MAX_PREVIEW_PROPERTIES)
        .map(|p| {
            let value = p["value"].as_str().unwrap_or_default();
            let value = if p["type"] == "string" {
                quoted(value)
            } else {
                value.to_string()
            };
            if array {
                value
            } else {
                format!("{}: {value}", p["name"].as_str().unwrap_or_default())
            }
        })
        .collect();
    if preview["overflow"].as_bool().unwrap_or(false) || properties.len() > MAX_PREVIEW_PROPERTIES {
        items.push("…".into());
    }
    let (open, close) = if array { ('[', ']') } else { ('{', '}') };
    Some(format!("{open}{}{close}", items.join(", ")))
}

/// `Uncaught TypeError: x is undefined` with its stack, or
/// `Uncaught (in promise) boom (https://a.test/app.js:3:9)`.
pub fn exception_text(details: &Value) -> String {
    let prefix = details["text"]
        .as_str()
        .filter(|t| !t.is_empty())
        .unwrap_or("Uncaught");
    let exception = &details["exception"];
    let thrown = if exception.is_object() {
        object_text(exception)
    } else {
        String::new()
    };
    // Chrome often puts the message in `text` as well as in the exception
    // (`Uncaught TypeError: x` and `TypeError: x` with its stack): say it once.
    let first_line = thrown.lines().next().unwrap_or_default();
    // Only as a whole word of `text`: `throw "t"` ends "Uncaught" as well.
    let said = prefix
        .strip_suffix(first_line)
        .is_some_and(|before| before.is_empty() && prefix != "Uncaught" || before.ends_with(' '));
    let mut text = if thrown.is_empty() {
        prefix.to_string()
    } else if said {
        format!("{prefix}{}", &thrown[first_line.len()..])
    } else {
        format!("{prefix} {thrown}")
    };
    // A stack already says where; otherwise point at the script line.
    if !text.contains('\n') {
        if let Some(url) = details["url"].as_str().filter(|u| !u.is_empty()) {
            let line = details["lineNumber"].as_u64().unwrap_or(0) + 1;
            let column = details["columnNumber"].as_u64().unwrap_or(0) + 1;
            text.push_str(&format!(" ({url}:{line}:{column})"));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(values: Value) -> String {
        format_args(values.as_array().unwrap())
    }

    #[test]
    fn plain_arguments_are_joined() {
        assert_eq!(
            args(
                json!([{"type": "string", "value": "boom"}, {"type": "number", "value": 2, "description": "2"}])
            ),
            "boom 2"
        );
        assert_eq!(args(json!([])), "");
    }

    #[test]
    fn format_specifiers_take_the_next_arguments() {
        let text = args(json!([
            {"type": "string", "value": "Warning: %s is %d%% done%c, see %o"},
            {"type": "string", "value": "Upload"},
            {"type": "number", "value": 42.7},
            {"type": "string", "value": "color: red"},
            {"type": "object", "className": "Object", "description": "Object",
                "preview": {"type": "object", "overflow": false,
                    "properties": [{"name": "id", "type": "number", "value": "3"}]}},
            {"type": "string", "value": "extra"},
        ]));
        assert_eq!(text, "Warning: Upload is 42% done, see {id: 3} extra");
    }

    #[test]
    fn missing_arguments_leave_the_specifier() {
        assert_eq!(
            args(json!([{"type": "string", "value": "%s and %x and 100%"}])),
            "%s and %x and 100%"
        );
        assert_eq!(
            args(json!([{"type": "string", "value": "%d"}, {"type": "string", "value": "x"}])),
            "NaN"
        );
        assert_eq!(
            args(json!([{"type": "string", "value": "%d items"}, {"type": "string", "value": "42"}])),
            "42 items"
        );
    }

    #[test]
    fn remote_objects_read_like_devtools() {
        assert_eq!(object_text(&json!({"type": "undefined"})), "undefined");
        assert_eq!(
            object_text(&json!({"type": "object", "subtype": "null", "value": null})),
            "null"
        );
        assert_eq!(
            object_text(&json!({"type": "number", "unserializableValue": "NaN", "description": "NaN"})),
            "NaN"
        );
        assert_eq!(
            object_text(
                &json!({"type": "object", "subtype": "error", "description": "Error: x\n    at f (a.js:1:1)",
                "preview": {"properties": []}})
            ),
            "Error: x\n    at f (a.js:1:1)"
        );
        assert_eq!(
            object_text(
                &json!({"type": "object", "subtype": "array", "description": "Array(7)",
                "preview": {"subtype": "array", "overflow": true, "properties": [
                    {"name": "0", "type": "number", "value": "1"},
                    {"name": "1", "type": "string", "value": "b"}]}})
            ),
            "[1, 'b', …]"
        );
        assert_eq!(
            object_text(&json!({"type": "object", "className": "Map", "description": "Map(2)"})),
            "Map(2)"
        );
    }

    #[test]
    fn exceptions_keep_the_message_and_where() {
        assert_eq!(
            exception_text(
                &json!({"text": "Uncaught", "exception": {"type": "object", "subtype": "error",
                "description": "TypeError: x is undefined\n    at a.js:1:2"}})
            ),
            "Uncaught TypeError: x is undefined\n    at a.js:1:2"
        );
        assert_eq!(
            exception_text(
                &json!({"text": "Uncaught (in promise)", "url": "https://a.test/app.js",
                "lineNumber": 2, "columnNumber": 8, "exception": {"type": "string", "value": "boom"}})
            ),
            "Uncaught (in promise) boom (https://a.test/app.js:3:9)"
        );
        assert_eq!(
            exception_text(&json!({"text": "Uncaught SyntaxError: Unexpected token"})),
            "Uncaught SyntaxError: Unexpected token"
        );
        assert_eq!(exception_text(&json!({})), "Uncaught");
    }

    #[test]
    fn a_thrown_value_that_ends_the_text_is_still_said() {
        let thrown = |text: &str, value: &str| {
            exception_text(&json!({"text": text, "exception": {"type": "string", "value": value}}))
        };
        assert_eq!(thrown("Uncaught", "t"), "Uncaught t");
        assert_eq!(thrown("Uncaught", "Uncaught"), "Uncaught Uncaught");
        assert_eq!(thrown("Uncaught (in promise)", ")"), "Uncaught (in promise) )");
        // Said in `text` already, whole.
        assert_eq!(thrown("Uncaught boom", "boom"), "Uncaught boom");
        assert_eq!(thrown("boom", "boom"), "boom");
    }

    #[test]
    fn an_exception_message_is_shown_once() {
        assert_eq!(
            exception_text(
                &json!({"text": "Uncaught TypeError: x is undefined", "exception": {"type": "object",
                "subtype": "error", "description": "TypeError: x is undefined\n    at a.js:1:2"}})
            ),
            "Uncaught TypeError: x is undefined\n    at a.js:1:2"
        );
    }

    #[test]
    fn numbers_that_json_cannot_hold() {
        let bigint = json!({"type": "bigint", "unserializableValue": "12n", "description": "12n"});
        let format = |spec: &str, arg: &Value| args(json!([{"type": "string", "value": spec}, arg]));
        assert_eq!(format("%d", &bigint), "12n");
        assert_eq!(format("%f", &bigint), "12n");
        assert_eq!(object_text(&bigint), "12n");
        let infinity = json!({"type": "number", "unserializableValue": "Infinity"});
        assert_eq!(format("%d", &infinity), "NaN");
        assert_eq!(format("%f", &infinity), "Infinity");
        let minus_zero = json!({"type": "number", "unserializableValue": "-0"});
        assert_eq!(format("%d", &minus_zero), "0");
        assert_eq!(format("%d", &json!({"type": "number", "value": -3.7})), "-3");
    }

    #[test]
    fn strings_inside_values_are_quoted() {
        let text = args(json!([
            {"type": "string", "value": "%o and %s"},
            {"type": "string", "value": "it's"},
            {"type": "string", "value": "plain"},
        ]));
        assert_eq!(text, "'it\\'s' and plain");
        let object = json!({"type": "object", "description": "Object", "preview": {"type": "object",
            "properties": [{"name": "name", "type": "string", "value": "x"}]}});
        assert_eq!(object_text(&object), "{name: 'x'}");
    }
}
