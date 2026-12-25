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
//!   [`MAX_ASSET_BYTES`]. An SVG is text: its text gets the text pass, as
//!   the page's text does, its URLs the URL pass, its styles the CSS pass,
//!   and its other attributes the text pass, but its geometry (path data,
//!   coordinates, sizes), which is numbers; one that is no longer an SVG
//!   after it is dropped. A stylesheet gets the CSS pass;
//! - nothing else of the event is kept.
//!
//! Images and fonts are binary and are kept as they are: like the step
//! screenshots, they are what the page showed.

use super::{Redactor, ReplayPage};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::LazyLock;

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
            kept.insert("text".into(), self.redact_css(text).into());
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
                Some(mime) => (mime, encoded.to_string()),
                None => {
                    let bytes = STANDARD.decode(encoded).ok()?;
                    if !is_svg(&bytes) {
                        return None;
                    }
                    let text = self.redact_svg(std::str::from_utf8(&bytes).ok()?);
                    if !is_svg(text.as_bytes()) {
                        return None;
                    }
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

const SVG: &str = "image/svg+xml";

/// A tag (or comment, declaration) in an SVG document.
static SVG_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]*>").expect("SVG tag pattern is valid"));
/// An attribute in an SVG tag; group 1 is its name, group 2 or 3 its value.
static SVG_ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"([A-Za-z_:][\w:.-]*)\s*=\s*(?:"([^"]*)"|'([^']*)')"#)
        .expect("SVG attribute pattern is valid")
});

/// SVG attributes that hold geometry, numbers and path commands, which no
/// pass reads right (a path's run of numbers is no card number).
const SVG_GEOMETRY: [&str; 37] = [
    "d",
    "points",
    "transform",
    "viewbox",
    "x",
    "y",
    "x1",
    "x2",
    "y1",
    "y2",
    "cx",
    "cy",
    "r",
    "rx",
    "ry",
    "fx",
    "fy",
    "dx",
    "dy",
    "width",
    "height",
    "offset",
    "rotate",
    "path",
    "values",
    "keytimes",
    "keysplines",
    "stroke-dasharray",
    "stroke-dashoffset",
    "stroke-width",
    "opacity",
    "fill-opacity",
    "stroke-opacity",
    "font-size",
    "gradienttransform",
    "patterntransform",
    "preserveaspectratio",
];

impl Redactor {
    /// An SVG document's text, redacted by what each part of it is.
    fn redact_svg(&mut self, svg: &str) -> String {
        let mut out = String::with_capacity(svg.len());
        let mut last = 0;
        let mut in_style = false;
        for tag in SVG_TAG.find_iter(svg) {
            let text = &svg[last..tag.start()];
            if in_style {
                out.push_str(&self.redact_css(text));
            } else if text.trim().is_empty() {
                out.push_str(text);
            } else {
                out.push_str(&self.redact_text(text));
            }
            let raw = tag.as_str();
            let lower = raw.to_ascii_lowercase();
            if lower.starts_with("</style") {
                in_style = false;
            } else if lower.starts_with("<style") && !lower.ends_with("/>") {
                in_style = true;
            }
            if raw.starts_with("<!--") {
                // A comment is no part of what the image shows.
                out.push_str("<!---->");
            } else if raw.starts_with("<?") || raw.starts_with("<!") {
                out.push_str(raw);
            } else {
                let tag = SVG_ATTRIBUTE.replace_all(raw, |caps: &regex::Captures| {
                    let name = &caps[1];
                    let (value, quote) = match (caps.get(2), caps.get(3)) {
                        (Some(value), _) => (value.as_str(), '"'),
                        (_, Some(value)) => (value.as_str(), '\''),
                        _ => return caps[0].to_string(),
                    };
                    let lower = name.to_ascii_lowercase();
                    let local = lower.rsplit(':').next().unwrap_or(&lower);
                    let redacted =
                        if SVG_GEOMETRY.contains(&local) || value.is_empty() || value.starts_with('#') {
                            value.to_string()
                        } else if matches!(local, "href" | "src") {
                            self.redact_url(value)
                        } else if local == "style" {
                            self.redact_css(value)
                        } else {
                            self.redact_text(value)
                        };
                    format!("{name}={quote}{redacted}{quote}")
                });
                out.push_str(&tag);
            }
            last = tag.end();
        }
        let tail = &svg[last..];
        if tail.trim().is_empty() {
            out.push_str(tail);
        } else {
            out.push_str(&self.redact_text(tail));
        }
        out
    }
}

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
fn sniff_binary(bytes: &[u8]) -> Option<&'static str> {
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

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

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
    fn an_svg_gets_the_text_pass() {
        let mut r = Redactor::new();
        let url = "https://app.test/icon.svg";
        let mut page = page_naming(&mut r, &[url]);
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg"><image href="https://cdn.test/p.png?token=SECRETTOK1"/><text>sk_live_51HxyzABCDEF0123456789abcd api_key=SECRETKEY2</text></svg>"#;
        let event = asset(url, json!({"type": SVG, "data": STANDARD.encode(svg)}));
        let kept = r.redact_replay_event(&mut page, event).unwrap();
        let text = String::from_utf8(
            STANDARD
                .decode(kept["data"]["payload"]["data"].as_str().unwrap())
                .unwrap(),
        )
        .unwrap();
        for secret in ["SECRETTOK1", "sk_live_51", "SECRETKEY2"] {
            assert!(!text.contains(secret), "{text}");
        }
        assert!(text.starts_with("<svg"), "{text}");
        assert_eq!(kept["data"]["payload"]["type"], SVG);
        // The URLs inside it let no asset through.
        assert!(
            r.redact_replay_event(&mut page, png_asset("https://cdn.test/p.png?token=[redacted]"))
                .is_none()
        );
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
            r#"<text x="40" y="27" font-family="sans-serif" font-size="18">Acme Projects</text></svg>"#,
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
}
