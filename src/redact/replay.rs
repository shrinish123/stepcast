//! Redaction for the page replay: rrweb events, which carry the page's DOM
//! (a full snapshot of each document, then its mutations) and what was done
//! in it (typing, clicks, scrolls, pointer moves).
//!
//! Fail closed: each event is rebuilt from the fields listed here, each
//! redacted by what it holds, and everything else is left out. An event
//! type, incremental source, node type or field this module does not know
//! never reaches the disk, and neither does a node or attribute whose name is
//! not a plain tag or attribute name. rrweb masks in the page too (secret
//! fields, and text inside `data-stepcast-mask`); nothing here relies on that.
//!
//! What each part goes through:
//! - text nodes: the text pass ([`Redactor::redact_text`]), the text of rich
//!   text editors (`contenteditable`) included, as the page shows it. Text a
//!   mutation puts in an editor goes out as stars until it settles, then
//!   redacted, read whole across the editor's text nodes ([`editor`]). The
//!   text of a `<script>` is never kept, the text of a `<textarea>` (what was
//!   typed) is treated as typed text (below), and any page text (a
//!   stylesheet's aside) inside an element marked `data-stepcast-mask`, at
//!   any depth, shadow roots and frames included, is masked.
//!   CSS (in `<style>`, `style` and `_cssText`, stylesheet rules) gets a pass
//!   of its own: URLs in `url(…)` get the URL pass, and token shapes and
//!   secrets seen before are masked anywhere; comments are emptied;
//! - attributes, by name: URL attributes (`href`, `src`, `action`, ...) get
//!   the URL pass; event handlers (`onclick`), `srcdoc`, `nonce` and inlined
//!   images or canvases (`rr_dataURL`) are dropped; the `value` of a field is
//!   typed text (below), but a hidden field's is always masked (CSRF tokens
//!   live there); whether an option is selected is dropped; a `<meta>`
//!   element's `content` is dropped; every
//!   other attribute goes through the key rules by its name, without `data-`
//!   (`data-api-key`, `data-token`), then the text pass;
//!   Inside an element marked `data-stepcast-mask` the images go too: the
//!   `src`, `srcset` and `poster` of its elements, the `href` of an SVG
//!   `<image>`, and the URLs in their `style`;
//! - a field's `value` changed in a mutation, and a textarea's text changed
//!   in one, are always masked: scripts that keep them in step with the
//!   field (React) would show every keystroke, a token's first letters
//!   among them, before the text pass can tell it is one;
//! - typed text (input events, and a field's `value` in a snapshot or a
//!   node added) is masked when the field is secret: it looks secret by its attributes now or did before
//!   ([`super::fields`], the rules the extension uses for the steps), it is
//!   in a marked element, a `<select>` holds a marked option, it took the
//!   place of a secret field removed in the same mutation (a show-password
//!   button that swaps the field), it is a secret field the page moved (put
//!   back with its id, whenever), it is hidden or a file picker, or it is
//!   no field this module knows. Other typed text gets the text pass, as the
//!   value its step shows does, so the replay shows what the step list
//!   prints and masks what it says `[redacted]`;
//! - pointer, scroll, viewport, media and selection events keep their
//!   numbers only;
//! - the images, fonts and stylesheets the page showed, which the extension
//!   sends as `stepcast-asset` custom events, are checked in [`asset`]: one
//!   is kept only if the redacted page named its URL outside masked elements.
//!
//! A mutation names the nodes it changes by id. [`ReplayPage`] remembers what
//! each node of the current document is and which node it is in, so text
//! added inside a `<script>`, a `<textarea>` or a masked element, or a
//! `value` set on a field, is redacted by where it is, and a change to a node
//! it does not know is left out. An element marked `data-stepcast-mask` by a
//! later mutation masks the text already in it from then on, and stays
//! marked if the attribute is taken away again or the element is moved,
//! until the next full snapshot.

mod asset;
mod editor;
mod image;
mod svg;

pub use asset::{MAX_ASSET_BYTES, asset_parts, asset_url};

use super::fields::{Control, FieldHints};
use super::{Redactor, url};
use regex::Regex;
use serde_json::{Map, Number, Value};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

/// rrweb's event types (`EventType` in `@rrweb/types`). Custom events are
/// kept only as stepcast's assets; plugin, asset and annotation events are
/// not recorded and so not kept.
const DOM_CONTENT_LOADED: u64 = 0;
const LOAD: u64 = 1;
const FULL_SNAPSHOT: u64 = 2;
const INCREMENTAL_SNAPSHOT: u64 = 3;
const META: u64 = 4;
const CUSTOM: u64 = 5;

/// rrweb's sources of incremental snapshots (`IncrementalSource`). Canvas,
/// font and log events are not recorded and so not kept.
const MUTATION: u64 = 0;
const MOUSE_MOVE: u64 = 1;
const MOUSE_INTERACTION: u64 = 2;
const SCROLL: u64 = 3;
const VIEWPORT_RESIZE: u64 = 4;
const INPUT: u64 = 5;
const TOUCH_MOVE: u64 = 6;
const MEDIA_INTERACTION: u64 = 7;
const STYLE_SHEET_RULE: u64 = 8;
const DRAG: u64 = 12;
const STYLE_DECLARATION: u64 = 13;
const SELECTION: u64 = 14;
const ADOPTED_STYLE_SHEET: u64 = 15;
const CUSTOM_ELEMENT: u64 = 16;

/// rrweb-snapshot's node types (`NodeType`).
const DOCUMENT_NODE: u64 = 0;
const DOCUMENT_TYPE_NODE: u64 = 1;
const ELEMENT_NODE: u64 = 2;
const TEXT_NODE: u64 = 3;
const CDATA_NODE: u64 = 4;
const COMMENT_NODE: u64 = 5;

/// Pieces of a text replaced in place, in order.
#[derive(Default)]
struct Splice(Vec<(std::ops::Range<usize>, String)>);

impl Splice {
    /// Notes that `range`, holding `was`, becomes `now` if that differs.
    fn replace(&mut self, range: std::ops::Range<usize>, was: &str, now: Option<String>) {
        if let Some(now) = now.filter(|now| now != was) {
            self.0.push((range, now));
        }
    }

    /// The text with the pieces replaced; `None` when there are none.
    fn apply(self, text: &str) -> Option<String> {
        if self.0.is_empty() {
            return None;
        }
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for (range, now) in self.0 {
            out.push_str(&text[last..range.start]);
            out.push_str(&now);
            last = range.end;
        }
        out.push_str(&text[last..]);
        Some(out)
    }
}

/// A URL in CSS: `url(…)`, quoted or not, or an `@import` string. One of
/// groups 1 to 5 is the URL. The redaction of CSS reads URLs with this, as
/// it always has.
static CSS_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)url\(\s*(?:"([^"]*)"|'([^']*)'|([^)"'\s]*))\s*\)|@import\s+(?:"([^"]*)"|'([^']*)')"#)
        .expect("CSS URL pattern is valid")
});

/// The same, escapes and all (`url(a\).png)` is one URL), as the page
/// reads it. Only for noting the URLs the page shows, never for what is
/// written: the redaction of CSS stays as it was.
static CSS_URL_ESCAPED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)url\(\s*(?:"((?:[^"\\]|\\[0-9A-Fa-f]{1,6}[ \t\r\n\f]?|\\[^0-9A-Fa-f])*)"|'((?:[^'\\]|\\[0-9A-Fa-f]{1,6}[ \t\r\n\f]?|\\[^0-9A-Fa-f])*)'|((?:[^)"'\s\\]|\\[0-9A-Fa-f]{1,6}[ \t\r\n\f]?|\\[^\n0-9A-Fa-f])*))\s*\)|@import\s+(?:"((?:[^"\\]|\\.)*)"|'((?:[^'\\]|\\.)*)')"#,
    )
    .expect("CSS URL pattern is valid")
});

/// A CSS escape: a hex code point (with the one space that may end it), or
/// any other character but a newline or a hex digit.
static CSS_ESCAPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\\(?:([0-9A-Fa-f]{1,6})[ \t\r\n\f]?|([^\n0-9A-Fa-f]))").expect("CSS escape pattern is valid")
});

/// CSS text with its escapes read (`\\75 rl` is `url`, `a\\).png` is `a).png`).
fn css_unescape(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('\\') {
        return std::borrow::Cow::Borrowed(text);
    }
    CSS_ESCAPE.replace_all(text, |caps: &regex::Captures| match (caps.get(1), caps.get(2)) {
        (Some(hex), _) => u32::from_str_radix(hex.as_str(), 16)
            .ok()
            .filter(|code| *code != 0)
            .and_then(char::from_u32)
            .unwrap_or('\u{fffd}')
            .to_string(),
        (_, Some(c)) => c.as_str().to_string(),
        _ => String::new(),
    })
}

/// CSS text with only its escapes of letters, digits, `-` and `_` read
/// (`\53 K` is `SK`): those mean the same written plainly, in a string or a
/// name, and the rest of the CSS is left as it is.
fn css_unescape_plain(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('\\') {
        return std::borrow::Cow::Borrowed(text);
    }
    CSS_ESCAPE.replace_all(text, |caps: &regex::Captures| {
        let read = match (caps.get(1), caps.get(2)) {
            (Some(hex), _) => u32::from_str_radix(hex.as_str(), 16)
                .ok()
                .and_then(char::from_u32),
            (_, Some(c)) => c.as_str().chars().next(),
            _ => None,
        };
        match read {
            Some(c) if c.is_alphanumeric() || matches!(c, '-' | '_') => c.to_string(),
            _ => caps[0].to_string(),
        }
    })
}

/// `image-set(…)`, whose images can be plain strings; group 1 is what is in it.
static IMAGE_SET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:-webkit-)?image-set\(((?:[^()]|\([^()]*\))*)\)").expect("image-set pattern is valid")
});

/// A quoted string in CSS, escapes and all; group 1 or 2 is its text. A
/// comment matches too, with neither group, so quotes in it are not paired.
static CSS_STRING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"/\*(?s:.*?)\*/|"((?:[^"\\\n]|\\.)*)"|'((?:[^'\\\n]|\\.)*)'"#)
        .expect("CSS string pattern is valid")
});

/// The start of a word that is a known token: Stripe, OpenAI and
/// Anthropic (`sk-`), Hugging Face, npm, GitHub, GitLab, Slack, Stripe
/// webhook, Shopify and Google OAuth client secret prefixes from their first
/// letters on, and AWS key ids, JWTs, Google API keys and OAuth tokens and
/// SendGrid keys (whose prefixes are also words) once a letter follows.
static TOKEN_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?-u:\b)(?:(?:sk_live_|sk_test_|sk-|hf_|npm_|rk_live_|rk_test_|ghp_|gho_|ghu_|ghs_|ghr_|github_pat_|glpat-|xox[abposr]-|whsec_|shpat_|shpss_|shpca_|shppa_|GOCSPX-)[A-Za-z0-9_\-]*|(?:AKIA|ASIA|AIza|eyJ|ya29\.|SG\.)[A-Za-z0-9_\-./+=]+)",
    )
    .expect("token prefix pattern is valid")
});

/// What rrweb writes for the text of a `<script>`.
const SCRIPT_TEXT: &str = "SCRIPT_PLACEHOLDER";

/// Attributes that hold one URL.
const URL_ATTRIBUTES: [&str; 16] = [
    "href",
    "src",
    "rr_src",
    "action",
    "formaction",
    "poster",
    "data",
    "cite",
    "background",
    "longdesc",
    "manifest",
    "codebase",
    "xlink:href",
    "itemid",
    "lowsrc",
    "dynsrc",
];

/// Attributes through which an element shows an image (or plays media): left
/// out inside a masked element. An SVG `<image>`'s `href` is one too.
const IMAGE_ATTRIBUTES: [&str; 8] = [
    "src",
    "srcset",
    "rr_src",
    "poster",
    "background",
    "lowsrc",
    "dynsrc",
    "data",
];

/// Attributes whose text the page shows, or reads out, as an element's own
/// text: stars inside a masked element, as its text is.
const TEXT_ATTRIBUTES: [&str; 9] = [
    "title",
    "alt",
    "placeholder",
    "label",
    "aria-label",
    "aria-description",
    "aria-placeholder",
    "aria-roledescription",
    "aria-valuetext",
];

/// Input types whose `value` is the label the button shows, not something typed.
const BUTTON_INPUT_TYPES: [&str; 4] = ["button", "submit", "reset", "image"];

/// The attribute that marks an element whose text is kept out of the replay.
const MASK_ATTRIBUTE: &str = "data-stepcast-mask";
/// What the extension marks a shadow host whose default slot is masked
/// with: rrweb masks the host's own text, not its shadow root's.
const SLOT_HOST_ATTRIBUTE: &str = "data-stepcast-slot-host";

/// How many nodes up a lookup of whether text is masked goes before it calls
/// it masked: a malformed event can make the ids a loop.
const MAX_DEPTH: usize = 4096;

/// What an element is, as far as redacting its text and attributes goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tag {
    /// Its text is code, never kept.
    Script,
    /// Its text is CSS.
    Style,
    /// Its text and `value` are what was typed.
    Textarea,
    /// `<input>` or `<select>`: its `value` is what was typed or picked,
    /// except for a button's label.
    Field {
        label: bool,
        select: bool,
    },
    /// Whether it is `selected` is what was picked.
    Option,
    /// Its `content` can be a CSRF token, and the replay needs none of it.
    Meta,
    /// `<link>`: only a stylesheet's is of use to the replay. Any other
    /// (`dns-prefetch`, `preconnect`, `prefetch`) would reach out to the
    /// recorded page's servers when the report is opened.
    Link {
        stylesheet: bool,
    },
    /// An SVG `<image>` or `<feImage>`, whose `href` is an image.
    Graphic,
    /// `<img>` or `<source>`, whose `src` and `srcset` are images.
    Image,
    /// `<video>`, whose `poster` is an image.
    Video,
    Other,
}

impl Tag {
    /// What an element is, by its tag name and attributes.
    fn of(tag_name: &str, attributes: &Map<String, Value>) -> Self {
        let attribute = |name: &str| attributes.get(name).and_then(Value::as_str);
        match tag_name.to_ascii_lowercase().as_str() {
            "script" => Self::Script,
            "style" => Self::Style,
            "textarea" => Self::Textarea,
            "select" => Self::Field {
                label: false,
                select: true,
            },
            "input" => Self::input(attribute("type")),
            "option" => Self::Option,
            "meta" => Self::Meta,
            "link" => Self::Link {
                stylesheet: attribute("rel").is_some_and(is_stylesheet_rel),
            },
            "image" | "feimage" => Self::Graphic,
            "img" | "source" => Self::Image,
            "video" => Self::Video,
            _ => Self::Other,
        }
    }

    /// An `<input>` of type `input_type`.
    fn input(input_type: Option<&str>) -> Self {
        Self::Field {
            label: input_type.is_some_and(|t| BUTTON_INPUT_TYPES.iter().any(|b| t.eq_ignore_ascii_case(b))),
            select: false,
        }
    }

    /// What kind of form field it is, for [`FieldHints`]; `None` for anything else.
    fn control(self) -> Option<Control> {
        match self {
            Self::Field { select: true, .. } => Some(Control::Select),
            Self::Field { select: false, .. } => Some(Control::Input),
            Self::Textarea => Some(Control::Textarea),
            _ => None,
        }
    }
}

/// Whether `attributes` hold `data-stepcast-mask`, as `[data-stepcast-mask]`
/// matches it: with any value. A `null` value (in a mutation) takes the
/// attribute away, so it does not count.
fn has_mask_attribute(attributes: &Map<String, Value>) -> bool {
    has_attribute(attributes, MASK_ATTRIBUTE)
}

/// Whether `attributes` hold `name`, with any value but `null`.
fn has_attribute(attributes: &Map<String, Value>, name: &str) -> bool {
    attributes
        .iter()
        .any(|(key, value)| key.eq_ignore_ascii_case(name) && !value.is_null())
}

/// How many stars masking `text` puts in the replay: one a character but
/// spaces, or none for text that shows none (spaces, or stars already).
impl ReplayPage {
    /// Notes that the text node `id` now shows `text`: what a mark arriving
    /// later stars of it.
    fn set_stars(&mut self, id: u64, text: &str) {
        if let Some(placed) = self.nodes.get_mut(&id) {
            placed.stars = stars_of(text);
        }
    }
}

fn stars_of(text: &str) -> u32 {
    if !text.chars().any(|c| c != '*' && !c.is_whitespace()) {
        return 0;
    }
    let stars = text.chars().filter(|c| !c.is_whitespace()).count();
    u32::try_from(stars).unwrap_or(u32::MAX)
}

/// Whether a serialized node among `children`, at any depth, is marked
/// `data-stepcast-mask`, as `holdsMask` in the extension looks for one. A
/// tree too deep to be a page's counts as holding one.
fn holds_marked_element(children: Option<&Value>, depth: usize) -> bool {
    let Some(Value::Array(children)) = children else {
        return false;
    };
    if depth >= 64 {
        return !children.is_empty();
    }
    children.iter().any(|child| {
        child
            .get("attributes")
            .and_then(Value::as_object)
            .is_some_and(has_mask_attribute)
            || holds_marked_element(child.get("childNodes"), depth + 1)
    })
}

/// Whether `attributes` make an element an editor: `contenteditable` with
/// any value but `false` (`""`, `true`, `plaintext-only`).
fn is_editor(attributes: &Map<String, Value>) -> bool {
    attributes.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("contenteditable")
            && match value {
                Value::String(v) => !v.trim().eq_ignore_ascii_case("false"),
                Value::Bool(v) => *v,
                _ => false,
            }
    })
}

/// Whether a `<link>`'s `rel` makes it a stylesheet.
fn is_stylesheet_rel(rel: &str) -> bool {
    rel.split_ascii_whitespace()
        .any(|word| word.eq_ignore_ascii_case("stylesheet"))
}

/// What a node of the replayed document is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Node {
    Element(Tag),
    /// A text node, by the element it is in.
    Text(Tag),
    /// A document, doctype, comment or CDATA section.
    Other,
}

/// A node of the replayed document: what it is and where it is.
#[derive(Debug, Clone, Copy)]
struct Placed {
    node: Node,
    /// The node it is in; `None` for the top document.
    parent: Option<u64>,
    /// It is a node of a shadow root (rrweb's `isShadow`), recorded as a
    /// child of the host.
    shadow: bool,
    /// For a text node shown unmasked, the stars masking it would show
    /// ([`stars_of`]); 0 for any other node.
    stars: u32,
}

/// The maps and sets of a page's nodes, by rrweb's node id. A large
/// snapshot looks each node up several times (where it is, whether it is
/// masked, in an editor), and std's SipHash took a quarter of its
/// redaction; [`IdHash`] mixes an id in a few instructions.
type IdMap<V> = HashMap<u64, V, IdHash>;
type IdSet = HashSet<u64, IdHash>;

/// Hashes node ids: an id with a key drawn once per process, through
/// splitmix64's finalizer. The page picks the ids, so the key keeps a page
/// from choosing ids that all fall in one bucket; the finalizer is a
/// bijection, so two ids never hash alike.
#[derive(Debug, Clone, Copy)]
struct IdHash {
    key: u64,
}

impl Default for IdHash {
    fn default() -> Self {
        static KEY: LazyLock<u64> = LazyLock::new(|| {
            use std::hash::{BuildHasher, Hasher};
            let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
            hasher.write_u64(0x5354_4550_4341_5354);
            hasher.finish()
        });
        Self { key: *KEY }
    }
}

impl std::hash::BuildHasher for IdHash {
    type Hasher = IdHasher;

    fn build_hasher(&self) -> IdHasher {
        IdHasher(self.key)
    }
}

/// See [`IdHash`]. Only ids are hashed with it; other input is folded in a
/// byte at a time, still keyed.
struct IdHasher(u64);

impl std::hash::Hasher for IdHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_u64(u64::from(byte));
        }
    }

    fn write_u64(&mut self, id: u64) {
        let mut x = self.0 ^ id;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        self.0 = x ^ (x >> 31);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

/// The most nodes a [`ReplayPage`] keeps, about 30 MB: a page's document is
/// a few thousand, but a long session on one page that keeps adding and
/// removing parts of it leaves behind the nodes inside each removed part,
/// which rrweb does not list (it removes the part's top node only).
const MAX_NODES: usize = 500_000;

/// What is known of the document being replayed: each node rrweb has
/// described, by id, from the last full snapshot on. A new full snapshot
/// starts it again; until the first, there is no document for incremental
/// events to change, so they are left out.
///
/// Memory stays bounded: past [`MAX_NODES`], the nodes cut off from the
/// document (inside a part that was removed) are forgotten, which changes
/// nothing for them: a node cut off is masked, and so is one not known, and
/// changes to either are left out or masked. What is known of the
/// forgotten form fields goes with them (a field not known is masked);
/// marks and editors are kept, so an element moved back keeps them, up to
/// the newest [`MAX_FORGOTTEN_MARKS`] of nodes no longer known.
/// If the document itself is still that large, the page is lost track of,
/// as when events were lost, until the next full snapshot.
#[derive(Debug)]
pub struct ReplayPage {
    nodes: IdMap<Placed>,
    /// The elements marked `data-stepcast-mask`, now or before: a mark stays
    /// when the attribute is taken away or the element is moved.
    marked: IdSet,
    /// The form fields, buttons among them: what their attributes say, and
    /// whether what is typed into them is secret.
    fields: IdMap<Field>,
    /// The ids of the fields known to be secret, so a removal looks at them
    /// only.
    secret_ids: IdSet,
    /// The secret fields the page removed in the last [`REPLACE_WINDOW_MS`]:
    /// a field added with one's name or id, or where one was, takes its place
    /// (a show-password button that swaps the field), and is secret too.
    replaced: Vec<Replaced>,
    /// The time of the event being read, in the page's milliseconds.
    now: f64,
    /// A node being added goes where a secret field was removed.
    adding_in_place: bool,
    /// The editors (`contenteditable`, not `false`), whose text is typed.
    editors: IdSet,
    /// The text in editors, held until it settles ([`editor`]).
    edits: editor::Edits,
    /// The SVG `<text>` elements, to read one whole when it changes.
    svg_texts: svg::Texts,
    /// The secret fields the page removed, by node id: rrweb keeps a node's
    /// id when the page moves it (a removal and an add of the same id), and
    /// a field moved is the same field, whatever it looks like when it comes
    /// back. Oldest first in `secret_removed_order`, to bound them.
    secret_removed: HashSet<u64>,
    secret_removed_order: std::collections::VecDeque<u64>,
    has_snapshot: bool,
    max_nodes: usize,
    /// The URLs the page shows something from outside masked elements,
    /// redacted, by their hash ([`url_key`]): in attributes and in CSS. An
    /// asset is kept only for one of them.
    urls: HashSet<u64>,
    /// The node each constructed stylesheet (rrweb's `styleId`) was adopted
    /// by, so the URLs of one a masked element adopts are not counted.
    style_owners: HashMap<u64, u64>,
    /// Set while a full snapshot is read: it is bounded as a whole, after.
    snapshotting: bool,
    /// Marks (`data-stepcast-mask`) are not taken notice of: the redactor
    /// reading the page masks nothing ([`Redactor::off`]).
    ignore_marks: bool,
    /// How many nodes were indexed to find the text under marks that
    /// arrived later ([`Redactor::star_marked_text`]), in this document.
    mark_reads: usize,
}

impl Default for ReplayPage {
    fn default() -> Self {
        Self::with_max_nodes(MAX_NODES)
    }
}

/// How long after a secret field is removed a field added in its place
/// counts as taking it: a swap is one mutation, or two in a row.
const REPLACE_WINDOW_MS: f64 = 1000.0;
/// Removed secret fields remembered at once.
const MAX_REPLACED: usize = 64;
/// Removed secret fields remembered by node id, for when the page puts one
/// back: a page removes this many secret fields only in a loop.
const MAX_SECRET_REMOVED: usize = 1 << 16;

/// The most nodes indexed in a document to find the text under marks that
/// arrive later, each mutation with one costing a pass over the page's
/// nodes: thousands of marks on a large page. Past it, the page is lost
/// track of.
const MAX_MARK_READS: usize = 1 << 24;

/// How many marks and editors are kept for nodes the page no longer has:
/// the newest, as rrweb numbers nodes as it meets them. A node moved back
/// keeps its mark or editor as long as it is one of them.
const MAX_FORGOTTEN_MARKS: usize = 1 << 16;

/// A secret field the page removed.
#[derive(Debug, Clone)]
struct Replaced {
    name: String,
    id: String,
    /// The node it was removed from (the removed node's parent).
    place: Option<u64>,
    at: f64,
}

/// A form field of the replayed document.
#[derive(Debug, Clone)]
struct Field {
    hints: FieldHints,
    /// What is typed into it is masked: it looked secret, now or before, or
    /// it is a `<select>` that held a marked option. Never taken back.
    secret: bool,
}

impl ReplayPage {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn with_max_nodes(max_nodes: usize) -> Self {
        Self {
            nodes: IdMap::default(),
            marked: IdSet::default(),
            fields: IdMap::default(),
            secret_ids: IdSet::default(),
            replaced: Vec::new(),
            now: 0.0,
            adding_in_place: false,
            editors: IdSet::default(),
            edits: editor::Edits::default(),
            svg_texts: svg::Texts::default(),
            secret_removed: HashSet::new(),
            secret_removed_order: std::collections::VecDeque::new(),
            has_snapshot: false,
            max_nodes,
            urls: HashSet::new(),
            style_owners: HashMap::new(),
            snapshotting: false,
            ignore_marks: false,
            mark_reads: 0,
        }
    }

    /// How many nodes the page keeps.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Forgets the nodes cut off from the document, once more than
    /// [`MAX_NODES`] are kept; loses track of a document still larger than
    /// three quarters of it.
    fn bound(&mut self) {
        if self.snapshotting || self.nodes.len() <= self.max_nodes {
            return;
        }
        // Each node's distance from the top document, or CUT_OFF: a node
        // above it is not known, or its parents form a cycle. A node is
        // marked CUT_OFF while its walk is in progress, so a walk that meets
        // it again is a cycle. Each node is walked once.
        const CUT_OFF: u32 = u32::MAX;
        let mut depth: HashMap<u64, u32> = HashMap::with_capacity(self.nodes.len());
        let mut ids: Vec<u64> = self.nodes.keys().copied().collect();
        // In a set order, so a sweep does the same whatever the map's: the
        // newest first, as rrweb numbers nodes as it meets them.
        ids.sort_unstable_by(|a, b| b.cmp(a));
        let mut chain = Vec::new();
        for id in ids {
            chain.clear();
            let mut at = id;
            // Up to a node whose depth is known (or in progress), the top
            // document, or a node not known.
            let mut next = loop {
                if let Some(&known) = depth.get(&at) {
                    break if known == CUT_OFF { CUT_OFF } else { known + 1 };
                }
                let Some(placed) = self.nodes.get(&at) else {
                    break CUT_OFF;
                };
                chain.push(at);
                depth.insert(at, CUT_OFF);
                match placed.parent {
                    None => break 0,
                    Some(parent) => at = parent,
                }
            };
            // From the top of the chain down. Past MAX_DEPTH, a node is cut
            // off anyway (see `masked`), which also keeps the count in range.
            for &id in chain.iter().rev() {
                depth.insert(id, next);
                next = if next == CUT_OFF || next as usize >= MAX_DEPTH {
                    CUT_OFF
                } else {
                    next + 1
                };
            }
        }
        // A node deeper than MAX_DEPTH is masked as cut off (see `masked`),
        // and forgotten with them.
        self.nodes
            .retain(|id, _| depth.get(id).is_some_and(|&d| (d as usize) < MAX_DEPTH));
        // What was known of the forgotten nodes as fields goes with them: a
        // field not known is masked, as its node is. Marks and editors stay,
        // as they stay when an element is moved: an editor put back without
        // its attribute is still an editor.
        let nodes = &self.nodes;
        self.fields.retain(|id, _| nodes.contains_key(id));
        self.secret_ids.retain(|id| nodes.contains_key(id));
        // The text held in editors goes too: a node swept is masked anyway.
        // The secret fields removed stay, as marks do.
        self.edits.retain(|id| nodes.contains_key(&id));
        self.svg_texts.retain(|id| nodes.contains_key(&id));
        self.prune_marks();
        if self.too_large() {
            self.lose_track();
        }
    }

    /// Bounds the marks and editors of nodes the page no longer has (swept,
    /// or only ever seen in an add whose parent was not known) to the newest
    /// [`MAX_FORGOTTEN_MARKS`] of each. Those of nodes it has all stay.
    fn prune_marks(&mut self) {
        let nodes = &self.nodes;
        for set in [&mut self.marked, &mut self.editors] {
            let mut forgotten: Vec<u64> = set.iter().copied().filter(|id| !nodes.contains_key(id)).collect();
            if forgotten.len() <= MAX_FORGOTTEN_MARKS {
                continue;
            }
            let cut = forgotten.len() - MAX_FORGOTTEN_MARKS;
            forgotten.select_nth_unstable(cut);
            for id in &forgotten[..cut] {
                set.remove(id);
            }
        }
    }

    /// Bounds the marks and editors of forgotten nodes once there are more
    /// than the page's nodes and twice [`MAX_FORGOTTEN_MARKS`], so each
    /// prune is paid for by as many notes.
    fn note_kept(&mut self) {
        let limit = self.nodes.len() + 2 * MAX_FORGOTTEN_MARKS;
        if self.marked.len() > limit || self.editors.len() > limit {
            self.prune_marks();
        }
    }

    /// Whether the document is too large to keep track of.
    fn too_large(&self) -> bool {
        self.nodes.len() > self.max_nodes / 4 * 3
    }

    /// Forgets the document, for when events of it were lost: the changes
    /// that follow cannot be placed until the next full snapshot.
    pub fn lose_track(&mut self) {
        // What was typed into editors before the loss still settles.
        self.keep_held();
        self.start_over();
    }

    /// Forgets the document, keeping only the editor text read before
    /// ([`ReplayPage::keep_held`]), which goes out with the next settled text.
    fn start_over(&mut self) {
        self.nodes = IdMap::default();
        self.marked = IdSet::default();
        self.fields = IdMap::default();
        self.secret_ids = IdSet::default();
        self.replaced = Vec::new();
        self.editors = IdSet::default();
        self.edits.start_over();
        self.svg_texts = svg::Texts::default();
        self.secret_removed = HashSet::new();
        self.secret_removed_order = std::collections::VecDeque::new();
        self.has_snapshot = false;
        self.urls = HashSet::new();
        self.style_owners = HashMap::new();
        self.mark_reads = 0;
    }

    /// What an add left out (its parent is not known) says of its node
    /// that outlives it: a `data-stepcast-mask` mark, and being an editor.
    /// A page that knew the parent keeps both for the node, also when it is
    /// later put back without the attributes; this page must too, as its
    /// parent may only have been forgotten (see [`ReplayPage::bound`]).
    /// The node may come with its children (`childNodes`), which are noted
    /// too, down to [`MAX_DEPTH`] levels.
    fn note_left_out(&mut self, add: &Map<String, Value>) {
        let Some(node) = add.get("node") else { return };
        let mut stack = vec![(node, 0usize)];
        while let Some((node, depth)) = stack.pop() {
            if let (Some(id), Some(Value::Object(attributes))) =
                (node.get("id").and_then(Value::as_u64), node.get("attributes"))
            {
                self.note_mask(id, attributes);
                if is_editor(attributes) {
                    self.editors.insert(id);
                }
            }
            if depth + 1 < MAX_DEPTH
                && let Some(Value::Array(children)) = node.get("childNodes")
            {
                stack.extend(children.iter().map(|child| (child, depth + 1)));
            }
        }
        self.note_kept();
    }

    /// Whether a full snapshot was read, so changes to it can be.
    pub fn has_snapshot(&self) -> bool {
        self.has_snapshot
    }

    #[cfg(test)]
    fn place(&mut self, id: u64, node: Node, parent: Option<u64>, marked: bool) {
        let placed = Placed {
            node,
            parent,
            shadow: false,
            stars: 0,
        };
        self.place_node(id, placed, marked);
    }

    fn place_node(&mut self, id: u64, placed: Placed, marked: bool) {
        self.nodes.insert(id, placed);
        if marked {
            self.marked.insert(id);
        }
        self.bound();
    }

    /// What the element `id` is, for the nodes in it; `Other` for a document.
    fn tag(&self, id: Option<u64>) -> Tag {
        match id.and_then(|id| self.nodes.get(&id)) {
            Some(Placed {
                node: Node::Element(tag),
                ..
            }) => *tag,
            _ => Tag::Other,
        }
    }

    /// Whether text in the node `id` is masked: it, or a node it is in, is
    /// marked `data-stepcast-mask`. A node cut off from the document (a node
    /// it is in was removed) counts as masked, and so does one whose chain of
    /// parents is too long to be a page's.
    fn masked(&self, id: u64) -> bool {
        let mut id = id;
        for _ in 0..MAX_DEPTH {
            if self.marked.contains(&id) {
                return true;
            }
            let Some(placed) = self.nodes.get(&id) else {
                return true;
            };
            let Some(parent) = placed.parent else {
                return false;
            };
            id = parent;
        }
        true
    }

    /// Marks the element `id` masked if `attributes` set `data-stepcast-mask`
    /// on it, also before it is placed (a node added in the same mutation).
    /// Taking the attribute away (`null`) leaves it marked.
    fn note_mask(&mut self, id: u64, attributes: &Map<String, Value>) {
        if !self.ignore_marks && has_mask_attribute(attributes) {
            self.marked.insert(id);
            self.mark_select_around(id);
        }
    }

    /// Whether what is typed into the node `id` is masked: see [`Field::secret`];
    /// a field in a marked element, a hidden field and a node that is no
    /// field this page knows are masked too.
    fn typed_secret(&self, id: u64) -> bool {
        self.masked(id)
            || self
                .fields
                .get(&id)
                .is_none_or(|field| field.secret || field.hints.never_shown())
    }

    /// Notes the field `id`; `secret_by_place` says a marked element is
    /// inside it, or it took the place of a secret field.
    fn note_field(&mut self, id: u64, hints: FieldHints, secret_by_place: bool) {
        let secret = hints.looks_secret() || secret_by_place;
        if secret {
            self.secret_ids.insert(id);
        } else {
            self.secret_ids.remove(&id);
        }
        self.fields.insert(id, Field { hints, secret });
    }

    /// Notes the secret fields that the nodes `removed` (by id, with the
    /// node each was removed from) take away, themselves or inside them,
    /// before they are forgotten, and forgets the removed fields; see
    /// [`ReplayPage::replaced`]. Only the secret fields are looked at.
    fn note_replaced(&mut self, removed: &HashMap<u64, Option<u64>>) {
        let now = self.now;
        self.replaced.retain(|r| (now - r.at).abs() <= REPLACE_WINDOW_MS);
        let mut gone = Vec::new();
        for &id in &self.secret_ids {
            let mut node = Some(id);
            for _ in 0..MAX_DEPTH {
                let Some(current) = node else { break };
                if let Some(&place) = removed.get(&current) {
                    if let Some(field) = self.fields.get(&id) {
                        let (name, field_id) = field.hints.identity();
                        self.replaced.push(Replaced {
                            name: name.to_string(),
                            id: field_id.to_string(),
                            place,
                            at: now,
                        });
                    }
                    gone.push(id);
                    break;
                }
                node = self.nodes.get(&current).and_then(|placed| placed.parent);
            }
        }
        for id in gone {
            self.secret_ids.remove(&id);
            self.fields.remove(&id);
            if self.secret_removed.insert(id) {
                self.secret_removed_order.push_back(id);
                if self.secret_removed_order.len() > MAX_SECRET_REMOVED
                    && let Some(oldest) = self.secret_removed_order.pop_front()
                {
                    self.secret_removed.remove(&oldest);
                }
            }
        }
        for id in removed.keys() {
            self.fields.remove(id);
        }
        if self.replaced.len() > MAX_REPLACED {
            let excess = self.replaced.len() - MAX_REPLACED;
            self.replaced.drain(..excess);
        }
    }

    /// Whether a field with this `name` and `id` takes the place of a secret
    /// field removed lately: it has its name or id, or it goes where one was.
    fn takes_place(&self, name: &str, id: &str) -> bool {
        self.adding_in_place
            || self.replaced.iter().any(|r| {
                (self.now - r.at).abs() <= REPLACE_WINDOW_MS
                    && ((!name.is_empty() && name == r.name) || (!id.is_empty() && id == r.id))
            })
    }

    /// Whether text in the node `id` is in an editor (`contenteditable`).
    fn in_editor(&self, id: u64) -> bool {
        if self.editors.is_empty() {
            return false;
        }
        let mut node = Some(id);
        for _ in 0..MAX_DEPTH {
            let Some(current) = node else { return false };
            if self.editors.contains(&current) {
                return true;
            }
            node = self.nodes.get(&current).and_then(|placed| placed.parent);
        }
        false
    }

    /// Takes in changed attributes of the field `id`. Once secret, it stays so.
    fn update_field(&mut self, id: u64, attributes: &Map<String, Value>) {
        if let Some(field) = self.fields.get_mut(&id) {
            field.hints.update(attributes);
            field.secret = field.secret || field.hints.looks_secret();
            if field.secret {
                self.secret_ids.insert(id);
            }
        }
    }

    /// A marked element inside a `<select>` (an option, or a group of them)
    /// makes what is picked in it secret, as the extension finds it.
    fn mark_select_around(&mut self, id: u64) {
        let mut id = id;
        // An option, then its group, then the select.
        for _ in 0..3 {
            let Some(parent) = self.nodes.get(&id).and_then(|placed| placed.parent) else {
                return;
            };
            if let Some(Placed {
                node: Node::Element(Tag::Field { select: true, .. }),
                ..
            }) = self.nodes.get(&parent)
                && let Some(field) = self.fields.get_mut(&parent)
            {
                field.secret = true;
                self.secret_ids.insert(parent);
                return;
            }
            id = parent;
        }
    }
}

impl Redactor {
    /// Redacts one rrweb event of `page`, rebuilt from the fields this module
    /// knows; `None` drops it (an unknown or malformed event, or a change to a
    /// document that has no full snapshot). See the [module docs](self).
    pub fn redact_replay_event(&mut self, page: &mut ReplayPage, event: Value) -> Option<Value> {
        self.guarded(|r| r.replay_event(page, event))
    }

    /// [`Redactor::redact_replay_event`], inside its guard.
    fn replay_event(&mut self, page: &mut ReplayPage, event: Value) -> Option<Value> {
        let Value::Object(mut event) = event else {
            return None;
        };
        let kind = event.get("type")?.as_u64()?;
        let timestamp = number(event.get("timestamp"))?;
        page.now = timestamp.as_f64().unwrap_or(page.now);
        page.ignore_marks = self.off;
        let Some(Value::Object(data)) = event.remove("data") else {
            return None;
        };
        self.replay_urls.clear();
        let data = match kind {
            DOM_CONTENT_LOADED | LOAD => Map::new(),
            META => self.replay_meta(&data)?,
            FULL_SNAPSHOT => self.full_snapshot(page, data)?,
            INCREMENTAL_SNAPSHOT if page.has_snapshot => self.incremental(page, data)?,
            CUSTOM if page.has_snapshot => self.replay_asset(page, &data)?,
            _ => return None,
        };
        page.urls.extend(self.replay_urls.drain(..));
        let mut out = Map::new();
        out.insert("type".into(), kind.into());
        out.insert("data".into(), Value::Object(data));
        out.insert("timestamp".into(), timestamp);
        Some(Value::Object(out))
    }

    /// The page's address and the size of its viewport.
    fn replay_meta(&mut self, data: &Map<String, Value>) -> Option<Map<String, Value>> {
        let href = data.get("href")?.as_str()?;
        let mut out = Map::new();
        out.insert("href".into(), self.redact_url(href).into());
        copy_numbers(&mut out, data, &["width", "height"])?;
        Some(out)
    }

    fn full_snapshot(
        &mut self,
        page: &mut ReplayPage,
        mut data: Map<String, Value>,
    ) -> Option<Map<String, Value>> {
        // A new document: what was held in the old one is shown by this one.
        page.start_over();
        page.edits.drop_lost();
        // Bounded once read whole: a sweep halfway would lose track of the
        // page, and the end of the walk would then take it up again.
        page.snapshotting = true;
        let node = data
            .remove("node")
            .and_then(|node| self.replay_node(page, node, None));
        page.snapshotting = false;
        let mut node = node?;
        // A token a highlighter split across text nodes of an editor.
        self.mask_snapshot_editors(page, &mut node);
        let mut offset = Map::new();
        if let Some(Value::Object(initial)) = data.get("initialOffset") {
            copy_optional_numbers(&mut offset, initial, &["top", "left"]);
        }
        page.has_snapshot = true;
        // Bounded as any page is: swept past the limit, lost if still too large.
        page.bound();
        let mut out = Map::new();
        out.insert("node".into(), node);
        out.insert("initialOffset".into(), Value::Object(offset));
        Some(out)
    }

    /// One serialized node and its children, in the node `parent` (`None`
    /// for the top document). Each node kept is noted in `page`.
    fn replay_node(&mut self, page: &mut ReplayPage, node: Value, parent: Option<u64>) -> Option<Value> {
        let Value::Object(mut node) = node else {
            return None;
        };
        let id = node.get("id")?.as_u64()?;
        let kind = node.get("type")?.as_u64()?;
        // The order of the nodes in editors, to read their text whole.
        let in_editor = parent.is_some_and(|parent| page.in_editor(parent));
        if let Some(parent) = parent
            && in_editor
        {
            page.edits.note_child(parent, id);
        }
        let shadow = node.get("isShadow") == Some(&Value::Bool(true));
        let placed = |node| Placed {
            node,
            parent,
            shadow,
            stars: 0,
        };
        let mut out = Map::new();
        out.insert("type".into(), kind.into());
        match kind {
            DOCUMENT_NODE => {
                if let Some(mode) = node.get("compatMode").and_then(Value::as_str)
                    && matches!(mode, "BackCompat" | "CSS1Compat")
                {
                    out.insert("compatMode".into(), mode.into());
                }
                // Noted before its children, which are in it.
                page.place_node(id, placed(Node::Other), false);
                let children = self.replay_children(page, node.remove("childNodes"), id);
                out.insert("childNodes".into(), children);
            }
            DOCUMENT_TYPE_NODE => {
                let name = node.get("name")?.as_str()?;
                if !is_tag_name(name) {
                    return None;
                }
                out.insert("name".into(), name.into());
                for field in ["publicId", "systemId"] {
                    let text = node.get(field).and_then(Value::as_str).unwrap_or_default();
                    out.insert(field.into(), self.redact_text(text).into());
                }
                page.place_node(id, placed(Node::Other), false);
            }
            ELEMENT_NODE => {
                let in_marked = parent.is_some_and(|parent| page.masked(parent));
                let (tag, marked, field, editor) =
                    self.replay_element(&mut out, &mut node, id, in_marked, page)?;
                if editor {
                    page.editors.insert(id);
                }
                if editor || in_editor {
                    let name = out.get("tagName").and_then(Value::as_str).unwrap_or_default();
                    page.edits.note_element(id, name);
                }
                page.place_node(id, placed(Node::Element(tag)), marked);
                if let Some(name) = out.get("tagName").and_then(Value::as_str) {
                    page.note_svg_element(id, parent, name);
                }
                if let Some((hints, holds_mark)) = field {
                    page.note_field(id, hints, holds_mark);
                }
                if marked {
                    page.mark_select_around(id);
                }
                let mut children = self.replay_children(page, node.remove("childNodes"), id);
                if !page.masked(id) && !page.in_editor(id) {
                    self.svg_text_read_whole(page, &out, &mut children);
                }
                out.insert("childNodes".into(), children);
            }
            TEXT_NODE => {
                let text = match node.remove("textContent") {
                    Some(Value::String(text)) => text,
                    _ => String::new(),
                };
                let tag = page.tag(parent);
                page.place_node(id, placed(Node::Text(tag)), false);
                page.note_svg_text(id, parent, &text);
                let typed_secret = parent.is_none_or(|parent| page.typed_secret(parent));
                let masked = page.masked(id);
                // What a mark arriving later would mask of it.
                let stars = match tag {
                    Tag::Script | Tag::Style => 0,
                    Tag::Textarea if typed_secret => 0,
                    _ if masked => 0,
                    _ => stars_of(&text),
                };
                if stars > 0
                    && let Some(placed) = page.nodes.get_mut(&id)
                {
                    placed.stars = stars;
                }
                let text = match page.editor_of(id) {
                    Some(editor) if !self.off && editor::is_held(tag, masked) => {
                        page.edits.note_text(id, &text);
                        if page.snapshotting {
                            self.text_in(tag, masked, typed_secret, true, text)
                        } else {
                            // Added as the page is typed into: held until it settles.
                            page.edits.touch(editor, id, page.now);
                            editor::held(&text)
                        }
                    }
                    editor => self.text_in(tag, masked, typed_secret, editor.is_some(), text),
                };
                out.insert("textContent".into(), text.into());
                if node.get("isStyle") == Some(&Value::Bool(true)) {
                    out.insert("isStyle".into(), true.into());
                }
            }
            CDATA_NODE | COMMENT_NODE => {
                // Comments are no part of what the page shows.
                out.insert("textContent".into(), "".into());
                page.place_node(id, placed(Node::Other), false);
            }
            _ => return None,
        }
        if let Some(root) = node.get("rootId").and_then(Value::as_u64) {
            out.insert("rootId".into(), root.into());
        }
        copy_flags(&mut out, &node, &["isShadowHost", "isShadow"]);
        out.insert("id".into(), id.into());
        Some(Value::Object(out))
    }

    fn replay_children(&mut self, page: &mut ReplayPage, children: Option<Value>, parent: u64) -> Value {
        let Some(Value::Array(children)) = children else {
            return Value::Array(Vec::new());
        };
        Value::Array(
            children
                .into_iter()
                .filter_map(|child| self.replay_node(page, child, Some(parent)))
                .collect(),
        )
    }

    /// The tag name, attributes and flags of an element node, into `out`;
    /// `in_marked` says it is inside an element marked `data-stepcast-mask`.
    /// Returns what the element is, whether it is marked itself, and for a
    /// form field what its attributes say and whether a marked element is
    /// inside it; `None` for a tag name that is not one.
    #[allow(clippy::type_complexity)]
    fn replay_element(
        &mut self,
        out: &mut Map<String, Value>,
        node: &mut Map<String, Value>,
        node_id: u64,
        in_marked: bool,
        page: &ReplayPage,
    ) -> Option<(Tag, bool, Option<(FieldHints, bool)>, bool)> {
        let name = node.get("tagName")?.as_str()?.to_string();
        if !is_tag_name(&name) {
            return None;
        }
        let attributes = match node.remove("attributes") {
            Some(Value::Object(attributes)) => attributes,
            None => Map::new(),
            Some(_) => return None,
        };
        let tag = Tag::of(&name, &attributes);
        let marked = !page.ignore_marks && has_mask_attribute(&attributes);
        let editor = is_editor(&attributes);
        // A field's value is masked or not by what the field is, which its
        // attributes and its options (a marked one) say.
        let field = tag.control().map(|control| {
            let hints = FieldHints::new(control, &attributes);
            let (name, id) = hints.identity();
            // A secret field the page moved (removed and added again, with
            // its id) is still secret.
            let secret_by_place = page.takes_place(name, id)
                || page.secret_removed.contains(&node_id)
                || (!page.ignore_marks && holds_marked_element(node.get("childNodes"), 0));
            (hints, secret_by_place)
        });
        let typed_secret = in_marked
            || marked
            || field
                .as_ref()
                .is_none_or(|(hints, holds_mark)| *holds_mark || hints.never_shown() || hints.looks_secret());
        out.insert("tagName".into(), name.into());
        out.insert(
            "attributes".into(),
            Value::Object(self.attributes(tag, attributes, typed_secret, in_marked || marked)),
        );
        copy_flags(out, node, &["isSVG", "needBlock", "isCustom"]);
        Some((tag, marked, field, editor))
    }

    /// The attributes of an element of kind `tag`; `typed_secret` masks
    /// what was typed into a field (its `value`), and `masked` (it is marked
    /// `data-stepcast-mask` or inside such an element) keeps its images out.
    fn attributes(
        &mut self,
        tag: Tag,
        attributes: Map<String, Value>,
        typed_secret: bool,
        masked: bool,
    ) -> Map<String, Value> {
        attributes
            .into_iter()
            .filter_map(|(name, value)| {
                let value = self.attribute(tag, &name, value, typed_secret, masked)?;
                Some((name, value))
            })
            .collect()
    }

    /// One attribute of an element of kind `tag`; `None` leaves it out. A
    /// `null` value, which removes the attribute in a mutation, is kept.
    fn attribute(
        &mut self,
        tag: Tag,
        name: &str,
        value: Value,
        typed_secret: bool,
        masked: bool,
    ) -> Option<Value> {
        if !is_attribute_name(name) {
            return None;
        }
        let lower = name.to_ascii_lowercase();
        if is_event_handler(&lower) || matches!(lower.as_str(), "srcdoc" | "nonce" | "rr_dataurl") {
            return None;
        }
        // What was picked, what a `<meta>` holds, and where a `<link>` that
        // is not a stylesheet points (the replay needs none of it).
        if matches!(
            (tag, lower.as_str()),
            (Tag::Option, "selected")
                | (Tag::Meta, "content" | "http-equiv")
                | (Tag::Link { stylesheet: false }, "href" | "imagesrcset")
        ) {
            return None;
        }
        // A masked element's images: what it shows is kept out, as its text is.
        let image = IMAGE_ATTRIBUTES.contains(&lower.as_str())
            || (tag == Tag::Graphic && matches!(lower.as_str(), "href" | "xlink:href"));
        if masked && image && !value.is_null() {
            return None;
        }
        match value {
            Value::Null => Some(Value::Null),
            Value::Bool(flag) => Some(Value::Bool(flag)),
            // rrweb's own numbers: scroll positions and media state.
            Value::Number(n) if lower.starts_with("rr_") => Some(Value::Number(n)),
            Value::Number(n) => self
                .attribute_text(tag, &lower, n.to_string(), typed_secret, masked)
                .map(Value::String),
            Value::String(text) => self
                .attribute_text(tag, &lower, text, typed_secret, masked)
                .map(Value::String),
            Value::Object(declarations) if lower == "style" => {
                Some(Value::Object(self.style_change(declarations, masked)))
            }
            _ => None,
        }
    }

    /// The text of an attribute, by its lowercase name `name`, of an
    /// element that is `masked` or not.
    fn attribute_text(
        &mut self,
        tag: Tag,
        name: &str,
        text: String,
        typed_secret: bool,
        masked: bool,
    ) -> Option<String> {
        match (tag, name) {
            (Tag::Field { label: false, .. } | Tag::Textarea, "value") => {
                Some(self.typed(&text, typed_secret))
            }
            _ if text.is_empty() => Some(text),
            // A stylesheet inside a masked element styles the whole page; an
            // element's own style shows images in it.
            // Nothing a masked element's style names lets anything through.
            (_, "style") if masked => {
                Some(self.counting(false, |r| r.redact_css_owned(without_css_urls(&text))))
            }
            (_, "_csstext") => Some(self.counting(!masked, |r| r.redact_css_owned(text))),
            (_, "style") => Some(self.redact_css_owned(text)),
            // What a masked element says of itself is masked, as its text is.
            _ if masked && TEXT_ATTRIBUTES.contains(&name) => Some(self.mask_text(&text)),
            (_, "srcset") => self.redact_srcset(&text, tag == Tag::Image),
            // A `javascript:` URL is code.
            _ if URL_ATTRIBUTES.contains(&name) && is_javascript_url(&text) => None,
            _ if URL_ATTRIBUTES.contains(&name) && shows_image(tag, name) && !masked => {
                let url = self.url_changed(&text).unwrap_or(text);
                self.replay_urls.push(url_key(&url));
                Some(url)
            }
            _ if URL_ATTRIBUTES.contains(&name) => Some(self.url_changed(&text).unwrap_or(text)),
            (_, "d") if svg::is_path_data(&text) => Some(self.svg_path_data(text)),
            _ => {
                // `data-api-key` is read as the key `api-key`.
                let key = name.strip_prefix("data-").unwrap_or(name);
                let mut value = Value::String(text);
                self.redact_field(key, &mut value);
                match value {
                    Value::String(text) => Some(text),
                    _ => None,
                }
            }
        }
    }

    /// The `style` of an element changed in a mutation: each property's new
    /// value, a value and its priority, or `false` for a property removed.
    /// A `masked` element's style loses its URLs.
    fn style_change(&mut self, declarations: Map<String, Value>, masked: bool) -> Map<String, Value> {
        let css = |r: &mut Self, css: &str| {
            if masked {
                r.counting(false, |r| r.redact_css(&without_css_urls(css)))
            } else {
                r.redact_css(css)
            }
        };
        declarations
            .into_iter()
            .filter(|(property, _)| is_css_property(property))
            .filter_map(|(property, value)| {
                let value = match value {
                    Value::String(text) => css(self, &text).into(),
                    Value::Array(pair) => match pair.as_slice() {
                        [Value::String(text), Value::String(priority)] => {
                            Value::Array(vec![css(self, text).into(), css_priority(priority).into()])
                        }
                        _ => return None,
                    },
                    Value::Bool(false) => Value::Bool(false),
                    _ => return None,
                };
                Some((property, value))
            })
            .collect()
    }

    /// The text of a text node in an element of kind `parent`, `masked` if
    /// it is inside an element marked `data-stepcast-mask`; `typed_secret`
    /// says what is typed into the parent is secret, for a `<textarea>`.
    ///
    /// Text in an editor (`editor`) is typed: rrweb records it at each
    /// keystroke, so a token being typed shows its first letters before the
    /// text pass can tell it is one. There a word that starts as a known
    /// token does ([`TOKEN_PREFIX`]) is masked whatever its length (issue
    /// #41).
    fn text_in(
        &mut self,
        parent: Tag,
        masked: bool,
        typed_secret: bool,
        editor: bool,
        text: String,
    ) -> String {
        match parent {
            Tag::Script => SCRIPT_TEXT.into(),
            Tag::Textarea => self.typed(&text, typed_secret),
            // Most text nodes are the whitespace between elements.
            _ if text.trim().is_empty() => text,
            // A stylesheet's text is no text the page shows; rrweb does not
            // mask it either.
            Tag::Style => self.counting(!masked, |r| r.redact_css_owned(text)),
            _ if masked => self.mask_text(&text),
            _ if editor => self.editor_text_pass(&text),
            _ => self
                .redact_text_changed(&text, super::text::TextKind::Free)
                .unwrap_or(text),
        }
    }

    /// The text pass of editor text, with every word that starts as a known
    /// token masked too, whatever its length. Both read the text as it is:
    /// a token's prefix masked first would hide from the text pass what is
    /// glued to it (a card number right after a token). Counted as the masks
    /// it shows.
    pub(super) fn editor_text_pass(&mut self, text: &str) -> String {
        // Redaction off shows the text as it is, and counts nothing.
        if self.off {
            return text.to_string();
        }
        if !TOKEN_PREFIX.is_match(text) {
            return self
                .redact_text_changed(text, super::text::TextKind::Free)
                .unwrap_or_else(|| text.to_string());
        }
        let before = self.count;
        let passed = self
            .redact_text_changed(text, super::text::TextKind::Free)
            .unwrap_or_else(|| text.to_string());
        let prefixed = self.mask_token_prefixes(text);
        let out = super::text::masked_ranges(text, &passed)
            .and_then(|ranges| super::text::with_masks(text, &prefixed, ranges))
            .unwrap_or_else(|| {
                // A pass that did more than put masks in (JSON read and written
                // again) is run over the prefixes masked, as it always was.
                self.redact_text_changed(&prefixed, super::text::TextKind::Free)
                    .unwrap_or(prefixed)
            });
        let masks = out.matches(super::MASK).count();
        self.count = before + masks.saturating_sub(text.matches(super::MASK).count()).max(1);
        out
    }

    /// `text` with every word that starts as a known token masked.
    fn mask_token_prefixes(&mut self, text: &str) -> String {
        if !TOKEN_PREFIX.is_match(text) {
            return text.to_string();
        }
        TOKEN_PREFIX
            .replace_all(text, |caps: &regex::Captures| self.mask_only(&caps[0]))
            .into_owned()
    }

    /// CSS: stylesheets, `style` attributes and rules. Secrets in CSS sit
    /// in URLs (`url(https://…?X-Amz-Signature=…)`), which get the URL pass,
    /// or have the shape of a token or were seen before, which is looked for
    /// everywhere. The text pass is not used: it reads `.pin:focus{…}` and
    /// `--token-color:#fff` as secrets named by their keys, which would break
    /// the page's styles for nothing.
    fn redact_css(&mut self, css: &str) -> String {
        self.note_css_urls(css);
        self.note_css_families(css);
        self.css_changed(css).unwrap_or_else(|| css.to_string())
    }

    /// [`Redactor::redact_css`] of a CSS text we own, kept as it is when
    /// nothing in it changes.
    fn redact_css_owned(&mut self, css: String) -> String {
        self.note_css_urls(&css);
        self.note_css_families(&css);
        self.css_changed(&css).unwrap_or(css)
    }

    /// [`Redactor::redact_css`], or `None` when the CSS comes out as it went
    /// in, as nearly every stylesheet does: the URLs are redacted in turn,
    /// and the text rebuilt only around those that changed.
    fn css_changed(&mut self, css: &str) -> Option<String> {
        if css.trim().is_empty() {
            return None;
        }
        let entry = self.mode == super::Reading::Entry;
        let out = if entry {
            self.with_additions(css, |r, css| r.css_stages(css))
        } else {
            self.entry(css, |r, css| r.css_stages(css))
        };
        if !entry {
            return out;
        }
        // Encoded secrets in the paths of its URLs, last.
        self.encoded_paths_in_text_changed(out.as_deref().unwrap_or(css))
            .or(out)
    }

    fn css_stages(&mut self, css: &str) -> Option<String> {
        let mut spliced = Splice::default();
        for caps in CSS_URL.captures_iter(css) {
            let url = (1..=5)
                .find_map(|group| caps.get(group))
                .expect("one URL group matches");
            spliced.replace(url.range(), url.as_str(), self.url_changed(url.as_str()));
        }
        let urls_redacted = spliced.apply(css);
        // URLs in other strings: `image-set("…" 1x)`, custom properties.
        let current = urls_redacted.as_deref().unwrap_or(css);
        let mut spliced = Splice::default();
        for caps in CSS_STRING.captures_iter(current) {
            // A comment has neither group.
            let Some(text) = caps.get(1).or_else(|| caps.get(2)) else {
                continue;
            };
            if url::looks_like_url(text.as_str()) {
                spliced.replace(text.range(), text.as_str(), self.url_changed(text.as_str()));
            }
        }
        let strings_redacted = spliced.apply(current).or(urls_redacted);
        let current = strings_redacted.as_deref().unwrap_or(css);
        let shapes_masked = self
            .around_memory(current, |r, text| r.token_shapes_masked(text))
            .or(strings_redacted);
        // A token written with escapes (`\73 k_live_…`) shows as itself.
        let current = shapes_masked.as_deref().unwrap_or(css);
        self.css_escapes_read(current).or(shapes_masked)
    }

    /// `css` with the escapes of letters and digits read, if the token
    /// shapes and values seen before then mask more in it; `None` otherwise.
    /// Only then is the CSS written so, which can change what an escaped
    /// selector matches (`.\31 0`), but never shows more.
    fn css_escapes_read(&mut self, css: &str) -> Option<String> {
        let read = css_unescape_plain(css);
        if read == css {
            return None;
        }
        self.around_memory(&read, |r, text| r.token_shapes_masked(text))
    }

    /// Notes the URLs `css` shows something from, as the page reads them
    /// (escapes and all) and as written, and the strings of its
    /// `image-set()`s. It reads only: what is written of the CSS comes from
    /// [`Redactor::css_changed`] alone. An asset is kept for one of these
    /// only if the URL pass leaves its URL as it is (see `asset`).
    fn note_css_urls(&mut self, css: &str) {
        let names = css.contains("@import")
            || css
                .as_bytes()
                .windows(4)
                .any(|w| w.eq_ignore_ascii_case(b"url(") || w.eq_ignore_ascii_case(b"set("));
        if !names {
            return;
        }
        for caps in CSS_URL_ESCAPED.captures_iter(css) {
            let url = (1..=5)
                .find_map(|group| caps.get(group))
                .expect("one URL group matches");
            self.note_page_url(url.as_str());
        }
        if css.as_bytes().windows(4).any(|w| w.eq_ignore_ascii_case(b"set(")) && IMAGE_SET.is_match(css) {
            for inside in IMAGE_SET.captures_iter(css) {
                let without_urls = CSS_URL_ESCAPED.replace_all(&inside[1], "");
                for string in CSS_STRING.captures_iter(&without_urls) {
                    if let Some(text) = string.get(1).or_else(|| string.get(2)) {
                        self.replay_urls.push(url_key(&css_unescape(text.as_str())));
                    }
                }
            }
        }
    }

    /// Notes the font families `css` uses ([`asset::families_named`]): only
    /// those let another origin's `@font-face` through.
    fn note_css_families(&mut self, css: &str) {
        asset::families_named(css, |family| self.replay_urls.push(family_key(family)));
    }

    /// Runs `f`; unless `counted`, the URLs it names let no asset through
    /// (CSS a masked element holds or adopts).
    fn counting<T>(&mut self, counted: bool, f: impl FnOnce(&mut Self) -> T) -> T {
        let named = self.replay_urls.len();
        let out = f(self);
        if !counted {
            self.replay_urls.truncate(named);
        }
        out
    }

    /// Notes `url`, redacted, as one the page shows (an image's `src`, a
    /// `url()`), and a CSS URL with escapes (`a\).png`) also as the page
    /// reads it (`a).png`), which it asks for. An asset is kept only for a
    /// URL the page shows; a link (`<a href>`) or a form's `action` names a
    /// URL without showing it.
    fn note_page_url(&mut self, url: &str) {
        self.replay_urls.push(url_key(url));
        if url.contains('\\') {
            self.replay_urls.push(url_key(&css_unescape(url)));
        }
    }

    /// A `srcset`: through the text pass whole, as any attribute is, exactly
    /// as it always was. When it is an image's (`shown`), the candidate URLs
    /// it comes out with are noted ([`srcset_urls`]): a URL the text pass
    /// changed names no response, so its asset is not kept, and neither is
    /// one the URL pass would change (see `asset`).
    fn redact_srcset(&mut self, srcset: &str, shown: bool) -> Option<String> {
        let mut value = Value::String(srcset.to_string());
        self.redact_field("srcset", &mut value);
        let Value::String(text) = value else {
            return None;
        };
        if shown {
            for url in srcset_urls(&text) {
                self.replay_urls.push(url_key(url));
            }
        }
        Some(text)
    }

    /// Text inside a masked element, as stars, keeping its spaces and line
    /// breaks, as rrweb masks text. Text that is stars already is not counted.
    fn mask_text(&mut self, text: &str) -> String {
        if self.off {
            return text.to_string();
        }
        if text.chars().any(|c| c != '*' && !c.is_whitespace()) {
            self.count += 1;
        }
        text.chars()
            .map(|c| if c.is_whitespace() { c } else { '*' })
            .collect()
    }

    /// What was typed into a field: masked when the field is secret,
    /// otherwise through the text pass, as the value of its step is.
    fn typed(&mut self, text: &str, secret: bool) -> String {
        if secret {
            self.mask_typed(text)
        } else {
            self.redact_text(text)
        }
    }

    /// What was typed, as stars, one per character, as rrweb masks it. A
    /// value that is not stars already counts as a redaction.
    fn mask_typed(&mut self, text: &str) -> String {
        if self.off {
            return text.to_string();
        }
        if text.chars().any(|c| c != '*') {
            self.count += 1;
        }
        "*".repeat(text.chars().count())
    }

    fn incremental(&mut self, page: &mut ReplayPage, data: Map<String, Value>) -> Option<Map<String, Value>> {
        let source = data.get("source")?.as_u64()?;
        let mut out = Map::new();
        out.insert("source".into(), source.into());
        match source {
            MUTATION => self.mutation(page, data, &mut out),
            MOUSE_MOVE | TOUCH_MOVE | DRAG => {
                let positions = each_object(data.get("positions"), |position| {
                    let mut kept = Map::new();
                    copy_numbers(&mut kept, position, &["x", "y", "id", "timeOffset"])?;
                    Some(kept)
                });
                out.insert("positions".into(), positions);
            }
            MOUSE_INTERACTION => {
                copy_numbers(&mut out, &data, &["type", "id"])?;
                copy_optional_numbers(&mut out, &data, &["x", "y", "pointerType"]);
                // An editor that loses focus is done with: its text settles.
                if data.get("type").and_then(Value::as_u64) == Some(editor::BLUR)
                    && let Some(editor) = data
                        .get("id")
                        .and_then(Value::as_u64)
                        .and_then(|id| page.editor_of(id))
                {
                    page.edits.blur(editor, page.now);
                }
            }
            SCROLL => copy_numbers(&mut out, &data, &["id", "x", "y"])?,
            VIEWPORT_RESIZE => copy_numbers(&mut out, &data, &["width", "height"])?,
            INPUT => {
                copy_numbers(&mut out, &data, &["id"])?;
                let text = data.get("text").and_then(Value::as_str).unwrap_or_default();
                let id = data.get("id").and_then(Value::as_u64);
                let field = id.is_some_and(|id| {
                    matches!(
                        page.nodes.get(&id).map(|placed| placed.node),
                        Some(Node::Element(Tag::Field { label: false, .. } | Tag::Textarea))
                    )
                });
                let secret = !field || id.is_none_or(|id| page.typed_secret(id));
                out.insert("text".into(), self.typed(text, secret).into());
                out.insert(
                    "isChecked".into(),
                    data.get("isChecked")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                        .into(),
                );
                copy_flags(&mut out, &data, &["userTriggered"]);
            }
            MEDIA_INTERACTION => {
                copy_numbers(&mut out, &data, &["type", "id"])?;
                copy_optional_numbers(&mut out, &data, &["currentTime", "volume", "playbackRate"]);
                copy_flags(&mut out, &data, &["muted", "loop"]);
            }
            STYLE_SHEET_RULE => {
                // Rules of a stylesheet a masked element holds, or of a
                // constructed one not known to be adopted outside one, show
                // nothing an asset may stand for.
                let owner = match number(data.get("styleId")).and_then(|id| id.as_u64()) {
                    Some(style) => page.style_owners.get(&style).copied(),
                    None => data.get("id").and_then(Value::as_u64),
                };
                let counted = owner.is_some_and(|owner| !page.masked(owner));
                self.counting(counted, |r| r.style_sheet_rule(&data, &mut out));
            }
            STYLE_DECLARATION => self.style_declaration(&data, &mut out)?,
            SELECTION => {
                let ranges = each_object(data.get("ranges"), |range| {
                    let mut kept = Map::new();
                    copy_numbers(&mut kept, range, &["start", "startOffset", "end", "endOffset"])?;
                    Some(kept)
                });
                out.insert("ranges".into(), ranges);
            }
            ADOPTED_STYLE_SHEET => {
                copy_numbers(&mut out, &data, &["id"])?;
                let owner = data.get("id").and_then(Value::as_u64).unwrap_or_default();
                if let Some(Value::Array(styles)) = data.get("styleIds") {
                    for style in styles.iter().filter_map(Value::as_u64) {
                        page.style_owners.insert(style, owner);
                    }
                }
                let counted = !page.masked(owner);
                out.insert("styleIds".into(), ids(data.get("styleIds")));
                if data.contains_key("styles") {
                    let styles = self.counting(counted, |r| {
                        each_object(data.get("styles"), |style| {
                            let mut kept = Map::new();
                            copy_numbers(&mut kept, style, &["styleId"])?;
                            kept.insert("rules".into(), r.added_rules(style.get("rules")));
                            Some(kept)
                        })
                    });
                    out.insert("styles".into(), styles);
                }
            }
            CUSTOM_ELEMENT => {
                if let Some(name) = data
                    .get("define")
                    .and_then(|d| d.get("name"))
                    .and_then(Value::as_str)
                {
                    if !is_tag_name(name) {
                        return None;
                    }
                    let mut define = Map::new();
                    define.insert("name".into(), name.into());
                    out.insert("define".into(), Value::Object(define));
                }
            }
            _ => return None,
        }
        Some(out)
    }

    /// A mutation, in the order rrweb's replayer applies it: nodes removed,
    /// nodes added, text changed, attributes changed. A change to a node the
    /// page does not know is left out, and so is a node added under one.
    fn mutation(
        &mut self,
        page: &mut ReplayPage,
        mut data: Map<String, Value>,
        out: &mut Map<String, Value>,
    ) {
        // An element marked `data-stepcast-mask` in this mutation masks the
        // text added to it and changed in it in the same mutation. The text
        // already in it, and in a shadow host marked a slot host, is masked
        // at the end.
        let mut marks_arrived = Vec::new();
        if let Some(Value::Array(changes)) = data.get("attributes") {
            for change in changes {
                if let Some(id) = change.get("id").and_then(Value::as_u64)
                    && let Some(Value::Object(attributes)) = change.get("attributes")
                {
                    if !page.ignore_marks && page.nodes.contains_key(&id) && !page.masked(id) {
                        if has_mask_attribute(attributes) {
                            marks_arrived.push((id, false));
                        } else if has_attribute(attributes, SLOT_HOST_ATTRIBUTE) {
                            marks_arrived.push((id, true));
                        }
                    }
                    page.note_mask(id, attributes);
                }
            }
        }
        // Secret fields this mutation removes, for a field it adds in their place.
        let removed: HashMap<u64, Option<u64>> = match data.get("removes") {
            Some(Value::Array(removes)) => removes
                .iter()
                .filter_map(|remove| {
                    let id = remove.get("id").and_then(Value::as_u64)?;
                    Some((id, remove.get("parentId").and_then(Value::as_u64)))
                })
                .collect(),
            _ => HashMap::new(),
        };
        if !removed.is_empty() {
            page.note_replaced(&removed);
        }
        let removes = each_object(data.get("removes"), |remove| {
            let mut kept = Map::new();
            copy_numbers(&mut kept, remove, &["parentId", "id"])?;
            copy_flags(&mut kept, remove, &["isShadow"]);
            if let Some(id) = remove.get("id").and_then(Value::as_u64) {
                page.edits.forget(id);
                page.svg_texts.forget(id);
                page.nodes.remove(&id);
            }
            Some(kept)
        });
        let mut adds = match data.remove("adds") {
            Some(Value::Array(adds)) => self.added_nodes(page, adds),
            _ => Vec::new(),
        };
        let mut texts = each_object(data.get("texts"), |change| {
            let id = change.get("id")?.as_u64()?;
            let Some(Placed {
                node: Node::Text(parent),
                ..
            }) = page.nodes.get(&id).copied()
            else {
                return None;
            };
            let mut kept = Map::new();
            copy_numbers(&mut kept, change, &["id"])?;
            page.note_svg_text_change(id, change.get("value"));
            let masked = page.masked(id);
            let editor = page
                .editor_of(id)
                .filter(|_| !self.off && editor::is_held(parent, masked));
            // What a mark arriving later would mask of it: a textarea's text
            // here goes out as stars.
            let stars = match (change.get("value"), parent) {
                (_, Tag::Script | Tag::Style | Tag::Textarea) => 0,
                _ if masked => 0,
                (Some(Value::String(text)), _) => stars_of(text),
                _ => 0,
            };
            if let Some(placed) = page.nodes.get_mut(&id) {
                placed.stars = stars;
            }
            // A textarea's text changed by a script follows what is typed,
            // keystroke by keystroke: masked always; the input event at the
            // change carries the value, as its step does. An editor's is
            // held until it settles.
            let value = match (change.get("value")?, editor) {
                (Value::String(text), Some(editor)) => {
                    page.edits.note_text(id, text);
                    page.edits.touch(editor, id, page.now);
                    Value::String(editor::held(text))
                }
                (Value::String(text), None) => Value::String(self.text_in(
                    parent,
                    masked,
                    true,
                    page.editor_of(id).is_some(),
                    text.clone(),
                )),
                (Value::Null, editor) => {
                    if editor.is_some() {
                        page.edits.note_text(id, "");
                    }
                    Value::Null
                }
                _ => return None,
            };
            kept.insert("value".into(), value);
            Some(kept)
        });
        let attributes = match data.remove("attributes") {
            Some(Value::Array(changes)) => self.attribute_changes(page, changes),
            _ => Vec::new(),
        };
        // SVG text read whole first: stars for a mark that arrived go after,
        // and win.
        self.svg_texts_changed(page, &mut adds, &mut texts);
        if !marks_arrived.is_empty()
            && let Value::Array(texts) = &mut texts
        {
            texts.extend(self.star_marked_text(page, marks_arrived));
        }
        out.insert("texts".into(), texts);
        out.insert("attributes".into(), Value::Array(attributes));
        out.insert("removes".into(), removes);
        out.insert("adds".into(), Value::Array(adds));
        copy_flags(out, &data, &["isAttachIframe"]);
    }

    /// The text already shown under the elements `marks` arrived on in a
    /// mutation (`data-stepcast-mask`, or, `true`, a slot host's mark, which
    /// masks its own text and not its shadow root's), as text changes that
    /// mask it: what the page showed before stays in the replay up to the
    /// mark, and is masked from it on. Text held in an editor stays held: it
    /// settles masked. The page's nodes are indexed once for the mutation,
    /// [`MAX_MARK_READS`] at most in a document; past it, the page is lost
    /// track of.
    fn star_marked_text(&mut self, page: &mut ReplayPage, mut marks: Vec<(u64, bool)>) -> Vec<Value> {
        if self.off {
            return Vec::new();
        }
        page.mark_reads = page.mark_reads.saturating_add(page.nodes.len());
        if page.mark_reads > MAX_MARK_READS {
            page.lose_track();
            return Vec::new();
        }
        let mut children: IdMap<Vec<u64>> = IdMap::default();
        for (&id, placed) in &page.nodes {
            if let Some(parent) = placed.parent {
                children.entry(parent).or_default().push(id);
            }
        }
        // Marks first, then slot hosts: each node's children are taken once
        // (a loop ends there), and a mark takes the shadow roots in it too.
        marks.sort_by_key(|&(id, slot_host)| (slot_host, id));
        let mut out = Vec::new();
        for (mark, slot_host) in marks {
            let mut stack = vec![(mark, 0usize)];
            while let Some((parent, depth)) = stack.pop() {
                let Some(mut kids) = children.remove(&parent) else {
                    continue;
                };
                kids.sort_unstable();
                for kid in kids {
                    let Some(placed) = page.nodes.get_mut(&kid) else {
                        continue;
                    };
                    if slot_host && placed.shadow {
                        continue;
                    }
                    if placed.stars > 0 && !page.edits.holds(kid) {
                        out.push(serde_json::json!({"id": kid, "value": "*".repeat(placed.stars as usize)}));
                        placed.stars = 0;
                        self.count += 1;
                    }
                    if depth + 1 < MAX_DEPTH {
                        stack.push((kid, depth + 1));
                    }
                }
            }
        }
        out
    }

    /// Nodes added in a mutation. rrweb lists a parent before the nodes added
    /// to it; an add whose parent comes later in the list is still placed, in
    /// a later pass, and one whose parent never comes is left out.
    fn added_nodes(&mut self, page: &mut ReplayPage, adds: Vec<Value>) -> Vec<Value> {
        let mut kept = Vec::with_capacity(adds.len());
        let mut waiting: Vec<Map<String, Value>> = adds
            .into_iter()
            .filter_map(|add| match add {
                Value::Object(add) => Some(add),
                _ => None,
            })
            .collect();
        // The nodes this mutation added in a secret field's place: rrweb
        // lists an added subtree flat, one add per node, so a node added under
        // one of them is in that place too.
        let mut in_place: HashSet<u64> = HashSet::new();
        // The nodes added in editors, to put in order once all are placed.
        let mut in_editors = Vec::new();
        loop {
            let before = waiting.len();
            let mut still_waiting = Vec::new();
            for mut add in waiting {
                let Some(parent) = add.get("parentId").and_then(Value::as_u64) else {
                    continue;
                };
                match page.nodes.get(&parent).map(|placed| placed.node) {
                    Some(Node::Element(_) | Node::Other) => {}
                    // A text node has no children.
                    Some(Node::Text(_)) => {
                        page.note_left_out(&add);
                        continue;
                    }
                    None => {
                        still_waiting.push(add);
                        continue;
                    }
                }
                // A node added where a secret field was removed lately takes
                // its place, with every field inside it.
                page.adding_in_place = in_place.contains(&parent)
                    || page
                        .replaced
                        .iter()
                        .any(|r| r.place == Some(parent) && (page.now - r.at).abs() <= REPLACE_WINDOW_MS);
                let id = add
                    .get("node")
                    .and_then(|node| node.get("id"))
                    .and_then(Value::as_u64);
                if page.adding_in_place
                    && let Some(id) = id
                {
                    in_place.insert(id);
                }
                let node = add
                    .remove("node")
                    .and_then(|node| self.replay_node(page, node, Some(parent)));
                page.adding_in_place = false;
                let Some(node) = node else {
                    continue;
                };
                if let Some(id) = id
                    && page.in_editor(parent)
                {
                    let sibling = |name: &str| add.get(name).and_then(Value::as_u64);
                    in_editors.push((parent, id, sibling("previousId"), sibling("nextId")));
                }
                let mut out = Map::new();
                out.insert("parentId".into(), add["parentId"].clone());
                for sibling in ["nextId", "previousId"] {
                    let id = match add.get(sibling) {
                        Some(id) if id.is_u64() => id.clone(),
                        // The replayer reads no next sibling as "append".
                        _ if sibling == "nextId" => Value::Null,
                        _ => continue,
                    };
                    out.insert(sibling.into(), id);
                }
                out.insert("node".into(), node);
                kept.push(Value::Object(out));
            }
            if still_waiting.is_empty() || still_waiting.len() == before {
                for add in &still_waiting {
                    page.note_left_out(add);
                }
                if !in_editors.is_empty() {
                    page.edits.order(in_editors);
                }
                return kept;
            }
            waiting = still_waiting;
        }
    }

    fn attribute_changes(&mut self, page: &mut ReplayPage, changes: Vec<Value>) -> Vec<Value> {
        changes
            .into_iter()
            .filter_map(|change| {
                let Value::Object(mut change) = change else {
                    return None;
                };
                let id = change.get("id")?.as_u64()?;
                let Some(Placed {
                    node: Node::Element(tag),
                    ..
                }) = page.nodes.get(&id).copied()
                else {
                    return None;
                };
                let Some(Value::Object(attributes)) = change.remove("attributes") else {
                    return None;
                };
                // A field that becomes a button, or a button that becomes a
                // field, is redacted as what it is now.
                let tag = match (tag, attributes.get("type")) {
                    // A `type` removed (`null`) makes a text field.
                    (
                        Tag::Field { select: false, .. },
                        Some(input_type @ (Value::String(_) | Value::Null)),
                    ) => {
                        let tag = Tag::input(input_type.as_str());
                        if let Some(placed) = page.nodes.get_mut(&id) {
                            placed.node = Node::Element(tag);
                        }
                        tag
                    }
                    _ => tag,
                };
                page.update_field(id, &attributes);
                // An element made an editor: what is in it is put in order.
                if is_editor(&attributes) {
                    let was = page.in_editor(id);
                    page.editors.insert(id);
                    if !was {
                        page.adopt_editor(id);
                    }
                }
                // A `value` changed by a script follows what is typed (React
                // keeps the attribute in step with every keystroke): masked
                // always. The input event at the change carries the value, as
                // its step does.
                let mut out = Map::new();
                out.insert("id".into(), id.into());
                let masked = page.masked(id);
                out.insert(
                    "attributes".into(),
                    Value::Object(self.attributes(tag, attributes, true, masked)),
                );
                Some(Value::Object(out))
            })
            .collect()
    }

    /// Rules inserted into or deleted from a stylesheet, or all of its text replaced.
    fn style_sheet_rule(&mut self, data: &Map<String, Value>, out: &mut Map<String, Value>) {
        copy_optional_numbers(out, data, &["id", "styleId"]);
        if data.contains_key("removes") {
            let removes = each_object(data.get("removes"), |remove| {
                let mut kept = Map::new();
                kept.insert("index".into(), rule_index(remove.get("index"))?);
                Some(kept)
            });
            out.insert("removes".into(), removes);
        }
        if data.contains_key("adds") {
            out.insert("adds".into(), self.added_rules(data.get("adds")));
        }
        for field in ["replace", "replaceSync"] {
            if let Some(css) = data.get(field).and_then(Value::as_str) {
                out.insert(field.into(), self.redact_css(css).into());
            }
        }
    }

    /// `[{rule, index?}]`, as stylesheet rules are added.
    fn added_rules(&mut self, rules: Option<&Value>) -> Value {
        each_object(rules, |rule| {
            let css = rule.get("rule")?.as_str()?;
            let mut kept = Map::new();
            kept.insert("rule".into(), self.redact_css(css).into());
            if rule.contains_key("index") {
                kept.insert("index".into(), rule_index(rule.get("index"))?);
            }
            Some(kept)
        })
    }

    /// One declaration of a rule set or removed.
    fn style_declaration(&mut self, data: &Map<String, Value>, out: &mut Map<String, Value>) -> Option<()> {
        copy_optional_numbers(out, data, &["id", "styleId"]);
        out.insert("index".into(), ids(data.get("index")));
        if let Some(Value::Object(set)) = data.get("set") {
            let property = set.get("property")?.as_str()?;
            if !is_css_property(property) {
                return None;
            }
            let mut kept = Map::new();
            kept.insert("property".into(), property.into());
            let value = match set.get("value") {
                Some(Value::String(css)) => self.redact_css(css).into(),
                _ => Value::Null,
            };
            kept.insert("value".into(), value);
            if let Some(priority) = set.get("priority").and_then(Value::as_str) {
                kept.insert("priority".into(), css_priority(priority).into());
            }
            out.insert("set".into(), Value::Object(kept));
        }
        if let Some(Value::Object(remove)) = data.get("remove") {
            let property = remove.get("property")?.as_str()?;
            if !is_css_property(property) {
                return None;
            }
            let mut kept = Map::new();
            kept.insert("property".into(), property.into());
            out.insert("remove".into(), Value::Object(kept));
        }
        Some(())
    }
}

/// A URL as [`ReplayPage`] notes it: a 64-bit hash, so noting the URLs a page
/// shows copies none of them.
fn url_key(url: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut hasher);
    hasher.finish()
}

/// A font family the page's CSS uses, noted with its URLs ([`url_key`]); no
/// URL holds a NUL.
fn family_key(family: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    "\0font-family\0".hash(&mut hasher);
    family.hash(&mut hasher);
    hasher.finish()
}

/// Whether the attribute `name` of an element of kind `tag` is an address the
/// page shows something from, which lets an asset through (see
/// [`Redactor::note_page_url`]).
fn shows_image(tag: Tag, name: &str) -> bool {
    matches!(
        (tag, name),
        (Tag::Image | Tag::Field { label: true, .. }, "src")
            | (Tag::Video, "poster")
            | (Tag::Graphic, "href" | "xlink:href")
            | (Tag::Link { stylesheet: true }, "href")
            | (_, "background")
    )
}

/// CSS with its `url(…)`s emptied (`url()`), for the style of a masked
/// element: the images it shows are kept out of the replay.
/// The URLs of a `srcset`'s candidates. A URL ends at whitespace, and commas
/// at its end end the candidate, as browsers read it, so the comma in a
/// `data:` URL does not split it.
fn srcset_urls(srcset: &str) -> Vec<&str> {
    let mut urls = Vec::new();
    let mut rest = srcset;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        if rest.is_empty() {
            return urls;
        }
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let (word, after) = rest.split_at(end);
        let url = word.trim_end_matches(',');
        if !url.is_empty() {
            urls.push(url);
        }
        rest = after;
        if url.len() < word.len() {
            continue;
        }
        let mut depth = 0i32;
        let end = rest
            .char_indices()
            .find(|&(_, c)| {
                match c {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                c == ',' && depth <= 0
            })
            .map_or(rest.len(), |(i, _)| i);
        rest = &rest[end..];
    }
}

fn without_css_urls(css: &str) -> String {
    // An `image-set()` names its images as plain strings too.
    let css = IMAGE_SET.replace_all(css, "none");
    let empty = |caps: &regex::Captures| {
        let whole = caps.get(0).expect("group 0").as_str();
        if whole
            .get(..4)
            .is_some_and(|start| start.eq_ignore_ascii_case("url("))
        {
            "url()".to_string()
        } else {
            // An `@import`, which a `style` attribute cannot hold.
            String::new()
        }
    };
    // Both ways of reading URLs: as the page does, then as redaction does.
    let css = CSS_URL_ESCAPED.replace_all(&css, empty);
    CSS_URL.replace_all(&css, empty).into_owned()
}

/// A number, as rrweb's times, positions and sizes are.
fn number(value: Option<&Value>) -> Option<Value> {
    match value? {
        Value::Number(n) => Some(Value::Number(n.clone())),
        _ => None,
    }
}

/// Copies the numbers `fields` from `from` into `to`; `None` if one is missing
/// or is not a number.
fn copy_numbers(to: &mut Map<String, Value>, from: &Map<String, Value>, fields: &[&str]) -> Option<()> {
    for field in fields {
        to.insert((*field).into(), number(from.get(*field))?);
    }
    Some(())
}

/// Copies those of the numbers `fields` that `from` has.
fn copy_optional_numbers(to: &mut Map<String, Value>, from: &Map<String, Value>, fields: &[&str]) {
    for field in fields {
        if let Some(n) = number(from.get(*field)) {
            to.insert((*field).into(), n);
        }
    }
}

/// Copies those of the booleans `fields` that `from` has.
fn copy_flags(to: &mut Map<String, Value>, from: &Map<String, Value>, fields: &[&str]) {
    for field in fields {
        if let Some(Value::Bool(flag)) = from.get(*field) {
            to.insert((*field).into(), Value::Bool(*flag));
        }
    }
}

/// The objects of an array, each rebuilt by `keep`, which drops those it
/// returns `None` for. Anything but an array is an empty one.
fn each_object(
    items: Option<&Value>,
    mut keep: impl FnMut(&Map<String, Value>) -> Option<Map<String, Value>>,
) -> Value {
    let Some(Value::Array(items)) = items else {
        return Value::Array(Vec::new());
    };
    Value::Array(
        items
            .iter()
            .filter_map(|item| keep(item.as_object()?).map(Value::Object))
            .collect(),
    )
}

/// The ids in an array of ids; anything else is left out.
fn ids(items: Option<&Value>) -> Value {
    let Some(Value::Array(items)) = items else {
        return Value::Array(Vec::new());
    };
    Value::Array(
        items
            .iter()
            .filter_map(|id| id.as_u64().map(|id| Value::Number(Number::from(id))))
            .collect(),
    )
}

/// Where a rule sits: an index, or a path of indexes into nested rules.
fn rule_index(index: Option<&Value>) -> Option<Value> {
    match index? {
        Value::Number(n) if n.is_u64() => Some(Value::Number(n.clone())),
        Value::Array(path) if path.iter().all(Value::is_u64) => Some(Value::Array(path.clone())),
        _ => None,
    }
}

/// `important` or nothing.
fn css_priority(priority: &str) -> &'static str {
    if priority.eq_ignore_ascii_case("important") {
        "important"
    } else {
        ""
    }
}

/// An element or doctype name: `div`, `my-widget`, `svg:path`, `foreignObject`.
fn is_tag_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 64
        && chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
}

/// An attribute name as pages write them, frameworks' (`@click`, `:value`,
/// `v-bind:x`) included. Anything else is not a name a page could have meant.
fn is_attribute_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 128
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, '_' | ':' | '@'))
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.' | '@'))
}

/// `javascript:…`, as browsers read it: case and leading spaces aside.
fn is_javascript_url(url: &str) -> bool {
    // Browsers drop leading controls and spaces, and tabs and line breaks anywhere.
    let scheme: String = url
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .take(11)
        .collect();
    scheme.eq_ignore_ascii_case("javascript:")
}

/// `onclick`, `onload`: code.
fn is_event_handler(lower: &str) -> bool {
    lower.len() > 2 && lower.starts_with("on") && lower[2..].bytes().all(|b| b.is_ascii_lowercase())
}

/// A CSS property name: `color`, `-webkit-mask`, `--brand-color`.
fn is_css_property(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redact::MASK;
    use serde_json::json;

    /// Node ids hash apart, the low bits too (where a table picks its
    /// bucket), also for ids a page picked to differ in their high bits
    /// only, which a hash that kept the id as it is would put in one bucket.
    #[test]
    fn node_ids_spread_over_the_buckets() {
        use std::hash::BuildHasher;
        let hash = IdHash::default();
        for step in [1u64, 1 << 7, 1 << 32, 1 << 50] {
            let buckets: HashSet<u64> = (0..1024u64).map(|i| hash.hash_one(i * step) & 2047).collect();
            assert!(
                buckets.len() > 600,
                "step {step}: {} buckets of 1024",
                buckets.len()
            );
        }
        let hashes: HashSet<u64> = (0..100_000u64).map(|i| hash.hash_one(i)).collect();
        assert_eq!(hashes.len(), 100_000);
    }

    impl Redactor {
        /// [`Redactor::redact_css`] as it was before it stopped rebuilding
        /// every URL.
        fn redact_css_as_before(&mut self, css: &str) -> String {
            if css.trim().is_empty() {
                return css.to_string();
            }
            let urls_redacted = CSS_URL.replace_all(css, |caps: &regex::Captures| {
                let whole = caps.get(0).expect("group 0");
                let url = (1..=5)
                    .find_map(|group| caps.get(group))
                    .expect("one URL group matches");
                format!(
                    "{}{}{}",
                    &whole.as_str()[..url.start() - whole.start()],
                    self.redact_url(url.as_str()),
                    &whole.as_str()[url.end() - whole.start()..]
                )
            });
            // URLs in other strings: `image-set("…" 1x)`, custom properties.
            let strings_redacted = CSS_STRING.replace_all(&urls_redacted, |caps: &regex::Captures| {
                let whole = caps.get(0).expect("group 0");
                let Some(text) = caps.get(1).or_else(|| caps.get(2)) else {
                    // A comment.
                    return whole.as_str().to_string();
                };
                if !url::looks_like_url(text.as_str()) {
                    return whole.as_str().to_string();
                }
                let quote = &whole.as_str()[..1];
                format!("{quote}{}{quote}", self.redact_url(text.as_str()))
            });
            self.around_memory(&strings_redacted, |r, text| r.token_shapes_masked(text))
                .unwrap_or_else(|| strings_redacted.into_owned())
        }
    }

    #[test]
    fn malformed_quotes_are_redacted_as_before() {
        // Minimised from differentials where reading escapes in what is
        // written redacted less: what is written reads URLs as it always has.
        for (css, secret) in [
            ("url(\"?4111111111111111\\\")", "4111111111111111"),
            ("url('?auth=Zx81Kq0Pw2\\')", "Zx81Kq0Pw2"),
            ("@import \"verifyemail/a1b2c3d4e5f6\\\"", "a1b2c3d4e5f6"),
            ("@import \"?token=\\\"\"?apikey=abc123def456\"", "abc123def456"),
            ("\"url(\"?token=\\\"\")\"'\"'#sig=Zx81Kq0Pw2'", "Zx81Kq0Pw2"),
            ("url(?otp=\\\")\"\"?token%3DZx81Kq0Pw2\"", "Zx81Kq0Pw2"),
        ] {
            let out = Redactor::new().redact_css(css);
            assert!(!out.contains(secret), "{css} -> {out}");
        }
    }

    #[test]
    fn the_urls_css_shows_are_noted_as_the_page_reads_them() {
        assert_eq!(css_unescape("a\\31 b\\).png"), "a1b).png");
        assert_eq!(css_unescape("\\75 rl"), "url");
        assert_eq!(css_unescape("\\0 x"), "\u{fffd}x");
        let mut r = Redactor::new();
        let css = "a{background:url(https://cdn.test/a\\31 b.png)} b{mask:url('https://cdn.test/c\\).png')} c{background:image-set('https://cdn.test/d.png' 1x)}";
        let out = r.redact_css(css);
        assert_eq!(out, css, "what is written is as before");
        for url in [
            "https://cdn.test/a1b.png",
            "https://cdn.test/c).png",
            "https://cdn.test/d.png",
        ] {
            assert!(r.replay_urls.contains(&url_key(url)), "{url}");
        }
    }

    #[test]
    fn a_corpus_of_page_css_is_redacted_exactly_as_before() {
        // Strings from a reviewer's fuzzed sessions, malformed quotes and
        // escapes among them, in one session's order: the same text and the
        // same count as the reference, which is how CSS was always redacted.
        let corpus: Vec<String> = serde_json::from_str(include_str!("../../tests/fixtures/css_corpus.json"))
            .expect("corpus is JSON");
        // The first reading only: the CSS rewrite is what is compared.
        let (mut fast, mut slow) = (Redactor::new(), Redactor::new());
        fast.memory_first_only = true;
        slow.memory_first_only = true;
        // But for a token written with escapes, now read (issue #66): there
        // only more is masked.
        let mut stronger = 0;
        for css in &corpus {
            let (fast_before, slow_before) = (fast.count(), slow.count());
            let (now, was) = (fast.redact_css(css), slow.redact_css_as_before(css));
            let (fast_masks, slow_masks) = (fast.count() - fast_before, slow.count() - slow_before);
            if now == was {
                assert_eq!(fast_masks, slow_masks, "{css:?}");
                continue;
            }
            assert!(
                css.contains('\\')
                    && now.matches(MASK).count() > was.matches(MASK).count()
                    && fast_masks > slow_masks,
                "{css:?}\nnow {now:?}\nwas {was:?}"
            );
            stronger += 1;
        }
        eprintln!("css corpus: {stronger} of {} masked more", corpus.len());
    }

    #[test]
    fn css_is_redacted_as_before() {
        let pieces = [
            ".a{color:red}",
            "url(https://cdn.test/a.png)",
            "url('https://cdn.test/a.png?token=abc123def456ghi')",
            "url(\"/img/x.png?v=3\")",
            "url(data:image/png;base64,iVBORw0KGgo=)",
            "@import 'https://cdn.test/x.css?sig=s3cr3tSig123';",
            "@import \"theme.css\";",
            "content:'sk_live_51HxyzABCDEF0123456789abcd';",
            "--u:'/p?access_token=SECRET2';",
            "/* url(https://x.test/?token=abc123def456) */",
            "content:\"KEEP: a/b\";",
            "font-family:'Inter';",
            "background:image-set(\"https://cdn.test/a.png?token=t0k3nValue99\" 1x);",
            "  ",
            "\n",
            "abc123def456ghi",
            "Bearer abcdefgh12345678ijkl",
            "content:'\\'';",
            "url(  https://a.test/b?c=d  )",
        ];
        let (mut fast, mut slow) = (Redactor::new(), Redactor::new());
        // The same memory on both sides: the slow way reads the pieces of a
        // sheet as entries of their own, with second readings of their own.
        fast.second_reading_forgets = true;
        slow.second_reading_forgets = true;
        let mut seed = 0x51ED_2701_9C4A_7B31u64;
        for _ in 0..4_000 {
            let mut css = String::new();
            for _ in 0..1 + seed % 6 {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                css.push_str(pieces[(seed >> 33) as usize % pieces.len()]);
            }
            assert_eq!(fast.redact_css(&css), slow.redact_css_as_before(&css), "{css:?}");
            assert_eq!(fast.count(), slow.count(), "{css:?}");
        }
    }
    fn element(id: u64, tag: &str, attributes: Value, children: Vec<Value>) -> Value {
        json!({"type": 2, "tagName": tag, "attributes": attributes, "childNodes": children, "id": id})
    }

    fn text(id: u64, content: &str) -> Value {
        json!({"type": 3, "textContent": content, "id": id})
    }

    /// A full snapshot of `body_children` in `<html><head/><body>`, with ids
    /// 1 (document) to 4 (body).
    fn snapshot(body_children: Vec<Value>) -> Value {
        json!({"type": 2, "timestamp": 1000, "data": {"node": {"type": 0, "id": 1, "childNodes": [
            {"type": 1, "name": "html", "publicId": "", "systemId": "", "id": 2},
            element(3, "html", json!({}), vec![
                element(5, "head", json!({}), vec![]),
                element(4, "body", json!({}), body_children),
            ]),
        ]}, "initialOffset": {"top": 0, "left": 0}}})
    }

    fn mutation(data: Value) -> Value {
        let mut data = data;
        data["source"] = json!(MUTATION);
        json!({"type": 3, "timestamp": 2000, "data": data})
    }

    fn redact(r: &mut Redactor, page: &mut ReplayPage, event: Value) -> Value {
        r.redact_replay_event(page, event).expect("kept")
    }

    /// A mutation adding a `<div>` with `children` text nodes under the body,
    /// ids from `first`, and removing the `<div>` added before it, whose text
    /// nodes rrweb does not list.
    fn churn(first: u64, children: u64) -> Value {
        let mut adds =
            vec![json!({"parentId": 4, "nextId": null, "node": element(first, "div", json!({}), vec![])})];
        for k in 1..=children {
            adds.push(json!({"parentId": first, "nextId": null, "node": text(first + k, "row text")}));
        }
        let removes = if first > 100 {
            vec![json!({"parentId": 4, "id": first - children - 1})]
        } else {
            vec![]
        };
        mutation(json!({"texts": [], "attributes": [], "removes": removes, "adds": adds}))
    }

    #[test]
    fn a_long_session_on_one_page_keeps_a_bounded_node_map() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::with_max_nodes(1000);
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(10, "p", json!({}), vec![text(11, "kept")])]),
        );
        let mut first = 101;
        let mut largest = 0;
        for _ in 0..2000 {
            redact(&mut r, &mut page, churn(first, 9));
            largest = largest.max(page.len());
            first += 10;
        }
        assert!(largest <= 1000, "{largest} nodes kept");
        assert!(page.has_snapshot(), "the document itself is small");
        // The document's own nodes, and the part added last, are still known.
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({"texts": [
            {"id": 11, "value": "still here"},
            {"id": first - 9, "value": "last part"},
            {"id": 105, "value": "in a part removed long ago"}
        ], "attributes": [], "removes": [], "adds": []})),
        );
        let texts = out["data"]["texts"].as_array().unwrap();
        assert_eq!(texts[0]["value"], "still here");
        assert_eq!(texts[1]["value"], "last part");
        assert!(
            texts.len() == 2
                || texts[2]["value"]
                    .as_str()
                    .unwrap()
                    .chars()
                    .all(|c| c == '*' || c == ' '),
            "a node cut off is left out or masked: {out}"
        );
    }

    #[test]
    fn a_sweep_keeps_the_nodes_above_one_too_deep() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::with_max_nodes(8000);
        redact(&mut r, &mut page, snapshot(vec![]));
        // A chain of 4,200 elements, deeper than MAX_DEPTH, and a text under
        // its 200th, numbered below the chain so the sweep (newest first)
        // reads it after the nodes too deep.
        let depth = MAX_DEPTH as u64 + 104;
        let mut adds: Vec<Value> = (0..depth)
            .map(|k| {
                let parent = if k == 0 { 4 } else { 1000 + k - 1 };
                json!({"parentId": parent, "nextId": null, "node": element(1000 + k, "div", json!({}), vec![])})
            })
            .collect();
        adds.push(json!({"parentId": 1200, "nextId": null, "node": text(999, "under the 200th")}));
        redact(
            &mut r,
            &mut page,
            mutation(json!({"texts": [], "attributes": [], "removes": [], "adds": adds})),
        );
        // A part of 3,000 nodes, removed, then one of 900 added: past the
        // limit, with the removed part to sweep.
        let part = |first: u64, nodes: u64| {
            let mut adds = vec![
                json!({"parentId": 4, "nextId": null, "node": element(first, "div", json!({}), vec![])}),
            ];
            adds.extend(
                (1..nodes)
                    .map(|k| json!({"parentId": first, "nextId": null, "node": text(first + k, "row")})),
            );
            mutation(json!({"texts": [], "attributes": [], "removes": [], "adds": adds}))
        };
        redact(&mut r, &mut page, part(20_000, 3000));
        redact(
            &mut r,
            &mut page,
            mutation(json!({"texts": [], "attributes": [],
            "removes": [{"parentId": 4, "id": 20_000}], "adds": []})),
        );
        redact(&mut r, &mut page, part(30_000, 900));
        assert!(page.has_snapshot());
        assert!(page.len() < 6000, "the sweep ran: {} nodes", page.len());
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({"texts": [{"id": 999, "value": "still placed"}],
            "attributes": [], "removes": [], "adds": []})),
        );
        assert_eq!(out["data"]["texts"][0]["value"], "still placed", "{out}");
    }

    #[test]
    fn an_editor_swept_and_put_back_is_still_an_editor() {
        let (mut ra, mut rb) = (Redactor::new(), Redactor::new());
        let (mut unbounded, mut bounded) = (ReplayPage::new(), ReplayPage::with_max_nodes(40));
        // What each page shows of the event: the bounded one may leave out
        // more, never show more.
        let mut both = |unbounded: &mut ReplayPage, bounded: &mut ReplayPage, event: Value| {
            let a = ra.redact_replay_event(unbounded, event.clone());
            let b = rb.redact_replay_event(bounded, event);
            (
                a.map(|a| a.to_string()).unwrap_or_default(),
                b.map(|b| b.to_string()).unwrap_or_default(),
            )
        };
        both(&mut unbounded, &mut bounded, snapshot(vec![]));
        // A part holding an editor and 30 rows.
        let mut part = vec![
            json!({"parentId": 4, "nextId": null, "node": element(50, "div", json!({}), vec![])}),
            json!({"parentId": 50, "nextId": null, "node": element(51, "div", json!({"contenteditable": "true"}), vec![])}),
        ];
        part.extend((0..30).map(|k| json!({"parentId": 50, "nextId": null, "node": text(60 + k, "row")})));
        both(
            &mut unbounded,
            &mut bounded,
            mutation(json!({"texts": [], "attributes": [], "removes": [], "adds": part})),
        );
        // The part is removed, and enough added to sweep it.
        let rows: Vec<Value> = (0..12)
            .map(|k| json!({"parentId": 4, "nextId": null, "node": text(100 + k, "row")}))
            .collect();
        both(
            &mut unbounded,
            &mut bounded,
            mutation(
                json!({"texts": [], "attributes": [], "removes": [{"parentId": 4, "id": 50}], "adds": rows}),
            ),
        );
        assert!(
            bounded.has_snapshot() && bounded.len() < 30,
            "swept and still tracked"
        );
        // The editor comes back without its attribute, with typed text in it.
        let out = both(
            &mut unbounded,
            &mut bounded,
            mutation(json!({"texts": [], "attributes": [], "removes": [], "adds": [
                {"parentId": 4, "nextId": null, "node": element(51, "div", json!({}), vec![])},
                {"parentId": 51, "nextId": null, "node": text(52, "key sk-ab12 typed")},
            ]})),
        );
        assert!(
            !out.0.contains("sk-ab12"),
            "the unbounded page masks it: {}",
            out.0
        );
        assert!(!out.1.contains("sk-ab12"), "so does the bounded one: {}", out.1);
    }

    #[test]
    fn a_document_below_the_limit_keeps_its_changes() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::with_max_nodes(100);
        // Between three quarters of the limit and the limit.
        let rows: Vec<Value> = (0..85).map(|k| text(10 + k, "row")).collect();
        redact(&mut r, &mut page, snapshot(rows));
        assert!(page.has_snapshot());
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({"texts": [{"id": 11, "value": "changed"}],
            "attributes": [], "removes": [], "adds": []})),
        );
        assert_eq!(out["data"]["texts"][0]["value"], "changed", "{out}");
    }

    #[test]
    fn a_sweep_over_a_very_deep_page_is_linear() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::with_max_nodes(30_000);
        redact(&mut r, &mut page, snapshot(vec![]));
        // 20,000 nested elements, then a part removed and more added: a sweep.
        let adds: Vec<Value> = (0..20_000u64)
            .map(|k| {
                let parent = if k == 0 { 4 } else { 1000 + k - 1 };
                json!({"parentId": parent, "nextId": null, "node": element(1000 + k, "div", json!({}), vec![])})
            })
            .collect();
        redact(
            &mut r,
            &mut page,
            mutation(json!({"texts": [], "attributes": [], "removes": [], "adds": adds})),
        );
        let started = std::time::Instant::now();
        page.max_nodes = 10_000;
        page.place(900_000, Node::Other, Some(4), false);
        assert!(
            started.elapsed().as_secs() < 5,
            "a sweep took {:?}",
            started.elapsed()
        );
        assert!(
            page.len() <= 10_000,
            "the nodes deeper than MAX_DEPTH went: {}",
            page.len()
        );
    }

    #[test]
    fn a_sweep_over_parent_cycles_is_linear() {
        // Self-loops and 2-cycles, as a page can make by moving a node into
        // itself or into its own child: cut off, and each walked once.
        let mut page = ReplayPage::with_max_nodes(200_000);
        page.place(1, Node::Other, None, false);
        page.place(4, Node::Element(Tag::Other), Some(1), false);
        for k in 0..60_000u64 {
            page.place(100_000 + k, Node::Element(Tag::Other), Some(100_000 + k), false);
        }
        for k in 0..30_000u64 {
            let (a, b) = (300_000 + 2 * k, 300_001 + 2 * k);
            page.place(a, Node::Element(Tag::Other), Some(b), false);
            page.place(b, Node::Element(Tag::Other), Some(a), false);
        }
        for k in 0..1_000u64 {
            page.place(900_000 + k, Node::Element(Tag::Other), Some(4), false);
        }
        let started = std::time::Instant::now();
        page.max_nodes = 100_000;
        page.place(999_999, Node::Other, Some(4), false);
        assert!(
            started.elapsed().as_secs() < 5,
            "a sweep took {:?}",
            started.elapsed()
        );
        assert_eq!(page.len(), 2 + 1_000 + 1, "only the nodes in the document stay");
    }

    #[test]
    fn marks_inside_an_add_left_out_are_kept() {
        for (attributes, typed) in [
            (json!({"data-stepcast-mask": ""}), "account number 12345678"),
            (json!({"contenteditable": "true"}), "key sk-ab12 typed"),
        ] {
            let mut r = Redactor::new();
            let mut page = ReplayPage::new();
            redact(&mut r, &mut page, snapshot(vec![]));
            // A part sent whole, under a parent not known: left out, its
            // inner element's mark or editor flag kept.
            let part = element(70, "div", json!({}), vec![element(71, "div", attributes, vec![])]);
            let _ = r.redact_replay_event(
                &mut page,
                mutation(json!({"texts": [], "attributes": [], "removes": [], "adds": [
                    {"parentId": 777, "nextId": null, "node": part},
                ]})),
            );
            let out = redact(
                &mut r,
                &mut page,
                mutation(json!({"texts": [], "attributes": [], "removes": [], "adds": [
                    {"parentId": 4, "nextId": null, "node": element(71, "div", json!({}), vec![])},
                    {"parentId": 71, "nextId": null, "node": text(72, typed)},
                ]})),
            );
            let secret = typed
                .split(' ')
                .rev()
                .nth(usize::from(typed.ends_with("typed")))
                .unwrap();
            assert!(!out.to_string().contains(secret), "{out}");
        }
    }

    #[test]
    fn a_mark_on_an_add_left_out_is_kept() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(&mut r, &mut page, snapshot(vec![]));
        // Its parent is not known, so the add is left out; its mark stays.
        let _ = r.redact_replay_event(&mut page, mutation(json!({"texts": [], "attributes": [], "removes": [], "adds": [
            {"parentId": 777, "nextId": null, "node": element(70, "div", json!({"data-stepcast-mask": ""}), vec![])},
        ]})));
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({"texts": [], "attributes": [], "removes": [], "adds": [
                {"parentId": 4, "nextId": null, "node": element(70, "div", json!({}), vec![])},
                {"parentId": 70, "nextId": null, "node": text(71, "account number 12345678")},
            ]})),
        );
        assert!(!out.to_string().contains("12345678"), "{out}");
    }

    #[test]
    fn a_document_too_large_to_keep_is_lost_track_of() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::with_max_nodes(100);
        let rows: Vec<Value> = (0..200).map(|k| text(10 + k, "row")).collect();
        let _ = r.redact_replay_event(&mut page, snapshot(rows));
        let change = mutation(
            json!({"texts": [{"id": 11, "value": "x"}], "attributes": [], "removes": [], "adds": []}),
        );
        let kept = r.redact_replay_event(&mut page, change);
        assert!(
            kept.is_none_or(|out| out["data"]["texts"].as_array().is_none_or(Vec::is_empty)),
            "nothing is placed on a page that is not tracked"
        );
        assert!(page.len() <= 100);
        assert!(!page.has_snapshot(), "a document over the limit is not tracked");
    }

    #[test]
    fn snapshot_text_and_attributes_are_redacted() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let out = redact(
            &mut r,
            &mut page,
            snapshot(vec![
                element(
                    10,
                    "a",
                    json!({"href": "https://app.test/cb?code=SECRET_CODE1&state=ok", "data-api-key": "SECRET_KEY1",
                        "onclick": "steal('SECRET_JS1')", "class": "nav-link", "title": "Open"}),
                    vec![text(11, "Your token: Bearer SECRET_BEARER_TOKEN1")],
                ),
                element(
                    12,
                    "script",
                    json!({"src": "/app.js?sig=SECRET_SIG1"}),
                    vec![text(13, "var k='SECRET_JS2'")],
                ),
                element(
                    14,
                    "textarea",
                    json!({"aria-label": "Recovery code", "value": "SECRET_TYPED"}),
                    vec![text(15, "SECRET_TYPED")],
                ),
                json!({"type": 5, "textContent": "SECRET_COMMENT", "id": 16}),
            ]),
        );
        let raw = out.to_string();
        assert!(!raw.contains("SECRET"), "{raw}");
        let body = &out["data"]["node"]["childNodes"][1]["childNodes"][1]["childNodes"];
        assert_eq!(body[0]["attributes"]["class"], "nav-link");
        assert_eq!(body[0]["attributes"]["title"], "Open");
        assert_eq!(body[0]["attributes"]["data-api-key"], MASK);
        assert_eq!(body[0]["attributes"].get("onclick"), None);
        assert_eq!(
            body[0]["attributes"]["href"],
            "https://app.test/cb?code=[redacted]&state=ok"
        );
        assert_eq!(body[1]["childNodes"][0]["textContent"], SCRIPT_TEXT);
        assert_eq!(body[2]["attributes"]["value"], "************");
        assert_eq!(body[2]["childNodes"][0]["textContent"], "************");
        assert_eq!(body[3]["textContent"], "");
        assert!(page.has_snapshot());
    }

    #[test]
    fn field_values_are_masked_but_button_labels_are_not() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let out = redact(
            &mut r,
            &mut page,
            snapshot(vec![
                element(
                    10,
                    "input",
                    json!({"type": "hidden", "name": "csrf", "value": "c5f1a9e2"}),
                    vec![],
                ),
                element(11, "input", json!({"type": "submit", "value": "Sign in"}), vec![]),
                element(
                    12,
                    "select",
                    json!({"value": "IN"}),
                    vec![element(
                        13,
                        "option",
                        json!({"value": "IN", "selected": true}),
                        vec![text(14, "India")],
                    )],
                ),
                element(
                    15,
                    "meta",
                    json!({"name": "csrf-token", "content": "c5f1a9e2"}),
                    vec![],
                ),
            ]),
        );
        let body = &out["data"]["node"]["childNodes"][1]["childNodes"][1]["childNodes"];
        assert_eq!(body[0]["attributes"]["value"], "********");
        assert_eq!(body[1]["attributes"]["value"], "Sign in");
        // Picked in a plain select: shown, as its step shows it.
        assert_eq!(body[2]["attributes"]["value"], "IN");
        assert_eq!(body[2]["childNodes"][0]["attributes"].get("selected"), None);
        assert_eq!(body[2]["childNodes"][0]["childNodes"][0]["textContent"], "India");
        assert_eq!(body[3]["attributes"], json!({"name": "csrf-token"}));
    }

    #[test]
    fn a_redactor_that_masks_nothing_keeps_encoded_paths_in_css_as_they_came() {
        // The pass over encoded paths runs last in a CSS text; with
        // redaction off it wrote a token shape it found decoded.
        let css = "a{background:url(/k/%67hp_abcdefghijklmnopqrstuvwxyz0123/x.png)}";
        let mut r = Redactor::off();
        let mut page = ReplayPage::new();
        let out = redact(
            &mut r,
            &mut page,
            snapshot(vec![
                element(10, "style", json!({}), vec![text(11, css)]),
                element(12, "div", json!({"style": css}), vec![]),
            ]),
        );
        let body = &out["data"]["node"]["childNodes"][1]["childNodes"][1]["childNodes"];
        assert_eq!(body[0]["childNodes"][0]["textContent"], css, "{out}");
        assert_eq!(body[1]["attributes"]["style"], css, "{out}");
        assert_eq!(r.count(), 0);
    }

    #[test]
    fn a_redactor_that_masks_nothing_keeps_what_was_typed_but_not_page_scripts() {
        let mut r = Redactor::off();
        let mut page = ReplayPage::new();
        let out = redact(
            &mut r,
            &mut page,
            snapshot(vec![
                element(
                    10,
                    "a",
                    json!({"href": "https://app.test/cb?code=SECRET_CODE1", "data-api-key": "SECRET_KEY1",
                        "onclick": "steal()"}),
                    vec![text(11, "Your token: Bearer SECRET_BEARER_TOKEN1")],
                ),
                element(12, "script", json!({}), vec![text(13, "var k='js'")]),
                element(
                    14,
                    "input",
                    json!({"type": "password", "value": "hunter2"}),
                    vec![],
                ),
                element(
                    15,
                    "input",
                    json!({"type": "hidden", "value": "c5f1a9e2"}),
                    vec![],
                ),
                element(
                    16,
                    "div",
                    json!({"data-stepcast-mask": ""}),
                    vec![text(17, "SECRET_MARKED")],
                ),
                element(
                    18,
                    "input",
                    json!({"name": "cardnumber", "value": "4111 1111 1111 1111"}),
                    vec![],
                ),
            ]),
        );
        let body = &out["data"]["node"]["childNodes"][1]["childNodes"][1]["childNodes"];
        assert_eq!(
            body[0]["attributes"]["href"],
            "https://app.test/cb?code=SECRET_CODE1"
        );
        assert_eq!(body[0]["attributes"]["data-api-key"], "SECRET_KEY1");
        assert_eq!(body[0]["attributes"].get("onclick"), None);
        assert_eq!(
            body[0]["childNodes"][0]["textContent"],
            "Your token: Bearer SECRET_BEARER_TOKEN1"
        );
        assert_eq!(body[1]["childNodes"][0]["textContent"], SCRIPT_TEXT);
        assert_eq!(body[2]["attributes"]["value"], "hunter2");
        assert_eq!(body[3]["attributes"]["value"], "c5f1a9e2");
        assert_eq!(body[4]["childNodes"][0]["textContent"], "SECRET_MARKED");
        assert_eq!(body[5]["attributes"]["value"], "4111 1111 1111 1111");
        let typed = r
            .redact_replay_event(
                &mut page,
                json!({"type": 3, "timestamp": 3000, "data": {"source": INPUT, "id": 14, "text": "hunter22", "isChecked": false}}),
            )
            .expect("kept");
        assert_eq!(typed["data"]["text"], "hunter22");
        assert_eq!(r.count(), 0);
    }

    #[test]
    fn mutations_are_redacted_by_where_they_happen() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                10,
                "textarea",
                json!({"name": "secret"}),
                vec![text(11, "")],
            )]),
        );
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({
                "adds": [
                    // The child comes before its parent in the list.
                    {"parentId": 20, "nextId": null, "node": text(21, "var k='SECRET_JS3'")},
                    {"parentId": 4, "nextId": null, "node": element(20, "script", json!({}), vec![])},
                    {"parentId": 4, "nextId": null, "node": element(22, "input", json!({"type": "text", "autocomplete": "cc-number"}), vec![])},
                    {"parentId": 999, "nextId": null, "node": text(23, "SECRET_ORPHAN")},
                ],
                "texts": [{"id": 11, "value": "SECRET_TYPED2"}, {"id": 21, "value": "SECRET_JS4"}, {"id": 404, "value": "x"}],
                "attributes": [
                    {"id": 22, "attributes": {"value": "SECRET_TYPED3", "data-token": "SECRET_TOKEN2", "style": {"color": "red", "background": ["url(https://cdn.test/a.png?token=SECRET_URL1)", "important"]}}},
                    {"id": 404, "attributes": {"title": "x"}}
                ],
                "removes": [{"parentId": 4, "id": 10}]
            })),
        );
        let raw = out.to_string();
        assert!(!raw.contains("SECRET"), "{raw}");
        let data = &out["data"];
        assert_eq!(
            data["adds"].as_array().unwrap().len(),
            3,
            "the orphan is left out: {data}"
        );
        assert_eq!(
            data["adds"][2]["node"]["textContent"], SCRIPT_TEXT,
            "placed after its parent"
        );
        assert_eq!(data["texts"].as_array().unwrap().len(), 2);
        assert_eq!(data["attributes"].as_array().unwrap().len(), 1);
        let style = &data["attributes"][0]["attributes"]["style"];
        assert_eq!(style["color"], "red");
        assert_eq!(style["background"][1], "important");
        assert_eq!(data["removes"], json!([{"parentId": 4, "id": 10}]));
    }

    #[test]
    fn typed_text_into_no_known_field_is_masked() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(&mut r, &mut page, snapshot(vec![]));
        let input = |text: &str| json!({"type": 3, "timestamp": 3000, "data": {"source": INPUT, "id": 4, "text": text, "isChecked": false, "extra": "SECRET"}});
        let out = redact(&mut r, &mut page, input("4111 1111 1111 1111"));
        assert_eq!(
            out["data"],
            json!({"source": INPUT, "id": 4, "text": "*******************", "isChecked": false})
        );
        let before = r.count();
        redact(&mut r, &mut page, input("****"));
        assert_eq!(r.count(), before, "rrweb's own mask is not counted again");
    }

    /// An input event: `text` typed into the node `id`.
    fn typed(id: u64, text: &str) -> Value {
        json!({"type": 3, "timestamp": 3000, "data": {"source": INPUT, "id": id, "text": text, "isChecked": false}})
    }

    #[test]
    fn typed_text_shows_as_its_step_does_unless_the_field_is_secret() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let out = redact(
            &mut r,
            &mut page,
            snapshot(vec![
                element(
                    10,
                    "input",
                    json!({"type": "search", "name": "q", "value": "TE-12"}),
                    vec![],
                ),
                element(
                    11,
                    "input",
                    json!({"type": "password", "value": "hunter2"}),
                    vec![],
                ),
                element(12, "input", json!({"name": "otp"}), vec![]),
                element(13, "input", json!({"autocomplete": "cc-number"}), vec![]),
                element(
                    14,
                    "input",
                    json!({"type": "hidden", "value": "c5f1a9e2"}),
                    vec![],
                ),
                element(
                    15,
                    "textarea",
                    json!({"name": "notes"}),
                    vec![text(16, "Ship it")],
                ),
                element(
                    17,
                    "div",
                    json!({"data-stepcast-mask": ""}),
                    vec![element(
                        18,
                        "input",
                        json!({"name": "nickname", "value": "Sam"}),
                        vec![],
                    )],
                ),
            ]),
        );
        let body = &out["data"]["node"]["childNodes"][1]["childNodes"][1]["childNodes"];
        assert_eq!(body[0]["attributes"]["value"], "TE-12");
        assert_eq!(body[1]["attributes"]["value"], "*******");
        assert_eq!(
            body[4]["attributes"]["value"], "********",
            "a hidden field's value is the page's"
        );
        assert_eq!(body[5]["childNodes"][0]["textContent"], "Ship it");
        assert_eq!(body[6]["childNodes"][0]["attributes"]["value"], "***");
        let text = |r: &mut Redactor, page: &mut ReplayPage, id: u64, value: &str| {
            redact(r, page, typed(id, value))["data"]["text"].clone()
        };
        assert_eq!(text(&mut r, &mut page, 10, "TE-1234"), "TE-1234");
        assert_eq!(text(&mut r, &mut page, 15, "Ship it now"), "Ship it now");
        for id in [11, 12, 13, 14, 18] {
            assert_eq!(text(&mut r, &mut page, id, "4242"), "****", "field {id}");
        }
        // The text pass still finds secrets in what a plain field holds.
        let token = text(&mut r, &mut page, 10, "Bearer sk_live_51HxYzAbCdEfGhIjKlMnOpQr");
        assert!(!token.to_string().contains("sk_live"), "{token}");
    }

    /// What the host keeps of `value` typed into a fresh field with `attributes`.
    fn kept_typed(attributes: Value, value: &str) -> String {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(10, "input", attributes, vec![])]),
        );
        redact(&mut r, &mut page, typed(10, value))["data"]["text"]
            .as_str()
            .unwrap()
            .to_string()
    }

    // The review of #37's adversarial cases, each now masked.

    #[test]
    fn adv_file_input_path_is_masked() {
        let path = r"C:\fakepath\SECRETFILE_salary_JohnDoe.pdf";
        let kept = kept_typed(json!({"type": "file", "name": "attachment"}), path);
        assert!(!kept.contains("SECRETFILE"), "{kept}");
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let out = redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                10,
                "input",
                json!({"type": "file", "value": path}),
                vec![],
            )]),
        );
        assert!(!out.to_string().contains("SECRETFILE"), "{out}");
    }

    #[test]
    fn adv_names_with_secrets_inside_are_masked() {
        for name in [
            "userpassword",
            "newpassword",
            "confirmpassword",
            "loginpassword",
            "pw",
            "pword",
            "passwort",
            "kennwort",
            "senha",
            "contrasena",
            "motdepasse",
            "authtoken",
            "apitoken",
            "accesstoken",
            "refreshtoken",
            "clientsecret",
            "secretkey",
            "otpcode",
            "smscode",
            "verifycode",
            "mfacode",
            "twofactor",
            "two_factor_code",
            "ccv",
            "creditcardnumber",
            "cardcvc",
            "securitycode",
            "privatekey",
            "mnemonic",
            "recovery_phrase",
            "license_key",
            "credential",
        ] {
            let kept = kept_typed(json!({"type": "text", "name": name}), "LEAKVALUE");
            assert!(!kept.contains("LEAKVALUE"), "{name}: {kept}");
        }
        // A short numeric code is a one-time code.
        let otp = kept_typed(
            json!({"name": "code", "inputmode": "numeric", "maxlength": "6"}),
            "481516",
        );
        assert_eq!(otp, "******");
    }

    #[test]
    fn adv_autocomplete_is_read_ignoring_case() {
        for ac in [
            "CC-NUMBER",
            "One-Time-Code",
            "cc-number",
            "section-pay billing cc-number",
        ] {
            assert_eq!(
                kept_typed(json!({"type": "text", "autocomplete": ac}), "LEAKVALUE"),
                "*********",
                "{ac}"
            );
        }
    }

    #[test]
    fn adv_rrweb_password_marker_is_honoured() {
        let kept = kept_typed(
            json!({"type": "text", "name": "p3", "data-rr-is-password": "true"}),
            "PWSECRET",
        );
        assert_eq!(kept, "********");
    }

    #[test]
    fn adv_password_field_replaced_by_a_text_field_stays_masked() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                20,
                "div",
                json!({}),
                vec![element(
                    10,
                    "input",
                    json!({"type": "password", "name": "p3"}),
                    vec![],
                )],
            )]),
        );
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({
                "removes": [{"parentId": 20, "id": 10}],
                "adds": [{"parentId": 20, "nextId": null, "node": element(11, "input", json!({"type": "text", "name": "p3", "value": "PWSWAP_secret3"}), vec![])}],
            })),
        );
        assert!(!out.to_string().contains("PWSWAP"), "{out}");
        let typed_out = redact(&mut r, &mut page, typed(11, "PWSWAP_secret3X"))["data"]["text"].clone();
        assert_eq!(typed_out, "***************");
        // A wrapper swapped with the field inside it counts too, by id.
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({
                "removes": [{"parentId": 4, "id": 20}],
                "adds": [{"parentId": 4, "nextId": null, "node": element(30, "div", json!({}), vec![
                    element(31, "input", json!({"type": "text", "id": "x", "name": "p3", "value": "PWWRAP_secret"}), vec![])
                ])}],
            })),
        );
        assert!(!out.to_string().contains("PWWRAP"), "{out}");
        // A field added long after, with nothing removed, is what it looks like.
        let mut later = mutation(json!({
            "adds": [{"parentId": 4, "nextId": null, "node": element(40, "input", json!({"type": "text", "name": "p3", "value": "PLAIN"}), vec![])}],
        }));
        later["timestamp"] = json!(60_000);
        let out = redact(&mut r, &mut page, later);
        assert!(out.to_string().contains("PLAIN"), "{out}");
    }

    #[test]
    fn adv_value_kept_in_step_with_typing_is_never_shown_keystroke_by_keystroke() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![
                element(
                    10,
                    "input",
                    json!({"type": "search", "name": "q", "value": "prefilled"}),
                    vec![],
                ),
                element(12, "textarea", json!({"name": "notes"}), vec![text(13, "draft")]),
            ]),
        );
        for prefix in ["g", "gh", "ghp_", "ghp_abcdefghijklmnopqrstuvwxyz0123456789"] {
            let out = redact(
                &mut r,
                &mut page,
                mutation(
                    json!({"attributes": [{"id": 10, "attributes": {"value": prefix}}], "texts": [{"id": 13, "value": prefix}]}),
                ),
            );
            assert!(!out.to_string().contains('g'), "{prefix}: {out}");
        }
        // The input event at the change carries the value, through the text pass.
        let typed_out = redact(&mut r, &mut page, typed(10, "TE-1234"))["data"]["text"].clone();
        assert_eq!(typed_out, "TE-1234");
    }

    #[test]
    fn adv_text_pass_on_plain_fields_masks_card_numbers_and_token_shapes() {
        for value in [
            "4111 1111 1111 1111",
            "4242424242424242",
            "AKIAIOSFODNN7EXAMPLE",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
            "sk_live_51HxYzAbCdEfGhIjKlMnOpQr",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
        ] {
            let kept = kept_typed(json!({"type": "search", "name": "q"}), value);
            assert!(!kept.contains(&value[4..12]), "{value} -> {kept}");
        }
        // Ordinary text stays, as in its step.
        for value in ["sam@example.test", "TE-1234", "+91 98765 43210"] {
            assert_eq!(kept_typed(json!({"type": "search", "name": "q"}), value), value);
        }
    }

    // The second review of #37's cases, each now masked.

    #[test]
    fn adv2_swapped_fields_stay_masked_across_batches_parents_and_without_names() {
        let typed_after = |r: &mut Redactor, page: &mut ReplayPage, id: u64| {
            redact(r, page, typed(id, "PWSWAP_X"))["data"]["text"].clone()
        };
        // (a) Removed in one mutation, added in the next.
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                10,
                "input",
                json!({"type": "password", "name": "p3"}),
                vec![],
            )]),
        );
        redact(
            &mut r,
            &mut page,
            mutation(json!({"removes": [{"parentId": 4, "id": 10}]})),
        );
        let add = redact(
            &mut r,
            &mut page,
            mutation(
                json!({"adds": [{"parentId": 4, "nextId": null, "node": element(11, "input", json!({"type": "text", "name": "p3", "value": "PWSWAP_a"}), vec![])}]}),
            ),
        );
        assert!(!add.to_string().contains("PWSWAP"), "{add}");
        assert_eq!(typed_after(&mut r, &mut page, 11), "********");
        // (b) In one mutation, under another parent, by name.
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![
                element(
                    20,
                    "div",
                    json!({}),
                    vec![element(
                        10,
                        "input",
                        json!({"type": "password", "name": "p3"}),
                        vec![],
                    )],
                ),
                element(21, "div", json!({}), vec![]),
            ]),
        );
        let add = redact(
            &mut r,
            &mut page,
            mutation(
                json!({"removes": [{"parentId": 20, "id": 10}], "adds": [{"parentId": 21, "nextId": null, "node": element(11, "input", json!({"type": "text", "name": "p3", "value": "PWSWAP_b"}), vec![])}]}),
            ),
        );
        assert!(!add.to_string().contains("PWSWAP"), "{add}");
        assert_eq!(typed_after(&mut r, &mut page, 11), "********");
        // (c) No name and no id: by place.
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(10, "input", json!({"type": "password"}), vec![])]),
        );
        let add = redact(
            &mut r,
            &mut page,
            mutation(
                json!({"removes": [{"parentId": 4, "id": 10}], "adds": [{"parentId": 4, "nextId": null, "node": element(11, "input", json!({"type": "text", "value": "PWSWAP_c"}), vec![])}]}),
            ),
        );
        assert!(!add.to_string().contains("PWSWAP"), "{add}");
        assert_eq!(typed_after(&mut r, &mut page, 11), "********");
        // (d) The wrapper swapped, the field inside it.
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                20,
                "div",
                json!({}),
                vec![element(10, "input", json!({"type": "password"}), vec![])],
            )]),
        );
        let add = redact(
            &mut r,
            &mut page,
            mutation(
                json!({"removes": [{"parentId": 4, "id": 20}], "adds": [{"parentId": 4, "nextId": null, "node": element(22, "div", json!({}), vec![element(11, "input", json!({"type": "text", "value": "PWSWAP_d"}), vec![])])}]}),
            ),
        );
        assert!(!add.to_string().contains("PWSWAP"), "{add}");
        assert_eq!(typed_after(&mut r, &mut page, 11), "********");
        // Long after, a field put there is what it looks like.
        let late = json!({"type": 3, "timestamp": 9000, "data": {"source": MUTATION, "adds": [{"parentId": 4, "nextId": null, "node": element(30, "input", json!({"type": "text", "value": "PLAIN"}), vec![])}], "removes": [], "texts": [], "attributes": []}});
        assert!(redact(&mut r, &mut page, late).to_string().contains("PLAIN"));
    }

    #[test]
    fn adv3_a_swap_into_a_wrapper_sent_flat_stays_masked() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                20,
                "div",
                json!({}),
                vec![element(10, "input", json!({"type": "password"}), vec![])],
            )]),
        );
        // rrweb lists the added subtree one node per add, children after parents.
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({"removes": [{"parentId": 20, "id": 10}], "adds": [
                {"parentId": 31, "nextId": null, "node": element(32, "input", json!({"type": "text", "value": "DEEP_PW"}), vec![])},
                {"parentId": 20, "nextId": null, "node": element(30, "div", json!({}), vec![])},
                {"parentId": 30, "nextId": null, "node": element(31, "span", json!({}), vec![])},
            ]})),
        );
        assert!(!out.to_string().contains("DEEP_PW"), "{out}");
        assert_eq!(
            redact(&mut r, &mut page, typed(32, "DEEP_PWx"))["data"]["text"],
            "********"
        );
    }

    #[test]
    fn adv2_password_marks_and_type_case() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(&mut r, &mut page, snapshot(vec![]));
        let add = redact(
            &mut r,
            &mut page,
            mutation(
                json!({"adds": [{"parentId": 4, "nextId": null, "node": element(11, "input", json!({"type": "text", "data-rr-is-password": "true", "value": "RRPW_1"}), vec![])}]}),
            ),
        );
        assert!(!add.to_string().contains("RRPW"), "{add}");
        redact(
            &mut r,
            &mut page,
            mutation(
                json!({"attributes": [{"id": 11, "attributes": {"data-rr-is-password": null, "type": "search"}}]}),
            ),
        );
        assert_eq!(
            redact(&mut r, &mut page, typed(11, "RRPW_2"))["data"]["text"],
            "******"
        );
        assert_eq!(kept_typed(json!({"type": "PASSWORD"}), "UPPW"), "****");
        assert_eq!(
            kept_typed(json!({"type": "text", "AUTOCOMPLETE": "CC-NUMBER"}), "UPAC"),
            "****"
        );
        assert_eq!(
            kept_typed(
                json!({"type": "text", "autocomplete": "section-x shipping cc-csc"}),
                "CSC"
            ),
            "***"
        );
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let out = redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                10,
                "input",
                json!({"type": "password", "value": 123456}),
                vec![],
            )]),
        );
        assert!(!out.to_string().contains("123456"), "{out}");
    }

    #[test]
    fn adv2_editor_keystrokes_never_show_a_token_prefix() {
        for token in [
            "sk_live_51HxYzAbCdEfGhIjKlMnOpQr",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "github_pat_11ABCDEFG0123456789_abcdefghijklmnop",
            "AKIAIOSFODNN7EXAMPLE",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
            "xoxb-123456789012-1234567890123-AbCdEfGhIjKlMnOpQrStUvWx",
            "AIzaSyD-abcdefghijklmnopqrstuvwxyz12345",
        ] {
            let mut r = Redactor::new();
            let mut page = ReplayPage::new();
            redact(
                &mut r,
                &mut page,
                snapshot(vec![element(
                    14,
                    "div",
                    json!({"contenteditable": "true"}),
                    vec![text(15, "")],
                )]),
            );
            // The prefix itself is public; what follows it never shows.
            let prefix = ["sk_live_", "ghp_", "github_pat_", "AKIA", "eyJ", "xoxb-", "AIza"]
                .into_iter()
                .find(|p| token.starts_with(p))
                .unwrap();
            let secret_from = prefix.len() + usize::from(prefix.chars().all(char::is_alphanumeric));
            for end in secret_from..=token.len() {
                let typed_so_far = format!("note {}", &token[..end]);
                let out = redact(
                    &mut r,
                    &mut page,
                    mutation(json!({"texts": [{"id": 15, "value": typed_so_far}]})),
                );
                let value = out["data"]["texts"][0]["value"].as_str().unwrap();
                // Held, as stars, until it settles.
                assert!(
                    !value.contains(&token[..secret_from.min(end)]) && value.starts_with("**** "),
                    "{typed_so_far} -> {value}"
                );
            }
            let settled = r.settle_replay_edits(&mut page, f64::INFINITY).expect("settled");
            let value = settled["data"]["texts"][0]["value"].as_str().unwrap();
            assert!(
                value.starts_with("note ") && !value.contains(&token[..secret_from]),
                "{token} settled as {value}"
            );
        }
        // Outside editors, and words that only look like a prefix, are left.
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let out = redact(
            &mut r,
            &mut page,
            snapshot(vec![
                element(
                    14,
                    "div",
                    json!({"contenteditable": "true"}),
                    vec![text(15, "Sales in ASIA grew; eyJ is a JWT's start")],
                ),
                element(16, "p", json!({}), vec![text(17, "docs: ghp_ tokens")]),
            ]),
        );
        let raw = out.to_string();
        assert!(raw.contains("Sales in ASIA grew; eyJ is"), "{raw}");
        assert!(raw.contains("docs: ghp_ tokens"), "{raw}");
    }

    /// A mutation at `t`.
    fn mutation_at(t: u64, data: Value) -> Value {
        let mut event = mutation(data);
        event["timestamp"] = json!(t);
        event
    }

    /// The texts of a mutation, by id.
    fn texts_of(event: &Value) -> Vec<(u64, String)> {
        event["data"]["texts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                (
                    t["id"].as_u64().unwrap(),
                    t["value"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect()
    }

    /// The text an event shows: of the texts it changes and the nodes it adds.
    fn shown_text(event: &Value) -> String {
        let data = &event["data"];
        let mut shown: Vec<String> = data["texts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t["value"].as_str().map(str::to_string))
            .collect();
        let mut stack: Vec<&Value> = data["adds"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|a| &a["node"])
            .collect();
        while let Some(node) = stack.pop() {
            if let Some(text) = node["textContent"].as_str() {
                shown.push(text.to_string());
            }
            stack.extend(node["childNodes"].as_array().into_iter().flatten());
        }
        shown.join("")
    }

    /// Whether `out` shows any run of `min` characters or more of `secret`.
    fn shows_part(out: &str, secret: &str, min: usize) -> Option<String> {
        let chars: Vec<char> = secret.chars().collect();
        for start in 0..chars.len() {
            for end in start + min..=chars.len() {
                let part: String = chars[start..end].iter().collect();
                if out.contains(&part) {
                    return Some(part);
                }
            }
        }
        None
    }

    /// Tokens of shapes the editor's prefixes did not know, and a secret of
    /// no known shape, each with the part of it that is the secret.
    const TYPED_SECRETS: [(&str, &str); 7] = [
        (
            "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw",
            "MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw",
        ),
        (
            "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",
            "ngeVfQFYQlKU0ufo8x5d1A",
        ),
        (
            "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",
            "4b2e8f6a1c9d3e7f0a5b8c2d6e9f1a3b",
        ),
        (
            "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",
            "1a2B3c4D5e6F7g8H9i0J1k2L3m4N",
        ),
        (
            "ya29.a0AfH6SMBx7Qw9zKp2LmN4vR8tY1uI3oE5",
            "a0AfH6SMBx7Qw9zKp2LmN4vR8tY1uI3oE5",
        ),
        (
            "sk-proj-Qw7Zx9Lm3Np5Rt8Vb2Hj6Kd4Fg1Sa0",
            "Qw7Zx9Lm3Np5Rt8Vb2Hj6Kd4Fg1Sa0",
        ),
        ("correct-horse-battery-staple", "correct-horse-battery-staple"),
    ];

    #[test]
    fn adv4_editor_keystrokes_show_nothing_until_the_text_settles() {
        for (token, secret) in TYPED_SECRETS {
            for highlighter in [false, true] {
                let mut r = Redactor::new();
                let mut page = ReplayPage::new();
                redact(
                    &mut r,
                    &mut page,
                    snapshot(vec![element(
                        14,
                        "div",
                        json!({"contenteditable": "true"}),
                        vec![element(16, "span", json!({}), vec![text(15, "")])],
                    )]),
                );
                let mut last = 0;
                for (k, (end, _)) in token
                    .char_indices()
                    .skip(1)
                    .chain([(token.len(), ' ')])
                    .enumerate()
                {
                    let typed = format!("note {}", &token[..end]);
                    let t = 2000 + 150 * k as u64;
                    last = t;
                    // Typed into the node, or rendered again as a new one
                    // (a highlighter), which takes the old one's place.
                    let change = if highlighter {
                        let id = 100 + k as u64;
                        let old = if k == 0 { 15 } else { id - 1 };
                        json!({"removes": [{"parentId": 16, "id": old}], "adds": [
                            {"parentId": 16, "nextId": null, "node": text(id, &typed)}
                        ]})
                    } else {
                        json!({"texts": [{"id": 15, "value": typed}]})
                    };
                    assert!(
                        r.settle_replay_edits(&mut page, t as f64).is_none(),
                        "not settled yet"
                    );
                    let out = redact(&mut r, &mut page, mutation_at(t, change));
                    let shown = shown_text(&out);
                    assert!(
                        shown.chars().all(|c| c == '*' || c == ' ') && !shown.is_empty(),
                        "{token} at {end}: {out}"
                    );
                }
                // Two seconds after the last key, at the next point of the
                // half-second grid.
                let due = (last + 2000).div_ceil(500) * 500;
                assert!(r.settle_replay_edits(&mut page, (due - 1) as f64).is_none());
                let settled = r.settle_replay_edits(&mut page, due as f64).expect("settled");
                assert_eq!(settled["timestamp"], json!(due));
                let texts = texts_of(&settled);
                assert_eq!(texts.len(), 1, "{settled}");
                assert!(texts[0].1.starts_with("note "), "{settled}");
                if secret != "correct-horse-battery-staple" {
                    // A token's shape is masked as the text pass masks it.
                    assert!(shows_part(&texts[0].1, secret, 4).is_none(), "{token}: {settled}");
                }
                assert!(r.settle_replay_edits(&mut page, f64::INFINITY).is_none(), "once");
            }
        }
    }

    #[test]
    fn adv4_an_editor_settles_when_it_loses_focus_or_the_page_ends() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                14,
                "div",
                json!({"contenteditable": "true"}),
                vec![text(15, "")],
            )]),
        );
        redact(
            &mut r,
            &mut page,
            mutation_at(3000, json!({"texts": [{"id": 15, "value": "draft one"}]})),
        );
        let blur = json!({"type": 3, "timestamp": 3100, "data": {"source": 2, "type": 6, "id": 14}});
        redact(&mut r, &mut page, blur);
        let settled = r
            .settle_replay_edits(&mut page, 3100.0)
            .expect("settled at the blur");
        assert_eq!(texts_of(&settled), [(15, "draft one".to_string())]);
        assert_eq!(settled["timestamp"], json!(3100));
        // Typed again, then the page ends before it settles: kept as it is,
        // at the time of the page's last event.
        redact(
            &mut r,
            &mut page,
            mutation_at(4000, json!({"texts": [{"id": 15, "value": "draft two"}]})),
        );
        let settled = r
            .settle_replay_edits(&mut page, f64::INFINITY)
            .expect("settled at the end");
        assert_eq!(texts_of(&settled), [(15, "draft two".to_string())]);
        assert_eq!(settled["timestamp"], json!(4000));
        // A node removed before it settles is not set.
        redact(
            &mut r,
            &mut page,
            mutation_at(5000, json!({"texts": [{"id": 15, "value": "gone"}]})),
        );
        redact(
            &mut r,
            &mut page,
            mutation_at(5100, json!({"removes": [{"parentId": 14, "id": 15}]})),
        );
        assert!(r.settle_replay_edits(&mut page, f64::INFINITY).is_none());
        // A new snapshot forgets what was held.
        redact(
            &mut r,
            &mut page,
            mutation_at(
                6000,
                json!({"adds": [
                    {"parentId": 14, "nextId": null, "node": text(16, "held")}
                ]}),
            ),
        );
        redact(&mut r, &mut page, snapshot(vec![]));
        assert!(r.settle_replay_edits(&mut page, f64::INFINITY).is_none());
    }

    #[test]
    fn adv4_a_token_split_across_text_nodes_is_masked_in_each() {
        let split = ["sk", "-proj", "Qw7Zx9Lm3Np5Rt8Vb2Hj6Kd4Fg1Sa0"];
        // No piece is a secret on its own: only the editor's text read whole is.
        for piece in split {
            assert_eq!(Redactor::new().redact_text(piece), piece);
        }
        let span =
            |id: u64, t: u64, piece: &str| element(id, "span", json!({"class": "tok"}), vec![text(t, piece)]);
        // In a snapshot.
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let out = redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                14,
                "div",
                json!({"contenteditable": "true"}),
                vec![
                    element(
                        20,
                        "div",
                        json!({"class": "line"}),
                        vec![
                            span(21, 22, "key = "),
                            span(23, 24, split[0]),
                            span(25, 26, split[1]),
                            span(27, 28, split[2]),
                        ],
                    ),
                    element(30, "div", json!({"class": "line"}), vec![span(31, 32, "done")]),
                ],
            )]),
        );
        let raw = out.to_string();
        assert!(shows_part(&raw, split[2], 4).is_none(), "{raw}");
        assert_eq!(
            raw.matches("[redacted]").count(),
            1,
            "one mask for the token: {raw}"
        );
        assert!(
            raw.contains("key = ") && raw.contains("done"),
            "the rest is kept: {raw}"
        );

        // Rendered again by a highlighter as it is typed: rrweb lists a line's
        // new nodes last first, each before the one after it.
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                14,
                "div",
                json!({"contenteditable": "true"}),
                vec![element(
                    20,
                    "div",
                    json!({"class": "line"}),
                    vec![span(21, 22, "key = ")],
                )],
            )]),
        );
        let adds = json!([
            {"parentId": 20, "nextId": null, "node": element(47, "span", json!({}), vec![])},
            {"parentId": 47, "nextId": null, "node": text(48, split[2])},
            {"parentId": 20, "nextId": 47, "node": element(45, "span", json!({}), vec![])},
            {"parentId": 45, "nextId": null, "node": text(46, split[1])},
            {"parentId": 20, "nextId": 45, "node": element(43, "span", json!({}), vec![])},
            {"parentId": 43, "nextId": null, "node": text(44, split[0])},
        ]);
        let out = redact(&mut r, &mut page, mutation_at(3000, json!({"adds": adds})));
        assert!(shows_part(&out.to_string(), split[2], 2).is_none(), "{out}");
        let settled = r.settle_replay_edits(&mut page, 5000.0).expect("settled");
        let texts = texts_of(&settled);
        let shown: String = texts.iter().map(|(_, t)| t.as_str()).collect();
        assert!(shows_part(&shown, split[2], 4).is_none(), "{settled}");
        assert!(texts.iter().all(|(id, _)| [44, 46, 48].contains(id)), "{settled}");
        // One mask for the token, in the node it starts in.
        assert_eq!(shown, "[redacted]", "{settled}");

        // A piece shown already is masked again once the rest comes.
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                14,
                "div",
                json!({"contenteditable": "true"}),
                vec![span(21, 22, "token whsec")],
            )]),
        );
        redact(
            &mut r,
            &mut page,
            mutation_at(
                3000,
                json!({"adds": [
                    {"parentId": 14, "nextId": null, "previousId": 21, "node": element(23, "span", json!({}), vec![])},
                    {"parentId": 23, "nextId": null, "node": text(24, "_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw")},
                ]}),
            ),
        );
        let settled = r.settle_replay_edits(&mut page, 5000.0).expect("settled");
        let texts = texts_of(&settled);
        assert!(
            texts.iter().any(|(id, t)| *id == 22 && t.starts_with("token ")),
            "{settled}"
        );
        assert!(
            shows_part(&settled.to_string(), "MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw", 4).is_none(),
            "{settled}"
        );

        // Words that only meet across nodes in some other order are kept.
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let out = redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                14,
                "div",
                json!({"contenteditable": "true"}),
                vec![
                    span(21, 22, "fn"),
                    span(23, 24, "("),
                    span(25, 26, "ask"),
                    span(27, 28, ")"),
                ],
            )]),
        );
        let raw = out.to_string();
        assert!(
            ["\"fn\"", "\"(\"", "\"ask\"", "\")\""]
                .iter()
                .all(|t| raw.contains(t)),
            "{raw}"
        );
    }

    #[test]
    fn adv5_a_node_settles_on_its_own_while_another_in_the_editor_keeps_changing() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                14,
                "div",
                json!({"contenteditable": "true"}),
                vec![
                    element(20, "p", json!({}), vec![text(15, "")]),
                    element(
                        21,
                        "span",
                        json!({"class": "word-count"}),
                        vec![text(17, "0 words")],
                    ),
                ],
            )]),
        );
        redact(
            &mut r,
            &mut page,
            mutation_at(3000, json!({"texts": [{"id": 15, "value": "hello world"}]})),
        );
        // A live counter changes every second from then on.
        let mut shown = Vec::new();
        for t in (3000..=40_000).step_by(1000) {
            if let Some(settled) = r.settle_replay_edits(&mut page, t as f64) {
                shown.extend(texts_of(&settled).into_iter().map(|(id, text)| (t, id, text)));
            }
            let count = format!("{} words", t / 1000);
            redact(
                &mut r,
                &mut page,
                mutation_at(t, json!({"texts": [{"id": 17, "value": count}]})),
            );
        }
        // The typed text settles 2 s after it was typed, whatever the counter does.
        assert_eq!(shown[0], (5000, 15, "hello world".to_string()), "{shown:?}");
        // The counter, never at rest, is sent once it has been held for
        // 30 s, but for its last word, which may still be being typed, and
        // the digits before it, which may be part of a card number.
        assert!(
            shown
                .iter()
                .any(|(t, id, text)| *id == 17 && *t == 33_000 && text == "** *****"),
            "{shown:?}"
        );
        // At the end, all of it.
        let settled = r.settle_replay_edits(&mut page, f64::INFINITY).expect("settled");
        assert_eq!(texts_of(&settled), [(17, "40 words".to_string())]);
    }

    #[test]
    fn adv5_text_held_when_the_page_is_lost_track_of_still_settles() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                14,
                "div",
                json!({"contenteditable": "true"}),
                vec![text(15, "")],
            )]),
        );
        redact(
            &mut r,
            &mut page,
            mutation_at(
                3000,
                json!({"texts": [{"id": 15, "value": "typed before the gap sk_live_51HxYzAbCdEfGhIjKlMnOpQr"}]}),
            ),
        );
        // A batch was lost: what follows waits for the next snapshot, but the
        // text typed before it goes out with the next settled text.
        page.lose_track();
        assert!(!page.has_snapshot());
        let settled = r.settle_replay_edits(&mut page, 3100.0).expect("settled");
        let texts = texts_of(&settled);
        assert_eq!(texts.len(), 1, "{settled}");
        assert!(
            texts[0].1.starts_with("typed before the gap ") && !texts[0].1.contains("51HxYz"),
            "{settled}"
        );
        assert_eq!(settled["timestamp"], json!(3000));
        assert!(r.settle_replay_edits(&mut page, f64::INFINITY).is_none(), "once");
        // A new snapshot drops what was held: it shows the page's text itself.
        let dropped = mutation_at(4000, json!({"texts": [{"id": 15, "value": "x"}]}));
        assert!(
            r.redact_replay_event(&mut page, dropped).is_none(),
            "no document to change"
        );
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                14,
                "div",
                json!({"contenteditable": "true"}),
                vec![text(15, "")],
            )]),
        );
        redact(
            &mut r,
            &mut page,
            mutation_at(5000, json!({"texts": [{"id": 15, "value": "held"}]})),
        );
        page.lose_track();
        redact(&mut r, &mut page, snapshot(vec![]));
        assert!(r.settle_replay_edits(&mut page, f64::INFINITY).is_none());
    }

    #[test]
    fn adv6_a_node_sent_again_keeps_the_masks_it_was_sent_with() {
        // A card number split across two nodes, the second long enough that
        // text typed after it is read with it but not with the first half.
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let long = format!("1111 1111 {}tok AKIA", "lorem ipsum ".repeat(180));
        let span = |id: u64, t: u64, piece: &str| element(id, "span", json!({}), vec![text(t, piece)]);
        let out = redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                14,
                "div",
                json!({"contenteditable": "true"}),
                vec![element(
                    20,
                    "div",
                    json!({}),
                    vec![
                        span(21, 22, "pay 4111 1111 "),
                        span(23, 24, &long),
                        span(25, 26, "IOSFODNN7EXAMPLE"),
                        span(27, 28, ""),
                    ],
                )],
            )]),
        );
        assert!(!out.to_string().contains("1111 1111"), "{out}");
        redact(
            &mut r,
            &mut page,
            mutation_at(3000, json!({"texts": [{"id": 28, "value": " typed"}]})),
        );
        let settled = r.settle_replay_edits(&mut page, f64::INFINITY).expect("settled");
        assert!(texts_of(&settled).iter().any(|(id, _)| *id == 28), "{settled}");
        assert!(!settled.to_string().contains("1111 1111"), "{settled}");
        assert!(!settled.to_string().contains("IOSFODNN7"), "{settled}");
    }

    #[test]
    fn adv6_a_token_prefix_hides_nothing_glued_to_it_from_the_text_pass() {
        // Found by a differential against main: a prefix masked first left
        // the rest of a card number, or of a token, for the text pass to miss.
        // Made up, and put together here so that no scanner takes them for keys.
        let glued_key = [
            "pay whsec_",
            "SG",
            ".1M6IsyZYfA04WIHwg3HFcu",
            ".9SdtEYPm8KKnIMOfBjqXHRMXRgh3E7Rmq5VkjOGpOKB ",
        ]
        .concat();
        for (typed, secret) in [
            (
                " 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x5500 0000 0000 0004 ok",
                "0000 0000 0004",
            ),
            (glued_key.as_str(), "9SdtEYPm8KKnIMOfBjqX"),
        ] {
            let mut r = Redactor::new();
            let mut page = ReplayPage::new();
            redact(
                &mut r,
                &mut page,
                snapshot(vec![element(
                    14,
                    "div",
                    json!({"contenteditable": "true"}),
                    vec![text(15, "")],
                )]),
            );
            redact(
                &mut r,
                &mut page,
                mutation_at(3000, json!({"texts": [{"id": 15, "value": typed}]})),
            );
            let settled = r.settle_replay_edits(&mut page, f64::INFINITY).expect("settled");
            assert!(shows_part(&settled.to_string(), secret, 4).is_none(), "{settled}");
            // As the text pass alone masks it.
            let alone = Redactor::new().redact_text(typed);
            assert!(shows_part(&alone, secret, 4).is_none(), "{alone}");
        }
    }

    /// A snapshot of an editor holding one line of `pieces`, a span each:
    /// span ids from 21, text ids from 22, the line 20.
    fn editor_line(pieces: &[&str]) -> Value {
        let spans = pieces
            .iter()
            .enumerate()
            .map(|(k, piece)| {
                element(
                    21 + 2 * k as u64,
                    "span",
                    json!({}),
                    vec![text(22 + 2 * k as u64, piece)],
                )
            })
            .collect();
        snapshot(vec![element(
            14,
            "div",
            json!({"contenteditable": "true"}),
            vec![element(20, "div", json!({}), spans)],
        )])
    }

    #[test]
    fn adv7_a_node_still_held_is_not_sent_when_a_neighbour_settles() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(&mut r, &mut page, editor_line(&["", ""]));
        // The first half of a card typed in one span, the rest still being
        // typed in the next when the first settles.
        redact(
            &mut r,
            &mut page,
            mutation_at(3000, json!({"texts": [{"id": 22, "value": "card 4539 1488 "}]})),
        );
        let rest = "0343 6467";
        let mut sent = Vec::new();
        for (k, end) in (1..=rest.len()).enumerate() {
            let t = 4500 + 400 * k as u64;
            if let Some(settled) = r.settle_replay_edits(&mut page, t as f64) {
                sent.extend(texts_of(&settled));
            }
            redact(
                &mut r,
                &mut page,
                mutation_at(t, json!({"texts": [{"id": 24, "value": &rest[..end]}]})),
            );
        }
        // The line settles as a whole: nothing of it while it is typed.
        assert!(sent.is_empty(), "{sent:?}");
        // Once it settles, both are masked where the card lies.
        let settled = r.settle_replay_edits(&mut page, f64::INFINITY).expect("settled");
        let last = texts_of(&settled);
        assert!(
            last.iter().any(|(id, t)| *id == 22 && t == "card [redacted]"),
            "{last:?}"
        );
        assert!(
            last.iter().any(|(id, t)| *id == 24 && !t.contains("0343")),
            "{last:?}"
        );
    }

    #[test]
    fn adv7_a_card_typed_a_character_a_node_shows_nothing_until_the_line_settles() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(&mut r, &mut page, editor_line(&["card "]));
        let mut sent = Vec::new();
        for (k, c) in "4539 1488 0343 6467".chars().enumerate() {
            let t = 3000 + 700 * k as u64;
            if let Some(settled) = r.settle_replay_edits(&mut page, t as f64) {
                sent.extend(texts_of(&settled));
            }
            let id = 100 + 2 * k as u64;
            redact(
                &mut r,
                &mut page,
                mutation_at(
                    t,
                    json!({"adds": [
                        {"parentId": 20, "nextId": null, "node": element(id, "span", json!({}), vec![])},
                        {"parentId": id, "nextId": null, "node": text(id + 1, &c.to_string())},
                    ]}),
                ),
            );
        }
        assert!(sent.is_empty(), "{sent:?}");
        let settled = r.settle_replay_edits(&mut page, f64::INFINITY).expect("settled");
        let shown: String = texts_of(&settled).into_iter().map(|(_, t)| t).collect();
        assert!(!shown.contains("4539") && !shown.contains('8'), "{shown}");
    }

    #[test]
    fn adv7_a_value_split_from_its_key_is_masked_in_the_snapshot_and_after() {
        for (pieces, value) in [
            (vec!["password=", "LXGzbUxmwqH"], "LXGzbUxmwqH"),
            (vec!["api_key", " = ", "\"AbCdEf123456XyZ\""], "AbCdEf123456XyZ"),
            (
                vec!["Authorization: Bearer ", "abcdef0123456789abcdef0123"],
                "abcdef0123456789",
            ),
        ] {
            let mut r = Redactor::new();
            let mut page = ReplayPage::new();
            let out = redact(&mut r, &mut page, editor_line(&pieces));
            assert!(!out.to_string().contains(value), "{pieces:?}: {out}");
        }
        // The value in the snapshot, its key typed before it later.
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let out = redact(&mut r, &mut page, editor_line(&["", "hunter2xyzQ"]));
        assert!(out.to_string().contains("hunter2xyzQ"), "no key yet: {out}");
        redact(
            &mut r,
            &mut page,
            mutation_at(3000, json!({"texts": [{"id": 22, "value": "password: "}]})),
        );
        let settled = r.settle_replay_edits(&mut page, f64::INFINITY).expect("settled");
        let texts = texts_of(&settled);
        assert!(
            texts
                .iter()
                .any(|(id, t)| *id == 24 && !t.contains("hunter2xyzQ")),
            "the value is sent again, masked: {settled}"
        );
    }

    #[test]
    fn adv7_a_card_being_typed_is_held_at_the_cap() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(&mut r, &mut page, editor_line(&[""]));
        let typed = "card 4539 1488 0343 6467 done";
        let mut sent = Vec::new();
        for (k, end) in (1..=typed.len()).enumerate() {
            let t = 3000 + 1500 * k as u64;
            if let Some(settled) = r.settle_replay_edits(&mut page, t as f64) {
                sent.extend(texts_of(&settled).into_iter().map(|(_, text)| (t, text)));
            }
            redact(
                &mut r,
                &mut page,
                mutation_at(t, json!({"texts": [{"id": 22, "value": &typed[..end]}]})),
            );
        }
        // Held 30 s while still typed: shown up to the card, never a group of it.
        assert!(sent.iter().any(|(_, text)| text.starts_with("card ")), "{sent:?}");
        assert!(
            sent.iter()
                .all(|(_, text)| !text.contains("4539") && !text.contains("1488")),
            "{sent:?}"
        );
    }

    #[test]
    fn adv7_empty_nodes_do_not_use_up_the_text_read_around() {
        // A card typed a character a span, with empty nodes after each.
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(&mut r, &mut page, editor_line(&[]));
        let card = "pay 4539 1488 0343 6467";
        let mut adds = Vec::new();
        let mut id = 100;
        for c in card.chars() {
            for piece in std::iter::once(c.to_string()).chain(std::iter::repeat_n(String::new(), 6)) {
                adds.push(
                    json!({"parentId": 20, "nextId": null, "node": element(id, "span", json!({}), vec![])}),
                );
                adds.push(json!({"parentId": id, "nextId": null, "node": text(id + 1, &piece)}));
                id += 2;
            }
        }
        redact(&mut r, &mut page, mutation_at(3000, json!({"adds": adds})));
        let settled = r.settle_replay_edits(&mut page, f64::INFINITY).expect("settled");
        let shown: String = texts_of(&settled).into_iter().map(|(_, t)| t).collect();
        assert!(shown.starts_with("pay ") && !shown.contains("4539"), "{shown}");
    }

    #[test]
    fn adv6_a_malformed_stream_settles_quickly() {
        // Nodes added under themselves and their own children, and twice in
        // one mutation naming each other: a settle reads each node once.
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                14,
                "div",
                json!({"contenteditable": "true"}),
                vec![element(20, "span", json!({}), vec![text(21, "a")])],
            )]),
        );
        let mut adds = Vec::new();
        for k in 0..200u64 {
            let id = 100 + k;
            adds.push(json!({"parentId": 20, "nextId": 20, "previousId": id, "node": element(id, "span", json!({}), vec![])}));
            adds.push(json!({"parentId": id, "nextId": null, "node": text(1000 + k, "tok AKIA")}));
            adds.push(json!({"parentId": 20, "nextId": id, "previousId": 20, "node": element(id, "span", json!({}), vec![])}));
        }
        adds.push(json!({"parentId": 150, "nextId": null, "node": element(20, "span", json!({}), vec![])}));
        let start = std::time::Instant::now();
        let _ = r.redact_replay_event(&mut page, mutation_at(3000, json!({"adds": adds})));
        let _ = r.settle_replay_edits(&mut page, f64::INFINITY);
        let took = start.elapsed();
        let limit = std::time::Duration::from_secs(if cfg!(debug_assertions) { 6 } else { 1 });
        assert!(took < limit, "{took:?}");
    }

    #[test]
    fn adv4_a_shown_password_moved_by_the_page_stays_masked() {
        for gap in [0, 5000] {
            let mut r = Redactor::new();
            let mut page = ReplayPage::new();
            redact(
                &mut r,
                &mut page,
                snapshot(vec![
                    element(
                        20,
                        "div",
                        json!({}),
                        vec![element(10, "input", json!({"type": "password"}), vec![])],
                    ),
                    element(30, "div", json!({}), vec![]),
                ]),
            );
            // Shown, then moved under another parent: no name, no id.
            redact(
                &mut r,
                &mut page,
                mutation_at(
                    2000,
                    json!({"attributes": [{"id": 10, "attributes": {"type": "text"}}]}),
                ),
            );
            redact(
                &mut r,
                &mut page,
                mutation_at(2100, json!({"removes": [{"parentId": 20, "id": 10}]})),
            );
            let out = redact(
                &mut r,
                &mut page,
                mutation_at(
                    2100 + gap,
                    json!({"adds": [{"parentId": 30, "nextId": null, "node": element(10, "input", json!({"type": "text", "value": "hunter2pw"}), vec![])}]}),
                ),
            );
            assert!(!out.to_string().contains("hunter2pw"), "{out}");
            let typed = json!({"type": 3, "timestamp": 2200 + gap, "data": {"source": 5, "id": 10, "text": "hunter2pw", "isChecked": false}});
            let out = redact(&mut r, &mut page, typed);
            assert_eq!(out["data"]["text"], "*********", "gap {gap}: {out}");
        }
        // A text field moved the same way was never secret, and is shown.
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![
                element(
                    20,
                    "div",
                    json!({}),
                    vec![element(10, "input", json!({"type": "text"}), vec![])],
                ),
                element(30, "div", json!({}), vec![]),
            ]),
        );
        redact(
            &mut r,
            &mut page,
            mutation_at(
                2100,
                json!({"removes": [{"parentId": 20, "id": 10}], "adds": [
                    {"parentId": 30, "nextId": null, "node": element(10, "input", json!({"type": "text"}), vec![])}
                ]}),
            ),
        );
        let typed = json!({"type": 3, "timestamp": 2200, "data": {"source": 5, "id": 10, "text": "hello", "isChecked": false}});
        assert_eq!(redact(&mut r, &mut page, typed)["data"]["text"], "hello");
    }

    #[test]
    fn a_field_found_secret_stays_masked() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(10, "input", json!({"name": "q"}), vec![])]),
        );
        redact(
            &mut r,
            &mut page,
            mutation(json!({"attributes": [{"id": 10, "attributes": {"type": "password"}}]})),
        );
        // A show-password toggle makes it a text field again.
        let out = redact(
            &mut r,
            &mut page,
            mutation(
                json!({"attributes": [{"id": 10, "attributes": {"type": "text", "value": "hunter22"}}]}),
            ),
        );
        assert_eq!(out["data"]["attributes"][0]["attributes"]["value"], "********");
        assert_eq!(
            redact(&mut r, &mut page, typed(10, "hunter22"))["data"]["text"],
            "********"
        );
    }

    #[test]
    fn a_select_holding_a_marked_option_is_masked() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let option = |id: u64, attributes: Value| element(id, "option", attributes, vec![]);
        let out = redact(
            &mut r,
            &mut page,
            snapshot(vec![
                element(
                    10,
                    "select",
                    json!({"value": "acme"}),
                    vec![option(11, json!({"data-stepcast-mask": ""}))],
                ),
                element(12, "select", json!({"value": "IN"}), vec![option(13, json!({}))]),
            ]),
        );
        let body = &out["data"]["node"]["childNodes"][1]["childNodes"][1]["childNodes"];
        assert_eq!(body[0]["attributes"]["value"], "****");
        assert_eq!(body[1]["attributes"]["value"], "IN");
        // An option marked later masks what is picked from then on.
        redact(
            &mut r,
            &mut page,
            mutation(json!({"attributes": [{"id": 13, "attributes": {"data-stepcast-mask": ""}}]})),
        );
        assert_eq!(redact(&mut r, &mut page, typed(12, "US"))["data"]["text"], "**");
    }

    #[test]
    fn changes_before_any_snapshot_are_dropped() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let scroll = json!({"type": 3, "timestamp": 1, "data": {"source": SCROLL, "id": 1, "x": 0, "y": 10}});
        assert_eq!(r.redact_replay_event(&mut page, scroll.clone()), None);
        redact(&mut r, &mut page, snapshot(vec![]));
        assert!(r.redact_replay_event(&mut page, scroll.clone()).is_some());
        page.lose_track();
        assert_eq!(r.redact_replay_event(&mut page, scroll), None);
    }

    #[test]
    fn unknown_events_sources_and_nodes_are_dropped() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(&mut r, &mut page, snapshot(vec![]));
        for event in [
            json!({"type": 5, "timestamp": 1, "data": {"tag": "x", "payload": {"token": "SECRET"}}}),
            json!({"type": 6, "timestamp": 1, "data": {"plugin": "rrweb/console@1", "payload": {}}}),
            json!({"type": 99, "timestamp": 1, "data": {}}),
            json!({"type": 3, "timestamp": 1, "data": {"source": 9, "id": 1, "commands": []}}),
            json!({"type": 3, "timestamp": 1, "data": {"source": 10, "family": "x", "fontSource": "https://a.test/?t=1"}}),
            json!({"type": 3, "timestamp": 1, "data": {"source": 77}}),
            json!({"type": 4, "data": {"href": "https://a.test/", "width": 1, "height": 1}}),
            json!({"type": 4, "timestamp": "soon", "data": {"href": "https://a.test/", "width": 1, "height": 1}}),
            json!([1, 2]),
        ] {
            assert_eq!(r.redact_replay_event(&mut page, event.clone()), None, "{event}");
        }
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({"adds": [
                {"parentId": 4, "nextId": null, "node": {"type": 9, "id": 30, "secret": "SECRET"}},
                {"parentId": 4, "nextId": null, "node": element(31, "div><img src=x", json!({}), vec![])},
                {"parentId": 4, "nextId": null, "node": element(32, "div", json!({"bad name": "SECRET", "x\"y": "SECRET"}), vec![])},
            ]})),
        );
        assert!(!out.to_string().contains("SECRET"), "{out}");
        assert_eq!(out["data"]["adds"].as_array().unwrap().len(), 1);
        assert_eq!(out["data"]["adds"][0]["node"]["attributes"], json!({}));
    }

    #[test]
    fn unknown_fields_are_left_out() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let meta = json!({"type": 4, "timestamp": 5, "delay": 3, "secret": "SECRET",
            "data": {"href": "https://app.test/?token=SECRET_T", "width": 1280, "height": 720, "extra": "SECRET"}});
        let out = redact(&mut r, &mut page, meta);
        assert_eq!(
            out,
            json!({"type": 4, "data": {"href": "https://app.test/?token=[redacted]", "width": 1280, "height": 720}, "timestamp": 5})
        );
        redact(&mut r, &mut page, snapshot(vec![]));
        let moved = json!({"type": 3, "timestamp": 6, "data": {"source": MOUSE_MOVE, "positions": [
            {"x": 1, "y": 2, "id": 4, "timeOffset": -5, "debug": "SECRET"}, {"x": "1"}
        ]}});
        assert_eq!(
            redact(&mut r, &mut page, moved)["data"],
            json!({"source": MOUSE_MOVE, "positions": [{"x": 1, "y": 2, "id": 4, "timeOffset": -5}]})
        );
    }

    #[test]
    fn stylesheet_rules_are_redacted_as_css() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(&mut r, &mut page, snapshot(vec![]));
        let rule = json!({"type": 3, "timestamp": 7, "data": {"source": STYLE_SHEET_RULE, "id": 5,
            "adds": [{"rule": ".a { background: url(\"https://cdn.test/x.png?X-Amz-Signature=SECRETSIG\") }", "index": [0, 1]}],
            "removes": [{"index": 2}, {"index": "x"}]}});
        let out = redact(&mut r, &mut page, rule);
        assert!(!out.to_string().contains("SECRETSIG"), "{out}");
        assert!(
            out["data"]["adds"][0]["rule"]
                .as_str()
                .unwrap()
                .starts_with(".a { background: url(\"https://cdn.test/x.png?")
        );
        assert_eq!(out["data"]["removes"], json!([{"index": 2}]));
    }

    #[test]
    fn css_keeps_its_rules_and_loses_its_secrets() {
        let mut r = Redactor::new();
        let ordinary =
            ":root{--token-color-primary:#047857}.pin:focus{outline:0}input[name=password]{border:0}";
        assert_eq!(r.redact_css(ordinary), ordinary);
        assert_eq!(
            r.redact_css(".a{background:url(https://cdn.test/a.png?token=SECRET1)}.b{color:red}"),
            ".a{background:url(https://cdn.test/a.png?token=[redacted])}.b{color:red}"
        );
        assert_eq!(
            r.redact_css("@import 'https://cdn.test/x.css?sig=SECRET2'; a{content:'sk_live_51HxyzABCDEF0123456789abcd'}"),
            "@import 'https://cdn.test/x.css?sig=[redacted]'; a{content:'[redacted]'}"
        );
        let font = "@font-face{src:url(data:font/woff2;base64,d09GMgABAAAAeyJhbGciOiJIUzI1NiJ9AAAA)}";
        assert_eq!(r.redact_css(font), font, "inlined fonts are not scanned");
    }

    #[test]
    fn urls_in_other_css_strings_are_redacted() {
        let mut r = Redactor::new();
        assert_eq!(
            r.redact_css(
                r#"a{background-image:image-set("https://cdn.test/a.png?X-Amz-Signature=SECRET1" 1x)}"#
            ),
            r#"a{background-image:image-set("https://cdn.test/a.png?X-Amz-Signature=[redacted]" 1x)}"#
        );
        assert_eq!(
            r.redact_css(".a{--u:'/p?access_token=SECRET2';content:\"KEEP: a/b\"}"),
            ".a{--u:'/p?access_token=[redacted]';content:\"KEEP: a/b\"}"
        );
    }

    #[test]
    fn css_strings_with_escapes_and_comments_are_paired_right() {
        let mut r = Redactor::new();
        let icons =
            r#".a:before{content:"\e900";background:url(/i.png?sig=abc123)}.b:before{content:"\e901"}"#;
        assert_eq!(
            r.redact_css(icons),
            r#".a:before{content:"\e900";background:url(/i.png?sig=[redacted])}.b:before{content:"\e901"}"#
        );
        let commented = "/* it's */ .a{--u:\"https://x.test/a?token=abc\\\"def\"}";
        assert!(
            !r.redact_css(commented).contains("token=abc"),
            "{}",
            r.redact_css(commented)
        );
        assert!(
            r.redact_css(commented)
                .starts_with("/* it's */ .a{--u:\"https://x.test/a?token=")
        );
        assert!(is_javascript_url("java\tscript:alert(1)"));
        assert!(is_javascript_url("\u{1}javascript:x"));
        assert!(!is_javascript_url("/javascript:x"));
    }

    #[test]
    fn what_could_load_or_run_from_the_report_is_dropped() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let out = redact(
            &mut r,
            &mut page,
            snapshot(vec![
                element(
                    10,
                    "link",
                    json!({"rel": "dns-prefetch", "href": "https://internal.corp.test"}),
                    vec![],
                ),
                element(
                    11,
                    "link",
                    json!({"rel": "preconnect stylesheet", "href": "https://cdn.test/a.css"}),
                    vec![],
                ),
                element(
                    12,
                    "a",
                    json!({"href": " JavaScript:login('x')", "title": "Go"}),
                    vec![],
                ),
            ]),
        );
        let body = &out["data"]["node"]["childNodes"][1]["childNodes"][1]["childNodes"];
        assert_eq!(body[0]["attributes"], json!({"rel": "dns-prefetch"}));
        assert_eq!(
            body[1]["attributes"]["href"], "https://cdn.test/a.css",
            "a stylesheet keeps its address"
        );
        assert_eq!(body[2]["attributes"], json!({"title": "Go"}));
    }

    #[test]
    fn editor_text_is_kept_but_its_secrets_are_not() {
        let mut r = Redactor::new();
        let mut headers = json!({"Authorization": "Bearer tok-1234567890abcdef"});
        r.redact_headers(&mut headers);
        let mut page = ReplayPage::new();
        let out = redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                10,
                "div",
                json!({"contenteditable": "true"}),
                vec![element(
                    11,
                    "p",
                    json!({}),
                    vec![text(12, "Meeting notes: ship on Friday")],
                )],
            )]),
        );
        let editor = &out["data"]["node"]["childNodes"][1]["childNodes"][1]["childNodes"][0];
        assert_eq!(
            editor["childNodes"][0]["childNodes"][0]["textContent"],
            "Meeting notes: ship on Friday"
        );
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({
                "adds": [{"parentId": 11, "nextId": null, "node": text(13, " and the password: hunter2")}],
                "texts": [{"id": 12, "value": "Signed in with tok-1234567890abcdef, key sk_live_51HxyzABCDEF0123456789abcd"}]
            })),
        );
        // Held as stars while it is typed, then shown redacted once it settles.
        let added = out["data"]["adds"][0]["node"]["textContent"].as_str().unwrap();
        assert_eq!(added, " *** *** ********* *******", "{added}");
        let changed = out["data"]["texts"][0]["value"].as_str().unwrap();
        assert!(changed.chars().all(|c| c == '*' || c == ' '), "{changed}");
        let settled = r.settle_replay_edits(&mut page, f64::INFINITY).expect("settled");
        let texts = texts_of(&settled);
        let added = &texts.iter().find(|(id, _)| *id == 13).unwrap().1;
        assert!(added.starts_with(" and the password"), "{added}");
        assert!(!added.contains("hunter2"), "{added}");
        let changed = &texts.iter().find(|(id, _)| *id == 12).unwrap().1;
        assert!(changed.starts_with("Signed in with "), "{changed}");
        assert!(!changed.contains("tok-1234567890abcdef"), "{changed}");
        assert!(!changed.contains("sk_live_"), "{changed}");
    }

    #[test]
    fn text_in_a_masked_element_is_masked_at_any_depth() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let out = redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                10,
                "div",
                json!({"contenteditable": "true", "data-stepcast-mask": ""}),
                vec![
                    element(11, "p", json!({}), vec![text(12, "my note")]),
                    // A shadow root's nodes are recorded as the host's children.
                    json!({"type": 2, "tagName": "span", "attributes": {}, "isShadow": true, "id": 13,
                        "childNodes": [text(14, "in the shadow")]}),
                    element(15, "style", json!({}), vec![text(16, ".a{color:red}")]),
                    element(17, "textarea", json!({}), vec![text(18, "two words")]),
                    element(19, "iframe", json!({}), vec![]),
                ],
            )]),
        );
        let raw = out.to_string();
        let editor = &out["data"]["node"]["childNodes"][1]["childNodes"][1]["childNodes"][0];
        assert_eq!(
            editor["childNodes"][0]["childNodes"][0]["textContent"], "** ****",
            "{raw}"
        );
        assert_eq!(
            editor["childNodes"][1]["childNodes"][0]["textContent"],
            "** *** ******"
        );
        assert_eq!(
            editor["childNodes"][2]["childNodes"][0]["textContent"], ".a{color:red}",
            "a stylesheet is not text the page shows"
        );
        assert_eq!(
            editor["childNodes"][3]["childNodes"][0]["textContent"], "*********",
            "a textarea is masked as a field, its spaces too"
        );
        // Text added deeper, a text changed, and a frame's document attached inside.
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({
                "adds": [
                    {"parentId": 11, "nextId": null, "node": element(20, "b", json!({}), vec![text(21, "more text")])},
                    {"parentId": 19, "nextId": null, "node": {"type": 0, "id": 30, "childNodes": [
                        element(31, "html", json!({}), vec![element(32, "body", json!({}), vec![text(33, "framed note")])])
                    ]}},
                ],
                "texts": [{"id": 12, "value": "edited note"}, {"id": 14, "value": "shadow edit"}],
                "isAttachIframe": true
            })),
        );
        let data = &out["data"];
        assert_eq!(
            data["adds"][0]["node"]["childNodes"][0]["textContent"],
            "**** ****"
        );
        assert_eq!(
            data["adds"][1]["node"]["childNodes"][0]["childNodes"][0]["childNodes"][0]["textContent"],
            "****** ****"
        );
        assert_eq!(
            data["texts"],
            json!([{"id": 12, "value": "****** ****"}, {"id": 14, "value": "****** ****"}])
        );
    }

    #[test]
    fn an_element_marked_later_masks_the_text_already_in_it() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                10,
                "div",
                json!({"contenteditable": "true"}),
                vec![element(11, "p", json!({}), vec![text(12, "draft")])],
            )]),
        );
        // Marked in the same mutation that changes and adds text in it.
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({
                "adds": [{"parentId": 11, "nextId": null, "node": text(13, "added")}],
                "texts": [{"id": 12, "value": "private"}],
                "attributes": [{"id": 10, "attributes": {"DATA-STEPCAST-MASK": ""}}]
            })),
        );
        assert_eq!(out["data"]["adds"][0]["node"]["textContent"], "*****");
        assert_eq!(out["data"]["texts"][0]["value"], "*******");
        // Taking the attribute away again leaves the element masked.
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({
                "texts": [{"id": 12, "value": "still private"}],
                "attributes": [{"id": 10, "attributes": {"data-stepcast-mask": null}}]
            })),
        );
        assert_eq!(out["data"]["texts"][0]["value"], "***** *******");
        // A `null` on an element never marked does not mark it.
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(10, "div", json!({}), vec![text(11, "page text")])]),
        );
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({
                "texts": [{"id": 11, "value": "new text"}],
                "attributes": [{"id": 10, "attributes": {"data-stepcast-mask": null}}]
            })),
        );
        assert_eq!(out["data"]["texts"][0]["value"], "new text");
    }

    #[test]
    fn text_cut_off_from_the_document_or_in_a_loop_counts_as_masked() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                10,
                "div",
                json!({}),
                vec![element(11, "p", json!({}), vec![text(12, "note")])],
            )]),
        );
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({"removes": [{"parentId": 4, "id": 10}], "texts": [{"id": 12, "value": "gone"}]})),
        );
        assert_eq!(out["data"]["texts"][0]["value"], "****");
        // A malformed event: 20 in 21 in 20.
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({"adds": [
                {"parentId": 4, "nextId": null, "node": element(20, "div", json!({}), vec![])},
                {"parentId": 20, "nextId": null, "node": element(21, "div", json!({}), vec![])},
                {"parentId": 21, "nextId": null, "node": element(20, "div", json!({}), vec![text(22, "loop")])},
            ]})),
        );
        assert_eq!(
            out["data"]["adds"][2]["node"]["childNodes"][0]["textContent"],
            "****"
        );
    }

    #[test]
    fn a_node_added_and_marked_in_one_mutation_is_masked() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(&mut r, &mut page, snapshot(vec![]));
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({
                "adds": [{"parentId": 4, "nextId": null, "node": element(10, "div", json!({}), vec![text(11, "private one")])}],
                "attributes": [{"id": 10, "attributes": {"data-stepcast-mask": "true"}}]
            })),
        );
        assert_eq!(
            out["data"]["adds"][0]["node"]["childNodes"][0]["textContent"],
            "******* ***"
        );
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({"texts": [{"id": 11, "value": "private two"}]})),
        );
        assert_eq!(out["data"]["texts"][0]["value"], "******* ***");
    }

    #[test]
    fn a_mark_taken_away_stays_when_the_element_is_moved() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![
                element(
                    10,
                    "div",
                    json!({"data-stepcast-mask": ""}),
                    vec![text(11, "note")],
                ),
                element(12, "section", json!({}), vec![]),
            ]),
        );
        redact(
            &mut r,
            &mut page,
            mutation(json!({"attributes": [{"id": 10, "attributes": {"data-stepcast-mask": null}}]})),
        );
        // rrweb moves a node as a remove, then an add of it with the same id.
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({
                "removes": [{"parentId": 4, "id": 10}],
                "adds": [{"parentId": 12, "nextId": null, "node": element(10, "div", json!({}), vec![])},
                    {"parentId": 10, "nextId": null, "node": text(11, "moved note")}],
                "texts": [{"id": 11, "value": "after move"}]
            })),
        );
        assert_eq!(out["data"]["adds"][1]["node"]["textContent"], "***** ****");
        assert_eq!(out["data"]["texts"][0]["value"], "***** ****");
        // A new full snapshot starts again.
        let out = redact(
            &mut r,
            &mut page,
            snapshot(vec![element(10, "div", json!({}), vec![text(11, "page text")])]),
        );
        assert_eq!(
            out["data"]["node"]["childNodes"][1]["childNodes"][1]["childNodes"][0]["childNodes"][0]["textContent"],
            "page text"
        );
    }

    #[test]
    fn a_button_whose_type_is_removed_becomes_a_field() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                10,
                "input",
                json!({"type": "submit", "name": "pin", "value": "Go"}),
                vec![],
            )]),
        );
        let out = redact(
            &mut r,
            &mut page,
            mutation(
                json!({"attributes": [{"id": 10, "attributes": {"type": null, "value": "typedpassword123"}}]}),
            ),
        );
        assert_eq!(
            out["data"]["attributes"][0]["attributes"]["value"],
            "****************"
        );
    }

    #[test]
    fn secrets_seen_elsewhere_in_the_session_are_masked_in_the_page() {
        let mut r = Redactor::new();
        let mut headers = json!({"Authorization": "Bearer tok-1234567890abcdef"});
        r.redact_headers(&mut headers);
        let mut page = ReplayPage::new();
        let out = redact(
            &mut r,
            &mut page,
            snapshot(vec![text(10, "Signed in with tok-1234567890abcdef")]),
        );
        assert!(!out.to_string().contains("tok-1234567890abcdef"), "{out}");
    }

    #[test]
    fn names_are_checked() {
        assert!(is_tag_name("my-widget"));
        assert!(is_tag_name("foreignObject"));
        assert!(!is_tag_name("1div"));
        assert!(!is_tag_name("div onload"));
        assert!(is_attribute_name("@click"));
        assert!(is_attribute_name("v-bind:href"));
        assert!(is_attribute_name("data-x"));
        assert!(!is_attribute_name("a b"));
        assert!(!is_attribute_name(""));
        assert!(is_event_handler("onclick"));
        assert!(!is_event_handler("on"));
        assert!(!is_event_handler("one-time"));
    }

    #[test]
    #[ignore = "a measurement: cargo test --release -- --ignored perf_removals --nocapture"]
    fn perf_removals_with_many_fields() {
        use std::time::Instant;
        for n in [0u64, 500, 5000] {
            let mut r = Redactor::new();
            let mut page = ReplayPage::new();
            let rows: Vec<Value> = (0..n)
                .map(|i| {
                    let field = element(
                        1001 + 2 * i,
                        "input",
                        json!({"type": "text", "name": format!("cell_{i}")}),
                        vec![],
                    );
                    element(1000 + 2 * i, "div", json!({}), vec![field])
                })
                .collect();
            redact(&mut r, &mut page, snapshot(rows));
            let m = 2000u64;
            let mut removing = 0.0;
            for k in 0..m {
                let id = 900_000 + k;
                let add = mutation(
                    json!({"adds": [{"parentId": 4, "nextId": null, "node": element(id, "span", json!({}), vec![text(id + 500_000, "x")])}]}),
                );
                redact(&mut r, &mut page, add);
                let remove = mutation(json!({"removes": [{"parentId": 4, "id": id}]}));
                let t = Instant::now();
                redact(&mut r, &mut page, remove);
                removing += t.elapsed().as_secs_f64();
            }
            println!(
                "PERF removals: {n} fields: {:.1} us per removal mutation",
                removing * 1e6 / m as f64
            );
        }
    }

    #[test]
    fn adv8_what_a_marked_element_says_of_itself_is_masked() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let words = json!({"title": "SECRET_TITLE", "alt": "SECRET_ALT", "aria-label": "SECRET_ARIA",
            "placeholder": "SECRET_PH", "class": "card"});
        let out = redact(
            &mut r,
            &mut page,
            snapshot(vec![
                element(
                    10,
                    "div",
                    json!({"data-stepcast-mask": ""}),
                    vec![element(11, "img", words.clone(), vec![])],
                ),
                element(20, "div", words.clone(), vec![]),
            ]),
        );
        let body = &out["data"]["node"]["childNodes"][1]["childNodes"][1]["childNodes"];
        let inner = &body[0]["childNodes"][0]["attributes"];
        assert_eq!(inner["title"], "************", "{out}");
        assert_eq!(inner["alt"], "**********");
        assert_eq!(inner["aria-label"], "***********");
        assert_eq!(inner["placeholder"], "*********");
        assert_eq!(inner["class"], "card", "other attributes are kept");
        // Outside a mark, they are shown.
        assert_eq!(body[1]["attributes"]["title"], "SECRET_TITLE");
        // Changed later, inside the mark and out.
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({"attributes": [
                {"id": 11, "attributes": {"title": "SECRET_LATER"}},
                {"id": 20, "attributes": {"title": "shown later"}},
            ]})),
        );
        assert!(!out.to_string().contains("SECRET_LATER"), "{out}");
        assert!(out.to_string().contains("shown later"), "{out}");
    }

    #[test]
    fn adv8_marks_and_editors_of_nodes_no_longer_known_are_bounded() {
        let mut page = ReplayPage::new();
        // Adds whose parents are not known, each marked and an editor: what
        // they say of their nodes is kept, but not without end.
        let total = 3 * MAX_FORGOTTEN_MARKS as u64;
        for id in 1..=total {
            let add = json!({"node": {"type": 2, "id": id, "tagName": "div",
                "attributes": {"data-stepcast-mask": "", "contenteditable": "true"}}});
            page.note_left_out(add.as_object().expect("object"));
        }
        let limit = 2 * MAX_FORGOTTEN_MARKS + 1;
        assert!(page.marked.len() <= limit, "{}", page.marked.len());
        assert!(page.editors.len() <= limit, "{}", page.editors.len());
        // The newest are kept.
        assert!(page.marked.contains(&total) && page.editors.contains(&total));
        assert!(!page.marked.contains(&1) && !page.editors.contains(&1));
    }

    #[test]
    fn adv8_a_marked_element_moved_back_stays_marked_after_a_sweep() {
        // The guarantee pruning keeps: a mark of a node swept stays while it
        // is among the newest.
        let mut r = Redactor::new();
        let mut page = ReplayPage::with_max_nodes(40);
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                10,
                "div",
                json!({"data-stepcast-mask": ""}),
                vec![text(11, "x")],
            )]),
        );
        redact(
            &mut r,
            &mut page,
            mutation(json!({"removes": [{"parentId": 4, "id": 10}]})),
        );
        // Churn past the limit, so the removed element is swept.
        for round in 0..4 {
            redact(&mut r, &mut page, mutation(churn(1000 + round * 100, 20)));
        }
        assert!(!page.nodes.contains_key(&10), "swept");
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({"adds": [{"parentId": 4, "nextId": null,
                "node": element(10, "div", json!({}), vec![text(12, "SECRET_BACK")])}]})),
        );
        assert!(!out.to_string().contains("SECRET_BACK"), "{out}");
    }

    #[test]
    fn adv8_an_element_made_an_editor_later_reads_its_nodes_in_order() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                20,
                "div",
                json!({}),
                vec![text(22, "a"), text(24, "b")],
            )]),
        );
        // Made an editor, then a key and its value typed into its two nodes.
        redact(
            &mut r,
            &mut page,
            mutation_at(
                2000,
                json!({"attributes": [{"id": 20, "attributes": {"contenteditable": "true"}}]}),
            ),
        );
        let typed = redact(
            &mut r,
            &mut page,
            mutation_at(
                2100,
                json!({"texts": [{"id": 22, "value": "password="}, {"id": 24, "value": "LXGzbUxmwqH"}]}),
            ),
        );
        assert!(!typed.to_string().contains("LXGz"), "held: {typed}");
        let settled = r.settle_replay_edits(&mut page, f64::INFINITY).expect("settled");
        let shown: String = texts_of(&settled).into_iter().map(|(_, t)| t).collect();
        assert!(!shown.contains("LXGz"), "{shown}");
        assert!(shown.contains("password="), "{shown}");
    }

    #[test]
    fn adv8_with_redaction_off_editor_text_is_shown_as_typed_and_counts_nothing() {
        let mut r = Redactor::off();
        let mut page = ReplayPage::new();
        redact(&mut r, &mut page, editor_line(&["token "]));
        let typed = "whsec_Ab12Cd34Ef56Gh78 and sk-proj-Qw7Zx9Lm3Np5Rt8V end";
        let out = redact(
            &mut r,
            &mut page,
            mutation_at(2000, json!({"texts": [{"id": 22, "value": typed}]})),
        );
        assert_eq!(out["data"]["texts"][0]["value"], typed, "{out}");
        assert!(
            r.settle_replay_edits(&mut page, f64::INFINITY).is_none(),
            "nothing held"
        );
        assert_eq!(r.count(), 0);
    }

    #[test]
    fn adv8_a_json_key_and_its_value_split_across_spans_are_masked() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let out = redact(
            &mut r,
            &mut page,
            editor_line(&["{\"password\": ", "\"hunter2xyzQ\"}"]),
        );
        assert!(!out.to_string().contains("hunter2xyzQ"), "snapshot: {out}");
        // Typed the same way, after.
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(&mut r, &mut page, editor_line(&["a", "b"]));
        redact(
            &mut r,
            &mut page,
            mutation_at(
                2000,
                json!({"texts": [{"id": 22, "value": "{\"password\": "}, {"id": 24, "value": "\"hunter2xyzQ\"}"}]}),
            ),
        );
        let settled = r.settle_replay_edits(&mut page, f64::INFINITY).expect("settled");
        let shown: String = texts_of(&settled).into_iter().map(|(_, t)| t).collect();
        assert!(!shown.contains("hunter2xyzQ"), "{shown}");
    }

    #[test]
    fn adv8_lines_done_are_forgotten_while_another_stays_held() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        // A counter on a line of its own, changed every 100 ms, so something
        // is always held; lines added, typed into and removed around it.
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                14,
                "div",
                json!({"contenteditable": "true"}),
                vec![element(15, "div", json!({}), vec![text(16, "0")])],
            )]),
        );
        let mut t = 2000;
        for k in 0..400u64 {
            let (line, node) = (1000 + 2 * k, 1001 + 2 * k);
            for step in 0..30 {
                t += 100;
                r.settle_replay_edits(&mut page, t as f64);
                let mut data = json!({"texts": [{"id": 16, "value": format!("{t}")}]});
                if step == 0 {
                    data["adds"] = json!([
                        {"parentId": 14, "nextId": null, "node": element(line, "div", json!({}), vec![])},
                        {"parentId": line, "nextId": null, "node": text(node, "word")},
                    ]);
                }
                redact(&mut r, &mut page, mutation_at(t, data));
            }
            redact(
                &mut r,
                &mut page,
                mutation_at(t, json!({"removes": [{"parentId": 14, "id": line}]})),
            );
        }
        assert!(page.edits.busy_len() < 10, "{}", page.edits.busy_len());
    }

    #[test]
    fn text_shown_before_a_mark_arrives_is_masked_from_then_on() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![
                element(
                    10,
                    "div",
                    json!({}),
                    vec![text(11, "Card 4111"), text(12, "  \n ")],
                ),
                element(13, "p", json!({}), vec![text(14, "public")]),
            ]),
        );
        let mark = || {
            mutation(json!({"texts": [], "removes": [], "adds": [],
                "attributes": [{"id": 10, "attributes": {"data-stepcast-mask": ""}}]}))
        };
        let out = redact(&mut r, &mut page, mark());
        // Its text goes out as stars; spaces, and text outside it, do not.
        assert_eq!(out["data"]["texts"], json!([{"id": 11, "value": "********"}]));
        // Once.
        let out = redact(&mut r, &mut page, mark());
        assert_eq!(out["data"]["texts"], json!([]));
        let out = redact(
            &mut r,
            &mut page,
            mutation(
                json!({"texts": [{"id": 11, "value": "Card 5500"}], "removes": [], "adds": [], "attributes": []}),
            ),
        );
        assert_eq!(out["data"]["texts"][0]["value"], "**** ****");
    }

    #[test]
    fn a_slot_host_marked_later_masks_its_own_text_not_its_shadow_roots() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![
                json!({"type": 2, "tagName": "x-card", "attributes": {}, "isShadowHost": true, "id": 10,
                "childNodes": [
                    json!({"type": 2, "tagName": "span", "attributes": {}, "isShadow": true, "id": 12,
                        "childNodes": [text(13, "Shadow ui")]}),
                    text(11, "Light text"),
                    element(14, "b", json!({}), vec![text(15, "bold")]),
                ]}),
            ]),
        );
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({"texts": [], "removes": [], "adds": [],
                "attributes": [{"id": 10, "attributes": {"data-stepcast-slot-host": ""}}]})),
        );
        assert_eq!(
            out["data"]["texts"],
            json!([{"id": 11, "value": "*********"}, {"id": 15, "value": "****"}])
        );
    }

    #[test]
    fn editor_text_held_when_a_mark_arrives_stays_held_and_settles_masked() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![
                element(
                    10,
                    "div",
                    json!({"contenteditable": "true"}),
                    vec![text(11, "draft")],
                ),
                element(12, "p", json!({}), vec![text(13, "shown")]),
            ]),
        );
        let out = redact(
            &mut r,
            &mut page,
            mutation(
                json!({"texts": [{"id": 11, "value": "note abc"}], "removes": [], "adds": [], "attributes": []}),
            ),
        );
        assert_eq!(out["data"]["texts"][0]["value"], "**** ***");
        let out = redact(
            &mut r,
            &mut page,
            mutation(json!({"texts": [], "removes": [], "adds": [],
                "attributes": [{"id": 4, "attributes": {"data-stepcast-mask": ""}}]})),
        );
        assert_eq!(out["data"]["texts"], json!([{"id": 13, "value": "*****"}]));
        let settled = r.settle_replay_edits(&mut page, f64::INFINITY).expect("settled");
        assert_eq!(settled["data"]["texts"], json!([{"id": 11, "value": "**** ***"}]));
    }

    #[test]
    fn marks_arriving_past_the_reads_a_document_allows_lose_track_of_it() {
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        redact(
            &mut r,
            &mut page,
            snapshot(vec![element(10, "div", json!({}), vec![text(11, "x")])]),
        );
        page.mark_reads = MAX_MARK_READS;
        redact(
            &mut r,
            &mut page,
            mutation(json!({"texts": [], "removes": [], "adds": [],
                "attributes": [{"id": 10, "attributes": {"data-stepcast-mask": ""}}]})),
        );
        assert!(!page.has_snapshot());
    }

    /// An SVG element, as rrweb serializes one.
    fn svg_el(id: u64, tag: &str, children: Vec<Value>) -> Value {
        json!({"type": 2, "tagName": tag, "attributes": {}, "childNodes": children, "id": id, "isSVG": true})
    }

    /// Every text a replay's events show, joined: the snapshot's and every
    /// text change's, in order, the last of each node kept.
    fn shown_after(events: &[Value]) -> String {
        let mut texts: std::collections::BTreeMap<u64, String> = std::collections::BTreeMap::new();
        fn walk(node: &Value, texts: &mut std::collections::BTreeMap<u64, String>) {
            if let (Some(id), Some(t)) = (node["id"].as_u64(), node["textContent"].as_str()) {
                texts.insert(id, t.to_string());
            }
            for child in node["childNodes"].as_array().into_iter().flatten() {
                walk(child, texts);
            }
        }
        for event in events {
            walk(&event["data"]["node"], &mut texts);
            for add in event["data"]["adds"].as_array().into_iter().flatten() {
                walk(&add["node"], &mut texts);
            }
            for change in event["data"]["texts"].as_array().into_iter().flatten() {
                if let (Some(id), Some(v)) = (change["id"].as_u64(), change["value"].as_str()) {
                    texts.insert(id, v.to_string());
                }
            }
        }
        texts.into_values().collect::<Vec<_>>().join("|")
    }

    #[test]
    fn a_mark_arriving_over_an_svg_text_read_whole_stars_where_its_text_went() {
        const PLAIN: &str = "MyPlainPhraseZebraQuartz";
        const TAIL: &str = "SVGQ9r8GKYqrTwjUPD8ILPZIo2La";
        let mark = |t| {
            mutation_at(
                t,
                json!({"attributes": [{"id": 10, "attributes": {"data-stepcast-mask": ""}}]}),
            )
        };
        // The whole text went into a node that was only white space.
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let mut events = vec![redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                10,
                "div",
                json!({}),
                vec![svg_el(
                    20,
                    "svg",
                    vec![svg_el(
                        21,
                        "text",
                        vec![
                            text(22, "\n  "),
                            svg_el(23, "tspan", vec![text(24, &format!("card {PLAIN} whsec_"))]),
                            svg_el(25, "tspan", vec![text(26, TAIL)]),
                        ],
                    )],
                )],
            )]),
        )];
        events.push(redact(&mut r, &mut page, mark(2000)));
        let shown = shown_after(&events);
        assert!(
            !shown.contains(PLAIN) && !shown.contains("card"),
            "ws first: {shown}"
        );
        // Joined later, by a tspan added.
        let mut r = Redactor::new();
        let mut page = ReplayPage::new();
        let mut events = vec![redact(
            &mut r,
            &mut page,
            snapshot(vec![element(
                10,
                "div",
                json!({}),
                vec![svg_el(
                    20,
                    "svg",
                    vec![svg_el(
                        21,
                        "text",
                        vec![
                            text(22, " "),
                            svg_el(23, "tspan", vec![text(24, &format!("{PLAIN} whsec_"))]),
                        ],
                    )],
                )],
            )]),
        )];
        events.push(redact(
            &mut r,
            &mut page,
            mutation_at(
                1500,
                json!({"adds": [
                    {"parentId": 21, "nextId": null, "node": svg_el(25, "tspan", vec![])},
                    {"parentId": 25, "nextId": null, "node": text(26, TAIL)},
                ]}),
            ),
        ));
        events.push(redact(&mut r, &mut page, mark(2000)));
        let shown = shown_after(&events);
        assert!(!shown.contains(PLAIN), "late join: {shown}");
    }
}
