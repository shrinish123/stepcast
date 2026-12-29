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
//!   and is written out again from its parts ([`super::svg`]). Another
//!   origin's stylesheet keeps only its `@font-face` rules, written out
//!   again from their allowed descriptors, then gets the CSS pass;
//! - nothing else of the event is kept.
//!
//! Fonts are binary and are kept as they are: public files, as the page
//! loaded them. Images are kept with only what draws them
//! ([`super::image`]).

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
        // Only a URL the page shows, checked first: an asset dropped here
        // counts no redaction and teaches the redactor nothing.
        if !page.urls.contains(&super::url_key(url)) || self.url_pass_changes(url) {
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
            let text = stylesheet_asset(page, text, &mut |prelude| self.prelude_redacted(prelude))?;
            let text = self.css_strings_redacted(&text).unwrap_or(text);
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
                Some(mime @ ("image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/avif")) => {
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
    /// `css` with the text of each of its strings (`content:`, `quotes`,
    /// custom properties) through the text pass, as page text is: what a
    /// stylesheet shows through `content:` is text the page shows, which
    /// rrweb never records as such. `None` when nothing changes. A URL in a
    /// string is the CSS pass's.
    fn css_strings_redacted(&mut self, css: &str) -> Option<String> {
        // A quoted string, escapes and line continuations (`\` and a line
        // break, CRLF as one) included; group 1 or 2 is its text. A comment matches too,
        // with neither group.
        static STRING: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r#"/\*(?s:.*?)\*/|"((?:[^"\\\n]|\\(?:\r\n|(?s:.)))*)"|'((?:[^'\\\n]|\\(?:\r\n|(?s:.)))*)'"#,
            )
            .expect("CSS string pattern is valid")
        });
        let mut spliced = super::Splice::default();
        for caps in STRING.captures_iter(css) {
            // A comment has neither group.
            let Some(text) = caps.get(1).or_else(|| caps.get(2)) else {
                continue;
            };
            let was = text.as_str();
            if was.trim().is_empty() || crate::redact::url::looks_like_url(was) {
                continue;
            }
            // As the page reads it: escapes (`\61 pi_key`) and line
            // continuations undone. One that reads as something to redact
            // is masked whole, as its escapes cannot be kept apart.
            let joined = was
                .replace("\\\r\n", "")
                .replace("\\\n", "")
                .replace("\\\r", "")
                .replace("\\\u{c}", "");
            let read = super::css_unescape(&joined);
            if read != was {
                if self.redact_text(&read) != read {
                    spliced.replace(text.range(), was, Some(crate::redact::MASK.to_string()));
                }
                continue;
            }
            let now = self.redact_text(was);
            if now == was {
                continue;
            }
            // What the pass wrote must not end the string, or the CSS around it.
            let quote = if caps.get(1).is_some() { '"' } else { '\'' };
            let now = if now.contains([quote, '\n', '\r', '\u{c}']) || now.ends_with('\\') {
                crate::redact::MASK.to_string()
            } else {
                now
            };
            spliced.replace(text.range(), was, Some(now));
        }
        let strings = spliced.apply(css);
        let current = strings.as_deref().unwrap_or(css);
        self.css_escapes_outside_strings_redacted(current).or(strings)
    }

    /// The selector or at-rule before a block of a stylesheet through the
    /// text pass, when it holds what the pass reads as data (`=`, `: `, a
    /// quote): junk before a rule (`api_key=SECRET .a`) is masked.
    fn prelude_redacted(&mut self, prelude: &str) -> String {
        if prelude.contains(['=', '"', '\'']) || prelude.contains(": ") {
            self.redact_text(prelude)
        } else {
            prelude.to_string()
        }
    }

    /// `css` with each unquoted `url(…)` and declaration value that has
    /// escapes in it outside quotes read as the page reads it, and masked
    /// whole if the text pass finds anything in that reading; `None` when
    /// nothing changes.
    fn css_escapes_outside_strings_redacted(&mut self, css: &str) -> Option<String> {
        static ESCAPED: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"(?i)url\(\s*([^"'()\s]*\\[^)]*?)\s*\)|(?:^|[{;])\s*-?-?[a-z][a-z0-9_-]*\s*:([^;{}"']*\\[^;{}"']*)"#)
                .expect("escaped CSS pattern is valid")
        });
        if !css.contains('\\') {
            return None;
        }
        let mut spliced = super::Splice::default();
        for caps in ESCAPED.captures_iter(css) {
            let Some(value) = caps.get(1).or_else(|| caps.get(2)) else {
                continue;
            };
            let read = super::css_unescape(value.as_str());
            if self.redact_text(&read) != read {
                spliced.replace(
                    value.range(),
                    value.as_str(),
                    Some(crate::redact::MASK.to_string()),
                );
            }
        }
        spliced.apply(css)
    }
}

/// Another origin's stylesheet (a CDN's, or a library's), as the replay
/// shows it: its rules, without comments, which then get the CSS pass the
/// page's own stylesheets get (see `replay_asset`), and its `@font-face`
/// rules, at any depth, each written out again from the descriptors it is
/// allowed ([`font_face`]), and only those whose family the page's own CSS
/// names before it or this stylesheet's own rules name (`font-family`,
/// `font`, a custom property; see [`families_named`]), as an icon font's
/// are; a face that is not shaped as allowed is left out. `None` when
/// nothing is left, or when it comes to more than [`MAX_ASSET_BYTES`].
fn stylesheet_asset(page: &ReplayPage, css: &str, prelude: &mut dyn FnMut(&str) -> String) -> Option<String> {
    let css = rules_only(&without_cdo_cdc(&without_comments(css)), prelude);
    let mut own = std::collections::HashSet::new();
    families_named(&css, |family| {
        own.insert(super::family_key(family));
    });
    let used = |family: &str| {
        let key = super::family_key(family);
        own.contains(&key) || page.urls.contains(&key)
    };
    let mut out = String::with_capacity(css.len());
    let mut last = 0;
    for block in font_face_blocks(&css) {
        if block.start < last {
            continue;
        }
        out.push_str(&css[last..block.start]);
        let open = block.start + css[block.start..].find('{').unwrap_or(0);
        if let Some((family, rule)) = font_face(&css[open + 1..block.end])
            && block.end < css.len()
            && used(&family)
        {
            out.push_str(&rule);
        }
        // Past the closing brace, which is ASCII, or the end of a block never closed.
        last = (block.end + 1).min(css.len());
    }
    out.push_str(&css[last..]);
    (!out.trim().is_empty() && out.len() <= MAX_ASSET_BYTES).then_some(out)
}

/// At-rules whose block is a list of rules, read as the top level is.
const RULE_LIST_AT_RULES: [&str; 6] = [
    "@media",
    "@supports",
    "@layer",
    "@container",
    "@document",
    "@starting-style",
];

/// The at-rules with a block of their own a stylesheet keeps whole, besides
/// the rule lists of [`RULE_LIST_AT_RULES`]; a block of any other goes.
/// (`@-webkit-keyframes` is the `@keyframes` many CDN sheets still carry.)
const BLOCK_AT_RULES: [&str; 11] = [
    "@font-face",
    "@keyframes",
    "@-webkit-keyframes",
    "@page",
    "@property",
    "@counter-style",
    "@font-palette-values",
    "@font-feature-values",
    "@scope",
    "@position-try",
    "@view-transition",
];

/// The at-rule statements (ended by `;`) a stylesheet keeps.
const AT_RULE_STATEMENTS: [&str; 4] = ["@import", "@charset", "@namespace", "@layer"];

/// Whether `text` (trimmed, lowercase) starts with the at-rule `name`, whole.
fn starts_with_at_rule(text: &str, name: &str) -> bool {
    text.starts_with(name) && !text[name.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '-')
}

/// `css`, which has no comments, without the `<!--` and `-->` that HTML once
/// needed around a stylesheet, wherever they are outside strings and blocks
/// (the CSSOM drops them there).
fn without_cdo_cdc(css: &str) -> String {
    if !css.contains("<!--") && !css.contains("-->") {
        return css.to_string();
    }
    let bytes = css.as_bytes();
    let mut out = String::with_capacity(css.len());
    let mut last = 0;
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            quote @ (b'"' | b'\'') => {
                i += 1;
                i += string_end(&css[i..], quote as char) + 1;
            }
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'<' if depth == 0 && css[i..].starts_with("<!--") => {
                out.push_str(&css[last..i]);
                i += 4;
                last = i;
            }
            b'-' if depth == 0 && css[i..].starts_with("-->") => {
                out.push_str(&css[last..i]);
                i += 3;
                last = i;
            }
            _ => i += 1,
        }
    }
    out.push_str(&css[last.min(css.len())..]);
    out
}

/// `css`, which has no comments, with what the CSSOM keeps of it outside
/// rules: a statement at the level of a list of rules that ends with `;`
/// and is not an at-rule (`api_key=SECRET;`) is left out, and so is
/// whatever follows the last rule. The rule lists of [`RULE_LIST_AT_RULES`]
/// are read the same way; every other block is kept as it is.
fn rules_only(css: &str, prelude: &mut dyn FnMut(&str) -> String) -> String {
    let bytes = css.as_bytes();
    let mut out = String::with_capacity(css.len());
    let mut start = 0;
    let mut depth = 0i32;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            quote @ (b'"' | b'\'') => {
                i += 1;
                i += string_end(&css[i..], quote as char) + 1;
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                i += 1;
            }
            b';' if depth <= 0 => {
                let statement = &css[start..=i];
                let at = statement.trim_start().to_ascii_lowercase();
                if AT_RULE_STATEMENTS
                    .iter()
                    .any(|name| starts_with_at_rule(&at, name))
                {
                    out.push_str(statement);
                }
                i += 1;
                start = i;
                depth = 0;
            }
            b'{' if depth <= 0 => {
                let end = block_end(css, i + 1);
                let head = &css[start..i];
                let at = head.trim_start().to_ascii_lowercase();
                let list = RULE_LIST_AT_RULES
                    .iter()
                    .any(|name| starts_with_at_rule(&at, name));
                // A block with no selector or at-rule before it is nothing,
                // and so is one of an at-rule the CSSOM does not know.
                let known = !at.starts_with('@')
                    || list
                    || BLOCK_AT_RULES.iter().any(|name| starts_with_at_rule(&at, name));
                if !head.trim().is_empty() && known {
                    out.push_str(&prelude(head));
                    out.push('{');
                    let body_end = end.min(css.len());
                    if list {
                        out.push_str(&rules_only(&css[i + 1..body_end], prelude));
                    } else {
                        out.push_str(&css[i + 1..body_end]);
                    }
                    if end < css.len() {
                        out.push('}');
                    }
                }
                if end >= css.len() {
                    // Never closed: the CSSOM closes it at the end.
                    return out;
                }
                i = end + 1;
                start = i;
                depth = 0;
            }
            _ => i += 1,
        }
    }
    // Whitespace between rules is kept; anything else after the last is not a rule.
    if css[start..].trim().is_empty() {
        out.push_str(&css[start..]);
    }
    out
}

/// Calls `name` with each font family `css` names in a `font-family` or
/// `font` declaration or a custom property (which a `var()` may put in
/// one), outside `@font-face` rules (which define a family, and use none),
/// in lower case. A family in a `font` shorthand comes after its sizes, so
/// each trailing run of words is named: some are not families, which only
/// lets a font through that the page may not use.
pub(super) fn families_named(css: &str, mut name: impl FnMut(&str)) {
    // The name and colon only: the value is read on to the next `;`, `{` or
    // `}` by hand, which is cheaper than a capture.
    static DECLARATION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:^|[{;\s])(?:font-family|font|--[a-z0-9_-]+)\s*:")
            .expect("font declaration pattern is valid")
    });
    if !css.as_bytes().windows(4).any(|w| w.eq_ignore_ascii_case(b"font")) && !css.contains("--") {
        return;
    }
    let faces = font_face_blocks(css);
    // The faces are in order and apart, and so are the declarations.
    let mut face = 0;
    let mut from = 0;
    while let Some(declaration) = DECLARATION.find_at(css, from) {
        let at = declaration.end();
        let end = css[at..].find([';', '{', '}']).map_or(css.len(), |len| at + len);
        from = end;
        while faces.get(face).is_some_and(|f| f.end < at) {
            face += 1;
        }
        if faces.get(face).is_some_and(|f| f.start <= at) {
            continue;
        }
        let value = &css[at..end];
        for item in value.split(',') {
            if item.contains(['\\', '(']) {
                continue;
            }
            // Its words, without quotes, apart by single spaces.
            let mut words = String::with_capacity(item.len());
            for word in item
                .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\''))
                .filter(|word| !word.is_empty() && !word.eq_ignore_ascii_case("!important"))
            {
                if !words.is_empty() {
                    words.push(' ');
                }
                words.push_str(word);
            }
            words.make_ascii_lowercase();
            // Each trailing run of up to six words, shortest first; a name is
            // at most 64 bytes long.
            let starts = words.rmatch_indices(' ').take(5).map(|(at, _)| at + 1).chain([0]);
            for start in starts {
                let family = &words[start..];
                if family.len() > 64 {
                    break;
                }
                if is_font_name(family) {
                    name(family);
                }
            }
        }
    }
}

/// Where the `@font-face` rules of `css` are, at any depth, in order and
/// apart: each from its `@` to its closing brace (or the end of `css`). The
/// next is looked for after the end of the last, so the text is read once.
fn font_face_blocks(css: &str) -> Vec<std::ops::Range<usize>> {
    static FONT_FACE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)@font-face\s*\{").expect("@font-face pattern is valid"));
    if !css.contains('@') {
        return Vec::new();
    }
    let mut blocks = Vec::new();
    let mut from = 0;
    while let Some(face) = FONT_FACE.find_at(css, from) {
        let end = block_end(css, face.end());
        blocks.push(face.start()..end);
        if end >= css.len() {
            break;
        }
        // Past the closing brace, which is ASCII.
        from = end + 1;
    }
    blocks
}

/// Where the block whose body starts at `start` ends: its closing brace,
/// or the end of `css` when it is never closed.
fn block_end(css: &str, start: usize) -> usize {
    let bytes = css.as_bytes();
    let mut depth = 0usize;
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            quote @ (b'"' | b'\'') => {
                i += 1;
                i += string_end(&css[i..], quote as char) + 1;
            }
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' if depth == 0 => return i,
            b'}' => {
                depth -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    css.len()
}

/// An `@font-face` rule written out again from the body of one, and its
/// family's name in lower case: only
/// `font-family`, `src`, `font-weight`, `font-style`, `font-stretch`,
/// `font-display` and `unicode-range`, each only with a value of the shape
/// it allows; other descriptors are left out. `None` when the body holds an
/// escape, a nested block, a descriptor of the list with another value, or
/// no `font-family` or `src`.
fn font_face(body: &str) -> Option<(String, String)> {
    if body.contains(['\\', '{', '}']) {
        return None;
    }
    let mut family = None;
    let mut src = None;
    let mut others = Vec::new();
    for declaration in split_outside(body, b';') {
        let declaration = declaration.trim();
        if declaration.is_empty() {
            continue;
        }
        let (name, value) = declaration.split_once(':')?;
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        match name.as_str() {
            "font-family" => family = Some(font_name(value)?),
            "src" => src = Some(font_src(value)?),
            "font-weight" => others.push(format!("font-weight:{}", words_of(value, 2, font_weight)?)),
            "font-style" => others.push(format!("font-style:{}", font_style(value)?)),
            "font-stretch" => others.push(format!("font-stretch:{}", words_of(value, 2, font_stretch)?)),
            "font-display" => others.push(format!(
                "font-display:{}",
                one_of(value, &["auto", "block", "swap", "fallback", "optional"])?
            )),
            "unicode-range" => others.push(format!("unicode-range:{}", unicode_range(value)?)),
            _ => {}
        }
    }
    let family = family?;
    let mut rule = format!("@font-face{{font-family:\"{family}\";src:{}", src?);
    for other in others {
        rule.push(';');
        rule.push_str(&other);
    }
    rule.push('}');
    Some((family.to_ascii_lowercase(), rule))
}

/// `text` split at `separator` outside strings and parentheses.
fn split_outside(text: &str, separator: u8) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut parts = Vec::new();
    let (mut start, mut depth, mut i) = (0, 0i32, 0);
    while i < bytes.len() {
        match bytes[i] {
            quote @ (b'"' | b'\'') => {
                i += 1;
                i += string_end(&text[i..], quote as char) + 1;
                continue;
            }
            b'(' => depth += 1,
            b')' => depth -= 1,
            c if c == separator && depth == 0 => {
                parts.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(&text[start.min(text.len())..]);
    parts
}

/// A font's name, quoted or not, if it is shaped as one ([`is_font_name`]).
fn font_name(value: &str) -> Option<&str> {
    let name = quoted(value).unwrap_or(value);
    is_font_name(name).then_some(name)
}

/// The text of `value` if it is one string, quoted with `"` or `'`.
fn quoted(value: &str) -> Option<&str> {
    let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let inner = value[1..].strip_suffix(quote)?;
    (!inner.contains(['"', '\'', '\n', '\r', '\u{c}'])).then_some(inner)
}

/// A `src`: `url(…)` with an optional `format(…)` and `tech(…)` from the
/// lists, or `local(…)` with a font's name, apart by commas.
fn font_src(value: &str) -> Option<String> {
    let mut sources = Vec::new();
    for source in split_outside(value, b',') {
        let mut rest = source.trim();
        let mut out = String::new();
        if let Some(inner) = function(&mut rest, "local") {
            out = format!("local(\"{}\")", font_name(inner.trim())?);
        } else if let Some(inner) = function(&mut rest, "url") {
            let inner = inner.trim();
            let url = quoted(inner).unwrap_or(inner);
            if url.is_empty()
                || url.contains(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '(' | ')'))
            {
                return None;
            }
            // A font inside the sheet is kept only if it is one.
            if url
                .get(..5)
                .is_some_and(|scheme| scheme.eq_ignore_ascii_case("data:"))
                && !is_font_data(url)
            {
                return None;
            }
            out = format!("url(\"{url}\")");
            for name in ["format", "tech"] {
                rest = rest.trim_start();
                if let Some(inner) = function(&mut rest, name) {
                    let listed = split_outside(inner, b',')
                        .into_iter()
                        .map(|item| {
                            let item = item.trim();
                            let item = quoted(item).unwrap_or(item).to_ascii_lowercase();
                            FONT_FORMATS.contains(&item.as_str()).then_some(item)
                        })
                        .collect::<Option<Vec<_>>>()?;
                    let listed = listed
                        .iter()
                        .map(|item| format!("\"{item}\""))
                        .collect::<Vec<_>>();
                    out.push_str(&format!(" {name}({})", listed.join(",")));
                }
            }
        }
        if out.is_empty() || !rest.trim().is_empty() {
            return None;
        }
        sources.push(out);
    }
    Some(sources.join(","))
}

/// Whether a `data:` URL holds a font: of a font's type (`font/woff2`,
/// `application/font-woff`, `application/x-font-ttf`), with a `charset` or
/// not, in base64 whose bytes are one of the fonts [`sniff_binary`] knows.
fn is_font_data(url: &str) -> bool {
    let Some((header, encoded)) = url.split_once(',') else {
        return false;
    };
    let header = header.to_ascii_lowercase();
    let Some(header) = header
        .strip_prefix("data:")
        .and_then(|h| h.strip_suffix(";base64"))
    else {
        return false;
    };
    let mut parts = header.split(';');
    let subtype = |name: &str| {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'+'))
    };
    let font_type = parts.next().is_some_and(|mime| {
        mime.strip_prefix("font/")
            .or_else(|| mime.strip_prefix("application/x-font-"))
            .or_else(|| mime.strip_prefix("application/font-"))
            .is_some_and(subtype)
    });
    // Only a charset, which no secret hides in.
    let parameters = parts.all(|parameter| {
        parameter
            .strip_prefix("charset=")
            .is_some_and(|value| value.len() <= 20 && subtype(value))
    });
    if !font_type || !parameters || encoded.is_empty() || !is_base64(encoded) {
        return false;
    }
    let head = &encoded[..encoded.len().min(64)];
    STANDARD
        .decode(head)
        .ok()
        .and_then(|bytes| sniff_binary(&bytes))
        .is_some_and(|mime| mime.starts_with("font/"))
}

/// The inside of `name(…)` at the start of `rest`, which moves past it.
fn function<'a>(rest: &mut &'a str, name: &str) -> Option<&'a str> {
    // Bytes are compared: `rest` may start with any character (`微软雅黑`).
    let n = name.len();
    let bytes = rest.as_bytes();
    if bytes.get(n) != Some(&b'(') || !bytes[..n].eq_ignore_ascii_case(name.as_bytes()) {
        return None;
    }
    // Past the ASCII name and `(`, a character boundary.
    let after = &rest[n + 1..];
    // Its closing parenthesis, outside strings; no other may open inside.
    let bytes = after.as_bytes();
    let mut i = 0;
    let close = loop {
        match *bytes.get(i)? {
            quote @ (b'"' | b'\'') => i += 1 + string_end(&after[i + 1..], quote as char) + 1,
            b'(' => return None,
            b')' => break i,
            _ => i += 1,
        }
    };
    let inner = &after[..close];
    *rest = &after[close + 1..];
    Some(inner)
}

/// `value` if it is one to `most` words, each one `allowed` takes.
fn words_of(value: &str, most: usize, allowed: fn(&str) -> bool) -> Option<String> {
    let words: Vec<&str> = value.split_whitespace().collect();
    ((1..=most).contains(&words.len()) && words.iter().all(|word| allowed(word))).then(|| words.join(" "))
}

/// A word of `font-weight`: a keyword, or a number from 1 to 1000.
fn font_weight(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "normal" | "bold" | "bolder" | "lighter"
    ) || word.parse::<f32>().is_ok_and(|n| (1.0..=1000.0).contains(&n)) && word.len() <= 8
}

/// A word of `font-stretch`: a keyword, or a percentage.
fn font_stretch(word: &str) -> bool {
    const KEYWORDS: [&str; 10] = [
        "normal",
        "ultra-condensed",
        "extra-condensed",
        "condensed",
        "semi-condensed",
        "semi-expanded",
        "expanded",
        "extra-expanded",
        "ultra-expanded",
        "auto",
    ];
    KEYWORDS.contains(&word.to_ascii_lowercase().as_str())
        || word
            .strip_suffix('%')
            .is_some_and(|n| n.len() <= 8 && n.parse::<f32>().is_ok_and(|n| (0.0..=1000.0).contains(&n)))
}

/// `font-style`: `normal`, `italic`, or `oblique` with up to two angles.
fn font_style(value: &str) -> Option<String> {
    let words: Vec<&str> = value.split_whitespace().collect();
    let (first, angles) = words.split_first()?;
    let first = first.to_ascii_lowercase();
    let angle = |word: &&str| {
        word.strip_suffix("deg")
            .is_some_and(|n| n.len() <= 8 && n.parse::<f32>().is_ok_and(|n| (-90.0..=90.0).contains(&n)))
    };
    match first.as_str() {
        "normal" | "italic" if angles.is_empty() => Some(first),
        "oblique" if angles.len() <= 2 && angles.iter().all(angle) => Some(words.join(" ")),
        _ => None,
    }
}

/// `value` if it is one of `allowed`, in any case.
fn one_of(value: &str, allowed: &[&str]) -> Option<String> {
    let value = value.to_ascii_lowercase();
    allowed.contains(&value.as_str()).then_some(value)
}

/// A `unicode-range`: ranges like `U+0000-00FF`, `U+0131` or `U+4??`, apart
/// by commas.
fn unicode_range(value: &str) -> Option<String> {
    let ranges = value
        .split(',')
        .map(|range| {
            let range = range.trim();
            let digits = range.strip_prefix("U+").or_else(|| range.strip_prefix("u+"))?;
            let (low, high) = digits.split_once('-').unwrap_or((digits, ""));
            let hex = |part: &str, wild: bool| {
                (1..=6).contains(&part.len())
                    && part.bytes().all(|b| b.is_ascii_hexdigit() || (wild && b == b'?'))
            };
            let fits = if high.is_empty() {
                hex(low, true)
            } else {
                hex(low, false) && hex(high, false)
            };
            fits.then(|| range.to_ascii_uppercase())
        })
        .collect::<Option<Vec<_>>>()?;
    Some(ranges.join(","))
}

/// The formats and technologies a web font's `src` names.
const FONT_FORMATS: [&str; 16] = [
    "woff2",
    "woff",
    "truetype",
    "opentype",
    "embedded-opentype",
    "svg",
    "collection",
    "woff2-variations",
    "woff-variations",
    "truetype-variations",
    "opentype-variations",
    "variations",
    "color-colrv0",
    "color-colrv1",
    "color-svg",
    "features-opentype",
];

/// Whether a string is shaped as a font's name: up to six words of up to 24
/// ASCII letters, or numbers of up to two digits, apart by single spaces or
/// hyphens. A key, a token or a sentence with punctuation is not one.
fn is_font_name(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && text.split([' ', '-']).count() <= 6
        && text.split([' ', '-']).all(|word| {
            (1..=24).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_alphabetic())
                || (1..=2).contains(&word.len()) && word.bytes().all(|b| b.is_ascii_digit())
        })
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
            b'\\' => i += 2,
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
        [_, _, _, _, b'f', b't', b'y', b'p', b'a', b'v', b'i', b'f', ..] => "image/avif",
        // ICO holds metadata of its own, which is not read out: it is not kept.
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
    use crate::redact::MASK;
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

    /// The `@font-face` rules of another origin's stylesheet as written out
    /// again, whatever families the page uses.
    fn rebuilt(css: &str) -> Option<String> {
        let css = without_comments(css);
        let rules: Vec<String> = font_face_blocks(&css)
            .into_iter()
            .filter(|block| block.end < css.len())
            .filter_map(|block| {
                let open = block.start + css[block.start..].find('{')?;
                font_face(&css[open + 1..block.end]).map(|(_, rule)| rule)
            })
            .collect();
        (!rules.is_empty()).then(|| rules.join("\n"))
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
    fn a_panic_while_an_assets_url_is_checked_leaves_no_dry_run_behind() {
        // The check (`url_pass_changes`) runs the URL pass as a dry run: a
        // panic in it skipped putting the flag and the count back, and the
        // redactor remembered nothing from then on.
        let mut r = Redactor::new();
        let _ = r.redact_text("password=hunter22");
        let url = "https://cdn.test/a.png";
        let mut page = page_naming(&mut r, &[url]);
        let count = r.count();
        r.panic_in = Some(crate::redact::Reading::Main);
        r.panic_if = Some(|r| r.dry_run);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            r.redact_replay_event(&mut page, png_asset(url))
        }));
        assert!(panicked.is_err());
        assert_eq!((r.dry_run, r.nesting, r.count()), (false, 0, count));
        (r.panic_in, r.panic_if) = (None, None);
        assert!(r.redact_replay_event(&mut page, png_asset(url)).is_some());
        let _ = r.redact_text("token=abcdef123456ghij");
        assert_eq!(r.redact_text("see abcdef123456ghij"), "see [redacted]");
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
    fn each_srcset_candidate_is_named_and_redacted() {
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
    fn a_srcset_gets_the_text_pass_whole_and_names_only_what_comes_out() {
        // A reviewer's cases: secrets the URL pass leaves and the text pass
        // finds. They come out as on main, and the asset of the URL as
        // written is not kept, as the address the replay names is another.
        for (url, secret) in [
            ("https://cdn.test/u/4111111111111111/a.png", "4111111111111111"),
            ("https://cdn.test/a.png?passwd=hunter22", "hunter22"),
            ("https://user:pa55w0rd@cdn.test/a.png", "pa55w0rd"),
            (
                "https://cdn.test/eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig_abcdEFGH12/a.png",
                "sig_abcdEFGH12",
            ),
        ] {
            for tag in ["img", "source", "div"] {
                let mut r = Redactor::new();
                let mut page = ReplayPage::new();
                let snapshot = json!({"type": 2, "timestamp": 1, "data": {"node": {"type": 0, "id": 1, "childNodes": [
                    {"type": 2, "id": 2, "tagName": tag, "attributes": {"srcset": format!("{url} 1x")}, "childNodes": []}
                ]}}});
                let kept = r.redact_replay_event(&mut page, snapshot).unwrap();
                let srcset = kept["data"]["node"]["childNodes"][0]["attributes"]["srcset"]
                    .as_str()
                    .unwrap();
                assert!(!srcset.contains(secret), "{tag}: {srcset}");
                assert!(
                    r.redact_replay_event(&mut page, png_asset(url)).is_none(),
                    "{tag}: {url}"
                );
            }
        }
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
        let cases: [(&[u8], Option<&str>); 13] = [
            (PNG, Some("image/png")),
            (b"\xff\xd8\xff\xe0", Some("image/jpeg")),
            (b"GIF89a..", Some("image/gif")),
            (b"RIFF\0\0\0\0WEBPVP8 ", Some("image/webp")),
            (b"\0\0\0\x20ftypavif", Some("image/avif")),
            (b"\0\0\x01\0\x01\0", None),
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
            {"type": 2, "id": 2, "tagName": "link", "attributes": {"rel": "stylesheet", "href": "https://fonts.test/css?family=A"}, "childNodes": []},
            {"type": 2, "id": 3, "tagName": "p", "attributes": {"style": "font: 700 1rem/1.4 'A', sans-serif"}, "childNodes": []}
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
            "@font-face{{font-family:A;src:url(\"{font}\")}} .a{{background:url(https://cdn.test/b.png?token=SECRETTOK2)}}"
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
    fn another_origins_font_faces_are_rebuilt() {
        // Google Fonts' shape, with what else a CDN sheet holds around it.
        let css = "/* SECRETC1 */ @font-face {\n  font-family: 'Roboto Web';\n  font-style: normal;\n  font-weight: 100 900;\n  font-display: swap;\n  src: local(\"Roboto\"), url(https://cdn.test/r.woff2) format('woff2'), url(\"https://cdn.test/r.woff\") format(\"woff\") tech(variations);\n  unicode-range: U+0000-00FF, U+0131, u+4??;\n  size-adjust: 90%;\n  ascent-override: SECRETC2;\n}\n.a::after{content:\"Logged in as Jane Doe\"} :root{--k:SECRETC3} @media print{@font-face{font-family:x;src:url(y)}}";
        assert_eq!(
            rebuilt(css).as_deref(),
            Some(
                "@font-face{font-family:\"Roboto Web\";src:local(\"Roboto\"),url(\"https://cdn.test/r.woff2\") format(\"woff2\"),url(\"https://cdn.test/r.woff\") format(\"woff\") tech(\"variations\");font-style:normal;font-weight:100 900;font-display:swap;unicode-range:U+0000-00FF,U+0131,U+4??}\n@font-face{font-family:\"x\";src:url(\"y\")}"
            )
        );
        // An @font-face with anything of the list in another shape is left
        // out whole; so is one without a family or a source.
        for face in [
            "font-family:\"api_key=Zx81Kq0Pw2\";src:url(a.woff2)",
            "font-family:\"sk live 51HxyzABCDEF0123456789abcd\";src:url(a.woff2)",
            "font-family:\"Inter\\3b x\";src:url(a.woff2)",
            "font-family:\"A\",\"B\";src:url(a.woff2)",
            "font-family:A;src:url(a.woff2) format(\"secret words\")",
            "font-family:A;src:url(a.woff2) format(woff2) SECRET",
            "font-family:A;src:url(\"a.woff2?x=\\\"SECRET\")",
            "font-family:A;src:url(a\"b.woff2)",
            "font-family:A;src:url(a.woff2(x))",
            "font-family:A;src:local(\"Logged in as Jane Doe, id 42\")",
            "font-family:A;src:url(a.woff2);font-weight:SECRET",
            "font-family:A;src:url(a.woff2);font-style:oblique SECRET",
            "font-family:A;src:url(a.woff2);unicode-range:U+SECRET",
            "font-family:A;src:url(a.woff2);font-display:SECRET",
            "font-family:A;font-weight:400",
            "src:url(a.woff2)",
            "font-family:A;src:url(a.woff2);x:{y}",
        ] {
            let css = format!("@font-face{{{face}}}");
            assert_eq!(rebuilt(&css), None, "{css}");
        }
        // Nothing else is a face to rebuild (the rest of the sheet gets the
        // CSS pass; see a_cdn_stylesheet_gets_the_css_pass_of_the_pages_own).
        for css in [
            ".a{--k:\"x\\\" api_key=SECRETV1\"} .b::after{content:\"api_key=SECRETV2\"}",
            ".a::after{content:\"a\\\nSECRETNL1\"} .b::after{content:\"x\nSECRETNL2\"}",
            ".a{--k:plain SECRETW1 words}",
            ".fa-x::before{content:\"\\f00d\"} .q{quotes:\"\\201C\" \"\\201D\"}",
            ":root{--tw-ring-color:rgb(59 130 246 / 0.5);--tw-content:''}",
            ".fa{font-family:\"Font Awesome 6 Free\",sans-serif}",
            ".a{background:image-set(\"x.png\" 1x, \")\" \"Logged in as Jane Doe\")}",
            ".a{background:url(x\"y.png) .b::after{content:\"Logged in as Jane Doe\"}",
            ".a{background:url(https://x.test/a.png?\\74 oken=SECRETH1)}",
            "@import \"https://x.test/t.css\\3f token\\3d SECRETH8\";",
            "@font-face{font-family:A;src:url(a.woff2)",
        ] {
            assert_eq!(rebuilt(css), None, "{css}");
        }
        // A `@font-face` in a block is one too.
        assert_eq!(
            rebuilt("@supports (x){@font-face{font-family:A;src:url(a)}}").as_deref(),
            Some("@font-face{font-family:\"A\";src:url(\"a\")}")
        );
    }

    #[test]
    fn any_characters_in_an_at_font_face_are_read_without_a_panic() {
        for face in [
            "font-family:A;src:微软雅黑",
            "font-family:A;src:lo微al(B)",
            "font-family:A;src:url(a.woff2) 微软雅黑(woff2)",
            "font-family:A;src:url(a.woff2) fé(woff2)",
            "font-family:微软雅黑;src:url(a.woff2)",
            "font-family:A;src:local(é),url(a.woff2) format(ü)",
            "font-family:A;src:ur\u{301}l(a)",
            "font-family:A;src:tech(é",
        ] {
            let css = format!("@font-face{{{face}}} .é{{font-family:A}}");
            assert_eq!(rebuilt(&css), None, "{css}");
            families_named(&css, |_| {});
        }
        assert_eq!(
            rebuilt("@font-face{font-family:A;src:url(https://cdn.test/é.woff2)}").as_deref(),
            Some("@font-face{font-family:\"A\";src:url(\"https://cdn.test/é.woff2\")}")
        );
    }

    #[test]
    fn the_at_font_face_rebuild_never_panics() {
        // Pieces of @font-face rules, multi-byte characters among them,
        // put together at random, and cut at random bytes.
        const PIECES: [&str; 40] = [
            "@font-face",
            "{",
            "}",
            ";",
            ":",
            ",",
            "(",
            ")",
            "\"",
            "'",
            "\\",
            "/*",
            "*/",
            " ",
            "\n",
            "font-family",
            "src",
            "url",
            "local",
            "format",
            "tech",
            "font-weight",
            "font-style",
            "unicode-range",
            "U+",
            "0-7F",
            "woff2",
            "oblique",
            "10deg",
            "微软雅黑",
            "é",
            "ü",
            "🙂",
            "data:font/woff2;base64,d09GMg==",
            "@media",
            "--k",
            "font",
            "var(",
            "Roboto Web",
            "!important",
        ];
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..20_000 {
            let mut css = String::new();
            for _ in 0..(next() % 40) {
                css.push_str(PIECES[(next() % PIECES.len() as u64) as usize]);
            }
            let _ = rebuilt(&css);
            families_named(&css, |_| {});
            let bytes = css.as_bytes();
            let cut = (next() as usize) % (bytes.len() + 1);
            let cut = String::from_utf8_lossy(&bytes[..cut]).into_owned();
            let _ = rebuilt(&cut);
            families_named(&cut, |_| {});
        }
    }

    #[test]
    fn a_cdn_font_is_kept_only_for_a_family_the_page_uses() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let snapshot = json!({"type": 2, "timestamp": 1, "data": {"node": {"type": 0, "id": 1, "childNodes": [
            {"type": 2, "id": 2, "tagName": "link", "attributes": {"rel": "stylesheet", "href": "https://cdn.test/f.css"}, "childNodes": []},
            {"type": 2, "id": 3, "tagName": "style", "attributes": {}, "childNodes": [
                {"type": 3, "id": 4, "textContent": ":root{--brand:\"Roboto Web\",sans-serif} h1{font-family:var(--brand)} @font-face{font-family:\"Icons\";src:url(i.woff2)}"}
            ]}
        ]}}});
        r.redact_replay_event(&mut page, snapshot).unwrap();
        // Roboto Web is used, through a custom property; the icon font by
        // the CDN's own rules, which come with it; an @font-face names a
        // family it does not use, and Unused is named nowhere.
        let css = "@font-face{font-family:\"Roboto Web\";src:url(https://cdn.test/r.woff2)} @font-face{font-family:Icons;src:url(https://cdn.test/i.woff2)} @font-face{font-family:Unused;src:url(https://cdn.test/u.woff2)} .fa{font-family:Icons}";
        let kept = r
            .redact_replay_event(
                &mut page,
                asset("https://cdn.test/f.css", json!({"type": "text/css", "text": css})),
            )
            .unwrap();
        assert_eq!(
            kept["data"]["payload"]["text"],
            "@font-face{font-family:\"Roboto Web\";src:url(\"https://cdn.test/r.woff2\")} @font-face{font-family:\"Icons\";src:url(\"https://cdn.test/i.woff2\")}  .fa{font-family:Icons}"
        );
        let font = |url: &str| {
            asset(
                url,
                json!({"type": "font/woff2", "data": STANDARD.encode(b"wOF2xxxx")}),
            )
        };
        assert!(
            r.redact_replay_event(&mut page, font("https://cdn.test/r.woff2"))
                .is_some()
        );
        assert!(
            r.redact_replay_event(&mut page, font("https://cdn.test/i.woff2"))
                .is_some()
        );
        assert!(
            r.redact_replay_event(&mut page, font("https://cdn.test/u.woff2"))
                .is_none()
        );
        // A sheet that holds only faces of families nobody uses is not embedded.
        let css = "@font-face{font-family:Unused;src:url(https://cdn.test/u.woff2)}";
        let event = asset("https://cdn.test/f.css", json!({"type": "text/css", "text": css}));
        assert!(r.redact_replay_event(&mut page, event).is_none());
    }

    #[test]
    fn a_font_in_a_data_url_is_kept_only_if_it_is_one() {
        let font = STANDARD.encode(b"wOF2\0\0\0\0rest");
        assert!(
            rebuilt(&format!(
                "@font-face{{font-family:A;src:url(data:font/woff2;base64,{font})}}"
            ))
            .is_some()
        );
        for src in [
            format!("data:font/woff2;base64,{}", STANDARD.encode(b"api_key=SECRETD1")),
            "data:font/woff2,SECRETD2".to_string(),
            "data:text/plain;base64,U0VDUkVURDM=".to_string(),
            format!("data:font/woff2;base64,{font}x"),
        ] {
            let css = format!("@font-face{{font-family:A;src:url({src})}}");
            assert_eq!(rebuilt(&css), None, "{css}");
        }
    }

    #[test]
    fn a_dropped_asset_counts_nothing_and_teaches_nothing() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        // The page reads `to\6b en` as `token`, and asks for the unescaped URL.
        let snapshot = json!({"type": 2, "timestamp": 1, "data": {"node": {"type": 0, "id": 1, "childNodes": [
            {"type": 2, "id": 2, "tagName": "div", "attributes": {"style": "background:url(https://cdn.test/a.png?to\\6b en=Zq8Kd0Lm3NwP)"}, "childNodes": []}
        ]}}});
        r.redact_replay_event(&mut page, snapshot).unwrap();
        let before = r.count();
        let event = asset(
            "https://cdn.test/a.png?token=Zq8Kd0Lm3NwP",
            json!({"type": "image/png", "data": STANDARD.encode(PNG)}),
        );
        assert!(r.redact_replay_event(&mut page, event).is_none());
        assert_eq!(r.count(), before);
        assert_eq!(r.memory.mask_in("x Zq8Kd0Lm3NwP x", crate::redact::MASK).1, 0);
    }

    #[test]
    fn a_font_in_a_data_url_has_a_fonts_type() {
        let font = STANDARD.encode(b"wOF2\0\0\0\0rest");
        for header in [
            "font/woff2",
            "FONT/WOFF2",
            "application/font-woff",
            "application/x-font-ttf",
            "font/woff2;charset=utf-8",
        ] {
            let css = format!("@font-face{{font-family:A;src:url(data:{header};base64,{font})}}");
            assert!(rebuilt(&css).is_some(), "{css}");
        }
        for header in [
            "font/woff2;token=Zx81Kq0Pw2LmNb7Vc6Xz",
            "font/woff2;token=sk_live_51HxyzABCDEF0123456789abcd",
            "font/woff2;sk_live_51HxyzABCDEF0123456789abcd",
            "font/woff2;user=jane.doe@example.com",
            "?token=Zx81Kq0Pw2LmNb7Vc6Xz",
            "Hunter22Secret",
            "",
            "font/",
            "application/octet-stream",
            "text/plain",
            "font/woff2;charset=Zx81Kq0Pw2LmNb7Vc6Xz0123",
        ] {
            let css = format!("@font-face{{font-family:A;src:url(data:{header};base64,{font})}}");
            assert_eq!(rebuilt(&css), None, "{css}");
        }
    }

    #[test]
    fn a_remembered_secret_in_any_encoding_lets_no_asset_through() {
        let secrets = [
            "correct horse battery",
            "Hunter22/Secret==",
            "Zq8Kd0Lm3NwP",
            "p@ss:w0rd!x",
        ];
        for secret in secrets {
            let escaped: String = secret
                .bytes()
                .map(|b| {
                    if b.is_ascii_alphanumeric() {
                        (b as char).to_string()
                    } else {
                        format!("%{b:02X}")
                    }
                })
                .collect();
            let all: String = secret.bytes().map(|b| format!("%{b:02X}")).collect();
            let twice = escaped.replace('%', "%25");
            let urls = [
                format!("https://cdn.test/a.png?q={secret}"),
                format!("https://cdn.test/a.png?q={escaped}"),
                format!("https://cdn.test/a.png?q={}", secret.replace(' ', "+")),
                format!("https://cdn.test/a.png?q={all}"),
                format!("https://cdn.test/a.png?q={twice}"),
                format!("https://cdn.test/a.png?{escaped}"),
                format!("https://cdn.test/a.png#q={escaped}"),
                format!("https://cdn.test/a.png#{escaped}"),
                format!("https://cdn.test/u/{escaped}/a.png"),
                format!("https://cdn.test/a.png?q=x,{escaped}"),
                format!("https://cdn.test/a.png?next=%2Fcb%3Fq%3D{twice}"),
            ];
            for url in urls.iter().filter(|url| !url.contains(' ')) {
                for (attribute, learn_first) in
                    [("style", true), ("style", false), ("src", false), ("src", true)]
                {
                    let mut r = Redactor::new();
                    let learn = |r: &mut Redactor| r.redact_json(&mut json!({"password": secret}));
                    if learn_first {
                        learn(&mut r);
                    }
                    let mut page = ReplayPage::new();
                    let value = if attribute == "style" {
                        format!("background:url('{url}')")
                    } else {
                        url.clone()
                    };
                    let tag = if attribute == "style" { "div" } else { "img" };
                    let snapshot = json!({"type": 2, "timestamp": 1, "data": {"node": {"type": 0, "id": 1, "childNodes": [
                        {"type": 2, "id": 2, "tagName": tag, "attributes": {attribute: value}, "childNodes": []}
                    ]}}});
                    r.redact_replay_event(&mut page, snapshot).unwrap();
                    if !learn_first {
                        learn(&mut r);
                    }
                    if !r.url_changed(url).is_some_and(|changed| &changed != url) {
                        continue;
                    }
                    let (count, remembered) = (r.count(), r.memory.len());
                    let event = asset(url, json!({"type": "image/png", "data": STANDARD.encode(PNG)}));
                    assert!(
                        r.redact_replay_event(&mut page, event).is_none(),
                        "{attribute} {learn_first} {url}"
                    );
                    assert_eq!((r.count(), r.memory.len()), (count, remembered), "{url}");
                }
            }
        }
    }

    #[test]
    fn reading_the_families_of_a_large_sheet_is_linear() {
        // A second at most, optimised; read twice over (quadratically), any
        // of these took minutes. An unoptimised build is several times slower.
        let limit = std::time::Duration::from_secs(if cfg!(debug_assertions) { 6 } else { 1 });
        for (name, css) in [
            ("unclosed @font-face{", "@font-face{".repeat(1 << 20 >> 4)),
            ("unclosed @font-face{a", "@font-face{a".repeat(1 << 20 >> 4)),
            ("@font-face{font:a}", "@font-face{font:a}".repeat(1 << 20 >> 4)),
            (
                "@font-face{}a{font:b}",
                "@font-face{}a{font:b}".repeat(1 << 20 >> 4),
            ),
            ("@font-face{\"", "@font-face{\"".repeat(1 << 20 >> 4)),
            (
                "a{font:b c d e f g h}",
                "a{font:b c d e f g h}".repeat(1 << 20 >> 4),
            ),
            ("--x: words", format!("a{{--x:{}}}", "ab ".repeat(1 << 20 >> 2))),
        ] {
            let start = std::time::Instant::now();
            families_named(&css, |_| {});
            let _ = rebuilt(&css);
            let _ = stylesheet_asset(&ReplayPage::new(), &css, &mut |p| p.to_string());
            let took = start.elapsed();
            assert!(took < limit, "{name}: {took:?}");
        }
    }

    #[test]
    fn a_masked_elements_style_names_no_family() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let snapshot = json!({"type": 2, "timestamp": 1, "data": {"node": {"type": 0, "id": 1, "childNodes": [
            {"type": 2, "id": 2, "tagName": "div", "attributes": {"data-stepcast-mask": "", "style": "font-family:Roboto Web"}, "childNodes": []}
        ]}}});
        r.redact_replay_event(&mut page, snapshot).unwrap();
        let css = "@font-face{font-family:\"Roboto Web\";src:url(https://cdn.test/r.woff2)}";
        let event = asset("https://cdn.test/f.css", json!({"type": "text/css", "text": css}));
        assert!(r.redact_replay_event(&mut page, event).is_none());
    }

    /// A page with a stylesheet `<link>` to `href`, and `own` as its own CSS.
    fn page_linking(r: &mut Redactor, href: &str, own: &str) -> ReplayPage {
        let mut page = ReplayPage::new();
        let snapshot = json!({"type": 2, "timestamp": 1, "data": {"node": {"type": 0, "id": 1, "childNodes": [
            {"type": 2, "id": 2, "tagName": "link", "attributes": {"rel": "stylesheet", "href": href}, "childNodes": []},
            {"type": 2, "id": 3, "tagName": "style", "attributes": {}, "childNodes": [
                {"type": 3, "id": 4, "textContent": own, "isStyle": true}
            ]}
        ]}}});
        r.redact_replay_event(&mut page, snapshot).unwrap();
        page
    }

    #[test]
    fn a_cdn_stylesheet_gets_the_css_pass_of_the_pages_own() {
        // A CDN's stylesheet comes with its rules, which get exactly what
        // the page's own CSS gets: tokens in URLs and strings are masked, the
        // rest is kept. What earlier rounds and their reviewers tried, among
        // them, comes out as it would from the page's own <style>.
        let href = "https://cdn.test/app.css";
        for css in [
            ".a{background:url(https://cdn.test/b.png?token=SECRETTOK2)} .c{color:red}",
            ".a{background-image:url('/img/bg.png?sig=Zx81Kq0Pw2&x=1')}",
            ".b::after{content:\"sk_live_51HxyzABCDEF0123456789abcd\"}",
            ":root{--u:'/p?access_token=SECRET2'}",
            "@import \"https://cdn.test/x.css?sig=SECRET2\"; .a{color:blue}",
            ".a{--k:\"x\\\" api_key=SECRETV1\"} .b::after{content:\"api_key=SECRETV2\"}",
            ".a::after{content:\"a\\\nSECRETNL1\"} .b::after{content:\"x\nSECRETNL2\"}",
            ".fa-x::before{content:\"\\f00d\"} .q{quotes:\"\\201C\" \"\\201D\"}",
            ":root{--tw-ring-color:rgb(59 130 246 / 0.5);--tw-content:''}",
            ".a{background:image-set(\"x.png\" 1x, \")\" \"Logged in as Jane Doe\")}",
            ".a{background:url(x\"y.png) .b::after{content:\"Logged in as Jane Doe\"}",
            ".a{background:url(https://x.test/a.png?\\74 oken=SECRETH1)}",
            "@import \"https://x.test/t.css\\3f token\\3d SECRETH8\";",
            "/* api_key=SECRETC1 */ .a{color:red}",
        ] {
            let mut r = Redactor::new();
            let mut page = page_linking(&mut r, href, "");
            let kept = r
                .redact_replay_event(&mut page, asset(href, json!({"type": "text/css", "text": css})))
                .unwrap_or_else(|| panic!("{css}"));
            let text = kept["data"]["payload"]["text"].as_str().unwrap();
            // The same CSS in the page's own <style>, in a session of its own.
            let mut own = Redactor::new();
            let mut own_page = ReplayPage::new();
            let snapshot = json!({"type": 2, "timestamp": 1, "data": {"node": {"type": 0, "id": 1, "childNodes": [
                {"type": 2, "id": 2, "tagName": "link", "attributes": {"rel": "stylesheet", "href": href}, "childNodes": []},
                {"type": 2, "id": 3, "tagName": "style", "attributes": {}, "childNodes": [
                    {"type": 3, "id": 4, "textContent": without_comments(css), "isStyle": true}
                ]}
            ]}}});
            let out = own.redact_replay_event(&mut own_page, snapshot).unwrap();
            let expected = out["data"]["node"]["childNodes"][1]["childNodes"][0]["textContent"]
                .as_str()
                .unwrap()
                .to_string();
            // At least as strict: nothing the page's own CSS loses is kept,
            // and its strings get the text pass too.
            for secret in [
                "SECRETTOK2",
                "Zx81Kq0Pw2",
                "sk_live_51Hxyz",
                "SECRET2",
                "SECRETH1",
            ] {
                assert!(
                    expected.contains(secret) || !text.contains(secret),
                    "{css} -> {text}"
                );
            }
            // With no strings or escapes, exactly what the page's own CSS gets.
            if !css.contains(['"', '\'', '\\']) {
                assert_eq!(text, expected, "{css}");
            }
            assert!(
                !text.contains("SECRETV1") && !text.contains("SECRETV2"),
                "{css} -> {text}"
            );
            // (A URL whose `?` and `=` are escapes, SECRETH8's, is read as
            // written, as in the page's own CSS.)
            for secret in [
                "SECRETTOK2",
                "Zx81Kq0Pw2",
                "sk_live_51Hxyz",
                "SECRET2",
                "SECRETC1",
            ] {
                assert!(!text.contains(secret), "{css} -> {text}");
            }
        }
    }

    /// [`rules_only`] with the preludes as they are.
    fn rules(css: &str) -> String {
        rules_only(&without_cdo_cdc(css), &mut |prelude| prelude.to_string())
    }

    #[test]
    fn what_is_outside_a_cdn_stylesheets_rules_is_left_out() {
        assert_eq!(
            rules(
                "api_key=SECRETJ1; .a{color:red} @charset \"utf-8\"; password: hunter2; .b{x:y} trailing SECRETJ2"
            ),
            " .a{color:red} @charset \"utf-8\"; .b{x:y}"
        );
        // In a list of rules, the same; in a rule's own block, nothing changes.
        assert_eq!(
            rules("@media (min-width:1px){token=SECRETJ3; .a{b:c}} .d{e:f; g}"),
            "@media (min-width:1px){ .a{b:c}} .d{e:f; g}"
        );
        // Only the at-rule statements a stylesheet keeps; no block without a
        // selector; `@scope`, whose block holds declarations, whole.
        assert_eq!(
            rules(
                "@import \"a.css\"; @namespace svg url(x); @layer a, b; @secret SECRETJ4; @layering x; .a{b:c}"
            ),
            "@import \"a.css\"; @namespace svg url(x); @layer a, b; .a{b:c}"
        );
        assert_eq!(rules("{api_key:SECRETJ5} .a{b:c}"), " .a{b:c}");
        // A block at-rule the CSSOM does not know goes; known ones stay whole.
        assert_eq!(rules("@secret-thing x{api_key:SECRETJ7} .c{d:e}"), " .c{d:e}");
        assert_eq!(
            rules("@keyframes spin{from{a:b}to{a:c}} @-webkit-keyframes s{0%{a:b}} @page{margin:0}"),
            "@keyframes spin{from{a:b}to{a:c}} @-webkit-keyframes s{0%{a:b}} @page{margin:0}"
        );
        assert_eq!(
            rules("@scope (.card){color:red; .t{b:c}}"),
            "@scope (.card){color:red; .t{b:c}}"
        );
        // `<!--` and `-->` around a sheet go, outside strings and blocks.
        assert_eq!(rules("<!-- .a{b:c} -->"), " .a{b:c} ");
        assert_eq!(
            rules(".a::after{content:\"<!--\"}"),
            ".a::after{content:\"<!--\"}"
        );
        // A `;` in a string, in parentheses or a block never closed.
        assert_eq!(rules(".a[x=\";\"]{b:c}"), ".a[x=\";\"]{b:c}");
        assert_eq!(rules(".a{b:url(x;y)"), ".a{b:url(x;y)");
        let href = "https://cdn.test/app.css";
        for (css, kept_text) in [
            ("api_key=SECRETJ1; .a{color:red}", " .a{color:red}"),
            // Junk in a selector (no `;` to end it) gets the text pass.
            ("api_key=SECRETJ6 .a{color:red}", ""),
        ] {
            let mut r = Redactor::new();
            let mut page = page_linking(&mut r, href, "");
            let kept = r
                .redact_replay_event(&mut page, asset(href, json!({"type": "text/css", "text": css})))
                .unwrap();
            let text = kept["data"]["payload"]["text"].as_str().unwrap();
            assert!(!text.contains("SECRETJ"), "{css} -> {text}");
            if !kept_text.is_empty() {
                assert_eq!(text, kept_text);
            }
        }
    }

    #[test]
    fn escapes_outside_strings_and_crlf_continuations_in_a_cdn_stylesheet_are_read() {
        let href = "https://cdn.test/app.css";
        for css in [
            ".a::after{content:\"api_\\\r\nkey=SECRETE3\"}",
            ":root{--k:\\61 pi_key\\3d SECRETE4}",
            ".a{background:url(https://cdn.test/a.png\\3f token\\3d SECRETE5)}",
            ".a{font-family:\\61 pi_key\\3d SECRETE6}",
            ".a{color:red;grid-area:pass\\word\\3a  hunter2SECRET}",
        ] {
            let mut r = Redactor::new();
            let mut page = page_linking(&mut r, href, "");
            let kept = r
                .redact_replay_event(&mut page, asset(href, json!({"type": "text/css", "text": css})))
                .unwrap();
            let text = kept["data"]["payload"]["text"].as_str().unwrap();
            assert!(!text.contains("SECRET"), "{css:?} -> {text:?}");
        }
    }

    #[test]
    fn an_escaped_secret_in_a_cdn_stylesheets_string_is_masked_whole() {
        let href = "https://cdn.test/app.css";
        for css in [
            ".a::after{content:\"\\61 pi_key=SECRETE1\"}",
            ".a::after{content:\"api_\\\nkey=SECRETE2\"}",
            ".a::after{content:'pass\\word: hunter2SECRET'}",
        ] {
            let mut r = Redactor::new();
            let mut page = page_linking(&mut r, href, "");
            let kept = r
                .redact_replay_event(&mut page, asset(href, json!({"type": "text/css", "text": css})))
                .unwrap();
            let text = kept["data"]["payload"]["text"].as_str().unwrap();
            assert!(!text.contains("SECRET"), "{css} -> {text}");
            assert!(text.contains(MASK), "{css} -> {text}");
        }
        // An escape that reads as nothing secret is kept as written.
        let mut r = Redactor::new();
        let mut page = page_linking(&mut r, href, "");
        let css = ".fa::before{content:\"\\f00d\"}";
        let kept = r
            .redact_replay_event(&mut page, asset(href, json!({"type": "text/css", "text": css})))
            .unwrap();
        assert_eq!(kept["data"]["payload"]["text"], css);
    }

    #[test]
    fn what_a_cdn_stylesheet_shows_through_content_gets_the_text_pass() {
        let href = "https://cdn.test/app.css";
        let mut r = Redactor::new();
        let mut page = page_linking(&mut r, href, "");
        let css = ".note::after{content:\" api_key=SECRETCONTENT1 shown\"} .q{quotes:'password: hunter2SECRET' '\\201D'} .fa::before{content:\"\\f00d\"} .u{background:url(\"https://cdn.test/a.png\")}";
        let kept = r
            .redact_replay_event(&mut page, asset(href, json!({"type": "text/css", "text": css})))
            .unwrap();
        let text = kept["data"]["payload"]["text"].as_str().unwrap();
        assert!(
            !text.contains("SECRETCONTENT1") && !text.contains("hunter2SECRET"),
            "{text}"
        );
        assert!(
            text.contains("content:\"\\f00d\"") && text.contains("url(\"https://cdn.test/a.png\")"),
            "{text}"
        );
        assert!(text.contains(".note::after{content:\""), "the rule stays: {text}");
    }

    #[test]
    fn a_cdn_stylesheets_rules_come_with_it_and_its_masked_parts_do_not() {
        let mut r = Redactor::new();
        let href = "https://cdn.test/app.css";
        let mut page = page_linking(&mut r, href, "body{font-family:Inter}");
        let css = "@font-face{font-family:Inter;src:url(https://cdn.test/i.woff2);ascent-override:SECRETA1} .grid{display:grid;gap:8px} @media (min-width:600px){.grid{grid-template-columns:1fr 1fr}} .hero{background:url(https://cdn.test/h.jpg?token=SECRETTOK3)}";
        let kept = r
            .redact_replay_event(&mut page, asset(href, json!({"type": "text/css", "text": css})))
            .unwrap();
        let text = kept["data"]["payload"]["text"].as_str().unwrap();
        assert!(
            text.starts_with("@font-face{font-family:\"Inter\";src:url(\"https://cdn.test/i.woff2\")}"),
            "{text}"
        );
        assert!(
            text.contains(
                ".grid{display:grid;gap:8px} @media (min-width:600px){.grid{grid-template-columns:1fr 1fr}}"
            ),
            "{text}"
        );
        assert!(
            !text.contains("SECRETA1") && !text.contains("SECRETTOK3"),
            "{text}"
        );
        // The image the hero names, its URL redacted, is not the page's to keep.
        assert!(
            r.redact_replay_event(&mut page, png_asset("https://cdn.test/h.jpg?token=SECRETTOK3"))
                .is_none()
        );
        // Only faces, none of them used: nothing to embed.
        let event = asset(
            href,
            json!({"type": "text/css", "text": "@font-face{font-family:Unused;src:url(u.woff2)}"}),
        );
        assert!(r.redact_replay_event(&mut page, event).is_none());
    }
}
