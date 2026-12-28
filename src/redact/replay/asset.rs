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
//!   origin's stylesheet keeps its style rules without strings, escapes
//!   and free text, and its `@font-face` rules written out again from
//!   their allowed descriptors ([`kept_rules`]), then gets the CSS pass;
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
            let text = stylesheet_asset(page, text)?;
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

/// Another origin's stylesheet (a library on a CDN), kept as the rules a
/// replay can draw with, so a page styled from a CDN does not replay
/// unstyled: [`kept_rules`] keeps its style rules and the blocks around them
/// without the strings, escapes and free text that could carry what the
/// page did not show, and its `@font-face` rules written out again
/// ([`font_face`]) for a family the page's CSS or the sheet's own rules use
/// (an icon font). The rest then gets the CSS pass, as the page's own CSS
/// does. `None` when nothing is left, or when it comes to more than
/// [`MAX_ASSET_BYTES`]. A stylesheet of the page's own origin comes with
/// rrweb's snapshot, as the page's CSS.
fn stylesheet_asset(page: &ReplayPage, css: &str) -> Option<String> {
    let css = without_comments(css);
    let mut own = std::collections::HashSet::new();
    families_named(&css, |family| {
        own.insert(family.to_string());
    });
    let used = |family: &str| own.contains(family) || page.urls.contains(&super::family_key(family));
    let mut text = String::new();
    kept_rules(&css, &used, 0, &mut text);
    (!text.is_empty() && text.len() <= MAX_ASSET_BYTES).then_some(text)
}

/// Writes to `out` the rules of `css` (without comments) that another
/// origin's stylesheet keeps, fail closed:
/// - a style rule whose selector holds no string, escape or nested rule,
///   with the declarations [`plain_declaration`] keeps, if any is;
/// - an `@font-face` rule written out again ([`font_face`]), if its family
///   is `used`;
/// - `@media`, `@supports`, `@layer`, `@container` and `@keyframes`
///   blocks whose prelude holds no string or escape, with the rules in them
///   kept the same way, if any is, four deep at most;
/// - nothing else: `@import`, `@charset`, `@namespace`, other at-rules, and
///   a block that is never closed (with all that follows it).
fn kept_rules(css: &str, used: &dyn Fn(&str) -> bool, depth: usize, out: &mut String) {
    let bytes = css.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // The prelude runs to a `{` outside strings and parentheses; a `;`
        // or a stray `}` ends a statement, which is left out.
        let start = i;
        let mut parens = 0i32;
        let mut open = None;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => i += 2,
                quote @ (b'"' | b'\'') => {
                    i += 1;
                    i += string_end(&css[i..], quote as char) + 1;
                }
                b'(' => {
                    parens += 1;
                    i += 1;
                }
                b')' => {
                    parens -= 1;
                    i += 1;
                }
                b'{' if parens <= 0 => {
                    open = Some(i);
                    break;
                }
                b';' | b'}' if parens <= 0 => break,
                _ => i += 1,
            }
        }
        let Some(open) = open else {
            i += 1;
            continue;
        };
        let end = block_end(css, open + 1);
        if end >= bytes.len() {
            return;
        }
        let prelude = css[start..open].trim();
        let body = &css[open + 1..end];
        i = end + 1;
        if prelude.is_empty() || prelude.contains(['"', '\'', '\\', ';', '}']) {
            continue;
        }
        if let Some(at) = prelude.strip_prefix('@') {
            let name = at
                .split(|c: char| c.is_whitespace() || c == '(')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            match name.as_str() {
                "font-face" => {
                    if let Some((family, rule)) = font_face(body)
                        && used(&family)
                    {
                        out.push_str(&rule);
                    }
                }
                "media" | "supports" | "layer" | "container" | "keyframes" | "-webkit-keyframes"
                    if depth < 4 =>
                {
                    let mut inner = String::new();
                    kept_rules(body, used, depth + 1, &mut inner);
                    if !inner.is_empty() {
                        out.push_str(prelude);
                        out.push('{');
                        out.push_str(&inner);
                        out.push('}');
                    }
                }
                _ => {}
            }
            continue;
        }
        if body.contains(['{', '}']) {
            continue;
        }
        let kept: Vec<String> = split_outside(body, b';')
            .into_iter()
            .filter_map(plain_declaration)
            .collect();
        if !kept.is_empty() {
            out.push_str(prelude);
            out.push('{');
            out.push_str(&kept.join(";"));
            out.push('}');
        }
    }
}

/// A declaration of a style rule another origin's stylesheet keeps, as
/// `name:value`, or `None` to leave it out. Left out: `content`, `quotes`
/// and `string-set`, which put text on the page; a value with an escape or
/// a string, but a URL in `url()` and a font's name in `font-family` or
/// `font` ([`is_font_name`]); and a custom property (`--name`) with a word
/// that is not lower-case letters and hyphens, or more than two words in a
/// row (function names and `--names` are not words).
fn plain_declaration(declaration: &str) -> Option<String> {
    let (name, value) = declaration.split_once(':')?;
    let (name, value) = (name.trim(), value.trim());
    let is_name = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    if !is_name(name) || value.is_empty() || value.contains('\\') {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    if matches!(lower.as_str(), "content" | "quotes" | "string-set") {
        return None;
    }
    let font = matches!(lower.as_str(), "font-family" | "font");
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let after_word =
            i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || matches!(bytes[i - 1], b'-' | b'_'));
        if !after_word
            && bytes
                .get(i..i + 4)
                .is_some_and(|word| word.eq_ignore_ascii_case(b"url("))
        {
            let close = i + 4 + value[i + 4..].find(')')?;
            let inner = value[i + 4..close].trim();
            let url = quoted(inner).unwrap_or(inner);
            if url.contains(['"', '\'', '(', ' ', '\t']) {
                return None;
            }
            i = close + 1;
            continue;
        }
        match bytes[i] {
            quote @ (b'"' | b'\'') => {
                let from = i + 1;
                let to = from + string_end(&value[from..], quote as char);
                if !font || bytes.get(to) != Some(&quote) || !is_font_name(&value[from..to]) {
                    return None;
                }
                i = to + 1;
            }
            _ => i += 1,
        }
    }
    if lower.starts_with("--") {
        // Its words: runs of letters, digits, `-` and `_`, but numbers,
        // `--names`, function names (a URL in `url()` with them) and colours
        // in hex.
        let is_part = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
        let mut run = 0;
        let mut i = 0;
        while i < bytes.len() {
            if !is_part(bytes[i]) {
                i += 1;
                continue;
            }
            let start = i;
            while i < bytes.len() && is_part(bytes[i]) {
                i += 1;
            }
            let word = &value[start..i];
            if bytes.get(i) == Some(&b'(') {
                if word.eq_ignore_ascii_case("url") {
                    i += value[i..].find(')')?;
                }
                run = 0;
                continue;
            }
            let number = word
                .trim_start_matches('-')
                .starts_with(|c: char| c.is_ascii_digit());
            if number || word.starts_with("--") || (start > 0 && bytes[start - 1] == b'#') {
                run = 0;
                continue;
            }
            run += 1;
            if run > 2 || !word.bytes().all(|b| b.is_ascii_lowercase() || b == b'-') {
                return None;
            }
        }
    }
    Some(format!("{name}:{value}"))
}

/// The top-level `@font-face` rules of `css` written out again
/// ([`font_face`]), each with its family's name: the rebuild alone, for
/// its tests.
#[cfg(test)]
fn font_faces(css: &str) -> Vec<(String, String)> {
    let css = without_comments(css);
    top_level_font_faces(&css).filter_map(font_face).collect()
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
            // at most 64 bytes long. The whole value is one of them only when
            // it has six words or fewer.
            let mut starts = [0; 6];
            let mut runs = 0;
            for (at, _) in words.rmatch_indices(' ').take(6) {
                starts[runs] = at + 1;
                runs += 1;
            }
            if runs < 6 {
                starts[runs] = 0;
                runs += 1;
            }
            for &start in &starts[..runs] {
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

/// The bodies (between the braces) of the top-level `@font-face` rules of
/// `css`, which has no comments; strings and nested blocks are skipped.
#[cfg(test)]
fn top_level_font_faces(css: &str) -> impl Iterator<Item = &str> {
    let bytes = css.as_bytes();
    let mut i = 0;
    let mut depth = 0usize;
    std::iter::from_fn(move || {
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
                b'@' if depth == 0
                    && bytes
                        .get(i..i + 10)
                        .is_some_and(|word| word.eq_ignore_ascii_case(b"@font-face")) =>
                {
                    let after = i + 10;
                    let open = after + css[after..].len() - css[after..].trim_start().len();
                    if bytes.get(open) != Some(&b'{') {
                        i = after;
                        continue;
                    }
                    let end = block_end(css, open + 1);
                    i = (end + 1).min(bytes.len());
                    if end < bytes.len() {
                        return Some(&css[open + 1..end]);
                    }
                }
                _ => i += 1,
            }
        }
        None
    })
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
        // AVIF and ICO hold metadata of their own, which is not read out:
        // they are not kept.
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

    /// The `@font-face` rules of another origin's stylesheet as written out
    /// again, whatever families the page uses.
    fn rebuilt(css: &str) -> Option<String> {
        let rules: Vec<String> = font_faces(css).into_iter().map(|(_, rule)| rule).collect();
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
            ("https://cdn.test/card/4111111111111111/a.png", "4111111111111111"),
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
            (b"\0\0\0\x20ftypavif", None),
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
            r#"<svg xmlns="http://www.w3.org/2000/svg"><text><![CDATA[api_key=SECRETKEY2]]></text></svg>"#,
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
    fn another_origins_stylesheet_keeps_only_its_font_faces_rebuilt() {
        // Google Fonts' shape, with what else a CDN sheet holds around it.
        let css = "/* SECRETC1 */ @font-face {\n  font-family: 'Roboto Web';\n  font-style: normal;\n  font-weight: 100 900;\n  font-display: swap;\n  src: local(\"Roboto\"), url(https://cdn.test/r.woff2) format('woff2'), url(\"https://cdn.test/r.woff\") format(\"woff\") tech(variations);\n  unicode-range: U+0000-00FF, U+0131, u+4??;\n  size-adjust: 90%;\n  ascent-override: SECRETC2;\n}\n.a::after{content:\"Logged in as Jane Doe\"} :root{--k:SECRETC3} @media print{@font-face{font-family:x;src:url(y)}}";
        assert_eq!(
            rebuilt(css).as_deref(),
            Some(
                "@font-face{font-family:\"Roboto Web\";src:local(\"Roboto\"),url(\"https://cdn.test/r.woff2\") format(\"woff2\"),url(\"https://cdn.test/r.woff\") format(\"woff\") tech(\"variations\");font-style:normal;font-weight:100 900;font-display:swap;unicode-range:U+0000-00FF,U+0131,U+4??}"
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
        // Anything else is not embedded at all: what earlier rounds kept,
        // emptied, and the reviewers' ways around that.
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
        // A `@font-face` in a string or a block is not one.
        assert_eq!(
            rebuilt(".a::after{content:\"@font-face{font-family:A;src:url(a)}\"}"),
            None
        );
        assert_eq!(
            rebuilt("@supports (x){@font-face{font-family:A;src:url(a)}}"),
            None
        );
    }

    /// The rules another origin's stylesheet keeps, every family used.
    fn kept(css: &str) -> String {
        let mut out = String::new();
        kept_rules(&without_comments(css), &|_| true, 0, &mut out);
        out
    }

    #[test]
    fn another_origins_stylesheet_keeps_its_plain_rules() {
        // A CDN library's shape: plain rules, custom properties, blocks.
        for css in [
            ".btn{display:inline-block;padding:.375rem .75rem;color:var(--bs-btn-color);border:1px solid transparent}",
            ":root{--bs-blue:#0d6efd;--bs-gutter-x:1.5rem;--tw-ring-offset-shadow:var(--tw-ring-inset) 0 0 0 var(--tw-ring-offset-width) var(--tw-ring-offset-color);--tw-ring-inset:inset}",
            ".hero{background:url(https://cdn.test/a.png) no-repeat;background-image:url(\"https://cdn.test/b.png\")}",
            "@media (min-width:576px){.container{max-width:540px}}",
            "@supports (display:grid){@media print{.g{display:grid}}}",
            "@keyframes spin{from{transform:rotate(0)}to{transform:rotate(360deg)}}",
            "@layer base{h1{font-weight:700}}",
            ".fa{font-family:\"Font Awesome 6 Free\",sans-serif;font-weight:900}",
            ".a>.b:hover,.c~.d::after{color:red}",
        ] {
            assert_eq!(kept(css), css, "{css}");
        }
        // Comments, statements and space between rules go.
        assert_eq!(
            kept(
                "/* SECRETC1 */ @charset \"UTF-8\"; @import url(https://cdn.test/x.css);\n.a { color: red ; }\n"
            ),
            ".a{color:red}"
        );
    }

    #[test]
    fn another_origins_stylesheet_keeps_no_text_the_page_did_not_show() {
        // What earlier rounds kept and the reviewers' ways around that: no
        // part of these is kept, or only the parts that carry no text.
        for css in [
            ".a{--k:\"x\\\" api_key=SECRETV1\"} .b::after{content:\"api_key=SECRETV2\"}",
            ".a::after{content:\"a\\\nSECRETNL1\"} .b::after{content:\"x\nSECRETNL2\"}",
            ".a{--k:plain SECRETW1 words}",
            ".a{--k:plain secret words here}",
            ":root{--k:SECRETC3}",
            ".fa-x::before{content:\"\\f00d\"} .q{quotes:\"\\201C\" \"\\201D\"}",
            ".a::after{content:attr(title)}",
            ".a{background:image-set(\"x.png\" 1x, \")\" \"Logged in as Jane Doe\")}",
            ".a{background:url(x\"y.png) .b::after{content:\"Logged in as Jane Doe\"}",
            ".a{background:url(https://x.test/a.png?\\74 oken=SECRETH1)}",
            ".a{background:xurl(\"Logged in as Jane Doe\")}",
            ".a{background:url(\"https://x.test/Jane Doe.png\")}",
            "@import \"https://x.test/t.css\\3f token\\3d SECRETH8\";",
            ".a[title=\"Jane Doe\"]{color:red}",
            ".a\\:SECRETE1{color:red}",
            ".a{grid-template-areas:\"Jane Doe\"}",
            ".a{font-family:\"api_key=SECRETF1\"}",
            "@media (x:\"Jane Doe\"){.a{color:red}}",
            "@page{@top-left{content:\"Jane Doe\"}}",
            ".a{color:red;.b{content:\"Jane Doe\"}}",
            ".a{color:red} .b{color:blue",
            "@font-face{font-family:A;src:url(a.woff2)",
            ".a{x:{y};content:\"Jane Doe\"}",
        ] {
            let out = kept(css);
            assert!(
                !out.contains("SECRET")
                    && !out.contains("Jane")
                    && !out.contains("secret")
                    && !out.contains("api_key"),
                "{css} -> {out}"
            );
        }
        assert_eq!(kept(".a{color:red} .b{color:blue"), ".a{color:red}");
        assert_eq!(kept(".a{color:red;content:\"x\";--k:SECRETC3}"), ".a{color:red}");
    }

    #[test]
    fn another_origins_stylesheet_is_read_without_a_panic() {
        // Pieces of CSS, multi-byte characters among them, put together at
        // random, and cut at random bytes.
        const PIECES: [&str; 16] = [
            "@media", "{", "}", ";", ":", "\"", "'", "\\", "(", ")", "url(", "--k", "é", "微", " ", ".a",
        ];
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        for _ in 0..2000 {
            let css: String = (0..next(24)).map(|_| PIECES[next(PIECES.len())]).collect();
            let _ = kept(&css);
            let mut cut = next(css.len() + 1);
            while !css.is_char_boundary(cut) {
                cut -= 1;
            }
            let _ = kept(&css[..cut]);
        }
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
        // family it does not use.
        let css = "@font-face{font-family:\"Roboto Web\";src:url(https://cdn.test/r.woff2)} @font-face{font-family:Icons;src:url(https://cdn.test/i.woff2)} @font-face{font-family:Unused;src:url(https://cdn.test/u.woff2)} .fa{font-family:Icons}";
        let kept = r
            .redact_replay_event(
                &mut page,
                asset("https://cdn.test/f.css", json!({"type": "text/css", "text": css})),
            )
            .unwrap();
        assert_eq!(
            kept["data"]["payload"]["text"],
            "@font-face{font-family:\"Roboto Web\";src:url(\"https://cdn.test/r.woff2\")}@font-face{font-family:\"Icons\";src:url(\"https://cdn.test/i.woff2\")}.fa{font-family:Icons}"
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
        // A sheet whose families the page never uses is not embedded. (Icons
        // is used now: by the rules kept from the sheet before.)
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
    fn a_six_word_family_after_a_shorthands_sizes_is_named() {
        let named = |css: &str| {
            let mut names = Vec::new();
            families_named(css, |family| names.push(family.to_string()));
            names
        };
        // Seven words or more: the trailing six are a family.
        let names = named("a{font:italic bold 12px/30px Noto Sans Mono CJK JP Bold}");
        assert!(
            names.iter().any(|n| n == "noto sans mono cjk jp bold"),
            "{names:?}"
        );
        let names = named("a{font:12px Noto Sans Mono CJK JP Bold}");
        assert!(
            names.iter().any(|n| n == "noto sans mono cjk jp bold"),
            "{names:?}"
        );
        // Six words or fewer: the whole value is one too.
        let names = named("a{font:Noto Sans Mono CJK JP Bold}");
        assert!(
            names.iter().any(|n| n == "noto sans mono cjk jp bold"),
            "{names:?}"
        );
        let names = named("a{font:Open Sans}");
        assert_eq!(names, ["sans", "open sans"]);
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
}
