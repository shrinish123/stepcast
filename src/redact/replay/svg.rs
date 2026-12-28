//! An SVG asset, kept only if it is a plain drawing: a strict allowlist,
//! fail closed. SVG is a document of its own (text, styles, scripts, nested
//! documents in data: URLs, entities), and redacting it part by part left
//! ways around every pass, so it is not redacted at all: an SVG is embedded
//! only if it holds nothing a pass would have to read, and is written out
//! again from what was parsed, not copied.
//!
//! What is kept: the elements of [`ELEMENTS`] (shapes, groups, gradients,
//! clip paths, masks, patterns, `<use>` and `<image>`); geometry and
//! presentation attributes whose values parse as numbers, lengths, path
//! data, transforms, colours, keywords or `url(#id)`; `id` and `class`
//! values of plain names the text pass leaves as they are; the SVG and XLink
//! namespaces; `href` to a same-document `#id`, or on `<image>` a base64
//! `data:` PNG, JPEG, GIF or WebP whose bytes are one; a `style` attribute of
//! such declarations; whitespace between elements; an `<?xml?>` declaration,
//! written out as the canonical one. Comments and `data-*` attributes are
//! left out of what is written (a Font Awesome licence comment, Heroicons'
//! `data-slot`), as they show nothing.
//!
//! Text is kept in `<text>` and its `<tspan>`s, and only there: the text
//! of each `<text>` is read whole, as it shows, by the text pass
//! ([`Redactor::redact_text`]), and written out redacted. If that masks
//! anything and the text is in pieces (around `<tspan>`s or comments), it
//! is all written into the first piece and the others are emptied, so no
//! token split across them shows. Its characters may be XML's five
//! references, but no other reference and no CDATA section.
//!
//! `<title>` and `<desc>` are left out too, with their text. Numbers are
//! kept as the drawing they are, whatever their digits (`x="0.4111…"`, a
//! `viewBox` of four spaced numbers), but for a number of 13 or more integer
//! digits.
//!
//! Anything else drops the asset, and the replay shows an empty box, as for
//! any asset that did not come: text (any non-blank character between
//! tags) outside a `<text>`, `<style>`, `<script>`, `<title>`, `<foreignObject>` or
//! any element not listed, an attribute not listed (event handlers, unknown
//! names, other case), a value that does not parse, a number of 13 or more
//! integer digits (a card number is no coordinate), a CDATA section, a
//! processing instruction other than the declaration, a doctype, a
//! character or entity reference other than XML's five, a duplicate
//! attribute, an unquoted value, or anything left unterminated.
//!
//! The scanner reads the text once, from left to right: its time is linear
//! in the asset's size whatever it holds.

use super::{Redactor, ReplayPage};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// The elements an SVG asset may hold.
const ELEMENTS: [&str; 21] = [
    "svg",
    "g",
    "path",
    "rect",
    "circle",
    "ellipse",
    "line",
    "polyline",
    "polygon",
    "defs",
    "use",
    "symbol",
    "clipPath",
    "mask",
    "linearGradient",
    "radialGradient",
    "stop",
    "pattern",
    "image",
    "text",
    "tspan",
];

/// How deep elements may nest.
const MAX_DEPTH: usize = 256;

/// The most attributes one tag may have; a drawing's have a handful.
const MAX_ATTRIBUTES: usize = 64;

/// The most integer digits a number may have.
const MAX_INTEGER_DIGITS: usize = 12;

const SVG_NS: &str = "http://www.w3.org/2000/svg";
const XLINK_NS: &str = "http://www.w3.org/1999/xlink";
const XML_DECLARATION: &str = r#"<?xml version="1.0" encoding="UTF-8"?>"#;

/// CSS's named colours, and the keywords a paint can be.
const COLOURS: [&str; 152] = [
    "none",
    "currentcolor",
    "transparent",
    "inherit",
    "aliceblue",
    "antiquewhite",
    "aqua",
    "aquamarine",
    "azure",
    "beige",
    "bisque",
    "black",
    "blanchedalmond",
    "blue",
    "blueviolet",
    "brown",
    "burlywood",
    "cadetblue",
    "chartreuse",
    "chocolate",
    "coral",
    "cornflowerblue",
    "cornsilk",
    "crimson",
    "cyan",
    "darkblue",
    "darkcyan",
    "darkgoldenrod",
    "darkgray",
    "darkgreen",
    "darkgrey",
    "darkkhaki",
    "darkmagenta",
    "darkolivegreen",
    "darkorange",
    "darkorchid",
    "darkred",
    "darksalmon",
    "darkseagreen",
    "darkslateblue",
    "darkslategray",
    "darkslategrey",
    "darkturquoise",
    "darkviolet",
    "deeppink",
    "deepskyblue",
    "dimgray",
    "dimgrey",
    "dodgerblue",
    "firebrick",
    "floralwhite",
    "forestgreen",
    "fuchsia",
    "gainsboro",
    "ghostwhite",
    "gold",
    "goldenrod",
    "gray",
    "green",
    "greenyellow",
    "grey",
    "honeydew",
    "hotpink",
    "indianred",
    "indigo",
    "ivory",
    "khaki",
    "lavender",
    "lavenderblush",
    "lawngreen",
    "lemonchiffon",
    "lightblue",
    "lightcoral",
    "lightcyan",
    "lightgoldenrodyellow",
    "lightgray",
    "lightgreen",
    "lightgrey",
    "lightpink",
    "lightsalmon",
    "lightseagreen",
    "lightskyblue",
    "lightslategray",
    "lightslategrey",
    "lightsteelblue",
    "lightyellow",
    "lime",
    "limegreen",
    "linen",
    "magenta",
    "maroon",
    "mediumaquamarine",
    "mediumblue",
    "mediumorchid",
    "mediumpurple",
    "mediumseagreen",
    "mediumslateblue",
    "mediumspringgreen",
    "mediumturquoise",
    "mediumvioletred",
    "midnightblue",
    "mintcream",
    "mistyrose",
    "moccasin",
    "navajowhite",
    "navy",
    "oldlace",
    "olive",
    "olivedrab",
    "orange",
    "orangered",
    "orchid",
    "palegoldenrod",
    "palegreen",
    "paleturquoise",
    "palevioletred",
    "papayawhip",
    "peachpuff",
    "peru",
    "pink",
    "plum",
    "powderblue",
    "purple",
    "rebeccapurple",
    "red",
    "rosybrown",
    "royalblue",
    "saddlebrown",
    "salmon",
    "sandybrown",
    "seagreen",
    "seashell",
    "sienna",
    "silver",
    "skyblue",
    "slateblue",
    "slategray",
    "slategrey",
    "snow",
    "springgreen",
    "steelblue",
    "tan",
    "teal",
    "thistle",
    "tomato",
    "turquoise",
    "violet",
    "wheat",
    "white",
    "whitesmoke",
    "yellow",
    "yellowgreen",
];

/// What an attribute (or a `style` declaration) may hold.
#[derive(Clone, Copy)]
enum Kind {
    /// One number, or a length with its unit.
    Length,
    /// Numbers, separated by spaces or commas.
    Numbers,
    /// Exactly four numbers.
    ViewBox,
    Path,
    Transform,
    /// A colour, a paint keyword, or `url(#id)` with a colour after it.
    Paint,
    /// `url(#id)` or `none`.
    Reference,
    /// One of these words.
    Keyword(&'static [&'static str]),
    /// A plain name (or names) the text pass leaves as it is.
    Name,
    /// Font family names, quoted or not, apart by commas, that the text
    /// pass leaves as they are.
    Families,
    /// `#id` the text pass leaves as it is; on `<image>` also a binary data: image.
    Href,
    Style,
    /// Exactly this.
    Exactly(&'static str),
}

const UNITS: &[&str] = &["userSpaceOnUse", "objectBoundingBox"];
const RULES: &[&str] = &["nonzero", "evenodd", "inherit"];

/// What each attribute may hold; one not here drops the asset.
fn attribute_kind(name: &str) -> Option<Kind> {
    use Kind::*;
    Some(match name {
        "width" | "height" | "x" | "y" | "x1" | "x2" | "y1" | "y2" | "cx" | "cy" | "r" | "rx" | "ry"
        | "fx" | "fy" | "fr" | "offset" | "stroke-width" | "stroke-miterlimit" | "stroke-dashoffset"
        | "opacity" | "fill-opacity" | "stroke-opacity" | "stop-opacity" | "pathLength" | "refX" | "refY" => {
            Length
        }
        "points" | "stroke-dasharray" | "dx" | "dy" | "rotate" => Numbers,
        "font-size" | "letter-spacing" | "word-spacing" | "textLength" => Length,
        "font-family" => Families,
        "font-weight" => Keyword(&[
            "normal", "bold", "bolder", "lighter", "100", "200", "300", "400", "500", "600", "700", "800",
            "900", "inherit",
        ]),
        "font-style" => Keyword(&["normal", "italic", "oblique", "inherit"]),
        "text-anchor" => Keyword(&["start", "middle", "end", "inherit"]),
        "dominant-baseline" | "alignment-baseline" => Keyword(&[
            "auto",
            "baseline",
            "middle",
            "central",
            "hanging",
            "alphabetic",
            "ideographic",
            "mathematical",
            "text-top",
            "text-bottom",
            "text-before-edge",
            "text-after-edge",
            "inherit",
        ]),
        "lengthAdjust" => Keyword(&["spacing", "spacingAndGlyphs"]),
        "xml:space" => Keyword(&["default", "preserve"]),
        "viewBox" => ViewBox,
        "d" => Path,
        "transform" | "gradientTransform" | "patternTransform" => Transform,
        "fill" | "stroke" | "stop-color" | "color" => Paint,
        "clip-path" | "mask" => Reference,
        "fill-rule" | "clip-rule" => Keyword(RULES),
        "stroke-linecap" => Keyword(&["butt", "round", "square", "inherit"]),
        "stroke-linejoin" => Keyword(&["miter", "round", "bevel", "miter-clip", "arcs", "inherit"]),
        "gradientUnits"
        | "patternUnits"
        | "patternContentUnits"
        | "maskUnits"
        | "maskContentUnits"
        | "clipPathUnits" => Keyword(UNITS),
        "spreadMethod" => Keyword(&["pad", "reflect", "repeat"]),
        "visibility" => Keyword(&["visible", "hidden", "collapse", "inherit"]),
        "display" => Keyword(&["none", "inline", "block", "inherit"]),
        "overflow" => Keyword(&["visible", "hidden", "auto", "scroll", "inherit"]),
        "shape-rendering" => Keyword(&[
            "auto",
            "optimizeSpeed",
            "crispEdges",
            "geometricPrecision",
            "inherit",
        ]),
        "vector-effect" => Keyword(&["none", "non-scaling-stroke"]),
        "preserveAspectRatio" => Keyword(&[
            "none", "xMinYMin", "xMidYMin", "xMaxYMin", "xMinYMid", "xMidYMid", "xMaxYMid", "xMinYMax",
            "xMidYMax", "xMaxYMax", "meet", "slice",
        ]),
        "aria-hidden" | "focusable" => Keyword(&["true", "false"]),
        "role" => Keyword(&["img", "presentation", "none"]),
        "version" => Keyword(&["1.0", "1.1"]),
        "id" | "class" => Name,
        "href" | "xlink:href" => Href,
        "style" => Style,
        "xmlns" => Exactly(SVG_NS),
        "xmlns:xlink" => Exactly(XLINK_NS),
        _ => return None,
    })
}

/// One parsed attribute, its value decoded.
struct Attribute<'a> {
    name: &'a str,
    value: String,
}

/// Reads an SVG document from left to right.
struct Scanner<'a> {
    text: &'a str,
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Scanner<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            bytes: text.as_bytes(),
            at: 0,
        }
    }

    fn rest(&self) -> &'a str {
        &self.text[self.at..]
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn eat(&mut self, prefix: &str) -> bool {
        if self.rest().starts_with(prefix) {
            self.at += prefix.len();
            true
        } else {
            false
        }
    }

    /// Skips XML whitespace and returns it.
    fn whitespace(&mut self) -> &'a str {
        let start = self.at;
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
        &self.text[start..self.at]
    }

    /// A name: a letter or `_`, then letters, digits, `-`, `_`, `.`, `:`.
    fn name(&mut self) -> Option<&'a str> {
        let start = self.at;
        match self.peek() {
            Some(c) if c.is_ascii_alphabetic() || c == b'_' => self.at += 1,
            _ => return None,
        }
        while matches!(self.peek(), Some(c) if c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b':'))
        {
            self.at += 1;
        }
        Some(&self.text[start..self.at])
    }

    /// A quoted value, its five XML entities decoded; `None` for anything
    /// else in it (`<`, another reference) or no closing quote.
    fn value(&mut self) -> Option<String> {
        let quote = self.peek().filter(|c| matches!(c, b'"' | b'\''))?;
        self.at += 1;
        let start = self.at;
        let end = start + self.bytes[start..].iter().position(|c| *c == quote)?;
        self.at = end + 1;
        decode(&self.text[start..end])
    }

    /// Skips the rest of an element called `name` whose start tag's name was
    /// just read: its attributes, what it holds, and its end tag; `None` if
    /// it never ends.
    fn skip_element(&mut self, name: &str) -> Option<()> {
        let mut quote = None;
        loop {
            let c = self.peek()?;
            self.at += 1;
            match (quote, c) {
                (Some(q), c) if c == q => quote = None,
                (Some(_), _) => {}
                (None, b'"' | b'\'') => quote = Some(c),
                (None, b'>') => break,
                _ => {}
            }
        }
        if self.bytes[self.at - 2] == b'/' {
            return Some(());
        }
        let close = format!("</{name}");
        loop {
            let at = self.rest().find(&close)?;
            self.at += at + close.len();
            self.whitespace();
            if self.eat(">") {
                return Some(());
            }
        }
    }

    /// Skips a comment (after its `<!--`), `None` if it never ends.
    fn comment(&mut self) -> Option<()> {
        let end = self.rest().find("-->")?;
        self.at += end + 3;
        Some(())
    }
}

/// An attribute value with XML's five entities decoded; `None` for `<` or
/// any other reference.
fn decode(raw: &str) -> Option<String> {
    if raw.contains('<') {
        return None;
    }
    if !raw.contains('&') {
        return Some(raw.to_string());
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let (entity, c) = [
            ("&amp;", '&'),
            ("&lt;", '<'),
            ("&gt;", '>'),
            ("&quot;", '"'),
            ("&apos;", '\''),
        ]
        .into_iter()
        .find(|(entity, _)| rest.starts_with(entity))?;
        out.push(c);
        rest = &rest[entity.len()..];
    }
    out.push_str(rest);
    Some(out)
}

/// A value written back into a double-quoted attribute.
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
    out
}

/// Reads numbers off `text`: `Some(count)` if it is only numbers and
/// separators (and, with `letters`, those letters), `None` otherwise or for
/// a number of more than [`MAX_INTEGER_DIGITS`] integer digits.
fn numbers(text: &str, letters: &[u8]) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut count = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if matches!(c, b' ' | b'\t' | b'\n' | b'\r' | b',') || letters.contains(&c) {
            i += 1;
            continue;
        }
        // A number: sign, digits, a point and digits, an exponent.
        let start = i;
        if matches!(c, b'+' | b'-') {
            i += 1;
        }
        let integer = bytes[i..].iter().take_while(|c| c.is_ascii_digit()).count();
        i += integer;
        let mut fraction = 0;
        if bytes.get(i) == Some(&b'.') {
            i += 1;
            fraction = bytes[i..].iter().take_while(|c| c.is_ascii_digit()).count();
            i += fraction;
        }
        if integer + fraction == 0 || integer > MAX_INTEGER_DIGITS {
            return None;
        }
        if matches!(bytes.get(i), Some(b'e' | b'E')) && !letters.contains(&bytes[i]) {
            i += 1;
            if matches!(bytes.get(i), Some(b'+' | b'-')) {
                i += 1;
            }
            let exponent = bytes[i..].iter().take_while(|c| c.is_ascii_digit()).count();
            if exponent == 0 || exponent > 3 {
                return None;
            }
            i += exponent;
        }
        debug_assert!(i > start);
        count += 1;
    }
    Some(count)
}

/// One number or length (`12`, `-1.5e-3`, `24px`, `50%`), or `auto`.
fn is_length(value: &str) -> bool {
    let value = value.trim();
    if matches!(value, "auto" | "inherit" | "normal") {
        return true;
    }
    let number = ["px", "em", "ex", "pt", "pc", "cm", "mm", "in", "%"]
        .iter()
        .find_map(|unit| value.strip_suffix(unit))
        .unwrap_or(value);
    !number.contains([' ', ',']) && numbers(number, &[]) == Some(1)
}

/// Transform functions: `rotate(45 12 12) translate(1,2)`.
fn is_transform(value: &str) -> bool {
    let mut rest = value.trim();
    if rest.is_empty() {
        return false;
    }
    while !rest.is_empty() {
        let Some(name) = ["matrix", "translate", "scale", "rotate", "skewX", "skewY"]
            .into_iter()
            .find(|name| rest.starts_with(name))
        else {
            return false;
        };
        rest = rest[name.len()..].trim_start();
        let Some(inside) = rest.strip_prefix('(') else {
            return false;
        };
        let Some(end) = inside.find(')') else {
            return false;
        };
        if !matches!(numbers(&inside[..end], &[]), Some(1..=6)) {
            return false;
        }
        rest = inside[end + 1..].trim_start_matches([' ', '\t', '\n', '\r', ',']);
    }
    true
}

/// A colour: a name, `#rgb` to `#rrggbbaa`, or `rgb()`/`hsl()` of numbers.
fn is_colour(value: &str) -> bool {
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    if COLOURS.contains(&lower.as_str()) {
        return true;
    }
    if let Some(hex) = value.strip_prefix('#') {
        return matches!(hex.len(), 3 | 4 | 6 | 8) && hex.bytes().all(|c| c.is_ascii_hexdigit());
    }
    ["rgb(", "rgba(", "hsl(", "hsla("].iter().any(|start| {
        lower
            .strip_prefix(start)
            .and_then(|rest| rest.strip_suffix(')'))
            .is_some_and(|inside| {
                matches!(
                    numbers(&inside.replace(['%', '/'], " ").replace("deg", " "), &[]),
                    Some(3 | 4)
                )
            })
    })
}

impl Redactor {
    /// An SVG asset written out again from its allowlisted parts, or `None`
    /// to drop it (see the [module docs](self)).
    pub(super) fn sanitize_svg(&mut self, svg: &str) -> Option<String> {
        // The text pass counts what it masks in a `<text>`, which a dropped
        // asset does not show.
        let count = self.count;
        let out = self.svg_written(svg);
        if out.is_none() {
            self.count = count;
        }
        out
    }

    fn svg_written(&mut self, svg: &str) -> Option<String> {
        let mut scan = Scanner::new(svg.strip_prefix('\u{feff}').unwrap_or(svg));
        let mut out = String::with_capacity(svg.len());
        scan.whitespace();
        if scan.rest().starts_with("<?xml") {
            self.svg_declaration(&mut scan)?;
            out.push_str(XML_DECLARATION);
        }
        let mut stack: Vec<&str> = Vec::new();
        let mut seen_root = false;
        // The `<text>` open, if one is: where it is in `out`, and its text so
        // far, each piece with where it goes after that.
        let mut text: Option<(usize, Vec<(usize, String)>)> = None;
        loop {
            if let Some((start, pieces)) = &mut text {
                let end = scan.rest().find('<').map_or(scan.text.len(), |len| scan.at + len);
                if end > scan.at {
                    pieces.push((out.len() - *start, decode(&scan.text[scan.at..end])?));
                    scan.at = end;
                }
            } else {
                let blank = scan.whitespace();
                if !stack.is_empty() {
                    out.push_str(blank);
                }
            }
            match scan.peek() {
                None => break,
                Some(b'<') => {}
                // Text: only a `<text>` holds any.
                Some(_) => return None,
            }
            if scan.eat("<!--") {
                scan.comment()?;
                continue;
            }
            if scan.eat("</") {
                let name = scan.name()?;
                scan.whitespace();
                if !scan.eat(">") || stack.pop() != Some(name) {
                    return None;
                }
                if name == "text" {
                    let (start, pieces) = text.take()?;
                    self.svg_text_written(&mut out, start, pieces);
                }
                out.push_str("</");
                out.push_str(name);
                out.push('>');
                continue;
            }
            // CDATA, a doctype, a processing instruction.
            if scan.rest().starts_with("<!") || scan.rest().starts_with("<?") || seen_root && stack.is_empty()
            {
                return None;
            }
            scan.at += 1;
            let name = scan.name()?;
            // A title or description is text for assistive tools, not the
            // drawing: left out with what it holds, as a comment is.
            if seen_root && matches!(name, "title" | "desc") {
                scan.skip_element(name)?;
                continue;
            }
            if !ELEMENTS.contains(&name) || (!seen_root && name != "svg") || stack.len() >= MAX_DEPTH {
                return None;
            }
            // A `<text>` holds text and `<tspan>`s; a `<tspan>` is in one.
            if text.is_some() != (name == "tspan") {
                return None;
            }
            seen_root = true;
            let attributes = self.svg_attributes(&mut scan, name)?;
            out.push('<');
            out.push_str(name);
            for attribute in &attributes {
                out.push(' ');
                out.push_str(attribute.name);
                out.push_str("=\"");
                out.push_str(&encode(&attribute.value));
                out.push('"');
            }
            if scan.eat("/>") {
                out.push_str("/>");
            } else if scan.eat(">") {
                out.push('>');
                stack.push(name);
                if name == "text" {
                    text = Some((out.len(), Vec::new()));
                }
            } else {
                return None;
            }
        }
        (seen_root && stack.is_empty()).then_some(out)
    }

    /// Writes the text of the `<text>` at `start` in `out` into it: its
    /// `pieces`, each with where it goes after `start`, read whole by the
    /// text pass. If that changes anything, the first piece holds it all.
    fn svg_text_written(&mut self, out: &mut String, start: usize, mut pieces: Vec<(usize, String)>) {
        let whole: String = pieces.iter().map(|(_, piece)| piece.as_str()).collect();
        let redacted = self.redact_text(&whole);
        if redacted != whole {
            for (at, (_, piece)) in pieces.iter_mut().enumerate() {
                *piece = if at == 0 { redacted.clone() } else { String::new() };
            }
        }
        let tail = out.split_off(start);
        let mut last = 0;
        for (at, piece) in pieces {
            out.push_str(&tail[last..at]);
            out.push_str(&encode(&piece));
            last = at;
        }
        out.push_str(&tail[last..]);
    }

    /// The `<?xml …?>` declaration: only `version`, `encoding` and
    /// `standalone`, with their usual values.
    fn svg_declaration(&mut self, scan: &mut Scanner) -> Option<()> {
        scan.eat("<?xml");
        loop {
            let gap = scan.whitespace();
            if scan.eat("?>") {
                return Some(());
            }
            if gap.is_empty() {
                return None;
            }
            let name = scan.name()?;
            scan.whitespace();
            if !scan.eat("=") {
                return None;
            }
            scan.whitespace();
            let value = scan.value()?;
            let fine = match name {
                "version" => matches!(value.as_str(), "1.0" | "1.1"),
                "encoding" => value.eq_ignore_ascii_case("utf-8"),
                "standalone" => matches!(value.as_str(), "yes" | "no"),
                _ => false,
            };
            if !fine {
                return None;
            }
        }
    }

    /// The attributes of a start tag, checked; `data-*` ones are left out.
    fn svg_attributes<'a>(&mut self, scan: &mut Scanner<'a>, element: &str) -> Option<Vec<Attribute<'a>>> {
        let mut kept: Vec<Attribute<'a>> = Vec::new();
        // Every attribute the tag names, `data-*` ones too, for duplicates;
        // a tag with more than MAX_ATTRIBUTES drops the asset.
        let mut names: HashSet<&str> = HashSet::new();
        loop {
            let gap = scan.whitespace();
            if matches!(scan.peek(), Some(b'/' | b'>')) {
                return Some(kept);
            }
            if gap.is_empty() {
                return None;
            }
            let name = scan.name()?;
            scan.whitespace();
            if !scan.eat("=") {
                return None;
            }
            scan.whitespace();
            let value = scan.value()?;
            if !names.insert(name) || names.len() > MAX_ATTRIBUTES {
                return None;
            }
            if name.starts_with("data-") {
                continue;
            }
            let kind = match (element, name) {
                // A list, a position for each character.
                ("text" | "tspan", "x" | "y") => Kind::Numbers,
                _ => attribute_kind(name)?,
            };
            // An <image>'s data: picture, written out without its metadata.
            if matches!(kind, Kind::Href) && element == "image" && value.starts_with("data:") {
                kept.push(Attribute {
                    name,
                    value: data_image(&value)?,
                });
                continue;
            }
            if !self.svg_fits(kind, &value, element) {
                return None;
            }
            kept.push(Attribute { name, value });
        }
    }

    /// Whether `value` is what `kind` allows, on an `element`.
    fn svg_fits(&mut self, kind: Kind, value: &str, element: &str) -> bool {
        match kind {
            Kind::Length => is_length(value),
            Kind::Numbers => value.trim() == "none" || numbers(value, &[]).is_some_and(|n| n > 0),
            Kind::ViewBox => numbers(value, &[]) == Some(4),
            Kind::Path => is_path_data(value),
            Kind::Transform => is_transform(value),
            Kind::Paint => {
                let value = value.trim();
                match value.strip_prefix("url(") {
                    Some(rest) => rest.split_once(')').is_some_and(|(id, after)| {
                        self.svg_fragment(id.trim()) && (after.trim().is_empty() || is_colour(after))
                    }),
                    None => is_colour(value),
                }
            }
            Kind::Reference => {
                let value = value.trim();
                value == "none"
                    || value
                        .strip_prefix("url(")
                        .and_then(|rest| rest.strip_suffix(')'))
                        .is_some_and(|id| self.svg_fragment(id.trim()))
            }
            Kind::Keyword(words) => {
                let words_in: Vec<&str> = value.split_ascii_whitespace().collect();
                !words_in.is_empty() && words_in.iter().all(|word| words.contains(word))
            }
            Kind::Name => {
                value
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b' ' | b'.' | b':'))
                    && self.svg_unchanged(value)
            }
            Kind::Families => {
                value.split(',').all(|family| {
                    let family = family.trim();
                    let name = family
                        .strip_prefix('"')
                        .and_then(|f| f.strip_suffix('"'))
                        .or_else(|| family.strip_prefix('\'').and_then(|f| f.strip_suffix('\'')))
                        .unwrap_or(family);
                    !name.is_empty()
                        && name
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b' '))
                }) && self.svg_unchanged(value)
            }
            Kind::Href => self.svg_fragment(value),
            Kind::Style => self.svg_style_fits(value, element),
            Kind::Exactly(expected) => value == expected,
        }
    }

    /// `#id`, a plain name the text pass leaves as it is.
    fn svg_fragment(&mut self, value: &str) -> bool {
        value.strip_prefix('#').is_some_and(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
                && self.svg_unchanged(id)
        })
    }

    /// Whether the text pass leaves `text` as it is.
    /// Counts no redaction: a value that would change drops the asset.
    fn svg_unchanged(&mut self, text: &str) -> bool {
        let count = self.count;
        let unchanged = self.redact_text(text) == text;
        self.count = count;
        unchanged
    }

    /// A `style` attribute: declarations of presentation properties only.
    fn svg_style_fits(&mut self, style: &str, element: &str) -> bool {
        style.split(';').all(|declaration| {
            let declaration = declaration.trim();
            if declaration.is_empty() {
                return true;
            }
            let Some((property, value)) = declaration.split_once(':') else {
                return false;
            };
            let property = property.trim();
            let value = value.trim().trim_end_matches("!important").trim();
            let presentation = !matches!(
                property,
                "id" | "class" | "href" | "xlink:href" | "style" | "xmlns" | "d"
            ) && !property.contains(':');
            presentation
                && attribute_kind(property)
                    .is_some_and(|kind| !matches!(kind, Kind::Style | Kind::Name | Kind::Href))
                && attribute_kind(property).is_some_and(|kind| self.svg_fits(kind, value, element))
        })
    }
}

/// A base64 `data:` PNG, JPEG, GIF or WebP whose bytes are one, written out
/// again without the image's metadata; `None` for anything else.
fn data_image(value: &str) -> Option<String> {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    let (kind, data) = value.strip_prefix("data:image/")?.split_once(";base64,")?;
    let bytes = STANDARD.decode(data.trim()).ok()?;
    let mime = match (kind, super::asset::sniff_binary(&bytes)?) {
        ("png", mime @ "image/png")
        | ("jpeg" | "jpg", mime @ "image/jpeg")
        | ("gif", mime @ "image/gif")
        | ("webp", mime @ "image/webp") => mime,
        _ => return None,
    };
    let clean = super::image::without_metadata(&bytes, mime)?;
    Some(format!("data:image/{kind};base64,{}", STANDARD.encode(clean)))
}

/// The letters of SVG path data's commands.
const PATH_COMMANDS: &[u8] = b"MmZzLlHhVvCcSsQqTtAa";

/// Whether an attribute value is only path data: numbers of at most
/// [`MAX_INTEGER_DIGITS`] integer digits, separators and path commands.
pub(super) fn is_path_data(value: &str) -> bool {
    numbers(value, PATH_COMMANDS).is_some()
}

/// What the text pass reads as one in an SVG element of the page: the text
/// of a `<text>`, `<tspan>` or `<textPath>`.
fn holds_svg_text(tag_name: &str) -> bool {
    ["text", "tspan", "textpath"]
        .iter()
        .any(|name| tag_name.eq_ignore_ascii_case(name))
}

impl Redactor {
    /// The path data (`d`) of an inline SVG element in the page, which
    /// [`is_path_data`]: a shape, not text, so token shapes are not looked
    /// for in it (they found some in long paths), but values seen before
    /// are. A `d` that is anything else gets the text pass.
    pub(super) fn svg_path_data(&mut self, d: String) -> String {
        self.around_memory(&d, |_, _| None).unwrap_or(d)
    }

    /// The children of an element `out` of the page, each redacted already:
    /// in an SVG `<text>`, `<tspan>` or `<textPath>`, its text is read again
    /// as one, as it shows. A CDATA section between two text nodes, which
    /// the replay empties, a script that split the text, or a `<tspan>` in
    /// the middle of it, leaves a token in pieces the text pass read apart.
    /// A `<text>` reads the text of its `<tspan>`s, `<textPath>`s and links
    /// too, in order; a `<tspan>` or `<textPath>` reads its own text nodes
    /// (a `<text>` it is in reads it again). If reading them whole masks
    /// more, the first text node holds it all and the others are emptied.
    pub(super) fn svg_text_read_whole(
        &mut self,
        page: &mut ReplayPage,
        out: &serde_json::Map<String, Value>,
        children: &mut Value,
    ) {
        let Value::Array(children) = children else {
            return;
        };
        let Some(tag_name) = out.get("tagName").and_then(Value::as_str) else {
            return;
        };
        if !holds_svg_text(tag_name) {
            return;
        }
        let mut texts = Vec::new();
        if tag_name.eq_ignore_ascii_case("text") {
            svg_texts_in(children, &mut texts);
        } else {
            texts.extend(children.iter_mut().filter(|child| is_text_node(child)));
        }
        self.svg_texts_read_whole(page, texts);
    }

    /// Reads the text nodes `texts`, in order, as one; if that masks more,
    /// the first holds it all and the others are emptied.
    fn svg_texts_read_whole(&mut self, page: &mut ReplayPage, mut texts: Vec<&mut Value>) {
        let pieces = texts.iter().map(|text| {
            text.get("textContent")
                .and_then(Value::as_str)
                .unwrap_or_default()
        });
        let Some(redacted) = self.svg_read_whole(pieces) else {
            return;
        };
        let mut first = Some(redacted);
        for text in &mut texts {
            let value = first.take().unwrap_or_default();
            // A mark that arrives later stars what the node shows now.
            if let Some(id) = text.get("id").and_then(Value::as_u64) {
                page.set_stars(id, &value);
            }
            text["textContent"] = Value::String(value);
        }
    }

    /// The text of `pieces` read whole, if it masks more than they were
    /// read apart; `None` when there are fewer than two, or nothing more.
    fn svg_read_whole<'a>(&mut self, pieces: impl Iterator<Item = &'a str>) -> Option<String> {
        let pieces: Vec<&str> = pieces.collect();
        if pieces.len() < 2 {
            return None;
        }
        let whole = pieces.concat();
        let count = self.count;
        let redacted = self.redact_text(&whole);
        if redacted == whole {
            self.count = count;
            return None;
        }
        Some(redacted)
    }

    /// Reads again, whole, the SVG `<text>` elements of the page that a
    /// mutation changed, as the snapshot's are read: one it added, or one a
    /// node was added to or removed from, or whose text changed (a D3
    /// relabel, a typewriter effect, a label wrapped into `<tspan>`s).
    /// `adds` and `texts` are the mutation's, each node redacted already.
    /// If reading a `<text>` whole masks more, its first text node holds it
    /// all and the others are emptied: those the mutation adds or changes
    /// where they are, the others by a text change of their own. Text set
    /// after the page loaded can come a few letters at a time, so a word
    /// that starts as a known token is masked whatever its length, as in an
    /// editor. A `<text>` past [`MAX_READ_NODES`] or [`MAX_READ_BYTES`] is
    /// read a node at a time, as before.
    pub(super) fn svg_texts_changed(&mut self, page: &mut ReplayPage, adds: &mut [Value], texts: &mut Value) {
        // Most mutations change no SVG text: nothing is built for them.
        if page.svg_texts.touched.is_empty() {
            return;
        }
        let touched = std::mem::take(&mut page.svg_texts.touched);
        let svg = &mut page.svg_texts;
        let placed: Vec<(u64, u64, Option<u64>, Option<u64>)> = adds
            .iter()
            .filter_map(|add| {
                let id = add.get("node")?.get("id")?.as_u64()?;
                let parent = add.get("parentId")?.as_u64()?;
                let sibling = |name: &str| add.get(name).and_then(Value::as_u64);
                svg.is_in(id, parent)
                    .then(|| (parent, id, sibling("previousId"), sibling("nextId")))
            })
            .collect();
        if !placed.is_empty() {
            svg.order(placed);
        }
        let mut roots: Vec<u64> = touched.iter().filter_map(|&id| svg.root_of(id)).collect();
        roots.sort_unstable();
        roots.dedup();
        // What each text node shows now, in the order they are found.
        let mut set: Vec<(u64, String)> = Vec::new();
        for root in roots {
            if page.masked(root) || page.in_editor(root) {
                continue;
            }
            let Some(pieces) = page.svg_texts.pieces(root) else {
                continue;
            };
            // Text in a marked element is masked; what is around it is read apart.
            for run in pieces.split(|&id| page.svg_marked(id, root)) {
                let whole: String = run.iter().map(|&id| page.svg_texts.text(id)).collect();
                // A node read alone was read so already, but for a token's start.
                if run.is_empty() || run.len() == 1 && !super::TOKEN_PREFIX.is_match(&whole) {
                    continue;
                }
                let count = self.count;
                let redacted = self.editor_text_pass(&whole);
                if redacted == whole {
                    self.count = count;
                    continue;
                }
                let mut first = Some(redacted);
                set.extend(run.iter().map(|&id| (id, first.take().unwrap_or_default())));
            }
        }
        if set.is_empty() {
            return;
        }
        // A mark that arrives later stars what each node shows now: the
        // first all of the text, the others nothing.
        for (id, value) in &set {
            page.set_stars(*id, value);
        }
        let index: HashMap<u64, usize> = set.iter().enumerate().map(|(i, (id, _))| (*id, i)).collect();
        let mut done = vec![false; set.len()];
        let id_of = |value: &Value| value.get("id").and_then(Value::as_u64);
        for add in adds.iter_mut() {
            if let Some(&i) = add.get("node").and_then(id_of).and_then(|id| index.get(&id)) {
                add["node"]["textContent"] = Value::String(set[i].1.clone());
                done[i] = true;
            }
        }
        let Value::Array(texts) = texts else { return };
        for change in texts.iter_mut() {
            if let Some(&i) = id_of(change).and_then(|id| index.get(&id)) {
                change["value"] = Value::String(set[i].1.clone());
                done[i] = true;
            }
        }
        for (i, (id, value)) in set.into_iter().enumerate() {
            if !done[i] {
                let mut change = serde_json::Map::new();
                change.insert("id".into(), id.into());
                change.insert("value".into(), value.into());
                texts.push(Value::Object(change));
            }
        }
    }
}

/// The most nodes of one SVG `<text>` a mutation reads whole: a label has a
/// few. Past it, its text nodes are read on their own.
const MAX_READ_NODES: usize = 1 << 10;

/// The most text of one SVG `<text>` a mutation reads whole, in bytes.
const MAX_READ_BYTES: usize = 1 << 14;

/// What is known of the page's SVG `<text>` elements, to read one whole
/// when a mutation changes it: which elements they are, where the nodes in
/// them are, and each text node's text as the page set it. Only the nodes
/// read with a `<text>` are kept (its text nodes, `<tspan>`s, `<textPath>`s
/// and links, as [`svg_text_part`] says), as linked siblings, the way
/// editors keep theirs ([`super::editor`]), so a change costs the same
/// whatever the page's size. They go when the page forgets their nodes.
#[derive(Debug, Default)]
pub(super) struct Texts {
    /// The `<text>` elements.
    roots: super::IdSet,
    /// Where each node in them is, and where the `<text>`s' children are.
    links: super::IdMap<Link>,
    /// The text of each text node in them, unredacted.
    texts: super::IdMap<String>,
    /// The nodes the mutation being read added, removed from or changed.
    touched: Vec<u64>,
}

/// Where a node is among its parent's children, and where its own are.
#[derive(Debug, Default, Clone, Copy)]
struct Link {
    parent: Option<u64>,
    previous: Option<u64>,
    next: Option<u64>,
    first: Option<u64>,
    last: Option<u64>,
}

/// Where a node goes among its parent's children.
#[derive(Debug, Clone, Copy)]
enum Place {
    After(u64),
    Before(u64),
    End,
}

impl Texts {
    /// Whether the nodes in `id` are read with a `<text>`: it is one, or an
    /// element read with one.
    fn holds(&self, id: u64) -> bool {
        self.roots.contains(&id)
            || self.links.get(&id).is_some_and(|link| link.parent.is_some()) && !self.texts.contains_key(&id)
    }

    /// The text of the text node `id`.
    fn text(&self, id: u64) -> &str {
        self.texts.get(&id).map_or("", String::as_str)
    }

    /// Whether `id` is among the children of `parent`.
    fn is_in(&self, id: u64, parent: u64) -> bool {
        self.links
            .get(&id)
            .is_some_and(|link| link.parent == Some(parent))
    }

    /// The `<text>` the node `id` is read with.
    fn root_of(&self, id: u64) -> Option<u64> {
        let mut at = id;
        for _ in 0..MAX_DEPTH {
            if self.roots.contains(&at) {
                return Some(at);
            }
            at = self.links.get(&at)?.parent?;
        }
        None
    }

    /// The text nodes of the `<text>` `root`, in document order; `None` past
    /// [`MAX_READ_NODES`] or [`MAX_READ_BYTES`].
    fn pieces(&self, root: u64) -> Option<Vec<u64>> {
        let mut pieces = Vec::new();
        let mut bytes = 0;
        let mut at = self.links.get(&root).and_then(|link| link.first);
        for _ in 0..=MAX_READ_NODES {
            let Some(node) = at else {
                return Some(pieces);
            };
            if let Some(text) = self.texts.get(&node) {
                bytes += text.len();
                if bytes > MAX_READ_BYTES {
                    return None;
                }
                pieces.push(node);
            }
            at = self.after(node, root);
        }
        None
    }

    /// The node read after `node` in document order, inside `root`.
    fn after(&self, node: u64, root: u64) -> Option<u64> {
        if let Some(first) = self.links.get(&node).and_then(|link| link.first) {
            return Some(first);
        }
        let mut at = node;
        for _ in 0..MAX_DEPTH {
            if at == root {
                return None;
            }
            let link = self.links.get(&at)?;
            if let Some(next) = link.next {
                return Some(next);
            }
            at = link.parent?;
        }
        None
    }

    /// Takes `id` out of its parent's children, if it is among them.
    fn unlink(&mut self, id: u64) {
        let Some(link) = self.links.get_mut(&id) else {
            return;
        };
        let (parent, previous, next) = (link.parent.take(), link.previous.take(), link.next.take());
        let Some(parent) = parent else { return };
        match previous.and_then(|p| self.links.get_mut(&p)) {
            Some(previous) => previous.next = next,
            None => {
                if let Some(parent) = self.links.get_mut(&parent) {
                    parent.first = next;
                }
            }
        }
        match next.and_then(|n| self.links.get_mut(&n)) {
            Some(next) => next.previous = previous,
            None => {
                if let Some(parent) = self.links.get_mut(&parent) {
                    parent.last = previous;
                }
            }
        }
    }

    /// Puts `id` in `parent`, at `place`, out of where it was: a node added
    /// twice in a mutation is moved, never linked twice.
    fn link(&mut self, parent: u64, id: u64, place: Place) {
        self.unlink(id);
        let place = match place {
            Place::After(p) | Place::Before(p) if p == id || !self.is_in(p, parent) => Place::End,
            place => place,
        };
        let (previous, next) = match place {
            Place::After(p) => (Some(p), self.links[&p].next),
            Place::Before(n) => (self.links[&n].previous, Some(n)),
            Place::End => (self.links.get(&parent).and_then(|p| p.last), None),
        };
        let node = self.links.entry(id).or_default();
        node.parent = Some(parent);
        node.previous = previous;
        node.next = next;
        let parent_link = self.links.entry(parent).or_default();
        if previous.is_none() {
            parent_link.first = Some(id);
        }
        if next.is_none() {
            parent_link.last = Some(id);
        }
        if let Some(previous) = previous.and_then(|p| self.links.get_mut(&p)) {
            previous.next = Some(id);
        }
        if let Some(next) = next.and_then(|n| self.links.get_mut(&n)) {
            next.previous = Some(id);
        }
    }

    /// Puts the nodes a mutation added where the page put them, as
    /// [`super::editor`] puts those added in editors: after their
    /// `previousId`, or before their `nextId`, once that sibling is in
    /// place; any left at the end. Each is `(parent, id, previous, next)`.
    fn order(&mut self, added: Vec<(u64, u64, Option<u64>, Option<u64>)>) {
        for &(_, id, ..) in &added {
            self.unlink(id);
        }
        // A node listed twice is placed where it is listed last.
        let mut last: HashMap<u64, usize> = HashMap::with_capacity(added.len());
        for (k, &(_, id, ..)) in added.iter().enumerate() {
            last.insert(id, k);
        }
        let mut waiting: HashMap<u64, Vec<usize>> = HashMap::new();
        let mut placed = vec![false; added.len()];
        let mut ready: Vec<usize> = (0..added.len()).rev().collect();
        while let Some(k) = ready.pop() {
            let (parent, id, previous, next) = added[k];
            if placed[k] || last[&id] != k {
                continue;
            }
            let after = previous.filter(|&p| p != id && self.is_in(p, parent));
            let before = next.filter(|&n| n != id && self.is_in(n, parent));
            // As rrweb's replayer: an add waits for the next sibling it
            // names, not for the one before.
            let at = match (after, before) {
                (Some(p), _) => Some(Place::After(p)),
                (None, Some(n)) => Some(Place::Before(n)),
                _ if next.is_none() => Some(Place::End),
                _ => None,
            };
            match at {
                Some(place) => {
                    self.link(parent, id, place);
                    placed[k] = true;
                    if let Some(after) = waiting.remove(&id) {
                        ready.extend(after.into_iter().rev());
                    }
                }
                None => {
                    if let Some(next) = next {
                        waiting.entry(next).or_default().push(k);
                    }
                }
            }
        }
        for (k, &(parent, id, ..)) in added.iter().enumerate() {
            if !placed[k] && last[&id] == k {
                self.link(parent, id, Place::End);
            }
        }
    }

    /// Forgets the node `id`, removed from the page, and everything known
    /// inside it; the `<text>` it was in is read again.
    pub(super) fn forget(&mut self, id: u64) {
        if self.roots.is_empty() && self.links.is_empty() {
            return;
        }
        if let Some(parent) = self.links.get(&id).and_then(|link| link.parent) {
            self.touched.push(parent);
        }
        self.unlink(id);
        let mut stack = vec![id];
        while let Some(node) = stack.pop() {
            self.roots.remove(&node);
            self.texts.remove(&node);
            if let Some(link) = self.links.remove(&node) {
                let mut kid = link.first;
                // Bounded, in case a malformed event made the siblings a loop.
                for _ in 0..self.links.len() + 1 {
                    let Some(current) = kid else { break };
                    stack.push(current);
                    kid = self.links.get(&current).and_then(|link| link.next);
                }
            }
        }
    }

    /// Keeps only what is known of the nodes `keep` keeps.
    pub(super) fn retain(&mut self, keep: impl Fn(u64) -> bool) {
        let gone: Vec<u64> = self.links.keys().copied().filter(|&id| !keep(id)).collect();
        for &id in &gone {
            self.unlink(id);
        }
        for id in gone {
            self.links.remove(&id);
        }
        self.roots.retain(|&id| keep(id));
        self.texts.retain(|&id, _| keep(id));
    }
}

impl ReplayPage {
    /// Notes the element `id`, called `tag_name`, in `parent`: a `<text>`,
    /// or an element read with one.
    pub(super) fn note_svg_element(&mut self, id: u64, parent: Option<u64>, tag_name: &str) {
        let svg = &mut self.svg_texts;
        if tag_name.eq_ignore_ascii_case("text") {
            svg.roots.insert(id);
        } else if !svg.roots.is_empty()
            && let Some(parent) = parent
            && svg.holds(parent)
            && svg_text_part(tag_name)
        {
            svg.link(parent, id, Place::End);
            if !self.snapshotting {
                svg.touched.push(id);
            }
        }
    }

    /// Notes the text node `id` in `parent`, with its `text`, if it is read
    /// with a `<text>`.
    pub(super) fn note_svg_text(&mut self, id: u64, parent: Option<u64>, text: &str) {
        let svg = &mut self.svg_texts;
        if !svg.roots.is_empty()
            && let Some(parent) = parent
            && svg.holds(parent)
        {
            svg.link(parent, id, Place::End);
            svg.texts.insert(id, text.to_string());
            if !self.snapshotting {
                svg.touched.push(id);
            }
        }
    }

    /// Notes the text change of the text node `id` to `value`, if it is read
    /// with a `<text>`.
    pub(super) fn note_svg_text_change(&mut self, id: u64, value: Option<&Value>) {
        let svg = &mut self.svg_texts;
        if svg.texts.is_empty() {
            return;
        }
        let text = match value {
            Some(Value::String(text)) => text.as_str(),
            Some(Value::Null) => "",
            _ => return,
        };
        if let Some(old) = svg.texts.get_mut(&id) {
            text.clone_into(old);
            svg.touched.push(id);
        }
    }

    /// Whether the text node `id` of the `<text>` `root`, which is not
    /// masked, is in an element marked `data-stepcast-mask`.
    fn svg_marked(&self, id: u64, root: u64) -> bool {
        if self.marked.is_empty() {
            return false;
        }
        let mut at = id;
        for _ in 0..MAX_DEPTH {
            if at == root {
                return false;
            }
            if self.marked.contains(&at) {
                return true;
            }
            match self.svg_texts.links.get(&at).and_then(|link| link.parent) {
                Some(parent) => at = parent,
                None => return true,
            }
        }
        true
    }
}

/// Whether a node of the replay is a text node.
fn is_text_node(node: &Value) -> bool {
    node.get("type").and_then(Value::as_u64) == Some(super::TEXT_NODE)
}

/// Whether an element in an SVG `<text>` is read with it: a `<tspan>`, a
/// `<textPath>` or a link. Another `<text>` is read on its own.
pub(super) fn svg_text_part(tag_name: &str) -> bool {
    ["tspan", "textpath", "a"]
        .iter()
        .any(|name| tag_name.eq_ignore_ascii_case(name))
}

/// The text nodes in `children` of an SVG `<text>`, and in the elements in
/// it that are read with it, in document order. Without recursion, as the
/// tree is walked elsewhere: a page can nest them deep.
fn svg_texts_in<'a>(children: &'a mut [Value], texts: &mut Vec<&'a mut Value>) {
    let mut stack: Vec<std::slice::IterMut<'a, Value>> = vec![children.iter_mut()];
    while let Some(level) = stack.last_mut() {
        let Some(child) = level.next() else {
            stack.pop();
            continue;
        };
        if is_text_node(child) {
            texts.push(child);
            continue;
        }
        let part = child
            .get("tagName")
            .and_then(Value::as_str)
            .is_some_and(svg_text_part);
        if part && let Some(Value::Array(inner)) = child.get_mut("childNodes") {
            stack.push(inner.iter_mut());
        }
    }
}

#[cfg(test)]
mod tests;
