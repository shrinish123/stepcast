//! Text typed into rich text editors (`contenteditable`), held until it
//! settles (issues #41, #51).
//!
//! rrweb records an editor's text at each keystroke, as a text change or,
//! in editors that render again as they go (syntax highlighters), as text
//! nodes added. A token being typed shows its first letters before the text
//! pass can tell it is one, and a token or secret whose shape the text pass
//! knows only in full (`whsec_…`, `ya29.…`) or not at all would show each of
//! its prefixes. So text a mutation puts in an editor goes out as stars,
//! keeping its length and spaces, and the editor's text as it settled goes
//! out later, redacted, in a mutation of its own ([`Redactor::settle_replay_edits`]):
//! once nothing in the editor changed for [`SETTLE_MS`], or once it lost
//! focus (rrweb's blur), or when the page or the session ends. What the
//! replay shows of an editor is then what the text pass shows of its text
//! at rest, never a state of it halfway through a word.
//!
//! Waiting was chosen over judging each keystroke: a keystroke cannot tell a
//! word being typed from one typed, and any rule that can (a list of
//! prefixes) misses the tokens it does not list and every secret of no known
//! shape. Waiting costs the replay only the sight of typing as it happens.
//!
//! A settled editor's text is also read whole: its text nodes joined in
//! document order, so a token a highlighter split across nodes
//! (`<span>sk-proj</span><span>Qw7…</span>`) is found, and every node it
//! touches is masked where it lies. The snapshot's editors are read whole
//! the same way. The order is kept for the nodes inside editors only, from
//! the snapshot and from the `previousId` and `nextId` of each node added.

use super::{Node, ReplayPage, TOKEN_PREFIX, Tag};
use crate::redact::Redactor;
use crate::redact::text::{TextKind, masked_ranges, with_masks};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

/// How long an editor's text stays unchanged before it counts as settled,
/// in the page's milliseconds: longer than a pause between keystrokes.
pub(super) const SETTLE_MS: f64 = 2000.0;

/// The most text of one editor read whole. Past it, a settled node is
/// redacted on its own, as a node outside an editor is.
const MAX_JOINED: usize = 1 << 20;

/// Where each text node lies in an editor's text read whole, in order.
type Spans = Vec<(u64, Range<usize>)>;

/// rrweb's `MouseInteractions.Blur`.
pub(super) const BLUR: u64 = 6;

/// What is known of the editors' text: each text node's text as the page
/// last set it, the order of the nodes in them, and the editors whose text
/// changed since it last settled.
#[derive(Debug, Default)]
pub(super) struct Edits {
    /// The text of each text node inside an editor, unredacted.
    texts: HashMap<u64, String>,
    /// The children of each node inside an editor (and of the editor), in order.
    kids: HashMap<u64, Vec<u64>>,
    /// The editors whose text changed and has not settled, by id.
    pending: HashMap<u64, Pending>,
    /// The elements inside editors that break a line (`<div>`, `<p>`,
    /// `<br>`): words on two lines are not one word.
    blocks: HashSet<u64>,
}

/// An editor whose text changed.
#[derive(Debug)]
struct Pending {
    /// When it settles, unless it changes again first.
    due: f64,
    /// The text nodes changed, which went out as stars.
    nodes: HashSet<u64>,
}

impl Edits {
    /// Notes the element `id`, in an editor, called `tag_name`.
    pub(super) fn note_element(&mut self, id: u64, tag_name: &str) {
        if is_block(tag_name) {
            self.blocks.insert(id);
        }
    }

    /// Notes the text of the text node `id`, in an editor.
    pub(super) fn note_text(&mut self, id: u64, text: &str) {
        self.texts.insert(id, text.to_string());
    }

    /// Notes `id` as the last child of `parent`, which is in an editor. In a
    /// snapshot the children come in order, once each.
    pub(super) fn note_child(&mut self, parent: u64, id: u64, snapshot: bool) {
        let kids = self.kids.entry(parent).or_default();
        if !snapshot {
            kids.retain(|&kid| kid != id);
        }
        kids.push(id);
    }

    /// Puts the nodes a mutation added in editors where the page put them:
    /// after their `previousId`, or before their `nextId`, as rrweb's
    /// replayer does, once that sibling is in place; any left at the end.
    /// Each is `(parent, id, previous, next)`.
    pub(super) fn order(&mut self, added: Vec<(u64, u64, Option<u64>, Option<u64>)>) {
        for &(parent, id, ..) in &added {
            if let Some(kids) = self.kids.get_mut(&parent) {
                kids.retain(|&kid| kid != id);
            }
        }
        let mut waiting = added;
        loop {
            let before = waiting.len();
            waiting.retain(|&(parent, id, previous, next)| {
                let kids = self.kids.entry(parent).or_default();
                let at = previous
                    .and_then(|p| kids.iter().position(|&kid| kid == p).map(|k| k + 1))
                    .or_else(|| next.and_then(|n| kids.iter().position(|&kid| kid == n)))
                    .or_else(|| (previous.is_none() && next.is_none()).then_some(kids.len()));
                match at {
                    Some(at) => {
                        kids.insert(at, id);
                        false
                    }
                    None => true,
                }
            });
            if waiting.is_empty() || waiting.len() == before {
                break;
            }
        }
        for (parent, id, ..) in waiting {
            self.kids.entry(parent).or_default().push(id);
        }
    }

    /// Forgets the node `id`, removed from `parent`, and everything known
    /// inside it. A node moved is added again, with all inside it.
    pub(super) fn forget(&mut self, parent: Option<u64>, id: u64) {
        if let Some(kids) = parent.and_then(|parent| self.kids.get_mut(&parent)) {
            kids.retain(|&kid| kid != id);
        }
        let mut stack = vec![id];
        while let Some(node) = stack.pop() {
            self.texts.remove(&node);
            self.blocks.remove(&node);
            for pending in self.pending.values_mut() {
                pending.nodes.remove(&node);
            }
            if let Some(kids) = self.kids.remove(&node) {
                stack.extend(kids);
            }
        }
    }

    /// Notes that the text node `node` in the editor `editor` changed, and
    /// went out as stars: the editor settles at `due` unless it changes again.
    pub(super) fn touch(&mut self, editor: u64, node: u64, due: f64) {
        let pending = self.pending.entry(editor).or_insert_with(|| Pending {
            due,
            nodes: HashSet::new(),
        });
        pending.due = due;
        pending.nodes.insert(node);
    }

    /// The editor `editor` lost focus at `now`: its text settles then.
    pub(super) fn blur(&mut self, editor: u64, now: f64) {
        if let Some(pending) = self.pending.get_mut(&editor) {
            pending.due = pending.due.min(now);
        }
    }

    /// Keeps only what is known of the nodes `keep` keeps.
    pub(super) fn retain(&mut self, keep: impl Fn(u64) -> bool) {
        self.texts.retain(|&id, _| keep(id));
        self.blocks.retain(|&id| keep(id));
        self.kids.retain(|&id, _| keep(id));
        for kids in self.kids.values_mut() {
            kids.retain(|&kid| keep(kid));
        }
        self.pending.retain(|&id, _| keep(id));
        for pending in self.pending.values_mut() {
            pending.nodes.retain(|&node| keep(node));
        }
    }

    /// Takes the editors settled by `until`: each with when it settled and
    /// the nodes changed.
    fn settled(&mut self, until: f64) -> Vec<(u64, f64, HashSet<u64>)> {
        let due: Vec<u64> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.due <= until)
            .map(|(&id, _)| id)
            .collect();
        let mut settled: Vec<(u64, f64, HashSet<u64>)> = due
            .into_iter()
            .filter_map(|id| {
                let pending = self.pending.remove(&id)?;
                Some((id, pending.due, pending.nodes))
            })
            .collect();
        // In a set order, so the event is the same whatever the map's.
        settled.sort_unstable_by_key(|(id, ..)| *id);
        settled
    }

    /// The text of the editor `root`, its text nodes that `joins` joined in
    /// document order, a line break around each block, and where each lies
    /// in it; `None` past [`MAX_JOINED`].
    fn join(&self, root: u64, joins: impl Fn(u64) -> bool) -> Option<(String, Spans)> {
        let mut joined = String::new();
        let mut spans = Vec::new();
        // Each node, and whether its children are done.
        let mut stack = vec![(root, false)];
        let mut seen = HashSet::new();
        while let Some((node, done)) = stack.pop() {
            if (done || self.blocks.contains(&node)) && !joined.is_empty() && !joined.ends_with('\n') {
                joined.push('\n');
            }
            if done {
                continue;
            }
            // A malformed event can make the ids a loop.
            if !seen.insert(node) {
                continue;
            }
            if let Some(text) = self.texts.get(&node)
                && joins(node)
            {
                if joined.len() + text.len() > MAX_JOINED {
                    return None;
                }
                let start = joined.len();
                joined.push_str(text);
                spans.push((node, start..joined.len()));
            }
            if self.blocks.contains(&node) {
                stack.push((node, true));
            }
            if let Some(kids) = self.kids.get(&node) {
                stack.extend(kids.iter().rev().map(|&kid| (kid, false)));
            }
        }
        Some((joined, spans))
    }
}

/// Whether an element called `tag_name` starts a line of its own, as
/// `innerText` reads it.
fn is_block(tag_name: &str) -> bool {
    const BLOCKS: [&str; 27] = [
        "address",
        "article",
        "aside",
        "blockquote",
        "br",
        "dd",
        "div",
        "dl",
        "dt",
        "figcaption",
        "figure",
        "footer",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "header",
        "hr",
        "li",
        "ol",
        "p",
        "pre",
        "section",
        "td",
        "ul",
    ];
    BLOCKS.iter().any(|block| tag_name.eq_ignore_ascii_case(block)) || tag_name.eq_ignore_ascii_case("tr")
}

/// What a mutation shows of text it puts in an editor until the text
/// settles: a star for each character, the spaces and line breaks kept.
pub(super) fn held(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_whitespace() { c } else { '*' })
        .collect()
}

/// Whether the text of a text node in an element of kind `parent` is
/// editor text that is held: not code, CSS or a textarea's, and not masked.
pub(super) fn is_held(parent: Tag, masked: bool) -> bool {
    !masked && !matches!(parent, Tag::Script | Tag::Style | Tag::Textarea)
}

impl ReplayPage {
    /// The outermost editor the node `id` is in (it may be one itself).
    pub(super) fn editor_of(&self, id: u64) -> Option<u64> {
        if self.editors.is_empty() {
            return None;
        }
        let mut found = None;
        let mut node = Some(id);
        for _ in 0..super::MAX_DEPTH {
            let Some(current) = node else { break };
            if self.editors.contains(&current) {
                found = Some(current);
            }
            node = self.nodes.get(&current).and_then(|placed| placed.parent);
        }
        found
    }

    /// The editor text of the text node `id`: what its element is, if its
    /// text is held (see [`is_held`]).
    fn held_text(&self, id: u64) -> Option<Tag> {
        match self.nodes.get(&id)?.node {
            Node::Text(tag) if is_held(tag, self.masked(id)) => Some(tag),
            _ => None,
        }
    }

    /// The outermost editors, for reading each whole once.
    fn outer_editors(&self) -> Vec<u64> {
        let mut editors: Vec<u64> = self
            .editors
            .iter()
            .copied()
            .filter(|&id| self.nodes.contains_key(&id) && self.editor_of(id) == Some(id))
            .collect();
        editors.sort_unstable();
        editors
    }
}

impl Redactor {
    /// The editors of `page` whose text settled by `until` (the time of the
    /// event about to be read; `f64::INFINITY` when the page or the session
    /// ends): a mutation that sets each text node changed in them to its
    /// text, redacted, and masks the nodes a secret read across them touches.
    /// `None` when none settled. Its time is when the last of them settled,
    /// or the time of the page's last event, if earlier.
    pub fn settle_replay_edits(&mut self, page: &mut ReplayPage, until: f64) -> Option<Value> {
        if page.edits.pending.is_empty() || !page.has_snapshot {
            return None;
        }
        self.guarded(|r| {
            let settled = page.edits.settled(until);
            if settled.is_empty() {
                return None;
            }
            let mut at = f64::MIN;
            let mut texts = Vec::new();
            for (editor, due, nodes) in settled {
                // At the end, an editor due later settles with the last event.
                at = at.max(if until.is_finite() { due } else { due.min(page.now) });
                for (id, text) in r.settled_texts(page, editor, &nodes) {
                    let mut change = Map::new();
                    change.insert("id".into(), id.into());
                    change.insert("value".into(), text.into());
                    texts.push(Value::Object(change));
                }
            }
            if texts.is_empty() {
                return None;
            }
            let mut data = Map::new();
            data.insert("source".into(), super::MUTATION.into());
            data.insert("texts".into(), Value::Array(texts));
            for field in ["attributes", "removes", "adds"] {
                data.insert(field.into(), Value::Array(Vec::new()));
            }
            let mut event = Map::new();
            event.insert("type".into(), super::INCREMENTAL_SNAPSHOT.into());
            event.insert("data".into(), Value::Object(data));
            event.insert("timestamp".into(), time(at));
            Some(Value::Object(event))
        })
    }

    /// The settled text of the nodes `changed` in the editor `editor`, and
    /// of any other node in it a secret read across nodes now touches.
    fn settled_texts(
        &mut self,
        page: &ReplayPage,
        editor: u64,
        changed: &HashSet<u64>,
    ) -> Vec<(u64, String)> {
        let masks = self.editor_masks(page, editor);
        let mut ids: Vec<u64> = changed
            .iter()
            .copied()
            .chain(masks.keys().copied())
            .filter(|id| page.nodes.contains_key(id) && page.edits.texts.contains_key(id))
            .collect();
        ids.sort_unstable();
        ids.dedup();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let raw = &page.edits.texts[&id];
            let extra = masks.get(&id).cloned().unwrap_or_default();
            let Some(tag) = page.held_text(id) else {
                // Masked since: as stars.
                if changed.contains(&id) {
                    out.push((id, held(raw)));
                }
                continue;
            };
            if changed.contains(&id) {
                let base = self.text_in(tag, false, true, true, raw.clone());
                out.push((id, self.masked_more(raw, base, extra)));
            } else {
                // Shown already: sent again only if a secret read across
                // nodes masks more of it.
                let before = self.count;
                let base = self.text_in(tag, false, true, true, raw.clone());
                self.count = before;
                let text = self.masked_more(raw, base.clone(), extra);
                if text != base {
                    out.push((id, text));
                }
            }
        }
        out
    }

    /// `base` (the text pass of `raw`) with the ranges `extra` of `raw`
    /// masked too, counted as one redaction if that masks more; all stars if
    /// `base` cannot be read as `raw` with masks.
    fn masked_more(&mut self, raw: &str, base: String, extra: Vec<Range<usize>>) -> String {
        if extra.is_empty() {
            return base;
        }
        let text = with_masks(raw, &base, extra).unwrap_or_else(|| held(raw));
        if text != base {
            self.count += 1;
        }
        text
    }

    /// Where a secret read across the text nodes of the editor `editor`
    /// lies, by node: the ranges of each node's text that the editor's text,
    /// read whole as a node's is ([`Redactor::text_in`]), masks. Not counted.
    fn editor_masks(&mut self, page: &ReplayPage, editor: u64) -> HashMap<u64, Vec<Range<usize>>> {
        let mut masks: HashMap<u64, Vec<Range<usize>>> = HashMap::new();
        let Some((joined, spans)) = page.edits.join(editor, |id| page.held_text(id).is_some()) else {
            return masks;
        };
        if spans.len() < 2 {
            return masks;
        }
        let before = self.count;
        let prefixed = self.mask_token_prefixes(&joined);
        let out = self
            .redact_text_changed(&prefixed, TextKind::Free)
            .unwrap_or(prefixed);
        self.count = before;
        // A pass that does more than put masks in (JSON read and written
        // again) cannot be placed: the token prefixes still can.
        let ranges = masked_ranges(&joined, &out)
            .unwrap_or_else(|| TOKEN_PREFIX.find_iter(&joined).map(|m| m.range()).collect());
        for range in ranges.into_iter().filter(|range| !range.is_empty()) {
            // The spans are in order: the first that ends past the start.
            let first = spans.partition_point(|(_, span)| span.end <= range.start);
            for (id, span) in &spans[first..] {
                if span.start >= range.end {
                    break;
                }
                let start = range.start.max(span.start) - span.start;
                let end = range.end.min(span.end) - span.start;
                if start < end {
                    masks.entry(*id).or_default().push(start..end);
                }
            }
        }
        masks
    }

    /// Masks, in the snapshot `node` of `page` read just now, what a secret
    /// read across the text nodes of each editor touches.
    pub(super) fn mask_snapshot_editors(&mut self, page: &ReplayPage, node: &mut Value) {
        let mut patches: HashMap<u64, String> = HashMap::new();
        for editor in page.outer_editors() {
            for (id, extra) in self.editor_masks(page, editor) {
                let (Some(tag), Some(raw)) = (page.held_text(id), page.edits.texts.get(&id)) else {
                    continue;
                };
                let before = self.count;
                let base = self.text_in(tag, false, true, true, raw.clone());
                self.count = before;
                let text = self.masked_more(raw, base.clone(), extra);
                if text != base {
                    patches.insert(id, text);
                }
            }
        }
        if patches.is_empty() {
            return;
        }
        let mut stack = vec![node];
        while let Some(node) = stack.pop() {
            let Value::Object(node) = node else { continue };
            if let Some(id) = node.get("id").and_then(Value::as_u64)
                && let Some(text) = patches.remove(&id)
            {
                node.insert("textContent".into(), text.into());
            }
            if let Some(Value::Array(children)) = node.get_mut("childNodes") {
                stack.extend(children.iter_mut());
            }
        }
    }
}

/// A time as rrweb writes it: a whole number of milliseconds if it is one.
fn time(at: f64) -> Value {
    if at.fract() == 0.0 && (0.0..=u64::MAX as f64).contains(&at) {
        Value::from(at as u64)
    } else {
        serde_json::Number::from_f64(at).map_or(Value::Null, Value::Number)
    }
}
