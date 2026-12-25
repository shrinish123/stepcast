//! A JSON body with nothing to mask, most of them, is told without building
//! a `serde_json::Value` of it: the body is read into a tree that borrows
//! its strings from the text (no maps, no hashing, no copies), and walked as
//! [`Redactor::redact_json`] walks a `Value`, asking the same text and URL
//! rules of the same strings in the same order.
//!
//! The walk only answers "would redaction change nothing?". Wherever the
//! `Value` walk would mask, or might (a sensitive key, a name and value
//! pair, a schema, a duplicate key), it gives up, and the body is redacted
//! through `Value` as before. While it runs, the redactor is in a dry run:
//! a mask it makes is counted and noted but not remembered, so giving up
//! only needs the count and the memory's search state put back. When it
//! does not give up, the calls it made are those the `Value` walk would
//! have made, which changed nothing either, so the redactor is left as the
//! `Value` walk would have left it, and the body is kept as recorded, as
//! the `Value` walk keeps it.

use super::rules::{self, KeyContext};
use super::text::TextKind;
use super::{FieldKey, Redactor};
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use std::borrow::Cow;
use std::fmt;

/// A JSON value whose strings borrow from the text when they have no escape.
#[derive(Debug)]
pub(super) enum Node<'a> {
    Null,
    Bool,
    /// As `Value` holds it, for the rules that read a number's digits.
    Number(serde_json::Number),
    String(Cow<'a, str>),
    Array(Vec<Node<'a>>),
    /// The members in their order, duplicates included.
    Object(Vec<(Cow<'a, str>, Node<'a>)>),
}

impl Node<'_> {
    fn as_str(&self) -> Option<&str> {
        match self {
            Node::String(text) => Some(text),
            _ => None,
        }
    }
}

/// A string, borrowed from the text when it has no escape.
struct Text<'a>(Cow<'a, str>);

impl<'de> Deserialize<'de> for Text<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TextVisitor;
        impl<'de> Visitor<'de> for TextVisitor {
            type Value = Text<'de>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a string")
            }
            fn visit_borrowed_str<E: de::Error>(self, text: &'de str) -> Result<Self::Value, E> {
                Ok(Text(Cow::Borrowed(text)))
            }
            fn visit_str<E: de::Error>(self, text: &str) -> Result<Self::Value, E> {
                Ok(Text(Cow::Owned(text.to_string())))
            }
            fn visit_string<E: de::Error>(self, text: String) -> Result<Self::Value, E> {
                Ok(Text(Cow::Owned(text)))
            }
        }
        deserializer.deserialize_str(TextVisitor)
    }
}

impl<'de> Deserialize<'de> for Node<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NodeVisitor;
        impl<'de> Visitor<'de> for NodeVisitor {
            type Value = Node<'de>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(Node::Null)
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(Node::Bool)
            }
            // As serde_json's own `Value` visitor makes them.
            fn visit_i64<E: de::Error>(self, n: i64) -> Result<Self::Value, E> {
                Ok(Node::Number(n.into()))
            }
            fn visit_u64<E: de::Error>(self, n: u64) -> Result<Self::Value, E> {
                Ok(Node::Number(n.into()))
            }
            fn visit_f64<E: de::Error>(self, n: f64) -> Result<Self::Value, E> {
                Ok(serde_json::Number::from_f64(n).map_or(Node::Null, Node::Number))
            }
            fn visit_borrowed_str<E: de::Error>(self, text: &'de str) -> Result<Self::Value, E> {
                Ok(Node::String(Cow::Borrowed(text)))
            }
            fn visit_str<E: de::Error>(self, text: &str) -> Result<Self::Value, E> {
                Ok(Node::String(Cow::Owned(text.to_string())))
            }
            fn visit_string<E: de::Error>(self, text: String) -> Result<Self::Value, E> {
                Ok(Node::String(Cow::Owned(text)))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(item) = seq.next_element()? {
                    items.push(item);
                }
                Ok(Node::Array(items))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut members = Vec::new();
                while let Some((Text(key), value)) = map.next_entry()? {
                    members.push((key, value));
                }
                Ok(Node::Object(members))
            }
        }
        deserializer.deserialize_any(NodeVisitor)
    }
}

/// The walk saw something that the `Value` walk masks, or may.
struct GiveUp;

type Walk = Result<(), GiveUp>;

/// The value of `key` among `members`, which hold no duplicate.
fn get<'n, 'a>(members: &'n [(Cow<'a, str>, Node<'a>)], key: &str) -> Option<&'n Node<'a>> {
    members.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn has_duplicate_keys(members: &[(Cow<'_, str>, Node<'_>)]) -> bool {
    if members.len() <= 16 {
        return members
            .iter()
            .enumerate()
            .any(|(i, (key, _))| members[..i].iter().any(|(earlier, _)| earlier == key));
    }
    let mut keys: Vec<&str> = members.iter().map(|(key, _)| key.as_ref()).collect();
    keys.sort_unstable();
    keys.windows(2).any(|pair| pair[0] == pair[1])
}

impl Redactor {
    /// Whether redacting the JSON `text` (a whole body) would change nothing,
    /// leaving the redactor as that redaction would; `false` when it may
    /// change something, or `text` is not JSON this reads, and the redactor
    /// is then as it was. See the [module docs](self).
    pub(super) fn json_kept_as_is(&mut self, text: &str) -> bool {
        let Ok(node) = serde_json::from_str::<Node>(text) else {
            return false;
        };
        let count = self.count;
        let search = self.memory.search_state();
        self.dry_run = true;
        self.dry_hit = false;
        let walked = self.check_json(&node);
        self.dry_run = false;
        if walked.is_ok() && !self.dry_hit && self.count == count {
            return true;
        }
        self.count = count;
        self.memory.restore_search_state(search);
        false
    }

    /// [`Redactor::redact_json`].
    fn check_json(&mut self, node: &Node) -> Walk {
        match node {
            Node::Object(members) => self.check_object(members),
            Node::Array(items) => {
                // `secret_name_of_pair`: `[name, value]` with a sensitive name.
                if let [Node::String(name), value] = items.as_slice()
                    && !matches!(value, Node::Null | Node::Bool)
                    && rules::is_sensitive_key(name, KeyContext::Data)
                {
                    return Err(GiveUp);
                }
                items.iter().try_for_each(|item| self.check_json(item))
            }
            Node::String(text) => self.check_text(text),
            Node::Null | Node::Bool | Node::Number(_) => Ok(()),
        }
    }

    /// A string as `redact_string` redacts it.
    fn check_text(&mut self, text: &str) -> Walk {
        let redacted = self.redact_text_changed(text, TextKind::Free);
        unchanged(text, redacted)
    }

    /// [`Redactor::redact_object`].
    fn check_object(&mut self, members: &[(Cow<'_, str>, Node<'_>)]) -> Walk {
        if has_duplicate_keys(members) {
            // `Value` keeps the last of them, in the place of the first.
            return Err(GiveUp);
        }
        if secret_name_of_field(members) || may_hold_secret_code(members) || is_preview_of_pair(members) {
            return Err(GiveUp);
        }
        let logprob = get(members, "logprob").is_some();
        for (key, child) in members {
            if logprob && key == "token" {
                self.check_json(child)?;
            } else {
                self.check_field(key, child)?;
            }
        }
        // `redact_keys`, after the values, as there.
        for (key, _) in members {
            if !super::may_hide_a_secret(key) {
                continue;
            }
            let redacted = if super::url::looks_like_url(key) || key.contains("://") {
                self.url_changed(key)
            } else {
                self.redact_text_changed(key, TextKind::Free)
            };
            if redacted.is_some_and(|redacted| redacted != *key) {
                return Err(GiveUp);
            }
        }
        Ok(())
    }

    /// [`Redactor::redact_field`].
    fn check_field(&mut self, key: &str, child: &Node) -> Walk {
        let FieldKey { facts, url } = self.field_key(key);
        match child {
            Node::Number(_) if facts.counter => Ok(()),
            Node::String(text) if facts.authorization && super::starts_with_auth_scheme(text) => Err(GiveUp),
            Node::String(text) if facts.is_ordinary_value(text) => Ok(()),
            _ if facts.sensitive => Err(GiveUp),
            Node::String(text) if url => {
                let redacted = self.url_or_text_changed(text);
                unchanged(text, redacted)
            }
            Node::String(text) if facts.shaped && rules::is_shaped_secret(key, text) => Err(GiveUp),
            Node::Number(n) if facts.shaped && rules::is_shaped_secret(key, &n.to_string()) => Err(GiveUp),
            _ => self.check_json(child),
        }
    }
}

/// Whether a string came out of redaction as it went in. A rule may hand
/// back an equal copy; the `Value` walk then writes back the same text, and
/// whether anything was masked is told by the count, checked at the end.
fn unchanged(text: &str, redacted: Option<String>) -> Walk {
    match redacted {
        Some(redacted) if redacted != text => Err(GiveUp),
        _ => Ok(()),
    }
}

/// `secret_name_of_field`, as a yes or no.
fn secret_name_of_field(members: &[(Cow<'_, str>, Node<'_>)]) -> bool {
    if get(members, "value").is_none() && get(members, "valuePreview").is_none() {
        return false;
    }
    let name = super::NAME_FIELDS
        .iter()
        .find_map(|field| get(members, field)?.as_str())
        .or_else(|| match get(members, "key")? {
            Node::Object(key) => get(key, "description")?.as_str(),
            _ => None,
        });
    name.is_some_and(|name| rules::is_sensitive_key(name, KeyContext::Data))
}

/// Whether `holds_secret_code` may say yes: a `code` next to any of the
/// fields it looks for, whatever the code is.
fn may_hold_secret_code(members: &[(Cow<'_, str>, Node<'_>)]) -> bool {
    get(members, "code").is_some()
        && (super::OAUTH_FIELDS
            .iter()
            .chain(super::OTP_FIELDS.iter())
            .chain(["state"].iter())
            .any(|field| get(members, field).is_some()))
}

/// Whether `mask_preview_of_pair` may mask: a console preview with two
/// properties.
fn is_preview_of_pair(members: &[(Cow<'_, str>, Node<'_>)]) -> bool {
    matches!(get(members, "properties"), Some(Node::Array(properties)) if properties.len() == 2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Map, Value, json};

    /// The JSON branch of `redact_body` as it was before this module.
    fn redact_json_body_via_value(r: &mut Redactor, body: &str) -> String {
        let mut value: Value = serde_json::from_str(body.trim()).unwrap();
        let before = r.count;
        r.redact_json(&mut value);
        if r.count == before {
            body.to_string()
        } else {
            value.to_string()
        }
    }

    struct Gen(u64);

    impl Gen {
        fn next(&mut self) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 as usize
        }
        fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
            items[self.next() % items.len()]
        }

        fn key(&mut self) -> String {
            self.pick(&[
                "id",
                "name",
                "status",
                "items",
                "data",
                "meta",
                "description",
                "created_at",
                "owner",
                "url",
                "href",
                "redirectUri",
                "avatarUrl",
                "password",
                "token",
                "access_token",
                "refreshToken",
                "authorization",
                "Authorization",
                "apiKey",
                "secret",
                "max_tokens",
                "cached_tokens",
                "card",
                "cardNumber",
                "pan",
                "vid",
                "logprob",
                "value",
                "valuePreview",
                "key",
                "field",
                "code",
                "state",
                "grant_type",
                "phone",
                "properties",
                "type",
                "minLength",
                "default",
                "pwd",
                "sid",
                "session",
                "/api/me?access_token=abc123def456ghi",
                "verifyOtp({\"otp\":\"482913\"})",
                "a key with spaces",
                "x-request-id",
                "email",
                "page",
                "number",
                "ccNumber",
                "pan_no",
                "tags",
            ])
            .to_string()
        }

        fn text(&mut self) -> String {
            self.pick(&[
                "pending",
                "approved",
                "",
                "Sam Patel",
                "sam@example.test",
                "2026-12-04T10:11:12.123Z",
                "123",
                "https://cdn.example.test/static/js/main.abc123.js",
                "https://api.example.test/v1/items?page=2&limit=50",
                "https://app.test/cb?code=abc123def456ghi789&state=xyz",
                "/reset/Qm9iMTIzNDU2Nzg5YWJjZGVm",
                "Bearer abcdefgh12345678ijkl",
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJlMTIzNDU2",
                "password=hunter22 and more",
                "{\"token\": \"inner-secret-123456\"}",
                "[redacted]",
                "4111 1111 1111 1111",
                "ABCDE1234F",
                "/home/sam",
                "1735000000",
                "sk_live_abcdefghijklmnop12",
                "plain words with \"quotes\" and \\u escapes",
                "Cookie: sid=abc123def456",
                "ordinary text",
                "AKIAABCDEFGHIJKLMNOP",
                "inner-secret-123456",
            ])
            .to_string()
        }

        fn value(&mut self, depth: usize) -> Value {
            match self.next() % if depth > 3 { 5 } else { 8 } {
                0 => Value::Null,
                1 => Value::Bool(self.next().is_multiple_of(2)),
                2 => match self.next() % 5 {
                    0 => json!(4_111_111_111_111_111u64),
                    1 => json!(1.5),
                    2 => json!(-3),
                    3 => json!(1e21),
                    _ => json!(self.next() % 100_000_000),
                },
                3 | 4 => Value::String(self.text()),
                5 => Value::Array((0..self.next() % 4).map(|_| self.value(depth + 1)).collect()),
                6 if self.next().is_multiple_of(4) => json!([self.key(), self.text()]),
                _ => {
                    let mut map = Map::new();
                    for _ in 0..self.next() % 6 {
                        map.insert(self.key(), self.value(depth + 1));
                    }
                    Value::Object(map)
                }
            }
        }

        /// A body as text: some with duplicate keys, escapes and whitespace
        /// that `Value` would not write back.
        fn body(&mut self) -> String {
            let value = match self.value(0) {
                value @ (Value::Object(_) | Value::Array(_)) => value,
                value => json!({"items": [value, self.value(1)], "id": self.next() % 1000}),
            };
            let text = value.to_string();
            match self.next() % 6 {
                0 if text.starts_with('{') && text.len() > 2 => {
                    format!(
                        "{{\"status\": \"x\", {}, \"status\": \"y\"}}",
                        &text[1..text.len() - 1]
                    )
                }
                1 => format!("  {}\n", text.replace(',', ", ")),
                2 => text.replace("pending", "pend\\u0069ng"),
                _ => text,
            }
        }
    }

    #[test]
    fn bodies_redact_as_through_value() {
        let mut g = Gen(0x9E37_79B9_7F4A_7C15);
        let (mut fast, mut slow) = (Redactor::new(), Redactor::new());
        let (mut kept, mut changed) = (0, 0);
        for i in 0..6_000 {
            let body = g.body();
            // The JSON branch of `redact_body` takes objects and arrays.
            if !body.trim().starts_with(['{', '[']) || serde_json::from_str::<Value>(body.trim()).is_err() {
                continue;
            }
            let expected = redact_json_body_via_value(&mut slow, &body);
            let got = fast.redact_body(&body, Some("application/json"));
            assert_eq!(got, expected, "body {i}: {body}");
            assert_eq!(fast.count(), slow.count(), "body {i}: {body}");
            if got == body {
                kept += 1
            } else {
                changed += 1
            }
            if i % 50 == 0 {
                // What each remembered, read back through text.
                let probe = "inner-secret-123456 abcdefgh12345678ijkl hunter22 abc123def456ghi789 sk_live_abcdefghijklmnop12";
                assert_eq!(fast.redact_text(probe), slow.redact_text(probe), "after body {i}");
            }
        }
        assert!(kept > 1500 && changed > 1500, "kept {kept}, changed {changed}");
    }

    #[test]
    fn reads_what_value_reads() {
        for text in [
            "{}",
            "[]",
            "[1, 2.5e3, -3, true, null, \"a\\\"b\", {\"k\": []}]",
            "{\"a\": 1, \"a\": 2}",
            "{\"a\": 1,}",
            "[1 2]",
            "{\"a\"}",
            "1e400",
            "[1e400]",
            "\"\\ud800\"",
            "{\"\\u0061\": 1}",
            "[[[[[[]]]]]]",
            "{\"a\": 1} x",
        ] {
            assert_eq!(
                serde_json::from_str::<Node>(text).is_ok(),
                serde_json::from_str::<Value>(text).is_ok(),
                "{text}"
            );
        }
        let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
        assert!(serde_json::from_str::<Node>(&deep).is_err());
        assert!(serde_json::from_str::<Value>(&deep).is_err());
    }
}
