//! Free-text redaction: console messages, exception text, log entries,
//! header values and any other string that is not a URL, body or header map.
//!
//! [`Redactor::redact_text`] runs these passes in order:
//! 1. text that is JSON as a whole is parsed and redacted as JSON;
//! 2. remembered secrets ([`super::memory`]);
//! 3. cookie strings: `Cookie:` and `Set-Cookie:` lines, and text that is
//!    nothing but `name=value; name=value` pairs (`document.cookie`);
//! 4. URLs, of any scheme, including connection strings;
//! 5. token shapes ([`rules::TOKEN_SHAPES`]);
//! 6. XML elements with sensitive names and text content (`<password>…</password>`);
//! 7. `key: value` pairs with sensitive keys, also inside HTML-escaped JSON
//!    (`{&quot;password&quot;:…}`).

// Written before the bump to Rust 1.88 (which rmcp needs), from which clippy
// suggests let-chains. Remove once the stacked PRs have landed and this
// module is updated.
#![allow(clippy::collapsible_if)]

use super::memory::Recall;
use super::rules::{self, KeyContext};
use super::{MASK, MAX_NESTING, Redactor, is_masked, url};
use regex::Regex;
use serde_json::Value;
use std::ops::Range;
use std::sync::LazyLock;

/// The opening tag of an XML element: `<password>`, `<wsse:Password Type="…">`.
static XML_OPEN_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<[A-Za-z_][\w.:-]*(?:\s[^<>]*)?>").expect("xml tag pattern is valid"));

/// A `Cookie:` or `Set-Cookie:` line. Groups: the prefix, `set-` if present, the cookies.
static COOKIE_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^([ \t]*(set-)?cookie:[ \t]*)([^\r\n]*[^\s])").expect("cookie line pattern is valid")
});

/// Text that is nothing but two or more `name=value` cookie pairs joined by
/// `; `, as `document.cookie` returns them. Connection strings join their
/// pairs with a bare `;` and are left to the `key=value` pass.
static COOKIE_PAIRS: LazyLock<Regex> = LazyLock::new(|| {
    let pair = r#"[A-Za-z0-9_.!#$%*+^|~-]+=(?:"[^"]*"|[^\s;,"\\]*)"#;
    Regex::new(&format!(r"^{pair}(?:;[ \t]+{pair})+;?$")).expect("cookie pairs pattern is valid")
});

/// HTML character references for quotes and ampersands, decoded before the
/// `key: value` pass so JSON inside an HTML attribute is read as JSON.
const ENTITIES: [(&str, char); 7] = [
    ("&quot;", '"'),
    ("&#34;", '"'),
    ("&#x22;", '"'),
    ("&#39;", '\''),
    ("&#x27;", '\''),
    ("&apos;", '\''),
    ("&amp;", '&'),
];

impl Redactor {
    /// Redacts free text: see the [module docs](self) for the passes.
    pub fn redact_text(&mut self, text: &str) -> String {
        if let Some(out) = self.redact_text_as_json(text) {
            return out;
        }
        let (mut out, hits) = self.memory.mask_in(text, MASK);
        self.count += hits;
        out = self.redact_cookie_text(&out);
        if out.contains("://") && rules::URL_IN_TEXT.is_match(&out) {
            out = rules::URL_IN_TEXT
                .replace_all(&out, |caps: &regex::Captures| {
                    // A `data://` or `javascript://` URL is redacted as text, by the
                    // passes below; redacting it as a URL would come back here.
                    if url::has_opaque_scheme(&caps[0]) {
                        caps[0].to_string()
                    } else {
                        self.redact_url(&caps[0])
                    }
                })
                .into_owned();
        }
        out = self.mask_token_shapes(&out);
        out = self.mask_xml_elements(&out);
        self.mask_key_values(&out)
    }

    /// Text that is JSON as a whole (a stringified object in a console message,
    /// a persisted store) is redacted as JSON, so nested objects and arrays of
    /// pairs are handled as they are in bodies. It is written back only if
    /// something was masked. Returns `None` for text that is not JSON.
    fn redact_text_as_json(&mut self, text: &str) -> Option<String> {
        let trimmed = text.trim();
        if !trimmed.starts_with(['{', '[']) || self.nesting >= MAX_NESTING {
            return None;
        }
        let mut value: Value = serde_json::from_str(trimmed).ok()?;
        let before = self.count;
        self.nesting += 1;
        self.redact_json(&mut value);
        self.nesting -= 1;
        Some(if self.count == before {
            text.to_string()
        } else {
            value.to_string()
        })
    }

    /// Masks token shapes (bearer tokens, JWTs, API keys), without the URL and
    /// `key=value` passes. Used on URLs themselves.
    pub(super) fn mask_token_shapes(&mut self, text: &str) -> String {
        let mut out = text.to_string();
        for shape in rules::TOKEN_SHAPES.iter() {
            let secrets: Vec<Range<usize>> = shape
                .secrets(&out)
                .into_iter()
                .filter(|span| {
                    let secret = &out[span.clone()];
                    secret != MASK
                        && (!shape.needs_token_like_value || rules::is_credential_after_scheme(secret))
                })
                .collect();
            if secrets.is_empty() {
                continue;
            }
            let mut masked = String::with_capacity(out.len());
            let mut last = 0;
            for span in secrets {
                masked.push_str(&out[last..span.start]);
                masked.push_str(&self.mask(&out[span.clone()]));
                last = span.end;
            }
            masked.push_str(&out[last..]);
            out = masked;
        }
        out
    }

    /// Cookie strings in text are masked as cookie headers are: every value,
    /// keeping the names and `Set-Cookie` attributes.
    fn redact_cookie_text(&mut self, text: &str) -> String {
        let trimmed = text.trim();
        if trimmed.contains("; ") && COOKIE_PAIRS.is_match(trimmed) {
            let start = text.len() - text.trim_start().len();
            let cookies = self.redact_cookies("cookie", trimmed);
            return format!("{}{cookies}{}", &text[..start], &text[start + trimmed.len()..]);
        }
        let names_cookie = text.contains("ookie:") || text.contains("OOKIE:");
        if !names_cookie || !COOKIE_LINE.is_match(text) {
            return text.to_string();
        }
        COOKIE_LINE
            .replace_all(text, |caps: &regex::Captures| {
                let header = if caps.get(2).is_some() {
                    "set-cookie"
                } else {
                    "cookie"
                };
                format!("{}{}", &caps[1], self.redact_cookies(header, &caps[3]))
            })
            .into_owned()
    }

    /// Masks the content of XML elements with sensitive names:
    /// `<password>hunter2</password>`, `<apiKey>…</apiKey>`, `<ns:Token>…</ns:Token>`.
    /// Only text content is masked, up to the element's own closing tag.
    fn mask_xml_elements(&mut self, text: &str) -> String {
        if !text.contains("</") {
            return text.to_string();
        }
        let mut out = String::new();
        let mut last = 0;
        for tag in XML_OPEN_TAG.find_iter(text) {
            let name_end = text[tag.start() + 1..]
                .find(|c: char| c.is_whitespace() || c == '>')
                .map_or(tag.end(), |i| tag.start() + 1 + i);
            let name = &text[tag.start() + 1..name_end];
            let local = name.rsplit(':').next().unwrap_or(name);
            if tag.start() < last || !rules::is_sensitive_key(local, KeyContext::Data) {
                continue;
            }
            // Text content, or a CDATA section: `<password><![CDATA[…]]></password>`.
            let after = &text[tag.end()..];
            let content_len = match after.strip_prefix("<![CDATA[") {
                Some(cdata) => cdata
                    .find("]]>")
                    .map_or(after.len(), |i| "<![CDATA[".len() + i + "]]>".len()),
                None => after.find('<').unwrap_or(after.len()),
            };
            let content = &after[..content_len];
            let closes = text[tag.end() + content_len..]
                .strip_prefix("</")
                .and_then(|rest| rest.strip_prefix(name))
                .is_some_and(|rest| rest.trim_start().starts_with('>'));
            let secret = content
                .trim()
                .strip_prefix("<![CDATA[")
                .and_then(|cdata| cdata.strip_suffix("]]>"))
                .unwrap_or(content.trim());
            if !closes || secret.is_empty() || is_masked(secret) {
                continue;
            }
            // Whitespace and CDATA markers around the secret are kept.
            let start = tag.end() + content.find(secret).unwrap_or(0);
            out.push_str(&text[last..start]);
            out.push_str(&self.mask_key(local, secret));
            last = start + secret.len();
        }
        if last == 0 {
            return text.to_string();
        }
        out.push_str(&text[last..]);
        out
    }

    /// `password=...`, `auth_token: "..."`, `"otp": "..."` and
    /// `Authorization: Basic ...` in free text. HTML-escaped quotes
    /// (`{&quot;password&quot;:&quot;…&quot;}`) are read as quotes.
    fn mask_key_values(&mut self, text: &str) -> String {
        if !text.contains([':', '=']) {
            return text.to_string();
        }
        let has_entities = text.contains('&') && ENTITIES.iter().any(|(entity, _)| text.contains(entity));
        let (secrets, spans): (Vec<(String, String)>, Vec<Range<usize>>) = if has_entities {
            let (decoded, offsets) = decode_entities(text);
            key_value_spans(&decoded)
                .into_iter()
                .map(|(span, key)| {
                    (
                        (key, decoded[span.clone()].to_string()),
                        offsets[span.start]..offsets[span.end],
                    )
                })
                .unzip()
        } else {
            key_value_spans(text)
                .into_iter()
                .map(|(span, key)| ((key, text[span.clone()].to_string()), span))
                .unzip()
        };
        if spans.is_empty() {
            return text.to_string();
        }
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for ((key, secret), span) in secrets.iter().zip(spans) {
            out.push_str(&text[last..span.start]);
            out.push_str(&self.mask_key(key, secret));
            last = span.end;
        }
        out.push_str(&text[last..]);
        out
    }
}

/// The secrets of the `key: value` pairs in `text`, with their keys, in order
/// and without overlaps.
///
/// Every identifier followed by `:`, `=` or `=>` is a candidate key, found by
/// [`rules::KEY_IN_TEXT`] in one pass; only sensitive ones have their value
/// read. Candidates end at their separator, so a value that holds another
/// pair is searched too (in `Error: token: abc` the value of `Error` holds
/// `token`), and work stays linear: a bare value inside one already measured
/// shares its end ([`BareValueEnds`]).
fn key_value_spans(text: &str) -> Vec<(Range<usize>, String)> {
    let mut locations = rules::VALUE_AFTER_KEY.capture_locations();
    let mut bare_ends = BareValueEnds::default();
    let mut spans: Vec<(Range<usize>, String)> = Vec::new();
    for found in rules::KEY_IN_TEXT.find_iter(text) {
        let key_start = found.start();
        if spans.last().is_some_and(|(last, _)| key_start < last.end) {
            // Inside a secret already found.
            continue;
        }
        let key_end = text[key_start..]
            .find(|c: char| !rules::is_key_char(c))
            .map_or(text.len(), |i| key_start + i);
        let key = &text[key_start..key_end];
        let context = if text[..key_start].ends_with(['?', '&', '#', ';']) {
            // A query or form pair in text: `/cb?code=…`, `…;AccountKey=…`.
            KeyContext::Url
        } else {
            KeyContext::Data
        };
        if !rules::may_hold_secret(key, context) {
            continue;
        }
        // Anchored at the key, so a key without a value costs nothing more.
        let at_key = &text[key_start..];
        if rules::VALUE_AFTER_KEY
            .captures_read(&mut locations, at_key)
            .is_none()
        {
            continue;
        }
        let Some(((start, end), group)) = (2..=5).find_map(|group| Some((locations.get(group)?, group)))
        else {
            continue;
        };
        let bare = group == 5;
        let value = if bare {
            key_start + start..bare_ends.end_of(text, key_start + end)
        } else {
            key_start + start..key_start + end
        };
        // A GraphQL variable definition, `($password: String!)`, names a type
        // (unlike a shell or PHP assignment, `$password = "…"`).
        if text[..key_start].ends_with('$') && text[key_end..value.start].contains(':') {
            continue;
        }
        let Some(span) = secret_span(text, key, context, value, bare) else {
            continue;
        };
        if spans.last().is_some_and(|(last, _)| span.start < last.end) {
            continue;
        }
        spans.push((span, key.to_string()));
    }
    spans
}

/// Where bare values end, remembering the last stretch measured: every bare
/// value that continues inside it ends where it does, so a text such as
/// `password:password:password:…` is measured once, not once per key.
#[derive(Default)]
struct BareValueEnds {
    measured: Option<Range<usize>>,
}

impl BareValueEnds {
    /// Where a bare value whose rest starts at `from` ends.
    fn end_of(&mut self, text: &str, from: usize) -> usize {
        if let Some(measured) = &self.measured {
            if measured.start <= from && from <= measured.end {
                return measured.end;
            }
        }
        let end = text[from..]
            .find(rules::ends_bare_value)
            .map_or(text.len(), |i| from + i);
        self.measured = Some(from..end);
        end
    }
}

/// Where the secret of a `key: value` match in free text is, if it has one.
/// `bare` values are unquoted, so they can be prose or a scheme word.
fn secret_span(
    text: &str,
    key: &str,
    context: KeyContext,
    value: Range<usize>,
    bare: bool,
) -> Option<Range<usize>> {
    let card = rules::may_hold_card_number(key) && rules::is_card_number(&text[value.clone()]);
    if !card && !rules::is_sensitive_key(key, context) {
        return None;
    }
    let mut span = value;
    if bare {
        // A bare value ends at `;` before another pair, as in cookie text
        // `sid=abc; theme=dark` or a connection string `AccountKey=…;EndpointSuffix=…`.
        if let Some(cut) = pair_after_semicolon(&text[span.clone()]) {
            span.end = span.start + cut;
        } else if text[span.clone()].ends_with(';') {
            span.end -= 1;
        }
    }
    if rules::is_authorization_key(key) {
        if let Some(credential) = credential_after_scheme(text, span.clone(), bare) {
            span = credential;
        }
    }
    let secret = &text[span.clone()];
    let ordinary = secret.is_empty()
        || is_masked(secret)
        // Already masked by the URL pass, and followed by punctuation: `token=[redacted]>`.
        || (secret.starts_with(MASK) && !secret[MASK.len()..].contains(char::is_alphanumeric))
        // A GraphQL variable or template placeholder: `login(password: $password)`.
        || (bare && (secret.starts_with('$') || reads_as_prose(text, key, span.clone())))
        || (rules::is_counter_key(key) && secret.bytes().all(|b| b.is_ascii_digit()));
    (!ordinary).then_some(span)
}

/// Where a `;` in a bare value starts another `name=` pair, if one does.
fn pair_after_semicolon(value: &str) -> Option<usize> {
    value.match_indices(';').map(|(i, _)| i).find(|&i| {
        let rest = value[i + 1..].trim_start();
        let name_len = rest.find(|c: char| !rules::is_key_char(c)).unwrap_or(rest.len());
        name_len > 0 && rest[name_len..].starts_with('=')
    })
}

/// Whether a bare value is the start of a sentence rather than a secret:
/// an ordinary word (`password: required`), or a small count or plain word
/// that a sentence goes on after (`session: 3 updates`, `auth: login
/// succeeded`). Plain words under password-like keys are still masked: a
/// password can be a word.
fn reads_as_prose(text: &str, key: &str, span: Range<usize>) -> bool {
    let value = &text[span.clone()];
    if rules::is_prose_word(value) {
        return true;
    }
    let continues = text[span.end..]
        .strip_prefix(' ')
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_lowercase()));
    let small_count = value.len() <= 3 && value.bytes().all(|b| b.is_ascii_digit());
    let plain_word =
        value.bytes().all(|b| b.is_ascii_lowercase()) && rules::recall_for(key) != Recall::IfPasswordLike;
    continues && (small_count || plain_word)
}

/// In `Authorization: Basic abc` the secret is `abc`, not the scheme. A bare
/// value is the scheme alone, so the credential is the word after it.
fn credential_after_scheme(text: &str, value: Range<usize>, bare: bool) -> Option<Range<usize>> {
    let content = &text[value.clone()];
    if bare {
        if !rules::is_auth_scheme(content) {
            return None;
        }
        let rest = &text[value.end..];
        let gap = rest.len() - rest.trim_start_matches([' ', '\t']).len();
        let length = rest[gap..]
            .find(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '"' | '\''))
            .unwrap_or(rest.len() - gap);
        (gap > 0 && length > 0).then(|| value.end + gap..value.end + gap + length)
    } else {
        let (scheme, credential) = content.split_once(char::is_whitespace)?;
        let credential = credential.trim_start();
        (rules::is_auth_scheme(scheme) && !credential.is_empty())
            .then(|| value.end - credential.len()..value.end)
    }
}

/// `text` with [`ENTITIES`] decoded, and for each byte of the result (and its
/// end) the offset in `text` it came from, so spans found in the decoded text
/// can be masked in the original.
fn decode_entities(text: &str) -> (String, Vec<usize>) {
    let mut decoded = String::with_capacity(text.len());
    let mut offsets = Vec::with_capacity(text.len() + 1);
    let mut i = 0;
    while i < text.len() {
        let entity = text[i..]
            .starts_with('&')
            .then(|| ENTITIES.iter().find(|(entity, _)| text[i..].starts_with(entity)))
            .flatten();
        let (decoded_char, source_len) = match entity {
            Some((entity, c)) => (*c, entity.len()),
            None => {
                let c = text[i..].chars().next().expect("i is inside text");
                (c, c.len_utf8())
            }
        };
        decoded.push(decoded_char);
        offsets.extend(std::iter::repeat_n(i, decoded_char.len_utf8()));
        i += source_len;
    }
    offsets.push(text.len());
    (decoded, offsets)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entities_map_back_to_the_original() {
        let (decoded, offsets) = decode_entities("a&quot;é&amp;b");
        assert_eq!(decoded, "a\"é&b");
        assert_eq!(offsets, vec![0, 1, 7, 7, 9, 14, 15]);
    }

    fn redact(text: &str) -> String {
        Redactor::new().redact_text(text)
    }

    #[test]
    fn json_text_is_redacted_as_json() {
        assert_eq!(
            redact(
                r#"{"session":{"id":"s3ss-abc-123","user":"sam"},"auth":{"pw":"hunter2"},"theme":"dark"}"#
            ),
            r#"{"session":{"id":"[redacted]","user":"[redacted]"},"auth":{"pw":"[redacted]"},"theme":"dark"}"#
        );
        assert_eq!(
            redact(r#"{"cardNumber":"4111111111111111","ssn":"123-45-6789","mfa":"123456","id":7}"#),
            r#"{"cardNumber":"[redacted]","ssn":"[redacted]","mfa":"[redacted]","id":7}"#
        );
        assert_eq!(
            redact(r#"[["email","a@b.c"],["password","hunter2"]]"#),
            r#"[["email","a@b.c"],["password","[redacted]"]]"#
        );
        // Escaped once and twice (persisted stores).
        assert_eq!(
            redact(r#"{"user":"{\"accessToken\":\"abc123def\",\"name\":\"sam\"}"}"#),
            r#"{"user":"{\"accessToken\":\"[redacted]\",\"name\":\"sam\"}"}"#
        );
        assert_eq!(
            redact(r#"{"auth":"{\\\"token\\\":\\\"abc123def\\\"}"}"#),
            r#"{"auth":"[redacted]"}"#
        );
        // Escaped JSON that is not a whole text, escaped twice.
        assert_eq!(
            redact(r#"stored {\\\"token\\\":\\\"abc123def\\\",\\\"n\\\":1}"#),
            r#"stored {\\\"token\\\":\\\"[redacted]\\\",\\\"n\\\":1}"#
        );
        // Nothing to mask: kept as written, spacing included.
        let plain = "{ \"theme\": \"dark\", \"n\": 1.50 }";
        assert_eq!(redact(plain), plain);
    }

    #[test]
    fn key_values_with_any_key_and_other_separators() {
        assert_eq!(
            redact(r#"{"password"=>"hunter2", "token"=>"abc123", "name"=>"sam"}"#),
            r#"{"password"=>"[redacted]", "token"=>"[redacted]", "name"=>"sam"}"#
        );
        // A key the old keyword list missed, inside text that is not JSON.
        assert_eq!(
            redact(r#"payload {"cardNumber":"4111 1111 1111 1111","ssn":"123-45-6789","pw":"x9"} sent"#),
            r#"payload {"cardNumber":"[redacted]","ssn":"[redacted]","pw":"[redacted]"} sent"#
        );
        // `{` after a sensitive key opens an object; it is not the value.
        assert_eq!(
            redact(r#"state {"session":{"user":"sam"} ok"#),
            r#"state {"session":{"user":"sam"} ok"#
        );
        // An escaped quote inside a value does not end it.
        assert_eq!(
            redact(r#"login(password: "ab\"cd1234", next: 1)"#),
            r#"login(password: "[redacted]", next: 1)"#
        );
        // A non-secret key whose value holds the next key.
        assert_eq!(redact("Error: token: abc123def"), "Error: token: [redacted]");
    }

    #[test]
    fn relative_urls_in_text() {
        assert_eq!(
            redact("Navigated to /auth/callback?code=4%2F0AX4XfWhabc123&state=xyz"),
            "Navigated to /auth/callback?code=[redacted]&state=xyz"
        );
        assert_eq!(
            redact("Error: bad state for /cb?code=abc123xyz&state=x"),
            "Error: bad state for /cb?code=[redacted]&state=x"
        );
        // `code` outside a query is an ordinary word.
        assert_eq!(redact("exit code: 137"), "exit code: 137");
    }

    #[test]
    fn connection_strings() {
        assert_eq!(
            redact(
                "DefaultEndpointsProtocol=https;AccountName=acct;AccountKey=Eby8vdM02x/K1SZ==;EndpointSuffix=core.windows.net"
            ),
            "DefaultEndpointsProtocol=https;AccountName=acct;AccountKey=[redacted];EndpointSuffix=core.windows.net"
        );
        assert_eq!(
            redact(
                "upload s3://AKIAIOSFODNN7EXAMPLE:wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY@bucket/key done"
            ),
            "upload s3://[redacted]:[redacted]@bucket/key done"
        );
    }

    #[test]
    fn cookie_strings_in_text() {
        assert_eq!(
            redact("li_at=AQEDARabc; JSESSIONID=\"ajax:123\"; theme=dark"),
            "li_at=[redacted]; JSESSIONID=[redacted]; theme=[redacted]"
        );
        assert_eq!(
            redact(
                "GET / HTTP/1.1\nCookie: sid=abc; lang=en\nSet-Cookie: token=xyz; Path=/; HttpOnly\nAccept: */*"
            ),
            "GET / HTTP/1.1\nCookie: sid=[redacted]; lang=[redacted]\nSet-Cookie: token=[redacted]; Path=/; HttpOnly\nAccept: */*"
        );
        // Text that only mentions a cookie keeps ordinary values readable.
        assert_eq!(
            redact("document.cookie: _myapp_session=abcDEF123; theme=dark"),
            "document.cookie: _myapp_session=[redacted]; theme=dark"
        );
    }

    #[test]
    fn xml_and_html_escaped_json() {
        assert_eq!(
            redact(
                "<login><username>sam</username><password> hunter2 </password><wsse:Password Type=\"t\">pw</wsse:Password><code>x = 1</code></login>"
            ),
            "<login><username>sam</username><password> [redacted] </password><wsse:Password Type=\"t\">[redacted]</wsse:Password><code>x = 1</code></login>"
        );
        assert_eq!(
            redact("<auth><token><![CDATA[abc<123>]]></token><note>x</note></auth>"),
            "<auth><token><![CDATA[[redacted]]]></token><note>x</note></auth>"
        );
        assert_eq!(
            redact(
                r#"<div data-props="{&quot;csrf_token&quot;:&quot;abc123XYZ&quot;,&quot;password&quot;:&quot;a&amp;b&quot;,&quot;theme&quot;:&quot;dark&quot;}">"#
            ),
            r#"<div data-props="{&quot;csrf_token&quot;:&quot;[redacted]&quot;,&quot;password&quot;:&quot;[redacted]&quot;,&quot;theme&quot;:&quot;dark&quot;}">"#
        );
    }

    #[test]
    fn tokens_after_escapes() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJlLXNpZw";
        assert_eq!(
            redact(&format!("state=%7B%22t%22%3A%22{jwt}%22%7D")),
            "state=%7B%22t%22%3A%22[redacted]%22%7D"
        );
        assert_eq!(redact("x%3Dsk_live_abcdefghij1234567890"), "x%3D[redacted]");
        assert_eq!(
            redact("Authorization%3A%20Bearer%20abcdef123456ghi"),
            "Authorization%3A%20Bearer%20[redacted]"
        );
        assert_eq!(
            redact(&format!(r#"{{\u0022t\u0022:\u0022{jwt}\u0022}}"#)),
            r#"{\u0022t\u0022:\u0022[redacted]\u0022}"#
        );
        // Inside a longer word it is not a token.
        assert_eq!(redact(&format!("x{jwt}")), format!("x{jwt}"));
    }

    #[test]
    fn more_token_shapes() {
        for secret in [
            "EAAGm0PX4ZCpsBAKZCZBabc123def456ghi789jkl",
            "GOCSPX-AbCdEfGhIjKlMnOpQrStUvWxYz12",
            "whsec_AbCdEfGhIjKlMnOpQrStUvWxYz123456",
            "sbp_0123456789abcdef0123456789abcdef01234567",
            "123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw",
        ] {
            assert_eq!(
                redact(&format!("key {secret} ok")),
                "key [redacted] ok",
                "{secret}"
            );
        }
        assert_eq!(
            redact("https://api.telegram.org/bot123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw/sendMessage"),
            "https://api.telegram.org/bot[redacted]/sendMessage"
        );
        // Base64 runs that only start like a Facebook token.
        assert_eq!(
            redact("data /EAAAAAAAAAAAAAAAAAAAAAAAAAAA/"),
            "data /EAAAAAAAAAAAAAAAAAAAAAAAAAAA/"
        );
    }

    #[test]
    fn prose_and_counts_after_a_key() {
        for text in [
            "auth: login succeeded for sam@example.com in 120ms",
            "[HMR] connected. session: 3 updates",
            "pin: 3 items",
            "What does `password: required` mean?",
            ":root{--secret-color:#f00}",
        ] {
            assert_eq!(redact(text), text);
        }
        // A password can be a word, even mid-sentence; a PIN is not a count.
        assert_eq!(redact("password: sunshine is set"), "password: [redacted] is set");
        assert_eq!(redact("pin: 4321 entered"), "pin: [redacted] entered");
    }

    #[test]
    fn pairs_after_a_semicolon() {
        assert_eq!(pair_after_semicolon("abc;EndpointSuffix=x"), Some(3));
        assert_eq!(pair_after_semicolon("abc;def&next=1"), None);
        assert_eq!(pair_after_semicolon("abc;"), None);
    }
}
