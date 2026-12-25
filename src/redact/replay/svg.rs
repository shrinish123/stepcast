//! An SVG asset's text, redacted part by part, fail closed: an SVG is a
//! document of its own, with text, URLs, styles and attributes, and the
//! passes the page's DOM gets apply to each of them.
//!
//! - Text (between tags, and inside CDATA sections) gets the text pass, its
//!   character references read first (`api&#95;key=…` is `api_key=…`);
//!   inside a `<style>` it gets the CSS pass.
//! - Comments are dropped, and so is every processing instruction but the
//!   leading `<?xml …?>` declaration (an `<?xml-stylesheet href=…?>` names a
//!   URL); a doctype gets the text pass (its entities can hold text).
//! - What a `<foreignObject>` holds is HTML (fields, text) and is dropped;
//!   the element stays, empty.
//! - Attributes: `href` and `src` get the URL pass; `style`, and any value
//!   with a `url(…)`, the CSS pass; `value` is masked; a fragment (`#id`) is
//!   kept; geometry (path data, coordinates, transforms) is kept only if it
//!   reads as geometry (numbers, path commands, units), else it is text;
//!   every other attribute goes through the key rules by its name, without
//!   `data-`, then the text pass, as the page's attributes do.
//! - URLs an SVG names let no asset through: they are not the page's.

use super::Redactor;
use crate::redact::MASK;
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

/// One part of an SVG document that is not text: a comment, a CDATA section
/// (group 1 is what it holds), a processing instruction, a doctype (with its
/// internal subset), or a tag, whose quoted attribute values may hold `>`.
static SVG_PART: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?s)<!--.*?-->|<!\[CDATA\[(.*?)\]\]>|<\?.*?\?>|(?i:<!DOCTYPE)(?:[^\[>]|\[.*?\])*>|<(?:[^>"']|"[^"]*"|'[^']*')*>"#,
    )
    .expect("SVG part pattern is valid")
});

/// An attribute in an SVG tag; group 1 is its name, group 2 or 3 its value.
static SVG_ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"([A-Za-z_:][\w:.-]*)\s*=\s*(?:"([^"]*)"|'([^']*)')"#)
        .expect("SVG attribute pattern is valid")
});

/// A tag's name, after `<` or `</`.
static TAG_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^</?\s*([A-Za-z_:][\w:.-]*)").expect("tag name pattern is valid"));

/// A same-document reference (`#gradient-1`), which names nothing outside.
static FRAGMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^#[A-Za-z0-9_-]+$").expect("fragment pattern is valid"));

/// The words geometry can hold: transform functions, units, aspect ratios.
static GEOMETRY_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)matrix|translate|scale|rotate|skewx|skewy|px|em|ex|pt|pc|cm|mm|in|deg|grad|rad|turn|ms|none|meet|slice|x(?:min|mid|max)y(?:min|mid|max)",
    )
    .expect("geometry words pattern is valid")
});

/// What is left of geometry once its words are gone: numbers, separators and
/// path commands.
static GEOMETRY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[\d\s.,+\-eE%()MmLlHhVvCcSsQqTtAaZz]*$").expect("geometry pattern is valid")
});

/// One length or number, with its unit (`12`, `-1.5e-3`, `24px`, `50%`).
static LENGTH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*[+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?(?:px|em|ex|pt|pc|cm|mm|in|%)?\s*$")
        .expect("length pattern is valid")
});

/// SVG attributes that hold one length or number each.
const SVG_LENGTHS: [&str; 22] = [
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
    "width",
    "height",
    "offset",
    "stroke-width",
    "stroke-dashoffset",
    "opacity",
    "fill-opacity",
    "stroke-opacity",
    "font-size",
];

/// SVG attributes that hold geometry, kept as they are when they read as it.
const SVG_GEOMETRY: [&str; 36] = [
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

/// Whether `value` reads as geometry.
fn is_geometry(value: &str) -> bool {
    GEOMETRY.is_match(&GEOMETRY_WORDS.replace_all(value, " "))
}

/// Text with its character references read (`&#95;`, `&#x5F;`, `&amp;`);
/// a named entity other than XML's own is left as it is.
fn decode(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let Some(end) = rest[..rest.len().min(12)].find(';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let name = &rest[1..end];
        let decoded = match name {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => name
                .strip_prefix("#x")
                .or_else(|| name.strip_prefix("#X"))
                .map(|hex| u32::from_str_radix(hex, 16))
                .or_else(|| name.strip_prefix('#').map(str::parse::<u32>))
                .and_then(Result::ok)
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Text written back for XML, in text or in an attribute quoted with `quote`.
fn encode(text: &str, quote: Option<char>) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if quote == Some('"') => out.push_str("&quot;"),
            '\'' if quote == Some('\'') => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

impl Redactor {
    /// An SVG document's text, redacted by what each part of it is (see the
    /// [module docs](self)). The URLs it names let no asset through.
    pub(super) fn redact_svg(&mut self, svg: &str) -> String {
        self.counting(false, |r| r.svg_parts(svg))
    }

    fn svg_parts(&mut self, svg: &str) -> String {
        let mut out = String::with_capacity(svg.len());
        let mut last = 0;
        let mut in_style = false;
        // How deep inside <foreignObject> elements, whose content goes.
        let mut foreign = 0usize;
        for part in SVG_PART.captures_iter(svg) {
            let whole = part.get(0).expect("group 0");
            let text = &svg[last..whole.start()];
            last = whole.end();
            if foreign == 0 {
                out.push_str(&self.svg_text(text, in_style));
            }
            let raw = whole.as_str();
            if raw.starts_with("<!--") {
                // A comment is no part of what the image shows.
            } else if let Some(inside) = part.get(1) {
                if foreign == 0 {
                    let redacted = self.svg_text(inside.as_str(), in_style).replace("]]>", "]]&gt;");
                    out.push_str("<![CDATA[");
                    out.push_str(&redacted);
                    out.push_str("]]>");
                }
            } else if raw.starts_with("<?") {
                // Only the XML declaration, at the very start, stays.
                let leading = svg[..whole.start()]
                    .trim_start_matches('\u{feff}')
                    .trim()
                    .is_empty();
                let declaration = raw
                    .get(..6)
                    .is_some_and(|start| start == "<?xml " || start == "<?xml?");
                if leading && declaration && foreign == 0 {
                    out.push_str(raw);
                }
            } else if raw.starts_with("<!") {
                if foreign == 0 {
                    out.push_str(&self.redact_text(raw));
                }
            } else {
                let name = TAG_NAME
                    .captures(raw)
                    .map(|caps| caps[1].to_ascii_lowercase())
                    .unwrap_or_default();
                let local = name.rsplit(':').next().unwrap_or(&name).to_string();
                let closing = raw.starts_with("</");
                let empty = raw.ends_with("/>");
                if local == "foreignobject" {
                    if closing {
                        foreign = foreign.saturating_sub(1);
                        if foreign == 0 {
                            out.push_str(raw);
                        }
                    } else {
                        if foreign == 0 {
                            out.push_str(&self.svg_tag(raw));
                        }
                        if !empty {
                            foreign += 1;
                        }
                    }
                    continue;
                }
                if foreign > 0 {
                    continue;
                }
                if local == "style" {
                    in_style = !closing && !empty;
                }
                if closing {
                    out.push_str(raw);
                } else {
                    out.push_str(&self.svg_tag(raw));
                }
            }
        }
        if foreign == 0 {
            out.push_str(&self.svg_text(&svg[last..], in_style));
        }
        out
    }

    /// Text between tags: the CSS pass inside a `<style>`, else the text pass.
    fn svg_text(&mut self, text: &str, in_style: bool) -> String {
        if text.trim().is_empty() {
            return text.to_string();
        }
        let decoded = decode(text);
        let redacted = if in_style {
            self.redact_css(&decoded)
        } else {
            self.redact_text(&decoded)
        };
        encode(&redacted, None)
    }

    /// A start tag, its attributes redacted.
    fn svg_tag(&mut self, raw: &str) -> String {
        SVG_ATTRIBUTE
            .replace_all(raw, |caps: &regex::Captures| {
                let name = &caps[1];
                let (value, quote) = match (caps.get(2), caps.get(3)) {
                    (Some(value), _) => (value.as_str(), '"'),
                    (_, Some(value)) => (value.as_str(), '\''),
                    _ => return caps[0].to_string(),
                };
                let redacted = self.svg_attribute(name, &decode(value));
                format!("{name}={quote}{}{quote}", encode(&redacted, Some(quote)))
            })
            .into_owned()
    }

    /// One attribute's value, already decoded, by its name.
    fn svg_attribute(&mut self, name: &str, value: &str) -> String {
        let lower = name.to_ascii_lowercase();
        let local = lower.rsplit(':').next().unwrap_or(&lower);
        if value.is_empty() || FRAGMENT.is_match(value) {
            value.to_string()
        } else if local == "value" {
            MASK.to_string()
        } else if SVG_LENGTHS.contains(&local) {
            // One number, or text (a card number is no width).
            if LENGTH.is_match(value) {
                value.to_string()
            } else {
                self.redact_text(value)
            }
        } else if SVG_GEOMETRY.contains(&local) && is_geometry(value) {
            value.to_string()
        } else if matches!(local, "href" | "src") {
            self.redact_url(value)
        } else if local == "style" || value.to_ascii_lowercase().contains("url(") {
            self.redact_css(value)
        } else {
            // As the page's attributes: `data-api-key` is read as `api-key`.
            let key = local.strip_prefix("data-").unwrap_or(local);
            let mut field = Value::String(value.to_string());
            self.redact_field(key, &mut field);
            match field {
                Value::String(text) => text,
                _ => MASK.to_string(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redact(svg: &str) -> String {
        Redactor::new().redact_svg(svg)
    }

    #[test]
    fn no_planted_secret_survives_in_any_part_of_an_svg() {
        let cases: [(&str, &str, &[&str]); 17] = [
            (
                "cdata-style",
                r#"<svg xmlns="http://www.w3.org/2000/svg"><style><![CDATA[.a{fill:url(https://x.test/p.png?token=SECRETTOK9)}]]></style></svg>"#,
                &["SECRETTOK9"],
            ),
            (
                "cdata-text",
                r#"<svg xmlns="http://www.w3.org/2000/svg"><text><![CDATA[key sk_live_51HxyzABCDEF0123456789abcd api_key=SECRETKEY8]]></text></svg>"#,
                &["sk_live_51", "SECRETKEY8"],
            ),
            (
                "hash-attr",
                r##"<svg xmlns="http://www.w3.org/2000/svg"><g aria-label="#order sk_live_51HxyzABCDEF0123456789abcd api_key=SECRETKEY7 jane.doe@example.com"><title>t</title></g></svg>"##,
                &["sk_live_51", "SECRETKEY7"],
            ),
            (
                "geometry-text",
                r#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="sk_live_51HxyzABCDEF0123456789abcd" x="api_key=SECRETKEY6" height="4111 1111 1111 1111"/></svg>"#,
                &["sk_live_51", "SECRETKEY6", "4111 1111 1111 1111"],
            ),
            (
                "animate-values",
                r#"<svg xmlns="http://www.w3.org/2000/svg"><image><animate attributeName="href" values="https://x.test/a.png?token=SECRETTOK5"/></image></svg>"#,
                &["SECRETTOK5"],
            ),
            (
                "ns-geometry",
                r#"<svg xmlns="http://www.w3.org/2000/svg"><g foo:d="api_key=SECRETKEY4"/></svg>"#,
                &["SECRETKEY4"],
            ),
            (
                "data-key",
                r#"<svg xmlns="http://www.w3.org/2000/svg"><g data-api-key="Zq8LmN3pQr7Tx2Vw" data-token="opaqueTokenValue123" data-password="hunter2hunter2"/></svg>"#,
                &["Zq8LmN3pQr7Tx2Vw", "opaqueTokenValue123", "hunter2hunter2"],
            ),
            (
                "amp-query",
                r#"<svg xmlns="http://www.w3.org/2000/svg"><image href="https://x.test/p.png?a=1&amp;token=SECRETTOK3" width="1" height="1"/></svg>"#,
                &["SECRETTOK3"],
            ),
            (
                "fill-url",
                r#"<svg xmlns="http://www.w3.org/2000/svg"><rect fill="url(https://x.test/p.png?token=SECRETTOK2)" width="1" height="1"/></svg>"#,
                &["SECRETTOK2"],
            ),
            (
                "title-desc",
                r#"<svg xmlns="http://www.w3.org/2000/svg"><title>api_key=SECRETKEY3</title><desc>sk_live_51HxyzABCDEF0123456789abcd</desc></svg>"#,
                &["SECRETKEY3", "sk_live_51"],
            ),
            (
                "foreign-object",
                r#"<svg xmlns="http://www.w3.org/2000/svg"><foreignObject width="10" height="10"><div xmlns="http://www.w3.org/1999/xhtml"><input type="password" value="hunter2secret"/><span>sk_live_51HxyzABCDEF0123456789abcd</span></div></foreignObject></svg>"#,
                &["hunter2secret", "sk_live_51"],
            ),
            (
                "pi",
                r#"<?xml-stylesheet href="https://x.test/s.css?token=SECRETPI1"?><svg xmlns="http://www.w3.org/2000/svg"/>"#,
                &["SECRETPI1"],
            ),
            (
                "doctype-entity",
                r#"<!DOCTYPE svg [<!ENTITY s "sk_live_51HxyzABCDEF0123456789abcd api_key=SECRETENT1">]><svg xmlns="http://www.w3.org/2000/svg"><text>&s;</text></svg>"#,
                &["sk_live_51", "SECRETENT1"],
            ),
            (
                "gt-in-attr",
                r#"<svg xmlns="http://www.w3.org/2000/svg"><g aria-label="a>b api_key=SECRETGT1 sk_live_51HxyzABCDEF0123456789abcd"/></svg>"#,
                &["SECRETGT1", "sk_live_51"],
            ),
            (
                "entity-text",
                r#"<svg xmlns="http://www.w3.org/2000/svg"><text>sk&#95;live&#95;51HxyzABCDEF0123456789abcd api&#95;key=SECRETENT2</text></svg>"#,
                &["SECRETENT2", "sk_live_51"],
            ),
            (
                "style-in-svg",
                r#"<svg xmlns="http://www.w3.org/2000/svg"><style>.a{fill:url(https://x.test/p.png?token=SECRETCSS1)}</style></svg>"#,
                &["SECRETCSS1"],
            ),
            (
                "comment-gt",
                r#"<svg xmlns="http://www.w3.org/2000/svg"><!-- a>b api_key=SECRETCOM1 --></svg>"#,
                &["SECRETCOM1"],
            ),
        ];
        // Plain personal text (an e-mail address) is kept, as in the page's
        // own attributes: the passes catch secrets by name and shape.
        for (name, svg, secrets) in cases {
            let out = redact(svg);
            for secret in secrets {
                assert!(!out.contains(secret), "{name}: {secret} survived\n{out}");
            }
            assert!(out.contains("<svg"), "{name}: {out}");
        }
    }

    #[test]
    fn an_ordinary_svg_keeps_its_shapes_references_and_data_images() {
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgYGD4DwABBAEAwS2OUAAAAABJRU5ErkJggg==";
        let svg = format!(
            concat!(
                r#"<?xml version="1.0" encoding="UTF-8"?>"#,
                r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" width="24px" height="24px" preserveAspectRatio="xMidYMid meet">"#,
                r##"<defs><linearGradient id="g-1" gradientTransform="rotate(45 0.5 0.5) translate(1,2) scale(1.5e-1)"><stop offset="50%" stop-color="#F2C14E"/></linearGradient></defs>"##,
                r#"<path d="M12 2l3 7h7l-5.5 4.5 2 7.5-6.5-4.5-6.5 4.5 2-7.5L2 9h7z" fill="url(#g-1)"/>"#,
                r##"<use href="#icon-star"/><image href="data:image/png;base64,{}" width="1" height="1"/>"##,
                r#"<text x="40" y="27">Acme &amp; Co</text></svg>"#,
            ),
            png
        );
        assert_eq!(redact(&svg), svg);
    }

    #[test]
    fn only_the_xml_declaration_stays_and_foreign_objects_are_emptied() {
        let out = redact(
            r#"<?xml version="1.0"?><?xml-stylesheet href="a.css"?><svg xmlns="http://www.w3.org/2000/svg"><foreignObject width="1" height="1"><p>hello</p></foreignObject><text>after</text></svg>"#,
        );
        assert_eq!(
            out,
            r#"<?xml version="1.0"?><svg xmlns="http://www.w3.org/2000/svg"><foreignObject width="1" height="1"></foreignObject><text>after</text></svg>"#
        );
    }

    #[test]
    fn the_urls_an_svg_names_let_no_asset_through() {
        let mut r = Redactor::new();
        r.redact_svg(r#"<svg xmlns="http://www.w3.org/2000/svg"><style>.a{fill:url(https://x.test/a.png)}</style><image href="https://x.test/b.png"/></svg>"#);
        assert!(r.replay_urls.is_empty(), "{:?}", r.replay_urls);
    }
}
