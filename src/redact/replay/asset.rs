//! The page's assets in the replay: the images, fonts and stylesheets it
//! showed from elsewhere, which `extension/content/replay-assets.js` sends
//! as rrweb custom events, so the report can show them without loading
//! anything:
//!
//! ```json
//! {"type": 5, "timestamp": …, "data": {"tag": "stepcast-asset",
//!   "payload": {"url": "https://…/logo.svg", "type": "image/svg+xml", "data": "<base64>"}}}
//! ```
//!
//! or, for a stylesheet, `"payload": {"url": …, "type": "text/css", "text": "…"}`.
//!
//! Each is checked and rebuilt, fail closed:
//! - it is kept only if the page showed something from its URL outside
//!   masked elements before it (an image, a stylesheet, a `url()`; not a
//!   link), which the redaction of a masked element's images makes sure of:
//!   an image only a masked element shows is never kept ([`ReplayPage`]);
//! - and only if the URL pass leaves its URL as it is: two addresses that
//!   differ in a secret alone (a signed URL) redact to the same text, and
//!   the report could not tell which of them an asset is;
//! - an image or font is kept only if its bytes are one of the formats
//!   [`sniff`] knows, whatever the page called it, and at most
//!   [`MAX_ASSET_BYTES`]. An SVG is kept only if it is a plain drawing,
//!   and is written out again from its parts ([`super::svg`]). A stylesheet
//!   gets the CSS pass, its comments and escapes checked first;
//! - nothing else of the event is kept.
//!
//! Images and fonts are binary and are kept as they are, like the step
//! screenshots, but for an image's metadata ([`super::image`]).

use super::{Redactor, ReplayPage};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value};

/// The tag of stepcast's asset events, as `content/replay-assets.js` sends them.
pub const ASSET_TAG: &str = "stepcast-asset";

/// The largest asset kept, in bytes: decoded, or a stylesheet's text. The
/// extension sends none larger (MAX_ASSET_BYTES in content/replay-assets.js).
pub const MAX_ASSET_BYTES: usize = 1 << 20;

/// The longest URL an asset is kept for.
const MAX_URL: usize = 4096;

/// The redacted URL of a kept asset event, or `None` for any other event.
pub fn asset_url(event: &Value) -> Option<&str> {
    Some(asset_parts(event)?.0)
}

/// The URL of an asset event, kept or not, and the length of what it
/// carries, its data or its text, before any work on it; `None` for any
/// other event. A kept asset's URL is the one it came with.
pub fn asset_parts(event: &Value) -> Option<(&str, usize)> {
    if event.get("type")?.as_u64()? != super::CUSTOM {
        return None;
    }
    let data = event.get("data")?;
    if data.get("tag")?.as_str()? != ASSET_TAG {
        return None;
    }
    let payload = data.get("payload")?;
    let carried = ["data", "text"]
        .iter()
        .filter_map(|field| payload.get(*field)?.as_str().map(str::len))
        .sum();
    Some((payload.get("url")?.as_str()?, carried))
}

impl Redactor {
    /// The `data` of an asset event of `page`, checked and rebuilt; `None`
    /// drops it. See the [module docs](self).
    pub(super) fn replay_asset(
        &mut self,
        page: &ReplayPage,
        data: &Map<String, Value>,
    ) -> Option<Map<String, Value>> {
        if data.get("tag")?.as_str()? != ASSET_TAG {
            return None;
        }
        let payload = data.get("payload")?.as_object()?;
        let url = payload.get("url")?.as_str()?;
        let scheme = url.get(..8).unwrap_or(url).to_ascii_lowercase();
        if url.len() > MAX_URL || !(scheme.starts_with("http://") || scheme.starts_with("https://")) {
            return None;
        }
        if self.url_changed(url).is_some_and(|changed| changed != url)
            || !page.urls.contains(&super::url_key(url))
        {
            return None;
        }
        let mut kept = Map::new();
        kept.insert("url".into(), url.into());
        if payload.get("type").and_then(Value::as_str) == Some("text/css") {
            let text = payload.get("text")?.as_str()?;
            if text.len() > MAX_ASSET_BYTES {
                return None;
            }
            // The URLs in it are the page's too: the fonts and images it
            // names can come after it.
            kept.insert("type".into(), "text/css".into());
            let text = self.stylesheet_asset(text)?;
            kept.insert("text".into(), self.redact_css_owned(text).into());
        } else {
            let encoded = payload.get("data")?.as_str()?;
            if encoded.len() > MAX_ASSET_BYTES.div_ceil(3) * 4 {
                return None;
            }
            // Checked, and its first bytes decoded to tell what it is; only an
            // SVG, which is text, is decoded in full.
            if encoded.is_empty() || !is_base64(encoded) {
                return None;
            }
            let head = STANDARD.decode(&encoded[..encoded.len().min(64)]).ok()?;
            let (mime, data) = match sniff_binary(&head) {
                // An image without its metadata (EXIF, comments, text).
                Some(mime @ ("image/png" | "image/jpeg" | "image/gif" | "image/webp")) => {
                    let bytes = STANDARD.decode(encoded).ok()?;
                    (
                        mime,
                        STANDARD.encode(super::image::without_metadata(&bytes, mime)?),
                    )
                }
                Some(mime) => (mime, encoded.to_string()),
                None => {
                    let bytes = STANDARD.decode(encoded).ok()?;
                    if !is_svg(&bytes) {
                        return None;
                    }
                    // Kept only as a plain drawing, written out again.
                    let text = self.sanitize_svg(std::str::from_utf8(&bytes).ok()?)?;
                    (SVG, STANDARD.encode(text))
                }
            };
            kept.insert("type".into(), mime.into());
            kept.insert("data".into(), data.into());
        }
        let mut out = Map::new();
        out.insert("tag".into(), ASSET_TAG.into());
        out.insert("payload".into(), Value::Object(kept));
        Some(out)
    }
}

impl Redactor {
    /// Another origin's stylesheet, made ready for the CSS pass: its
    /// comments go; the text of its strings that are not URLs (`content`,
    /// `quotes`, counter styles, any the page can show) and the values of
    /// its custom properties get the text pass, escapes read first. One
    /// with a CSS escape that stands for a letter (`\75 rl(` is `url(`) is
    /// dropped: the passes could not tell what it names.
    fn stylesheet_asset(&mut self, css: &str) -> Option<String> {
        let css = without_comments(css);
        if escapes_a_letter(&css) {
            return None;
        }
        let css = self.custom_properties(&css);
        Some(self.css_strings(&css))
    }

    /// The values of custom properties (`--brand-name: …`) through the text
    /// pass, but those that name a URL, which the CSS pass reads.
    fn custom_properties(&mut self, css: &str) -> String {
        let mut out = String::with_capacity(css.len());
        let mut last = 0;
        for found in CUSTOM_PROPERTY.find_iter(css) {
            if found.start() < last {
                continue;
            }
            let start = found.end();
            let end = value_end(css, start);
            let value = &css[start..end];
            out.push_str(&css[last..start]);
            if value.to_ascii_lowercase().contains("url(") {
                out.push_str(value);
            } else {
                let decoded = super::css_unescape(value);
                let redacted = self.redact_text(&decoded);
                if redacted == decoded {
                    out.push_str(value);
                } else {
                    out.push_str(&redacted.replace('\\', "\\\\"));
                }
            }
            last = end;
        }
        out.push_str(&css[last..]);
        out
    }

    /// Every quoted string that is not a URL, its text through the text pass.
    fn css_strings(&mut self, css: &str) -> String {
        let bytes = css.as_bytes();
        let mut out = String::with_capacity(css.len());
        let mut last = 0;
        let mut i = 0;
        while i < bytes.len() {
            let quote = bytes[i];
            if quote != b'"' && quote != b'\'' {
                i += 1;
                continue;
            }
            let start = i + 1;
            let end = start + string_end(&css[start..], quote as char);
            let inside = &css[start..end];
            if !names_a_url(&css[..i]) {
                let decoded = super::css_unescape(inside);
                let redacted = self.redact_text(&decoded);
                if redacted != decoded {
                    out.push_str(&css[last..start]);
                    out.push_str(&css_string(&redacted, quote as char));
                    last = end;
                }
            }
            i = (end + 1).min(bytes.len());
        }
        out.push_str(&css[last..]);
        out
    }
}

/// A custom property's name and colon.
static CUSTOM_PROPERTY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?:^|[{;\s])--[A-Za-z0-9_-]+\s*:").expect("custom property pattern is valid")
});

/// Whether a string that starts right after `before` is a URL: in `url(`,
/// after `@import`, or inside an `image-set(`.
fn names_a_url(before: &str) -> bool {
    let trimmed = before.trim_end();
    let tail = &trimmed.as_bytes()[trimmed.len().saturating_sub(7)..];
    if tail.len() >= 4 && tail[tail.len() - 4..].eq_ignore_ascii_case(b"url(") {
        return true;
    }
    if tail.len() == 7 && tail.eq_ignore_ascii_case(b"@import") {
        return true;
    }
    // Within the last few hundred bytes, an image-set( not closed yet.
    let window = &before.as_bytes()[before.len().saturating_sub(512)..];
    let lower: Vec<u8> = window.to_ascii_lowercase();
    lower
        .windows(10)
        .rposition(|w| w == b"image-set(")
        .is_some_and(|at| {
            let mut depth = 1i32;
            for c in &lower[at + 10..] {
                match c {
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    _ => {}
                }
            }
            depth > 0
        })
}

/// `text` as the inside of a CSS string quoted with `quote`.
fn css_string(text: &str, quote: char) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\a "),
            '\r' => out.push_str("\\d "),
            '\u{c}' => out.push_str("\\c "),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

/// Where a string quoted with `quote` that starts at `text` ends (before its
/// closing quote, or the line break that ends it unclosed), escapes and all.
fn string_end(text: &str, quote: char) -> usize {
    let mut escaped = false;
    for (i, c) in text.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            // An unescaped line break ends a string that was never closed.
            '\n' | '\r' | '\u{c}' => return i,
            c if c == quote => return i,
            _ => {}
        }
    }
    text.len()
}

/// Where a declaration's value that starts at `start` ends: at its `;` or
/// `}` outside strings.
fn value_end(css: &str, start: usize) -> usize {
    let mut rest = start;
    let bytes = css.as_bytes();
    while rest < bytes.len() {
        match bytes[rest] {
            b';' | b'}' => return rest,
            quote @ (b'"' | b'\'') => {
                rest += 1;
                rest += string_end(&css[rest..], quote as char);
                rest += 1;
            }
            _ => rest += 1,
        }
    }
    css.len()
}

/// CSS without its comments; strings are read so a `/*` in one is kept. An
/// unterminated comment takes the rest.
fn without_comments(css: &str) -> String {
    if !css.contains("/*") {
        return css.to_string();
    }
    let bytes = css.as_bytes();
    let mut out = String::with_capacity(css.len());
    let mut i = 0;
    let mut last = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                out.push_str(&css[last..i]);
                i = css[i + 2..].find("*/").map_or(css.len(), |end| i + 2 + end + 2);
                last = i;
            }
            quote @ (b'"' | b'\'') => {
                i += 1;
                i = (i + string_end(&css[i..], quote as char) + 1).min(css.len());
            }
            _ => i += 1,
        }
    }
    out.push_str(&css[last.min(css.len())..]);
    out
}

/// Whether a CSS escape in `css` stands for an ASCII letter (`\\75`, `\\u`).
fn escapes_a_letter(css: &str) -> bool {
    let mut rest = css;
    while let Some(at) = rest.find('\\') {
        rest = &rest[at + 1..];
        let hex: String = rest.chars().take_while(char::is_ascii_hexdigit).take(6).collect();
        let c = if hex.is_empty() {
            rest.chars().next()
        } else {
            u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32)
        };
        if c.is_some_and(|c| c.is_ascii_alphabetic()) {
            return true;
        }
        rest = &rest[rest.chars().next().map_or(0, char::len_utf8)..];
    }
    false
}

const SVG: &str = "image/svg+xml";

/// Whether `text` is standard base64: whole groups of four characters of
/// its alphabet, padded with `=` at the end only.
fn is_base64(text: &str) -> bool {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return false;
    }
    let padding = bytes.iter().rev().take_while(|b| **b == b'=').count();
    padding <= 2
        && bytes[..bytes.len() - padding]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'+' || *b == b'/')
}

/// What an image or font is, by its first bytes; `None` for anything else
/// (HTML, scripts, a format the replay has no use for).
#[cfg(test)]
fn sniff(bytes: &[u8]) -> Option<&'static str> {
    sniff_binary(bytes).or_else(|| is_svg(bytes).then_some(SVG))
}

/// What a binary image or font is, by its first bytes (an SVG is text and
/// is not one of them).
pub(super) fn sniff_binary(bytes: &[u8]) -> Option<&'static str> {
    Some(match bytes {
        [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, ..] => "image/png",
        [0xff, 0xd8, 0xff, ..] => "image/jpeg",
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => "image/gif",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "image/webp",
        [
            _,
            _,
            _,
            _,
            b'f',
            b't',
            b'y',
            b'p',
            b'a',
            b'v',
            b'i',
            b'f' | b's',
            ..,
        ] => "image/avif",
        [0, 0, 1, 0, ..] => "image/x-icon",
        [b'w', b'O', b'F', b'2', ..] => "font/woff2",
        [b'w', b'O', b'F', b'F', ..] => "font/woff",
        [0, 1, 0, 0, ..] | [b't', b'r', b'u', b'e', ..] => "font/ttf",
        [b'O', b'T', b'T', b'O', ..] => "font/otf",
        _ => return None,
    })
}

/// `rest` after a construct that starts with `open` and ends with `close`.
fn skip<'a>(rest: &'a str, open: &str, close: &str) -> Option<&'a str> {
    rest.strip_prefix(open)
        .and_then(|after| after.find(close).map(|end| &after[end + close.len()..]))
}

/// Whether `bytes` are an SVG document: UTF-8 text whose first element,
/// after an XML declaration, comments and a doctype, is `<svg>`.
fn is_svg(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut rest = text.trim_start_matches('\u{feff}');
    // Each turn skips one thing before the root element, a few at most.
    for _ in 0..16 {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix("<svg") {
            return after.starts_with(|c: char| c.is_whitespace() || c == '>' || c == '/');
        }
        let next = skip(rest, "<?", "?>")
            .or_else(|| skip(rest, "<!--", "-->"))
            .or_else(|| skip(rest, "<!DOCTYPE", ">"))
            .or_else(|| skip(rest, "<!doctype", ">"));
        match next {
            Some(after) => rest = after,
            None => return false,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A 1×1 PNG.
    const PNG: &[u8] = b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\x0d\x49\x44\x41\x54\x78\x9c\x63\x60\x60\x60\xf8\x0f\x00\x01\x04\x01\x00\xc1\x2d\x8e\x50\x00\x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82";

    fn page_naming(r: &mut Redactor, urls: &[&str]) -> ReplayPage {
        let mut page = ReplayPage::new();
        let images: Vec<Value> = urls
            .iter()
            .enumerate()
            .map(|(i, url)| json!({"type": 2, "id": 10 + i, "tagName": "img", "attributes": {"src": url}, "childNodes": []}))
            .collect();
        let snapshot = json!({"type": 2, "timestamp": 1, "data": {"node": {"type": 0, "id": 1, "childNodes": [
            {"type": 2, "id": 2, "tagName": "body", "attributes": {}, "childNodes": images}
        ]}, "initialOffset": {"top": 0, "left": 0}}});
        r.redact_replay_event(&mut page, snapshot).unwrap();
        page
    }

    fn asset(url: &str, payload: Value) -> Value {
        let mut payload = payload;
        payload["url"] = url.into();
        json!({"type": 5, "timestamp": 2, "data": {"tag": ASSET_TAG, "payload": payload}})
    }

    fn png_asset(url: &str) -> Value {
        asset(url, json!({"type": "image/png", "data": STANDARD.encode(PNG)}))
    }

    #[test]
    fn an_asset_the_page_names_is_kept_as_what_its_bytes_are() {
        let mut r = Redactor::new();
        let mut page = page_naming(&mut r, &["https://cdn.test/a.png"]);
        let event = asset(
            "https://cdn.test/a.png",
            json!({"type": "text/html", "data": STANDARD.encode(PNG), "extra": "SECRET"}),
        );
        let kept = r.redact_replay_event(&mut page, event).unwrap();
        assert_eq!(
            kept,
            json!({"type": 5, "timestamp": 2, "data": {"tag": ASSET_TAG, "payload": {
                "url": "https://cdn.test/a.png", "type": "image/png", "data": STANDARD.encode(PNG)}}})
        );
        assert_eq!(asset_url(&kept), Some("https://cdn.test/a.png"));
    }

    #[test]
    fn each_srcset_candidate_is_named_and_gets_the_url_pass() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let snapshot = json!({"type": 2, "timestamp": 1, "data": {"node": {"type": 0, "id": 1, "childNodes": [
            {"type": 2, "id": 2, "tagName": "img", "attributes": {
                "srcset": "https://cdn.test/a.png?sig=SECRETSIG3 1x,https://cdn.test/b.png 2x, data:image/png;base64,AAAA,BBBB 3x"},
                "childNodes": []}
        ]}}});
        let kept = r.redact_replay_event(&mut page, snapshot).unwrap();
        let srcset = kept["data"]["node"]["childNodes"][0]["attributes"]["srcset"]
            .as_str()
            .unwrap();
        assert_eq!(
            srcset,
            "https://cdn.test/a.png?sig=[redacted] 1x,https://cdn.test/b.png 2x, data:image/png;base64,AAAA,BBBB 3x"
        );
        assert!(
            r.redact_replay_event(&mut page, png_asset("https://cdn.test/b.png"))
                .is_some()
        );
        assert!(
            r.redact_replay_event(&mut page, png_asset("https://cdn.test/a.png?sig=SECRETSIG3"))
                .is_none(),
            "its address holds a secret"
        );
    }

    #[test]
    fn css_a_masked_element_holds_or_adopts_lets_no_asset_through() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let snapshot = json!({"type": 2, "timestamp": 1, "data": {"node": {"type": 0, "id": 1, "childNodes": [
            {"type": 2, "id": 2, "tagName": "div", "attributes": {"data-stepcast-mask": ""}, "childNodes": [
                {"type": 2, "id": 3, "tagName": "style", "attributes": {}, "childNodes": [
                    {"type": 3, "id": 4, "isStyle": true, "textContent": ".a{background:url(https://app.test/style-text.png)}"}]},
                {"type": 2, "id": 5, "tagName": "style", "attributes": {"_cssText": ".b{background:url(https://app.test/css-text.png)}"}, "childNodes": []},
                {"type": 2, "id": 6, "tagName": "link", "attributes": {"rel": "stylesheet", "href": "https://app.test/masked.css"}, "childNodes": []}
            ]},
            {"type": 2, "id": 7, "tagName": "style", "attributes": {}, "childNodes": []}
        ]}}});
        r.redact_replay_event(&mut page, snapshot).unwrap();
        let rules = |rule: &str| json!([{"rule": rule}]);
        let events = [
            // Adopted by the masked element, then a rule inserted into it.
            json!({"type": 3, "timestamp": 2, "data": {"source": 15, "id": 2, "styleIds": [1],
                "styles": [{"styleId": 1, "rules": rules(".c{background:url(https://app.test/adopted.png)}")}]}}),
            json!({"type": 3, "timestamp": 3, "data": {"source": 8, "styleId": 1, "adds": rules(".d{background:url(https://app.test/inserted.png)}")}}),
            // A constructed stylesheet adopted nowhere known.
            json!({"type": 3, "timestamp": 3, "data": {"source": 8, "styleId": 9, "adds": rules(".e{background:url(https://app.test/unknown.png)}")}}),
            // A rule inserted into the masked <style>, and one into the public one.
            json!({"type": 3, "timestamp": 4, "data": {"source": 8, "id": 3, "adds": rules(".f{background:url(https://app.test/masked-rule.png)}")}}),
            json!({"type": 3, "timestamp": 4, "data": {"source": 8, "id": 7, "adds": rules(".g{background:url(https://app.test/public-rule.png)}")}}),
        ];
        for event in events {
            assert!(r.redact_replay_event(&mut page, event).is_some());
        }
        for (name, kept) in [
            ("style-text.png", false),
            ("css-text.png", false),
            ("masked.css", false),
            ("adopted.png", false),
            ("inserted.png", false),
            ("unknown.png", false),
            ("masked-rule.png", false),
            ("public-rule.png", true),
        ] {
            let url = format!("https://app.test/{name}");
            assert_eq!(
                r.redact_replay_event(&mut page, png_asset(&url)).is_some(),
                kept,
                "{url}"
            );
        }
    }

    #[test]
    fn an_asset_the_page_does_not_name_is_dropped() {
        let mut r = Redactor::new();
        let mut page = page_naming(&mut r, &["https://cdn.test/a.png"]);
        assert!(
            r.redact_replay_event(&mut page, png_asset("https://cdn.test/other.png"))
                .is_none()
        );
        // Before any snapshot, nothing is named.
        let mut empty = ReplayPage::new();
        assert!(
            r.redact_replay_event(&mut empty, png_asset("https://cdn.test/a.png"))
                .is_none()
        );
    }

    #[test]
    fn an_asset_whose_url_holds_a_secret_is_dropped() {
        // Two signed URLs that differ in the signature alone redact to the
        // same text: the report could not tell which image is which.
        let mut r = Redactor::new();
        let url = "https://cdn.test/a.png?X-Amz-Signature=SECRETSIG1";
        let mut page = page_naming(&mut r, &[url]);
        assert!(r.redact_replay_event(&mut page, png_asset(url)).is_none());
    }

    #[test]
    fn a_link_or_a_form_names_a_url_without_showing_it() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let snapshot = json!({"type": 2, "timestamp": 1, "data": {"node": {"type": 0, "id": 1, "childNodes": [
            {"type": 2, "id": 2, "tagName": "a", "attributes": {"href": "https://app.test/a.png"}, "childNodes": []},
            {"type": 2, "id": 3, "tagName": "form", "attributes": {"action": "https://app.test/b.png"}, "childNodes": []},
            {"type": 2, "id": 4, "tagName": "link", "attributes": {"rel": "preload", "href": "https://app.test/c.png"}, "childNodes": []},
            {"type": 2, "id": 5, "tagName": "video", "attributes": {"poster": "https://app.test/d.png", "src": "https://app.test/e.png"}, "childNodes": []},
            {"type": 2, "id": 6, "tagName": "div", "attributes": {"style": "background: image-set(\"https://app.test/f.png\" 1x); mask: url(https://app.test/g\\).png)"}, "childNodes": []}
        ]}}});
        r.redact_replay_event(&mut page, snapshot).unwrap();
        for (url, kept) in [
            ("https://app.test/a.png", false),
            ("https://app.test/b.png", false),
            ("https://app.test/c.png", false),
            ("https://app.test/d.png", true),
            ("https://app.test/e.png", false),
            ("https://app.test/f.png", true),
            // As the page reads it, its escape undone.
            ("https://app.test/g).png", true),
        ] {
            assert_eq!(
                r.redact_replay_event(&mut page, png_asset(url)).is_some(),
                kept,
                "{url}"
            );
        }
    }

    #[test]
    fn anything_but_a_known_image_or_font_is_dropped() {
        let mut r = Redactor::new();
        let url = "https://cdn.test/a";
        let mut page = page_naming(&mut r, &[url]);
        for bytes in [
            &b"<html><script>alert(1)</script>"[..],
            b"",
            b"\x89PN",
            b"console.log(1)",
        ] {
            let event = asset(url, json!({"type": "image/png", "data": STANDARD.encode(bytes)}));
            assert!(r.redact_replay_event(&mut page, event).is_none(), "{bytes:?}");
        }
        for data in [json!("not base64!"), json!(5), Value::Null] {
            let event = asset(url, json!({"type": "image/png", "data": data}));
            assert!(r.redact_replay_event(&mut page, event).is_none());
        }
        let big = vec![0u8; MAX_ASSET_BYTES + 1];
        let mut too_large = PNG.to_vec();
        too_large.extend(big);
        let event = asset(
            url,
            json!({"type": "image/png", "data": STANDARD.encode(&too_large)}),
        );
        assert!(r.redact_replay_event(&mut page, event).is_none());
        for scheme in [
            "javascript:alert(1)",
            "data:image/png;base64,AAAA",
            "file:///etc/passwd",
        ] {
            assert!(
                r.redact_replay_event(&mut page, png_asset(scheme)).is_none(),
                "{scheme}"
            );
        }
        let other_tag = json!({"type": 5, "timestamp": 2, "data": {"tag": "other", "payload": {"url": url}}});
        assert!(r.redact_replay_event(&mut page, other_tag).is_none());
    }

    #[test]
    fn known_formats_are_sniffed() {
        let cases: [(&[u8], Option<&str>); 12] = [
            (PNG, Some("image/png")),
            (b"\xff\xd8\xff\xe0", Some("image/jpeg")),
            (b"GIF89a..", Some("image/gif")),
            (b"RIFF\0\0\0\0WEBPVP8 ", Some("image/webp")),
            (b"\0\0\0\x20ftypavif", Some("image/avif")),
            (b"wOF2\0\x01", Some("font/woff2")),
            (b"wOFF\0\x01", Some("font/woff")),
            (b"\0\x01\0\0\0\x10", Some("font/ttf")),
            (b"OTTO\0\x10", Some("font/otf")),
            (
                b"<?xml version=\"1.0\"?>\n<!-- c -->\n<!DOCTYPE svg>\n<svg xmlns=\"x\"/>",
                Some(SVG),
            ),
            (b"<svgx/>", None),
            (b"<html><svg/></html>", None),
        ];
        for (bytes, mime) in cases {
            assert_eq!(sniff(bytes), mime, "{bytes:?}");
        }
    }

    #[test]
    fn an_svg_that_is_more_than_a_drawing_is_dropped() {
        let mut r = Redactor::new();
        let url = "https://app.test/icon.svg";
        let mut page = page_naming(&mut r, &[url]);
        for svg in [
            r#"<svg xmlns="http://www.w3.org/2000/svg"><text>api_key=SECRETKEY2</text></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><image href="https://cdn.test/p.png?token=SECRETTOK1"/></svg>"#,
        ] {
            let event = asset(url, json!({"type": SVG, "data": STANDARD.encode(svg)}));
            assert!(r.redact_replay_event(&mut page, event).is_none(), "{svg}");
        }
    }

    #[test]
    fn an_ordinary_svg_comes_through_as_it_was() {
        let mut r = Redactor::new();
        let url = "https://app.test/logo.svg";
        let mut page = page_naming(&mut r, &[url]);
        let svg = concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="24" height="24" viewBox="0 0 24 24">"#,
            r#"<defs><linearGradient id="paint0_linear_1234_5678" x1="0" y1="0" x2="24" y2="24" gradientUnits="userSpaceOnUse">"#,
            r##"<stop stop-color="#0B6E4F"/><stop offset="1" stop-color="#F2C14E"/></linearGradient></defs>"##,
            r#"<path fill-rule="evenodd" clip-rule="evenodd" d="M12 2l3 7h7l-5.5 4.5 2 7.5-6.5-4.5-6.5 4.5 2-7.5L2 9h7z" fill="url(#paint0_linear_1234_5678)"/>"#,
            r#"</svg>"#,
        );
        let event = asset(url, json!({"type": SVG, "data": STANDARD.encode(svg)}));
        let kept = r.redact_replay_event(&mut page, event).unwrap();
        let data = kept["data"]["payload"]["data"].as_str().unwrap();
        assert_eq!(String::from_utf8(STANDARD.decode(data).unwrap()).unwrap(), svg);
    }

    #[test]
    fn a_stylesheet_gets_the_css_pass_and_lets_its_fonts_through() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let snapshot = json!({"type": 2, "timestamp": 1, "data": {"node": {"type": 0, "id": 1, "childNodes": [
            {"type": 2, "id": 2, "tagName": "link", "attributes": {"rel": "stylesheet", "href": "https://fonts.test/css?family=A"}, "childNodes": []}
        ]}}});
        r.redact_replay_event(&mut page, snapshot).unwrap();
        let font = "https://fonts.test/a.woff2";
        assert!(
            r.redact_replay_event(
                &mut page,
                asset(
                    font,
                    json!({"type": "font/woff2", "data": STANDARD.encode(b"wOF2xxxx")})
                )
            )
            .is_none(),
            "no font before the stylesheet that names it"
        );
        let css = format!(
            "@font-face{{src:url(\"{font}\")}} .a{{background:url(https://cdn.test/b.png?token=SECRETTOK2)}}"
        );
        let kept = r
            .redact_replay_event(
                &mut page,
                asset(
                    "https://fonts.test/css?family=A",
                    json!({"type": "text/css", "text": css}),
                ),
            )
            .unwrap();
        let text = kept["data"]["payload"]["text"].as_str().unwrap();
        assert!(!text.contains("SECRETTOK2") && text.contains(font), "{text}");
        let kept = r
            .redact_replay_event(
                &mut page,
                asset(
                    font,
                    json!({"type": "font/woff2", "data": STANDARD.encode(b"wOF2xxxx")}),
                ),
            )
            .unwrap();
        assert_eq!(kept["data"]["payload"]["type"], "font/woff2");
        // A stylesheet's text is never larger than an asset.
        let huge = "a".repeat(MAX_ASSET_BYTES + 1);
        let event = asset(
            "https://fonts.test/css?family=A",
            json!({"type": "text/css", "text": huge}),
        );
        assert!(r.redact_replay_event(&mut page, event).is_none());
    }

    #[test]
    fn an_image_only_a_masked_element_shows_is_never_kept() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let snapshot = json!({"type": 2, "timestamp": 1, "data": {"node": {"type": 0, "id": 1, "childNodes": [
            {"type": 2, "id": 2, "tagName": "div", "attributes": {"data-stepcast-mask": ""}, "childNodes": [
                {"type": 2, "id": 3, "tagName": "img", "attributes": {"src": "https://app.test/secret.png", "srcset": "https://app.test/secret2.png 2x"}, "childNodes": []},
                {"type": 2, "id": 4, "tagName": "div", "attributes": {"style": "background:url(https://app.test/secret3.png)"}, "childNodes": []},
                {"type": 2, "id": 5, "tagName": "image", "isSVG": true, "attributes": {"href": "https://app.test/secret4.png"}, "childNodes": []}
            ]}
        ]}}});
        let kept = r.redact_replay_event(&mut page, snapshot).unwrap();
        let text = kept.to_string();
        assert!(!text.contains("secret"), "{text}");
        assert!(text.contains("url()"), "{text}");
        for n in ["", "2", "3", "4"] {
            let url = format!("https://app.test/secret{n}.png");
            assert!(
                r.redact_replay_event(&mut page, png_asset(&url)).is_none(),
                "{url}"
            );
        }
        // Nor one set later by a mutation.
        let mutation = json!({"type": 3, "timestamp": 3, "data": {"source": 0, "texts": [], "removes": [], "adds": [],
            "attributes": [{"id": 3, "attributes": {"src": "https://app.test/secret5.png", "style": {"background": "url(https://app.test/secret6.png)"}}}]}});
        let kept = r.redact_replay_event(&mut page, mutation).unwrap();
        assert!(!kept.to_string().contains("secret"), "{kept}");
        for n in ["5", "6"] {
            let url = format!("https://app.test/secret{n}.png");
            assert!(
                r.redact_replay_event(&mut page, png_asset(&url)).is_none(),
                "{url}"
            );
        }
    }

    #[test]
    fn ordinary_asset_urls_come_through_the_url_pass_unchanged() {
        // An asset is dropped when the URL pass changes its URL; these are
        // the shapes of ordinary image and font addresses, which must not.
        let mut r = Redactor::new();
        for url in [
            "https://cdn.test/a.png?w=100&h=50",
            "https://cdn.test/a.png?q=a+b",
            "https://cdn.test/a%20b.png",
            "https://cdn.test/img/%E2%9C%93.png",
            "https://cdn.test/_next/image?url=%2F_next%2Fstatic%2Fmedia%2Fhero.4f3a2b1c.jpg&w=1920&q=75",
            "https://images.test/photo-1500000000000-abcdef123456?ixlib=rb-4.0.3&auto=format&fit=crop&w=800&q=80",
            "https://cdn.test/avatars/u/12345678/abcdef0123456789abcdef0123456789.png",
            "https://cdn.test/static/js/main.3f9c2a1b.chunk.png",
            "https://fonts.gstatic.com/s/inter/v13/UcCO3FwrK3iLTeHuS_fvQtMwCp50KnMw2boKoduKmMEVuLyfAZ9hiA.woff2",
            "https://cdn.test/a.png?cb=1735148000000",
            "https://cdn.test/a.png?id=550e8400-e29b-41d4-a716-446655440000",
        ] {
            assert!(
                r.url_changed(url).is_none_or(|changed| changed == url),
                "{url} -> {:?}",
                r.url_changed(url)
            );
        }
    }

    #[test]
    fn another_origins_stylesheet_loses_its_comments_and_its_content_secrets() {
        let mut r = Redactor::new();
        let sk = "sk_live_51HxyzABCDEF0123456789abcd";
        let css = format!(
            "/* {sk} api_key=SECRETC1 */.a{{content:\"api_key=SECRETC2\"}} .b::after {{ content: 'x {sk}' }} .c{{content:\"/* kept */\"}} .sm\\:flex{{display:flex}} .w-\\[calc\\(100\\%-2rem\\)\\]{{width:1px}} .\\31 0{{a:b}} .i::before{{content:\"\\f101\"}} /* unterminated {sk}"
        );
        let out = r.stylesheet_asset(&css).unwrap();
        for secret in ["SECRETC1", "SECRETC2", "sk_live_51"] {
            assert!(!out.contains(secret), "{out}");
        }
        for kept in [
            ".sm\\:flex{display:flex}",
            "\\[calc\\(100\\%-2rem\\)\\]",
            ".\\31 0{a:b}",
            "\\f101",
            "content:\"/* kept */\"",
        ] {
            assert!(out.contains(kept), "{kept} in {out}");
        }
        // An escape that stands for a letter could spell `url(`: dropped.
        for escaped in [
            ".a{background:\\75 rl(https://x.test/?token=SECRETESC1)}",
            ".a{background:u\\rl(x)}",
        ] {
            assert_eq!(r.stylesheet_asset(escaped), None, "{escaped}");
        }
    }
}
