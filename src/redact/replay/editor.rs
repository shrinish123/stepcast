//! Text typed into rich text editors (`contenteditable`), held until it
//! settles (issues #41, #51).
//!
//! rrweb records an editor's text at each keystroke, as a text change or,
//! in editors that render again as they go (syntax highlighters), as text
//! nodes added. A token being typed shows its first letters before the text
//! pass can tell it is one, and a token or secret whose shape the text pass
//! knows only in full (`whsec_…`, `ya29.…`) or not at all would show each of
//! its prefixes. So text a mutation puts in an editor goes out as stars,
//! keeping its length and spaces, and its text as it settled goes out later,
//! redacted, in a mutation of its own ([`Redactor::settle_replay_edits`]):
//! once the text node did not change for [`SETTLE_MS`] (or, a node the page
//! keeps changing, [`MAX_HOLD_MS`] after it first did), once the editor lost
//! focus (rrweb's blur), or when the page, the session or the page's track
//! (a lost batch) ends. What the replay shows of an editor is then what the
//! text pass shows of its text at rest, never a state of it halfway through
//! a word. Each node waits for itself only: a word counter or a cursor that
//! another node of the editor keeps changing holds back nothing else.
//!
//! Waiting was chosen over judging each keystroke: a keystroke cannot tell a
//! word being typed from one typed, and any rule that can (a list of
//! prefixes) misses the tokens it does not list and every secret of no known
//! shape. Waiting costs the replay only the sight of typing as it happens.
//!
//! Settled text is also read in context: the text nodes of its line around
//! it, joined in document order, so a token a highlighter split across
//! nodes (`<span>sk-proj</span><span>Qw7…</span>`) is found, and every node
//! it touches is masked where it lies, once for the whole secret. The
//! snapshot's editors are read whole, a line break between blocks. The
//! order is kept for the nodes inside editors only, as linked siblings, from
//! the snapshot and from the `previousId` and `nextId` of each node added,
//! so a change to an editor costs the same whatever its size.

use super::{Node, ReplayPage, TOKEN_PREFIX, Tag};
use crate::redact::text::{TextKind, masked_ranges, with_masks};
use crate::redact::{MASK, Redactor};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::Range;

/// How long a text node of an editor stays unchanged before its text counts
/// as settled, in the page's milliseconds: longer than a pause between
/// keystrokes.
pub(super) const SETTLE_MS: f64 = 2000.0;

/// The longest a text node the page keeps changing is held, from its first
/// change not yet settled: longer than anyone takes to type a token by hand
/// (a 40-character key at 3 a second is 13 s), so a node that never rests
/// (a live counter, a collaborator typing) still shows.
pub(super) const MAX_HOLD_MS: f64 = 30_000.0;

/// The text read around a node that settles, on its line, each way, in
/// bytes: a line of a highlighter split into many nodes is read whole.
const CONTEXT: usize = 8 << 10;

/// The most nodes passed over each way to find that text: elements with no
/// text in them (and a malformed loop) end the reading.
const MAX_VISITS: usize = 1 << 14;

/// The most text of one editor read whole, in a snapshot. Past it, its
/// nodes are redacted on their own, as nodes outside editors are.
const MAX_JOINED: usize = 1 << 20;

/// A map by node id. rrweb numbers the nodes itself, from 1 up, so the ids
/// need no hash that resists chosen keys: a multiply spreads them, at a
/// fraction of the default's cost, which these maps pay for every node an
/// editor's changes add or remove.
type ById<V> = HashMap<u64, V, BuildHasherDefault<IdHasher>>;
type IdSet = HashSet<u64, BuildHasherDefault<IdHasher>>;

/// The hasher of [`ById`]: Fibonacci hashing of the id.
#[derive(Default)]
struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(8) ^ u64::from(b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }

    fn write_u64(&mut self, id: u64) {
        self.0 = (self.0 ^ id).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

/// rrweb's `MouseInteractions.Blur`.
pub(super) const BLUR: u64 = 6;

/// What is known of the editors' text: each text node's text as the page
/// last set it, where the nodes in them are, and the text nodes changed and
/// not settled.
#[derive(Debug, Default)]
pub(super) struct Edits {
    /// The text of each text node inside an editor, unredacted.
    texts: ById<String>,
    /// Where each node inside an editor is (and the editors' children).
    links: ById<Link>,
    /// The elements inside editors that break a line (`<div>`, `<p>`,
    /// `<br>`): words on two lines are not one word.
    blocks: IdSet,
    /// The text nodes changed, which went out as stars, by id.
    pending: ById<Hold>,
    /// No node of `pending` settles before this.
    next_due: f64,
    /// What was held when the page was lost track of (a lost batch), read
    /// then, to go out with the next settled text.
    lost: Vec<Settling>,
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

/// A text node changed and not settled.
#[derive(Debug, Clone, Copy)]
struct Hold {
    /// The outermost editor it is in.
    editor: u64,
    /// When it settles, unless it changes again first.
    due: f64,
    /// When it first changed since it last settled.
    first: f64,
}

/// Text nodes settling, read out of the page: their text in context, and
/// the text of those no longer held (masked since).
#[derive(Debug, Default)]
pub(super) struct Settling {
    /// When they settled.
    at: f64,
    chunks: Vec<Chunk>,
    /// Text nodes changed that are masked now, with their text, as stars.
    masked: Vec<(u64, String)>,
    /// The text nodes changed.
    changed: HashSet<u64>,
}

/// Text of an editor read in a piece: its text nodes joined in order, and
/// where each lies in it.
#[derive(Debug)]
struct Chunk {
    joined: String,
    spans: Vec<(u64, Tag, Range<usize>)>,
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

    /// Notes `id` as the last child of `parent`, which is in an editor.
    pub(super) fn note_child(&mut self, parent: u64, id: u64) {
        self.unlink(id);
        self.link(parent, id, self.links.get(&parent).and_then(|p| p.last), None);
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

    /// Puts `id` (not among any children) in `parent`, between `previous`
    /// and `next`, siblings already there (`None`: an end).
    fn link(&mut self, parent: u64, id: u64, previous: Option<u64>, next: Option<u64>) {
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

    /// Whether `id` is among the children of `parent`.
    fn is_in(&self, id: u64, parent: u64) -> bool {
        self.links
            .get(&id)
            .is_some_and(|link| link.parent == Some(parent))
    }

    /// Puts the nodes a mutation added in editors where the page put them:
    /// after their `previousId`, or before their `nextId`, as rrweb's
    /// replayer does, once that sibling is in place; any left at the end.
    /// Each is `(parent, id, previous, next)`. Linear: an add waits on the
    /// sibling it names, and is placed when that one is.
    pub(super) fn order(&mut self, added: Vec<(u64, u64, Option<u64>, Option<u64>)>) {
        for &(_, id, ..) in &added {
            self.unlink(id);
        }
        let mut waiting: HashMap<u64, Vec<usize>> = HashMap::new();
        let mut placed = vec![false; added.len()];
        let mut ready: Vec<usize> = (0..added.len()).rev().collect();
        while let Some(k) = ready.pop() {
            let (parent, id, previous, next) = added[k];
            if placed[k] {
                continue;
            }
            let after = previous.filter(|&p| self.is_in(p, parent));
            let before = next.filter(|&n| self.is_in(n, parent));
            let at = match (after, before) {
                (Some(p), _) => Some((Some(p), self.links[&p].next)),
                (None, Some(n)) => Some((self.links[&n].previous, Some(n))),
                // Neither named: the end.
                _ if previous.is_none() && next.is_none() => {
                    Some((self.links.get(&parent).and_then(|p| p.last), None))
                }
                _ => None,
            };
            match at {
                Some((p, n)) => {
                    self.link(parent, id, p, n);
                    placed[k] = true;
                    if let Some(after) = waiting.remove(&id) {
                        ready.extend(after.into_iter().rev());
                    }
                }
                None => {
                    for anchor in previous.into_iter().chain(next) {
                        waiting.entry(anchor).or_default().push(k);
                    }
                }
            }
        }
        for (k, &(parent, id, ..)) in added.iter().enumerate() {
            if !placed[k] {
                self.note_child(parent, id);
            }
        }
    }

    /// Forgets the node `id`, removed from the page, and everything known
    /// inside it. A node moved is added again, with all inside it.
    pub(super) fn forget(&mut self, id: u64) {
        self.unlink(id);
        let mut stack = vec![id];
        while let Some(node) = stack.pop() {
            self.texts.remove(&node);
            self.blocks.remove(&node);
            self.pending.remove(&node);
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

    /// Notes that the text node `node` in the editor `editor` changed at
    /// `now`, and went out as stars: it settles [`SETTLE_MS`] later unless
    /// it changes again, and [`MAX_HOLD_MS`] after its first change at most.
    pub(super) fn touch(&mut self, editor: u64, node: u64, now: f64) {
        let was_empty = self.pending.is_empty();
        let hold = self.pending.entry(node).or_insert(Hold {
            editor,
            due: now,
            first: now,
        });
        hold.editor = editor;
        hold.due = (now + SETTLE_MS).min(hold.first + MAX_HOLD_MS);
        let due = hold.due;
        self.next_due = if was_empty { due } else { self.next_due.min(due) };
    }

    /// The editor `editor` lost focus at `now`: its text settles then.
    pub(super) fn blur(&mut self, editor: u64, now: f64) {
        for hold in self.pending.values_mut().filter(|hold| hold.editor == editor) {
            hold.due = hold.due.min(now);
            self.next_due = self.next_due.min(hold.due);
        }
    }

    /// Keeps only what is known of the nodes `keep` keeps.
    pub(super) fn retain(&mut self, keep: impl Fn(u64) -> bool) {
        let gone: Vec<u64> = self.links.keys().copied().filter(|&id| !keep(id)).collect();
        for id in &gone {
            self.unlink(*id);
        }
        for id in gone {
            self.links.remove(&id);
        }
        self.texts.retain(|&id, _| keep(id));
        self.blocks.retain(|&id| keep(id));
        self.pending.retain(|&id, _| keep(id));
    }

    /// Forgets the document's editors, keeping what was held when the page
    /// was lost track of.
    pub(super) fn start_over(&mut self) {
        let lost = self.take_lost();
        *self = Self {
            lost,
            ..Self::default()
        };
    }

    /// Forgets what was held when the page was lost track of: a new
    /// document replaces the one it was in.
    pub(super) fn drop_lost(&mut self) {
        self.lost.clear();
    }

    /// Takes what was held when the page was lost track of.
    fn take_lost(&mut self) -> Vec<Settling> {
        std::mem::take(&mut self.lost)
    }

    /// The node read after `node` in document order, inside `root`.
    fn after(&self, node: u64, root: u64) -> Option<u64> {
        if let Some(first) = self.links.get(&node).and_then(|link| link.first) {
            return Some(first);
        }
        let mut at = node;
        for _ in 0..super::MAX_DEPTH {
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

    /// The node read before `node` in document order, inside `root`.
    fn before(&self, node: u64, root: u64) -> Option<u64> {
        if node == root {
            return None;
        }
        let link = self.links.get(&node)?;
        let Some(mut at) = link.previous else {
            return link.parent;
        };
        // The last node inside the sibling before.
        for _ in 0..super::MAX_DEPTH {
            match self.links.get(&at).and_then(|link| link.last) {
                Some(last) => at = last,
                None => break,
            }
        }
        Some(at)
    }

    /// The nearest element around `node` that breaks a line, or `root`.
    fn line_of(&self, node: u64, root: u64) -> u64 {
        let mut at = node;
        for _ in 0..super::MAX_DEPTH {
            if at == root {
                return root;
            }
            match self.links.get(&at).and_then(|link| link.parent) {
                Some(parent) if self.blocks.contains(&parent) => return parent,
                Some(parent) => at = parent,
                None => return root,
            }
        }
        root
    }
}

/// Text nodes read in order, joined: a line break between two in different
/// blocks.
#[derive(Default)]
struct Joining {
    joined: String,
    spans: Vec<(u64, Tag, Range<usize>)>,
    line: Option<u64>,
}

impl Joining {
    fn push(&mut self, id: u64, tag: Tag, text: &str, line: u64) {
        if self.line.is_some_and(|last| last != line) {
            self.joined.push('\n');
        }
        self.line = Some(line);
        let start = self.joined.len();
        self.joined.push_str(text);
        self.spans.push((id, tag, start..self.joined.len()));
    }

    fn chunk(self) -> Chunk {
        Chunk {
            joined: self.joined,
            spans: self.spans,
        }
    }
}

/// Whether an element called `tag_name` starts a line of its own, as
/// `innerText` reads it.
fn is_block(tag_name: &str) -> bool {
    const BLOCKS: [&str; 28] = [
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
        "tr",
        "ul",
    ];
    BLOCKS.iter().any(|block| tag_name.eq_ignore_ascii_case(block))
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

    /// Keeps what is held for the next settled text, read now, before the
    /// page is lost track of: what follows a lost batch cannot be placed,
    /// but what was typed before it was.
    pub(super) fn keep_held(&mut self) {
        if let Some(settling) = self.settling(f64::INFINITY) {
            self.edits.lost.push(settling);
        }
    }

    /// Takes the text nodes settled by `until` out of what is held, read in
    /// context; `None` if none did.
    fn settling(&mut self, until: f64) -> Option<Settling> {
        if self.edits.pending.is_empty() || until < self.edits.next_due {
            return None;
        }
        let mut due: Vec<(u64, Hold)> = self
            .edits
            .pending
            .iter()
            .filter(|(_, hold)| hold.due <= until)
            .map(|(&id, &hold)| (id, hold))
            .collect();
        if due.is_empty() {
            return None;
        }
        // In a set order, so the event is the same whatever the map's.
        due.sort_unstable_by_key(|(id, _)| *id);
        for (id, _) in &due {
            self.edits.pending.remove(id);
        }
        self.edits.next_due = self
            .edits
            .pending
            .values()
            .map(|hold| hold.due)
            .fold(f64::INFINITY, f64::min);
        let mut settling = Settling {
            // At the end, a node due later settles with the last event.
            at: due
                .iter()
                .map(|(_, hold)| {
                    if until.is_finite() {
                        hold.due
                    } else {
                        hold.due.min(self.now)
                    }
                })
                .fold(f64::MIN, f64::max),
            changed: due.iter().map(|(id, _)| *id).collect(),
            ..Settling::default()
        };
        let mut read: HashSet<u64> = HashSet::new();
        for (id, hold) in due {
            if read.contains(&id) {
                continue;
            }
            let Some(text) = self.edits.texts.get(&id) else {
                continue;
            };
            if self.held_text(id).is_none() {
                settling.masked.push((id, text.clone()));
                continue;
            }
            let chunk = self.read_around(id, hold.editor, &settling.changed, &read);
            read.extend(chunk.spans.iter().map(|(id, ..)| *id));
            settling.chunks.push(chunk);
        }
        Some(settling)
    }

    /// The text of the editor `root` around its text node `id`, on its line
    /// (in the element that breaks it, see [`is_block`]): [`CONTEXT`] bytes
    /// each way past the last node of `changed` met that is not `read`
    /// already. Words on two lines are not one word, and the line is all
    /// that is read, so a change costs the same in a long document.
    fn read_around(&self, id: u64, root: u64, changed: &HashSet<u64>, read: &HashSet<u64>) -> Chunk {
        let extends = |node: u64| changed.contains(&node) && !read.contains(&node);
        let edits = &self.edits;
        // Back from the node, then on from it.
        let line = edits.line_of(id, root);
        let mut back = Vec::new();
        let (mut left, mut at) = (CONTEXT, id);
        for _ in 0..MAX_VISITS {
            let Some(node) = edits.before(at, root) else { break };
            at = node;
            if let (Some(text), Some(tag)) = (edits.texts.get(&node), self.held_text(node)) {
                if edits.line_of(node, root) != line {
                    break;
                }
                back.push((node, tag, text));
                left = if extends(node) {
                    CONTEXT
                } else {
                    left.saturating_sub(text.len())
                };
                if left == 0 {
                    break;
                }
            }
        }
        let mut joining = Joining::default();
        for (node, tag, text) in back.into_iter().rev() {
            joining.push(node, tag, text, line);
        }
        let tag = self.held_text(id).unwrap_or(Tag::Other);
        joining.push(id, tag, &edits.texts[&id], line);
        let (mut left, mut at) = (CONTEXT, id);
        for _ in 0..MAX_VISITS {
            let Some(node) = edits.after(at, root) else { break };
            at = node;
            if let (Some(text), Some(tag)) = (edits.texts.get(&node), self.held_text(node)) {
                if edits.line_of(node, root) != line {
                    break;
                }
                joining.push(node, tag, text, line);
                left = if extends(node) {
                    CONTEXT
                } else {
                    left.saturating_sub(text.len())
                };
                if left == 0 {
                    break;
                }
            }
        }
        joining.chunk()
    }

    /// The whole text of the editor `root`; `None` past [`MAX_JOINED`].
    fn read_whole(&self, root: u64) -> Option<Chunk> {
        let edits = &self.edits;
        let mut joining = Joining::default();
        let mut at = root;
        for _ in 0..edits.links.len() + 1 {
            let Some(node) = edits.after(at, root) else { break };
            at = node;
            if let (Some(text), Some(tag)) = (edits.texts.get(&node), self.held_text(node)) {
                if joining.joined.len() + text.len() > MAX_JOINED {
                    return None;
                }
                joining.push(node, tag, text, edits.line_of(node, root));
            }
        }
        Some(joining.chunk())
    }
}

/// Where a secret read across nodes lies in one of them: the range of its
/// text, and whether the secret started in a node before it.
type Cut = (Range<usize>, bool);

impl Redactor {
    /// The text of `page`'s editors that settled by `until` (the time of the
    /// event about to be read; `f64::INFINITY` when the page or the session
    /// ends), and what was held when the page was lost track of: a mutation
    /// that sets each text node changed to its text, redacted, and masks the
    /// nodes a secret read across them touches. `None` when none settled.
    /// Its time is when the last of them settled, or the time of the page's
    /// last event, if earlier.
    pub fn settle_replay_edits(&mut self, page: &mut ReplayPage, until: f64) -> Option<Value> {
        if page.edits.lost.is_empty() && (page.edits.pending.is_empty() || !page.has_snapshot) {
            return None;
        }
        self.guarded(|r| {
            let mut settled = page.edits.take_lost();
            if page.has_snapshot {
                settled.extend(page.settling(until));
            }
            let mut at = f64::MIN;
            let mut texts = Vec::new();
            for settling in settled {
                at = at.max(settling.at);
                for (id, text) in r.settled_texts(settling) {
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

    /// The settled text of the nodes changed, and of any other node read
    /// with them that a secret read across nodes now touches.
    fn settled_texts(&mut self, settling: Settling) -> Vec<(u64, String)> {
        let mut out: Vec<(u64, String)> = settling
            .masked
            .iter()
            .map(|(id, text)| (*id, held(text)))
            .collect();
        // A node read in two chunks is masked where either finds a secret.
        let mut nodes: HashMap<u64, (Tag, &str, Vec<Cut>)> = HashMap::new();
        for chunk in &settling.chunks {
            let mut cuts = self.cuts(chunk);
            for (id, tag, span) in &chunk.spans {
                let node = nodes
                    .entry(*id)
                    .or_insert_with(|| (*tag, &chunk.joined[span.clone()], Vec::new()));
                node.2.extend(cuts.remove(id).unwrap_or_default());
            }
        }
        let mut nodes: Vec<_> = nodes.into_iter().collect();
        nodes.sort_unstable_by_key(|(id, _)| *id);
        for (id, (tag, raw, extra)) in nodes {
            if settling.changed.contains(&id) {
                let base = self.text_in(tag, false, true, true, raw.to_string());
                out.push((id, self.masked_more(raw, base, extra)));
            } else if !extra.is_empty() {
                // Shown already: sent again only if a secret read across
                // nodes masks more of it.
                let before = self.count;
                let base = self.text_in(tag, false, true, true, raw.to_string());
                self.count = before;
                let text = self.masked_more(raw, base.clone(), extra);
                if text != base {
                    out.push((id, text));
                }
            }
        }
        out
    }

    /// `base` (the text pass of `raw`) with the cuts `extra` of `raw`
    /// masked too, counted as one redaction if that masks more; all stars if
    /// `base` cannot be read as `raw` with masks. A secret that started in a
    /// node before is masked there: here its part goes, not marked again.
    fn masked_more(&mut self, raw: &str, base: String, extra: Vec<Cut>) -> String {
        if extra.is_empty() {
            return base;
        }
        let goes_first = extra.iter().any(|(range, started)| *started && range.start == 0);
        let ranges = extra.into_iter().map(|(range, _)| range).collect();
        let mut text = with_masks(raw, &base, ranges).unwrap_or_else(|| held(raw));
        if goes_first && let Some(rest) = text.strip_prefix(MASK) {
            text = rest.to_string();
        }
        if text != base {
            self.count += 1;
        }
        text
    }

    /// Where a secret read across the text nodes of `chunk` lies, by node:
    /// the cuts of each node's text that the chunk's text, read as a node's
    /// is ([`Redactor::text_in`]), masks. Not counted.
    fn cuts(&mut self, chunk: &Chunk) -> HashMap<u64, Vec<Cut>> {
        let mut cuts: HashMap<u64, Vec<Cut>> = HashMap::new();
        let Chunk { joined, spans } = chunk;
        if spans.len() < 2 {
            return cuts;
        }
        let before = self.count;
        let prefixed = self.mask_token_prefixes(joined);
        let out = self
            .redact_text_changed(&prefixed, TextKind::Free)
            .unwrap_or(prefixed);
        self.count = before;
        // A pass that does more than put masks in (JSON read and written
        // again) cannot be placed: the token prefixes still can.
        let ranges = masked_ranges(joined, &out)
            .unwrap_or_else(|| TOKEN_PREFIX.find_iter(joined).map(|m| m.range()).collect());
        for range in ranges.into_iter().filter(|range| !range.is_empty()) {
            // The spans are in order: the first that ends past the start.
            let first = spans.partition_point(|(.., span)| span.end <= range.start);
            for (id, _, span) in &spans[first..] {
                if span.start >= range.end {
                    break;
                }
                let start = range.start.max(span.start) - span.start;
                let end = range.end.min(span.end) - span.start;
                if start < end {
                    cuts.entry(*id)
                        .or_default()
                        .push((start..end, range.start < span.start));
                }
            }
        }
        cuts
    }

    /// Masks, in the snapshot `node` of `page` read just now, what a secret
    /// read across the text nodes of each editor touches.
    pub(super) fn mask_snapshot_editors(&mut self, page: &ReplayPage, node: &mut Value) {
        let mut patches: HashMap<u64, String> = HashMap::new();
        for editor in page.outer_editors() {
            let Some(chunk) = page.read_whole(editor) else {
                continue;
            };
            let mut cuts = self.cuts(&chunk);
            for (id, tag, span) in &chunk.spans {
                let Some(extra) = cuts.remove(id) else { continue };
                let raw = &chunk.joined[span.clone()];
                let before = self.count;
                let base = self.text_in(*tag, false, true, true, raw.to_string());
                self.count = before;
                let text = self.masked_more(raw, base.clone(), extra);
                if text != base {
                    patches.insert(*id, text);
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The children of `parent`, in order.
    fn kids(edits: &Edits, parent: u64) -> Vec<u64> {
        let mut out = Vec::new();
        let mut kid = edits.links.get(&parent).and_then(|link| link.first);
        while let Some(id) = kid {
            out.push(id);
            kid = edits.links[&id].next;
        }
        // And the same, back from the last.
        let mut back = Vec::new();
        let mut kid = edits.links.get(&parent).and_then(|link| link.last);
        while let Some(id) = kid {
            back.push(id);
            kid = edits.links[&id].previous;
        }
        back.reverse();
        assert_eq!(out, back, "linked both ways");
        out
    }

    /// Adds `ids` to `parent` as a mutation lists them, each naming its next
    /// sibling (`None`: the last).
    fn added(edits: &mut Edits, parent: u64, adds: &[(u64, Option<u64>)]) {
        for &(id, _) in adds {
            edits.note_child(parent, id);
        }
        edits.order(adds.iter().map(|&(id, next)| (parent, id, None, next)).collect());
    }

    #[test]
    fn nodes_added_are_put_where_the_page_put_them_in_any_order() {
        let mut edits = Edits::default();
        for id in [1, 2, 3] {
            edits.note_child(10, id);
        }
        // rrweb's order: the last first, each before the one listed before it.
        added(&mut edits, 10, &[(7, Some(3)), (6, Some(7)), (5, Some(6))]);
        assert_eq!(kids(&edits, 10), [1, 2, 5, 6, 7, 3]);
        // The first first, each before one listed after it.
        added(&mut edits, 10, &[(11, Some(12)), (12, Some(13)), (13, Some(1))]);
        assert_eq!(kids(&edits, 10), [11, 12, 13, 1, 2, 5, 6, 7, 3]);
        // A node moved: taken out of its place, put in the new one.
        added(&mut edits, 10, &[(2, None)]);
        assert_eq!(kids(&edits, 10), [11, 12, 13, 1, 5, 6, 7, 3, 2]);
        // One naming a sibling that never comes goes at the end.
        added(&mut edits, 10, &[(20, Some(99))]);
        assert_eq!(kids(&edits, 10), [11, 12, 13, 1, 5, 6, 7, 3, 2, 20]);
        edits.forget(13);
        edits.forget(2);
        assert_eq!(kids(&edits, 10), [11, 12, 1, 5, 6, 7, 3, 20]);
    }

    #[test]
    fn many_nodes_added_first_first_are_placed_in_linear_time() {
        let n = 50_000u64;
        let mut edits = Edits::default();
        let adds: Vec<(u64, Option<u64>)> = (0..n)
            .map(|k| (100 + k, (k + 1 < n).then_some(101 + k)))
            .collect();
        let start = std::time::Instant::now();
        added(&mut edits, 10, &adds);
        let took = start.elapsed();
        assert_eq!(kids(&edits, 10), (100..100 + n).collect::<Vec<_>>());
        // Quadratically, this took minutes.
        let limit = std::time::Duration::from_secs(if cfg!(debug_assertions) { 6 } else { 1 });
        assert!(took < limit, "{took:?}");
    }
}
