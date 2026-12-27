//! GraphQL variables passed to sensitive arguments: in `login(password: $p)`
//! the secret is `variables.p`, under a name that says nothing. The
//! operation is read with a light scanner (names, `:`, `$variables`, strings
//! and comments skipped), not parsed: an argument is any name followed by
//! `:` and a variable, or a list of them, at any depth, so the arguments of
//! input objects (`login(input: {otp: $code})`) count too.
//!
//! Requests come as a JSON body (`{"query": …, "variables": {…}}`, batched
//! in an array or not) or as a query string (`?query=…&variables=…`, a GET
//! or a form).

use super::rules::{self, KeyContext};
use super::url::decode_repeatedly;
use super::{MASK, Redactor};
use serde_json::{Map, Value};

/// The variables `document` passes to sensitive arguments, each with the
/// argument's name: `login(password: $p)` gives `("p", "password")`.
pub(super) fn sensitive_variables(document: &str) -> Vec<(String, String)> {
    let bytes = document.as_bytes();
    let mut found: Vec<(String, String)> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'#' => i = line_end(bytes, i),
            b'"' => i = string_end(bytes, i),
            b'$' => i = name_end(bytes, i + 1),
            b if is_name_start(b) => {
                let end = name_end(bytes, i);
                let name = &document[i..end];
                i = end;
                let after = skip_ignored(bytes, end);
                if bytes.get(after) != Some(&b':') || !rules::is_sensitive_key(name, KeyContext::Data) {
                    continue;
                }
                for variable in bound_variables(document, skip_ignored(bytes, after + 1)) {
                    if !found.iter().any(|(known, _)| known == variable) {
                        found.push((variable.to_string(), name.to_string()));
                    }
                }
            }
            _ => i += 1,
        }
    }
    found
}

/// The variables a value starting at `at` is made of: `$p`, or the
/// variables of a list, `[$a, $b]`. Anything else (a literal, an input
/// object, whose own arguments the scan reads) has none.
fn bound_variables(document: &str, at: usize) -> Vec<&str> {
    let bytes = document.as_bytes();
    match bytes.get(at) {
        Some(b'$') => {
            let end = name_end(bytes, at + 1);
            if end > at + 1 {
                vec![&document[at + 1..end]]
            } else {
                Vec::new()
            }
        }
        Some(b'[') => {
            let mut variables = Vec::new();
            let mut i = skip_ignored(bytes, at + 1);
            while bytes.get(i) == Some(&b'$') {
                let end = name_end(bytes, i + 1);
                if end == i + 1 {
                    break;
                }
                variables.push(&document[i + 1..end]);
                i = skip_ignored(bytes, end);
            }
            variables
        }
        _ => Vec::new(),
    }
}

fn is_name_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

/// Where the name that starts at `from` ends.
fn name_end(bytes: &[u8], from: usize) -> usize {
    from + bytes[from.min(bytes.len())..]
        .iter()
        .take_while(|&&b| b.is_ascii_alphanumeric() || b == b'_')
        .count()
}

/// Past white space, commas (which GraphQL ignores) and comments.
fn skip_ignored(bytes: &[u8], mut i: usize) -> usize {
    while let Some(&b) = bytes.get(i) {
        match b {
            b'#' => i = line_end(bytes, i),
            b' ' | b'\t' | b'\r' | b'\n' | b',' => i += 1,
            _ => break,
        }
    }
    i
}

fn line_end(bytes: &[u8], from: usize) -> usize {
    bytes[from..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(bytes.len(), |n| from + n)
}

/// Past the string that starts at `from` (a `"`): `"…"` with its escapes,
/// or a block string `"""…"""`, in which `\"""` does not end it.
fn string_end(bytes: &[u8], from: usize) -> usize {
    if bytes[from..].starts_with(b"\"\"\"") {
        let mut i = from + 3;
        while i < bytes.len() {
            if bytes[i..].starts_with(b"\\\"\"\"") {
                i += 4;
            } else if bytes[i..].starts_with(b"\"\"\"") {
                return i + 3;
            } else {
                i += 1;
            }
        }
        return bytes.len();
    }
    let mut i = from + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return i + 1,
            // A string does not run past its line.
            b'\n' => return i,
            _ => i += 1,
        }
    }
    bytes.len()
}

/// The variables of a GraphQL request object (`{"query": …, "variables":
/// …}`) passed to sensitive arguments, each with the argument's name; none
/// when the object is not one.
pub(super) fn bindings_of(map: &Map<String, Value>) -> Vec<(String, String)> {
    match (map.get("query"), map.get("variables")) {
        (Some(Value::String(query)), Some(Value::Object(_) | Value::String(_))) if query.contains('$') => {
            sensitive_variables(query)
        }
        _ => Vec::new(),
    }
}

impl Redactor {
    /// Masks the variables in `variables` (an object, or JSON text of one)
    /// that `bindings` names, as their argument's name allows. Whether any
    /// was masked.
    pub(super) fn mask_graphql_variables(
        &mut self,
        variables: &mut Value,
        bindings: &[(String, String)],
    ) -> bool {
        match variables {
            Value::Object(map) => {
                let mut masked = false;
                for (variable, argument) in bindings {
                    if let Some(value) = map.get_mut(variable) {
                        let before = self.count;
                        self.mask_all(value, rules::recall_for(argument));
                        masked |= self.count != before;
                    }
                }
                masked
            }
            Value::String(text) => {
                let Ok(mut parsed @ Value::Object(_)) = serde_json::from_str::<Value>(text) else {
                    return false;
                };
                let masked = self.mask_graphql_variables(&mut parsed, bindings);
                if masked {
                    *text = parsed.to_string();
                }
                masked
            }
            _ => false,
        }
    }

    /// A query string or form that is a GraphQL request
    /// (`query=…&variables=…`) with the variables passed to sensitive
    /// arguments masked inside its `variables`; `None` when it is not one,
    /// or nothing was masked. The rest of `variables` is written back
    /// percent-encoded, so the pass over the pairs reads it as before.
    pub(super) fn graphql_query_changed(&mut self, query: &str) -> Option<String> {
        if !query.contains("variables=") || (!query.contains('$') && !query.contains("%24")) {
            return None;
        }
        let pairs: Vec<&str> = query.split('&').collect();
        let value_of = |name: &str| {
            pairs.iter().enumerate().find_map(|(index, pair)| {
                let (key, value) = pair.split_once('=')?;
                (decode_repeatedly(key) == name).then_some((index, value))
            })
        };
        let (_, document) = value_of("query")?;
        let bindings = sensitive_variables(&decode_repeatedly(document));
        if bindings.is_empty() {
            return None;
        }
        let (index, variables) = value_of("variables")?;
        let mut variables = Value::String(decode_repeatedly(variables).into_owned());
        if !self.mask_graphql_variables(&mut variables, &bindings) {
            return None;
        }
        let key = pairs[index].split_once('=')?.0;
        let encoded = format!("{key}={}", encode_query_value(variables.as_str()?));
        let mut out: Vec<&str> = pairs;
        out[index] = &encoded;
        Some(out.join("&"))
    }
}

/// Percent-encodes a query value: everything but unreserved characters,
/// and the brackets of [`MASK`], which other masked values show as they are.
fn encode_query_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len() * 2);
    let mut rest = value;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix(MASK) {
            out.push_str(MASK);
            rest = after;
            continue;
        }
        let c = rest.chars().next().expect("not empty");
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~') {
            out.push(c);
        } else {
            let mut buf = [0; 4];
            for byte in c.encode_utf8(&mut buf).bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
        rest = &rest[c.len_utf8()..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn variables(document: &str) -> Vec<(String, String)> {
        sensitive_variables(document)
    }

    #[test]
    fn arguments_bound_to_variables_are_found() {
        let pair = |v: &str, a: &str| (v.to_string(), a.to_string());
        assert_eq!(
            variables("mutation { login(password: $p) }"),
            [pair("p", "password")]
        );
        assert_eq!(
            variables(
                "mutation Login($e: String!, $p: String!, $c: String) {\n  login(email: $e, password: $p) { token }\n  verify(input: {otp: $c, remember: true}) { ok }\n}"
            ),
            [pair("p", "password"), pair("c", "otp")]
        );
        // Nested input objects, lists, comments and odd spacing.
        assert_eq!(
            variables(
                "mutation{a(input:{credentials:{newPassword :$np}}) b(apiKeys: [$k1, $k2]) # token: $no\n}"
            ),
            [
                pair("np", "newPassword"),
                pair("k1", "apiKeys"),
                pair("k2", "apiKeys")
            ]
        );
        // Variable definitions, aliases, ordinary arguments, and strings
        // that only look like arguments.
        assert!(
            variables(
                r#"query Q($password: String = "x", $first: Int) { token: viewer(first: $first) { a(q: "password: $p") b(d: """secret: $s \""" token: $t""") } }"#
            )
            .is_empty()
        );
        assert!(variables("").is_empty() && variables("{ a(password: $) }").is_empty());
    }

    #[test]
    fn variables_bound_to_sensitive_arguments_are_masked_in_json_bodies() {
        let mut r = Redactor::new();
        let out = r.redact_body(
            r#"{"query":"mutation { login(password: $p) }","variables":{"p":"hunter2"}}"#,
            Some("application/json"),
        );
        assert_eq!(
            out,
            r#"{"query":"mutation { login(password: $p) }","variables":{"p":"[redacted]"}}"#
        );
        // The password is remembered, as a password.
        assert_eq!(r.redact_text("then hunter2 again"), "then [redacted] again");

        // An input object, a batch, and variables sent as JSON text.
        let mut body = json!([
            {"operationName": "Verify", "query": "mutation Verify($in: String!, $u: ID) { verify(user: $u, input: {code: $in, otp: $in}) { ok } }",
             "variables": {"in": "482913", "u": "user-42"}},
            {"query": "mutation($t: String) { refresh(refreshToken: $t) }", "variables": "{\"t\":\"r-9f8e7d6c\"}"},
            {"query": "query($id: ID!, $first: Int) { node(id: $id) { items(first: $first) } }", "variables": {"id": "user-42", "first": 10}},
        ]);
        let mut r = Redactor::new();
        r.redact_json(&mut body);
        assert_eq!(body[0]["variables"], json!({"in": MASK, "u": "user-42"}));
        assert_eq!(body[1]["variables"], json!({"t": MASK}).to_string());
        assert_eq!(body[2]["variables"], json!({"id": "user-42", "first": 10}));
    }

    #[test]
    fn variables_bound_to_sensitive_arguments_are_masked_in_query_strings() {
        let query = "mutation($p: String!, $u: String) { login(user: $u, password: $p) { id } }";
        let encode = |s: &str| encode_query_value(s);
        let url = format!(
            "https://api.test/graphql?query={}&variables={}&op=Login",
            encode(query),
            encode(r#"{"p":"hunter2","u":"sam"}"#)
        );
        let mut r = Redactor::new();
        let out = r.redact_url(&url);
        assert!(!out.contains("hunter2"), "{out}");
        assert!(
            out.contains(&format!(
                "&variables={}&op=Login",
                encode(r#"{"p":"[redacted]","u":"sam"}"#)
            )),
            "{out}"
        );
        assert!(out.contains(&encode(query)), "the query is kept: {out}");
        // A form body, with `+` for spaces, and nothing to mask.
        let mut r = Redactor::new();
        let form = "query=mutation+%7B+login(password%3A+%24p)+%7D&variables=%7B%22p%22%3A%22hunter2%22%7D";
        let out = r.redact_body(form, Some("application/x-www-form-urlencoded"));
        assert!(!out.contains("hunter2"), "{out}");
        let plain = "query=query+%7B+node(id%3A+%24id)+%7D&variables=%7B%22id%22%3A%22u42%22%7D";
        assert_eq!(
            r.redact_body(plain, Some("application/x-www-form-urlencoded")),
            plain
        );
    }
}
