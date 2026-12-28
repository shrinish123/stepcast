//! GraphQL variables passed to sensitive arguments: in `login(password: $p)`
//! the secret is `variables.p`, under a name that says nothing. The
//! operation is read with a light scanner (names, `:`, brackets and
//! `$variables`; strings and comments skipped), not parsed. A variable is
//! bound to a sensitive argument when it is the argument's value or
//! anywhere inside it (`credentials: {user: $u}`, `tokens: [$a, $b]`), at
//! any depth, so the arguments of input objects (`input: {otp: $code}`)
//! count too; and when it is the `value` beside a `name` that names a
//! secret (`setSetting(name: "api_key", value: $v)`).
//!
//! Requests come as a JSON body (`{"query": …, "variables": {…}}`, batched
//! in an array or not) or as a query string (`?query=…&variables=…`, a GET
//! or a form). The ordinary rules run first; what this module masks is
//! masked after them, so they mask and remember what they always did.

use super::memory::Recall;
use super::rules::{self, KeyContext};
use super::url::decode_repeatedly;
use super::{MASK, NAME_FIELDS, Redactor};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

/// Bindings read from one document, at most: a document that binds more
/// is not an operation anyone sends, and each costs a lookup.
const MAX_BINDINGS: usize = 1024;
/// Brackets the scanner keeps apart, at most: deeper ones are read as part
/// of the innermost it keeps, so a document of brackets costs no memory.
const MAX_DEPTH: usize = 256;

/// The variables a GraphQL document passes to sensitive arguments.
#[derive(Debug, Default)]
pub(super) struct Bindings {
    /// Each variable, with the name of the argument (or the secret a
    /// `name` names) it is bound to: `login(password: $p)` gives
    /// `("p", "password")`.
    pub(super) variables: Vec<(String, String)>,
    /// The variables bound only from inside the value of an argument
    /// (`signIn(auth: {provider: $p})`), not as its value or a key of its own.
    inside: HashSet<String>,
    /// Where each variable is in [`Self::variables`].
    index: HashMap<String, usize>,
}

impl Bindings {
    pub(super) fn is_empty(&self) -> bool {
        self.variables.is_empty()
    }

    /// Binds `variable` to `argument`, as its value or a key of its own
    /// (`direct`) or from inside it, unless [`MAX_BINDINGS`] are bound. A
    /// variable bound again keeps its strongest binding: a password's
    /// argument wins over another (`auth: {provider: $p}` then
    /// `login(password: $p)`), and one direct binding is enough.
    fn bind(&mut self, variable: &str, argument: &str, direct: bool) {
        if let Some(&at) = self.index.get(variable) {
            let bound = &mut self.variables[at].1;
            if rules::recall_for(argument) == Recall::IfPasswordLike
                && rules::recall_for(bound) != Recall::IfPasswordLike
            {
                *bound = argument.to_string();
            }
            if direct {
                self.inside.remove(variable);
            }
            return;
        }
        if self.variables.len() >= MAX_BINDINGS {
            return;
        }
        self.index.insert(variable.to_string(), self.variables.len());
        self.variables.push((variable.to_string(), argument.to_string()));
        if !direct {
            self.inside.insert(variable.to_string());
        }
    }

    /// How a value bound to `variable` (bound to `argument`) is remembered:
    /// as the argument's name allows, but one found only inside an
    /// argument that is not a password's (`auth: {provider: $p}`) only when
    /// it looks random. Such a value is masked with all the argument holds,
    /// harmless ones too, and need not mask them for the rest of the session.
    pub(super) fn recall(&self, variable: &str, argument: &str) -> Recall {
        let recall = rules::recall_for(argument);
        if recall != Recall::IfPasswordLike && self.inside.contains(variable) {
            Recall::IfOpaque
        } else {
            recall
        }
    }
}

/// One open bracket of the document.
#[derive(Default)]
struct Frame<'a> {
    /// The sensitive argument this bracket is the value of, or is inside.
    sensitive: Option<&'a str>,
    /// The secret a `name: "api_key"` inside this bracket names.
    named: Option<String>,
    /// Variables given as `value: $v` inside this bracket, before any `name`.
    values: Vec<&'a str>,
}

/// The variables `document` passes to sensitive arguments.
pub(super) fn bindings(document: &str) -> Bindings {
    let bytes = document.as_bytes();
    let mut found = Bindings::default();
    let mut frames = vec![Frame::default()];
    // Brackets opened past [`MAX_DEPTH`], read as part of the innermost frame.
    let mut deeper = 0usize;
    // The name of the argument whose value comes next (`name:` was read).
    let mut pending: Option<&str> = None;
    let mut i = 0;
    while i < bytes.len() && found.variables.len() < MAX_BINDINGS {
        let frame = frames.last_mut().expect("the outermost frame stays");
        match bytes[i] {
            b'#' => i = line_end(bytes, i),
            b' ' | b'\t' | b'\r' | b'\n' | b',' => i += 1,
            b'"' => {
                let end = string_end(bytes, i);
                if pending.is_some_and(|name| NAME_FIELDS.contains(&name)) {
                    let named = string_content(document, i, end);
                    if rules::is_sensitive_key(named, KeyContext::Data) {
                        for variable in std::mem::take(&mut frame.values) {
                            found.bind(variable, named, true);
                        }
                        frame.named = Some(named.to_string());
                    }
                }
                pending = None;
                i = end;
            }
            b'{' | b'[' | b'(' => {
                let sensitive = pending
                    .filter(|name| rules::is_sensitive_key(name, KeyContext::Data))
                    .or(frame.sensitive);
                if frames.len() < MAX_DEPTH {
                    frames.push(Frame {
                        sensitive,
                        ..Frame::default()
                    });
                } else {
                    deeper += 1;
                }
                pending = None;
                i += 1;
            }
            b'}' | b']' | b')' => {
                if deeper > 0 {
                    deeper -= 1;
                } else if frames.len() > 1 {
                    frames.pop();
                }
                pending = None;
                i += 1;
            }
            b'$' => {
                let end = name_end(bytes, i + 1);
                let variable = &document[i + 1..end];
                let argument = pending
                    .filter(|name| rules::is_sensitive_key(name, KeyContext::Data))
                    .or(frame.sensitive);
                if variable.is_empty() {
                    // Not a variable.
                } else if let Some(argument) = argument {
                    let direct = pending.is_some_and(|name| rules::is_sensitive_key(name, KeyContext::Data));
                    found.bind(variable, argument, direct);
                } else if pending == Some("value") {
                    match &frame.named {
                        Some(named) => {
                            let named = named.clone();
                            found.bind(variable, &named, true);
                        }
                        None => frame.values.push(variable),
                    }
                }
                pending = None;
                i = end.max(i + 1);
            }
            b if is_name_start(b) => {
                let end = name_end(bytes, i);
                let after = skip_ignored(bytes, end);
                if bytes.get(after) == Some(&b':') {
                    pending = Some(&document[i..end]);
                    i = after + 1;
                } else {
                    pending = None;
                    i = end;
                }
            }
            _ => {
                pending = None;
                i += 1;
            }
        }
    }
    found
}

/// Where the defaults of bound variables are in `document`
/// (`($p: String = "default-pass")`), the text of a string's or the whole
/// of another literal, each with how it is remembered
/// ([`Bindings::recall`]). In a list or object
/// default (`($p: [String] = ["a", "b"])`, `($c: Creds = {pw: "x"})`) each
/// string and number in it is one, the field names left as they are.
pub(super) fn bound_defaults(document: &str, bound: &Bindings) -> Vec<(Range<usize>, Recall)> {
    let bytes = document.as_bytes();
    let arguments: std::collections::HashMap<&str, Recall> = bound
        .variables
        .iter()
        .map(|(variable, argument)| (variable.as_str(), bound.recall(variable, argument)))
        .collect();
    let mut defaults = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'#' => i = line_end(bytes, i),
            b'"' => i = string_end(bytes, i),
            b'$' => {
                let end = name_end(bytes, i + 1);
                let variable = &document[i + 1..end];
                i = end.max(i + 1);
                let Some(&argument) = arguments.get(variable) else {
                    continue;
                };
                // `: Type!` or `: [Type]`, then `=`.
                let mut j = skip_ignored(bytes, end);
                if bytes.get(j) != Some(&b':') {
                    continue;
                }
                j += 1;
                while bytes.get(j).is_some_and(|&b| {
                    b.is_ascii_alphanumeric()
                        || matches!(b, b'_' | b'!' | b'[' | b']' | b' ' | b'\t' | b'\r' | b'\n')
                }) {
                    j += 1;
                }
                if bytes.get(j) != Some(&b'=') {
                    continue;
                }
                let start = skip_ignored(bytes, j + 1);
                let next = match bytes.get(start) {
                    Some(b'"') => {
                        let (literal, end) = string_literal(document, start);
                        if !literal.is_empty() {
                            defaults.push((literal, argument));
                        }
                        end
                    }
                    Some(b'{' | b'[') => {
                        let (literals, end) = literals_inside(document, start);
                        defaults.extend(literals.into_iter().map(|literal| (literal, argument)));
                        end
                    }
                    Some(b'$') | None => continue,
                    Some(_) => {
                        let end = scalar_end(bytes, start);
                        if end > start {
                            defaults.push((start..end, argument));
                        }
                        end
                    }
                };
                i = next.max(i);
            }
            _ => i += 1,
        }
    }
    defaults
}

/// The text of the string literal that starts at `start` (a `"`), without
/// its quotes, and where the literal ends.
fn string_literal(document: &str, start: usize) -> (Range<usize>, usize) {
    let bytes = document.as_bytes();
    let end = string_end(bytes, start);
    let quote = if bytes[start..].starts_with(b"\"\"\"") {
        "\"\"\""
    } else {
        "\""
    };
    let text = &document[start..end];
    let closed = text.len() >= 2 * quote.len() && text.ends_with(quote);
    (
        start + quote.len()..if closed { end - quote.len() } else { end },
        end,
    )
}

/// Where the literal that is not a string, list or object (`482913`,
/// `TOKEN_ENUM`), starting at `start`, ends.
fn scalar_end(bytes: &[u8], start: usize) -> usize {
    start
        + bytes[start..]
            .iter()
            .take_while(|&&b| {
                !matches!(
                    b,
                    b',' | b')' | b']' | b'}' | b' ' | b'\t' | b'\r' | b'\n' | b'@' | b'#' | b'"'
                )
            })
            .count()
}

/// The strings and numbers of the list or object literal that starts at
/// `start` (a `[` or `{`), at any depth, and where it ends: its field names
/// and other names (`true`, `null`, enum values) are left out.
fn literals_inside(document: &str, start: usize) -> (Vec<Range<usize>>, usize) {
    let bytes = document.as_bytes();
    let mut literals = Vec::new();
    let mut depth = 0usize;
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'#' => i = line_end(bytes, i),
            b'"' => {
                let (literal, end) = string_literal(document, i);
                if !literal.is_empty() {
                    literals.push(literal);
                }
                i = end;
            }
            b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b']' | b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
                if depth == 0 {
                    break;
                }
            }
            // The end of the variable definitions: the literal was not closed.
            b')' => break,
            b if b.is_ascii_digit() || b == b'-' => {
                let end = scalar_end(bytes, i);
                literals.push(i..end);
                i = end;
            }
            b if is_name_start(b) => i = name_end(bytes, i),
            _ => i += 1,
        }
    }
    (literals, i)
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

/// The text of the string `document[start..end]`, without its quotes.
fn string_content(document: &str, start: usize, end: usize) -> &str {
    let inner = &document[start + 1..end];
    inner.strip_suffix('"').unwrap_or(inner)
}

/// The variables of a GraphQL request object (`{"query": …, "variables":
/// …}`) passed to sensitive arguments; none when the object is not one.
pub(super) fn bindings_of(map: &Map<String, Value>) -> Bindings {
    let request = map.contains_key("variables") || map.contains_key("operationName");
    match map.get("query") {
        Some(Value::String(query)) if query.contains('$') && (request || is_operation(query)) => {
            bindings(query)
        }
        _ => Bindings::default(),
    }
}

/// Whether `document` reads as a GraphQL operation: `query`, `mutation` or
/// `subscription` first (comments and white space aside), or a selection
/// set. A request with neither `variables` nor `operationName` is one when
/// its `query` is (`{"query": "mutation($p: String = \"…\") {…}"}`).
pub(super) fn is_operation(document: &str) -> bool {
    let bytes = document.as_bytes();
    let start = skip_ignored(bytes, 0);
    if bytes.get(start) == Some(&b'{') {
        return true;
    }
    let word = &document[start..name_end(bytes, start)];
    matches!(word, "query" | "mutation" | "subscription")
}

/// A `variables` value as it came, before the ordinary rules read it: the
/// bound values, kept to be remembered as [`Bindings::recall`] allows.
pub(super) fn bound_values(variables: Option<&Value>, bound: &Bindings) -> Vec<(Value, Recall)> {
    let parsed;
    let object = match variables {
        Some(Value::Object(object)) => object,
        Some(Value::String(text)) => match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(object)) => {
                parsed = object;
                &parsed
            }
            _ => return Vec::new(),
        },
        _ => return Vec::new(),
    };
    bound
        .variables
        .iter()
        .filter_map(|(variable, argument)| {
            Some((object.get(variable)?.clone(), bound.recall(variable, argument)))
        })
        .filter(|(value, _)| !matches!(value, Value::Null | Value::Bool(_)))
        .collect()
}

impl Redactor {
    /// Remembers bound values as they came, as [`Bindings::recall`] allows,
    /// without masking or counting anything.
    pub(super) fn remember_bound(&mut self, values: Vec<(Value, Recall)>) {
        let count = self.count;
        for (mut value, recall) in values {
            self.mask_all(&mut value, recall);
        }
        self.count = count;
    }

    /// After the ordinary rules: masks the bound variables of a GraphQL
    /// request object, and the defaults its document gives them. `values`
    /// are the bound values as they came ([`bound_values`]).
    pub(super) fn mask_graphql_request(
        &mut self,
        map: &mut Map<String, Value>,
        bound: &Bindings,
        values: Vec<(Value, Recall)>,
    ) {
        let any_value = !values.is_empty();
        self.remember_bound(values);
        match map.get_mut("variables") {
            Some(Value::Object(variables)) => {
                for (variable, argument) in &bound.variables {
                    if let Some(value) = variables.get_mut(variable) {
                        self.mask_all(value, bound.recall(variable, argument));
                    }
                }
            }
            // JSON text is masked whole, not written back changed.
            Some(Value::String(text)) if any_value && !super::is_masked(text) => {
                *text = self.mask_only(text);
            }
            _ => {}
        }
        if let Some(Value::String(document)) = map.get_mut("query")
            && let Some(masked) = self.defaults_masked(document, bound)
        {
            *document = masked;
        }
    }

    /// `document` with the defaults of its bound variables masked, as their
    /// argument's name allows; `None` when it gives none.
    fn defaults_masked(&mut self, document: &str, bound: &Bindings) -> Option<String> {
        let defaults = bound_defaults(document, bound);
        if defaults.is_empty() {
            return None;
        }
        let mut out = String::with_capacity(document.len());
        let mut copied = 0;
        for (range, recall) in defaults {
            let literal = &document[range.clone()];
            if literal.is_empty() || super::is_masked(literal) {
                continue;
            }
            out.push_str(&document[copied..range.start]);
            out.push_str(&self.mask_as(literal, recall));
            copied = range.end;
        }
        out.push_str(&document[copied..]);
        (copied > 0).then_some(out)
    }

    /// A query string or form that is a GraphQL request: the bindings of
    /// its `query`, when it has a `variables` too. `pairs` are its pairs.
    pub(super) fn query_string_bindings(pairs: &[&str]) -> Option<Bindings> {
        let key_is = |pair: &str, name: &str| {
            let key = pair.split_once('=').map_or(pair, |(key, _)| key);
            decode_repeatedly(key).eq_ignore_ascii_case(name)
        };
        let request = pairs
            .iter()
            .any(|pair| key_is(pair, "variables") || key_is(pair, "operationName"));
        let mut found = Bindings::default();
        for pair in pairs.iter().filter(|pair| key_is(pair, "query")) {
            let document = decode_repeatedly(pair.split_once('=').map_or("", |(_, v)| v));
            if document.contains('$') && (request || is_operation(&document)) {
                let read = bindings(&document);
                for (variable, argument) in &read.variables {
                    found.bind(variable, argument, !read.inside.contains(variable));
                }
            }
        }
        (!found.is_empty()).then_some(found)
    }

    /// One pair of a GraphQL query string, after the ordinary rules made
    /// `redacted` of it (`None`: kept): a `variables` that holds a bound
    /// value, or a `query` that gives one a default, is masked whole, and
    /// the bound values are remembered, also when the rules masked it whole. Never written back changed, so it
    /// is masked as the ordinary rules would, or more.
    pub(super) fn graphql_pair_changed(
        &mut self,
        pair: &str,
        redacted: Option<String>,
        bound: &Bindings,
    ) -> Option<String> {
        self.adding(|r| r.graphql_pair_masked(pair, redacted, bound))
    }

    fn graphql_pair_masked(
        &mut self,
        pair: &str,
        redacted: Option<String>,
        bound: &Bindings,
    ) -> Option<String> {
        let Some((key, value)) = pair.split_once('=') else {
            return redacted;
        };
        if value.is_empty() {
            return redacted;
        }
        let decoded_key = decode_repeatedly(key);
        let decoded = decode_repeatedly(value);
        let holds_secret = if decoded_key.eq_ignore_ascii_case("variables") {
            let parsed = serde_json::from_str::<Value>(&decoded).ok();
            let values = bound_values(parsed.as_ref(), bound);
            let any = !values.is_empty();
            self.remember_bound(values);
            any
        } else if decoded_key.eq_ignore_ascii_case("query") {
            let defaults = bound_defaults(&decoded, bound);
            let count = self.count;
            for (range, recall) in &defaults {
                let _ = self.mask_as(&decoded[range.clone()], *recall);
            }
            self.count = count;
            !defaults.is_empty()
        } else {
            false
        };
        let whole = format!("{key}={MASK}");
        if !holds_secret || redacted.as_deref() == Some(whole.as_str()) {
            return redacted;
        }
        // The AWS pass at the end of the event reads the pair as it was.
        self.defer_aws_words(value);
        let _ = self.mask_only(&decoded);
        Some(whole)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn variables(document: &str) -> Vec<(String, String)> {
        bindings(document).variables
    }

    fn pair(v: &str, a: &str) -> (String, String) {
        (v.to_string(), a.to_string())
    }

    #[test]
    fn arguments_bound_to_variables_are_found() {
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
        // Nested input objects, lists, objects and lists under a sensitive
        // argument, comments and odd spacing.
        assert_eq!(
            variables(
                "mutation{a(input:{credentials:{newPassword :$np}}) b(apiKeys: [$k1, $k2]) # token: $no\n c(credentials: {user: $u, extra: [{v: $w}]}) d(passwords: [{v: $a}]) e(first: $n)}"
            ),
            [
                pair("np", "newPassword"),
                pair("k1", "apiKeys"),
                pair("k2", "apiKeys"),
                pair("u", "credentials"),
                pair("w", "credentials"),
                pair("a", "passwords"),
            ]
        );
        // A `value` beside a `name` that names a secret, in either order.
        assert_eq!(
            variables(
                r#"mutation { a: setSetting(name: "api_key", value: $v) b: set(value: $w, key: "smtp_password") c: set(name: "theme", value: $x) }"#
            ),
            [pair("v", "api_key"), pair("w", "smtp_password")]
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
    fn defaults_of_bound_variables_are_found() {
        let document = r#"mutation($p: String! = "default-pass", $pin: Int = 1234, $n: Int = 5, $t: [String] = ["x", -7, [ENUM_V, "y"]], $c: Creds = {user: "sam", pins: [42], ok: true}) { login(password: $p, pin: $pin, n: $n, tokens: $t, credentials: $c) }"#;
        let bound = bindings(document);
        let found: Vec<(&str, Recall)> = bound_defaults(document, &bound)
            .into_iter()
            .map(|(range, recall)| (&document[range], recall))
            .collect();
        let of = |argument: &str| rules::recall_for(argument);
        assert_eq!(
            found,
            [
                ("default-pass", of("password")),
                ("1234", of("pin")),
                ("x", of("tokens")),
                ("-7", of("tokens")),
                ("y", of("tokens")),
                ("sam", of("credentials")),
                ("42", of("credentials")),
            ]
        );
    }

    #[test]
    fn values_only_inside_an_argument_are_remembered_when_random() {
        let bound = bindings(
            "mutation { signIn(auth: {provider: $p, token: $t}) login(credentials: {user: $u}, password: $pw) a(newPassword: {v: $n}) }",
        );
        assert_eq!(bound.recall("p", "auth"), Recall::IfOpaque);
        assert_eq!(bound.recall("t", "token"), rules::recall_for("token"));
        assert_eq!(bound.recall("u", "credentials"), Recall::IfOpaque);
        assert_eq!(bound.recall("pw", "password"), Recall::IfPasswordLike);
        assert_eq!(bound.recall("n", "newPassword"), Recall::IfPasswordLike);
    }

    #[test]
    fn a_variable_bound_again_keeps_its_strongest_binding() {
        for document in [
            "mutation { signIn(auth: {provider: $p}) login(password: $p) }",
            "mutation { signIn(auth: {provider: $p, password: $p}) }",
            "mutation { login(password: $p) signIn(auth: {provider: $p}) }",
        ] {
            let bound = bindings(document);
            assert_eq!(bound.variables, [pair("p", "password")], "{document}");
            assert_eq!(bound.recall("p", "password"), Recall::IfPasswordLike);
        }
        // Inside an argument, then directly bound to one that is not a
        // password's: no longer only inside.
        let bound = bindings("mutation { signIn(auth: {provider: $t}) verify(token: $t) }");
        assert_eq!(bound.variables, [pair("t", "auth")]);
        assert_eq!(bound.recall("t", "auth"), rules::recall_for("auth"));
    }

    #[test]
    fn many_bindings_cost_a_lookup_each() {
        // Distinct variables in one list and as separate arguments.
        for document in [
            format!(
                "mutation {{ a(password: [{}]) }}",
                (0..200_000)
                    .map(|i| format!("$v{i}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            (0..100_000).map(|i| format!("password: $v{i} ")).collect(),
        ] {
            let start = std::time::Instant::now();
            let bound = bindings(&document);
            assert_eq!(bound.variables.len(), MAX_BINDINGS);
            let _ = bound_defaults(&document, &bound);
            let limit = if cfg!(debug_assertions) { 5.0 } else { 0.5 };
            assert!(start.elapsed().as_secs_f64() < limit, "{:?}", start.elapsed());
        }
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

        // An input object, a batch, variables sent as JSON text (masked
        // whole, not written back changed), and a default in the document.
        let mut body = json!([
            {"operationName": "Verify", "query": "mutation Verify($in: String!, $u: ID) { verify(user: $u, input: {code: $in, otp: $in}) { ok } }",
             "variables": {"in": "482913", "u": "user-42"}},
            {"query": "mutation($t: String) { refresh(refreshToken: $t) }", "variables": "{\"t\":\"r-9f8e7d6c5b4a\"}"},
            {"query": "query($id: ID!, $first: Int) { node(id: $id) { items(first: $first) } }", "variables": {"id": "user-42", "first": 10}},
            {"query": "mutation($p: String = \"default-pass9\") { login(password: $p) }", "variables": {}},
            {"query": "mutation($c: Creds) { x(credentials: $c) }", "variables": {"c": {"user": "sam", "secretAnswer": "blue"}}},
        ]);
        let mut r = Redactor::new();
        r.redact_json(&mut body);
        assert_eq!(body[0]["variables"], json!({"in": MASK, "u": "user-42"}));
        assert_eq!(body[1]["variables"], MASK);
        assert_eq!(body[2]["variables"], json!({"id": "user-42", "first": 10}));
        assert_eq!(
            body[3]["query"],
            "mutation($p: String = \"[redacted]\") { login(password: $p) }"
        );
        assert_eq!(
            body[4]["variables"],
            json!({"c": {"user": MASK, "secretAnswer": MASK}})
        );
        // Each is remembered as its argument allows, the JSON text's too
        // (a short code is not).
        assert_eq!(
            r.redact_text("r-9f8e7d6c5b4a default-pass9 482913"),
            "[redacted] [redacted] 482913"
        );
    }

    #[test]
    fn the_ordinary_rules_read_bound_values_first() {
        // A token inside a bound value is remembered as the rules remember
        // it, and a value masked by its own name keeps the argument's recall.
        let mut r = Redactor::new();
        let mut body = json!({"query": "mutation($n: String, $password: String) { a(note: $n) b(secret: $n) c(password: $password) }",
            "variables": {"n": "see ghp_abcdefghijklmnopqrstuvwxyz0123 here", "password": "hunter2"}});
        r.redact_json(&mut body);
        assert_eq!(body["variables"], json!({"n": MASK, "password": MASK}));
        assert_eq!(
            r.redact_text("ghp_abcdefghijklmnopqrstuvwxyz0123 and hunter2"),
            "[redacted] and [redacted]"
        );
    }

    #[test]
    fn variables_bound_to_sensitive_arguments_are_masked_in_query_strings() {
        let encode = |s: &str| {
            s.bytes()
                .map(|b| {
                    if b.is_ascii_alphanumeric() {
                        (b as char).to_string()
                    } else {
                        format!("%{b:02X}")
                    }
                })
                .collect::<String>()
        };
        let query = "mutation($p: String!, $u: String) { login(user: $u, password: $p) { id } }";
        let url = format!(
            "https://api.test/graphql?query={}&variables={}&op=Login",
            encode(query),
            encode(r#"{"p":"hunter2","u":"sam"}"#)
        );
        let mut r = Redactor::new();
        let out = r.redact_url(&url);
        assert_eq!(
            out,
            format!(
                "https://api.test/graphql?query={}&variables=[redacted]&op=Login",
                encode(query)
            )
        );
        assert_eq!(r.redact_text("pw hunter2"), "pw [redacted]");
        // A form, with `+` for spaces, any case of the keys, `;` between
        // pairs, a second `variables`, and a default in the document.
        let mut r = Redactor::new();
        let form = "Query=mutation+%7B+login(password%3A+%24p)+%7D;x=1&Variables=%7B%7D&variables=%7B%22p%22%3A%22hunter2%22%7D";
        assert_eq!(
            r.redact_body(form, Some("application/x-www-form-urlencoded")),
            "Query=mutation+%7B+login(password%3A+%24p)+%7D;x=1&Variables=%7B%7D&variables=[redacted]"
        );
        let defaults = format!(
            "query={}&variables=%7B%7D",
            encode(r#"mutation($p: String = "dflt-pass9") { login(password: $p) }"#)
        );
        assert_eq!(r.redact_query(&defaults), "query=[redacted]&variables=%7B%7D");
        assert_eq!(r.redact_text("dflt-pass9"), "[redacted]");
        // Nothing bound: kept.
        let plain = "query=query+%7B+node(id%3A+%24id)+%7D&variables=%7B%22id%22%3A%22u42%22%7D";
        assert_eq!(
            r.redact_body(plain, Some("application/x-www-form-urlencoded")),
            plain
        );
    }
}
