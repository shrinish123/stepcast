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
//! once the text node did not change for [`SETTLE_MS`], at the next point
//! of a [`BUCKET_MS`] grid (or, a node the page keeps changing, up to its
//! last space [`MAX_HOLD_MS`] after it first did), once the editor lost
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
//! so a change to an editor costs the same whatever its size. A node sent
//! again keeps the masks it was sent with while its text is the same.

use super::{Node, ReplayPage, TOKEN_PREFIX, Tag};
use crate::redact::text::{masked_ranges, with_masks};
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

/// Nodes settle on a grid of this many milliseconds, each at the first
/// point of it past its own time, never before: nodes added one after
/// another (text streamed in) settle together, read once.
const BUCKET_MS: f64 = 500.0;

/// The text read around the nodes that settle, on their line, each way, in
/// bytes: a token split across a highlighter's nodes is read whole.
const CONTEXT: usize = 2 << 10;

/// The most text nodes with text read past the last one settling, each
/// way, whatever their length: a line streamed in a character a node costs
/// no more. Empty ones do not count, nor do they use the context up.
const CONTEXT_NODES: usize = 256;

/// How far up or down the tree a step of reading the text in order goes: a
/// line's text is not this deep, and a malformed event that makes the nodes
/// a loop costs no more than this.
const MAX_STEP: usize = 256;

/// The most nodes passed over each way to find that text: elements with no
/// text in them (and a malformed loop) end the reading.
const MAX_VISITS: usize = 1 << 12;

/// The most nodes passed over by all the reading one settle does: past it,
/// what is left settles read on its own, as text outside editors is.
const MAX_SETTLE_VISITS: usize = 1 << 16;

/// The most text of one editor read whole, in a snapshot. Past it, its
/// nodes are redacted on their own, as nodes outside editors are.
const MAX_JOINED: usize = 1 << 20;

/// The most elements a document makes editors by changing their attributes
/// whose nodes are put in order then: each costs a pass over the page's
/// nodes. Past it, an element made an editor holds its text per node.
const MAX_ADOPTED: u32 = 64;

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
    /// For each line with nodes held, when the last of them settles (or
    /// later, for one that went since): the others on it wait for that.
    busy: ById<f64>,
    /// The nodes due that wait for the last one held on their line, by
    /// line: waiting as a group, they cost nothing while the line is typed.
    parked: ById<Parked>,
    /// The line each waiting node waits with, and when it first changed.
    parked_at: ById<(u64, f64)>,
    /// For a node whose text was sent with masks a secret read across nodes
    /// put in (its cuts), those cuts, while its text stays the same: a node
    /// sent again keeps them, whatever the text read around it then.
    sent_cuts: ById<Vec<Cut>>,
    /// What was held when the page was lost track of (a lost batch), read
    /// then, to go out with the next settled text.
    lost: Vec<Settling>,
    /// How many elements made editors by an attribute change were put in
    /// order ([`ReplayPage::adopt_editor`]).
    adopted: u32,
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
    /// When it last changed.
    last: f64,
    /// It settles at [`MAX_HOLD_MS`], still changing: its last word stays held.
    capped: bool,
    /// Its line: the element around it that breaks a line, or the editor.
    line: u64,
}

/// The nodes of a line that wait for its last node held.
#[derive(Debug)]
struct Parked {
    editor: u64,
    /// When they are looked at again: when the line was to be done.
    due: f64,
    /// When the first of them was first changed, plus [`MAX_HOLD_MS`]:
    /// they settle then, the line done or not.
    cap: f64,
    nodes: Vec<(u64, Hold)>,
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
    /// Of those held too long, where the word still being typed starts: it
    /// stays held.
    partial: HashMap<u64, usize>,
    /// Nodes read with them that are still held: what they show stays stars
    /// until they settle themselves, and read these again then.
    held: HashSet<u64>,
}

/// Text of an editor read in a piece: its text nodes joined in order, and
/// where each lies in it.
#[derive(Debug)]
struct Chunk {
    joined: String,
    spans: Vec<(u64, Tag, Range<usize>)>,
}

impl Edits {
    /// How many lines are known to be typed into, held or done.
    #[cfg(test)]
    pub(super) fn busy_len(&self) -> usize {
        self.busy.len()
    }

    /// Notes the element `id`, in an editor, called `tag_name`.
    pub(super) fn note_element(&mut self, id: u64, tag_name: &str) {
        if is_block(tag_name) {
            self.blocks.insert(id);
        }
    }

    /// Whether the text node `id` changed and is held, not settled yet.
    pub(super) fn holds(&self, id: u64) -> bool {
        self.pending.contains_key(&id) || self.parked_at.contains_key(&id)
    }

    /// Notes the text of the text node `id`, in an editor.
    pub(super) fn note_text(&mut self, id: u64, text: &str) {
        if self.texts.get(&id).is_none_or(|old| old != text) {
            self.sent_cuts.remove(&id);
            self.texts.insert(id, text.to_string());
        }
    }

    /// Notes `id` as the last child of `parent`, which is in an editor.
    pub(super) fn note_child(&mut self, parent: u64, id: u64) {
        self.link(parent, id, Place::End);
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
            // One waiting with its line is skipped when the line settles.
            self.parked_at.remove(&node);
            self.sent_cuts.remove(&node);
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
        let was_empty = self.pending.is_empty() && self.parked.is_empty();
        if was_empty {
            self.busy.clear();
        }
        let line = self.line_of(node, editor);
        // A node changed while it waited goes on from when it first changed.
        let first = self.parked_at.remove(&node).map_or(now, |(_, first)| first);
        let hold = self.pending.entry(node).or_insert(Hold {
            editor,
            due: f64::NEG_INFINITY,
            first,
            last: now,
            capped: false,
            line,
        });
        hold.line = line;
        let old = hold.due;
        let rest = on_grid(now + SETTLE_MS);
        hold.editor = editor;
        hold.last = now;
        hold.capped = hold.first + MAX_HOLD_MS < rest;
        hold.due = if hold.capped {
            hold.first + MAX_HOLD_MS
        } else {
            rest
        };
        let due = hold.due;
        let busy = self.busy.entry(line).or_insert(due);
        *busy = busy.max(due);
        if was_empty {
            self.next_due = due;
        } else if old == self.next_due && due > old {
            // The first due was put off: the next is another's, maybe.
            self.next_due = self.first_due();
        } else {
            self.next_due = self.next_due.min(due);
        }
    }

    /// When the first node held settles, or a line's waiting nodes are
    /// looked at again.
    fn first_due(&self) -> f64 {
        self.pending
            .values()
            .map(|hold| hold.due)
            .chain(self.parked.values().map(|parked| parked.due))
            .fold(f64::INFINITY, f64::min)
    }

    /// The editor `editor` lost focus at `now`: its text settles then.
    pub(super) fn blur(&mut self, editor: u64, now: f64) {
        for hold in self.pending.values_mut().filter(|hold| hold.editor == editor) {
            hold.due = hold.due.min(now);
            hold.capped = false;
            self.next_due = self.next_due.min(hold.due);
            // Its line is done with too.
            if let Some(busy) = self.busy.get_mut(&hold.line) {
                *busy = busy.min(now);
            }
        }
        for parked in self.parked.values_mut().filter(|parked| parked.editor == editor) {
            parked.due = parked.due.min(now);
            parked.cap = parked.cap.min(now);
            self.next_due = self.next_due.min(parked.due);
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
        self.parked_at.retain(|&id, _| keep(id));
        for parked in self.parked.values_mut() {
            parked.nodes.retain(|&(id, _)| keep(id));
        }
        self.parked.retain(|_, parked| !parked.nodes.is_empty());
        self.sent_cuts.retain(|&id, _| keep(id));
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
        for _ in 0..MAX_STEP {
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
        for _ in 0..MAX_STEP {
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
        for _ in 0..MAX_STEP {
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

/// Where a node goes among its parent's children.
#[derive(Debug, Clone, Copy)]
enum Place {
    After(u64),
    Before(u64),
    End,
}

/// The first point of the [`BUCKET_MS`] grid at or past `at`.
fn on_grid(at: f64) -> f64 {
    (at / BUCKET_MS).ceil() * BUCKET_MS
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

/// What one settle has found out while reading, and how much more it may read.
struct Reader {
    /// Whether each node passed is masked ([`ReplayPage::masked`]).
    masked: ById<bool>,
    /// Nodes it may still pass over.
    visits: usize,
}

impl Default for Reader {
    fn default() -> Self {
        Self {
            masked: ById::default(),
            visits: MAX_SETTLE_VISITS,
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

/// Where the text a node held too long keeps holding starts: its last word,
/// and the runs of digits and dashes before it, which may be the groups of
/// a card number still being typed.
fn held_from(text: &str) -> usize {
    let word_start = |end: usize| {
        text[..end]
            .rfind(char::is_whitespace)
            .map_or(0, |k| k + text[k..].chars().next().map_or(1, char::len_utf8))
    };
    let mut at = word_start(text.len());
    loop {
        let before = text[..at].trim_end();
        if before.is_empty() {
            return 0;
        }
        let start = word_start(before.len());
        let word = &before[start..];
        if word.is_empty() || !word.chars().all(|c| c.is_ascii_digit() || c == '-') {
            return at;
        }
        at = start;
    }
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

    /// Puts in order what is already in the element `editor`, which a
    /// change to its attributes made an editor, so text added among it later
    /// is read in context. rrweb numbers the nodes of a snapshot in document
    /// order, so the order of their ids is the page's. The tags of the
    /// elements in it are not known, so each counts as a line of its own:
    /// their text, shown as page text before, is not joined. Up to
    /// [`MAX_ADOPTED`] per document, and [`MAX_SETTLE_VISITS`] nodes each.
    pub(super) fn adopt_editor(&mut self, editor: u64) {
        if self.edits.adopted >= MAX_ADOPTED {
            return;
        }
        self.edits.adopted += 1;
        let mut children: ById<Vec<u64>> = ById::default();
        for (&id, placed) in &self.nodes {
            if let Some(parent) = placed.parent {
                children.entry(parent).or_default().push(id);
            }
        }
        let mut stack = vec![(editor, 0usize)];
        let mut visits = 0;
        // Each parent's children are taken once: a loop ends there.
        while let Some((parent, depth)) = stack.pop() {
            let Some(mut kids) = children.remove(&parent) else {
                continue;
            };
            kids.sort_unstable();
            for kid in kids {
                visits += 1;
                if visits > MAX_SETTLE_VISITS {
                    return;
                }
                self.edits.note_child(parent, kid);
                if matches!(
                    self.nodes.get(&kid).map(|placed| placed.node),
                    Some(Node::Element(_))
                ) {
                    self.edits.blocks.insert(kid);
                }
                if depth + 1 < super::MAX_DEPTH {
                    stack.push((kid, depth + 1));
                }
            }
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
        if (self.edits.pending.is_empty() && self.edits.parked.is_empty()) || until < self.edits.next_due {
            return None;
        }
        // A line done by now, with nothing on it held or waiting, is
        // forgotten: not known, a line counts as done.
        let edits = &mut self.edits;
        let live: IdSet = edits
            .pending
            .values()
            .map(|hold| hold.line)
            .chain(edits.parked.keys().copied())
            .collect();
        edits
            .busy
            .retain(|line, &mut done| done > until || live.contains(line));
        let mut due: Vec<(u64, Hold)> = self
            .edits
            .pending
            .iter()
            .filter(|(_, hold)| hold.due <= until)
            .map(|(&id, &hold)| (id, hold))
            .collect();
        for (id, _) in &due {
            self.edits.pending.remove(id);
        }
        // The lines whose waiting nodes are due: they settle now if the
        // line is done, or once they have waited as long as any node may.
        let lines: Vec<u64> = self
            .edits
            .parked
            .iter()
            .filter(|(_, parked)| parked.due <= until)
            .map(|(&line, _)| line)
            .collect();
        let mut released = HashSet::new();
        for line in lines {
            let busy = self.edits.busy.get(&line).copied().unwrap_or(f64::NEG_INFINITY);
            let parked = self.edits.parked.get_mut(&line).expect("a line found just now");
            if until.is_finite() && busy > until && parked.cap > until {
                parked.due = busy.min(parked.cap);
                continue;
            }
            let parked = self.edits.parked.remove(&line).expect("a line found just now");
            for (id, hold) in parked.nodes {
                // One changed again since is held on its own; one removed is gone.
                if self.edits.parked_at.get(&id).map(|(line, _)| *line) != Some(line) {
                    continue;
                }
                self.edits.parked_at.remove(&id);
                if !self.edits.texts.contains_key(&id) || self.edits.pending.contains_key(&id) {
                    continue;
                }
                // Whole nodes, done with: what is still being typed on the
                // line is in a node held on its own.
                released.insert(id);
                due.push((
                    id,
                    Hold {
                        due: parked.due,
                        capped: false,
                        ..hold
                    },
                ));
            }
        }
        // A line settles as a whole: while a node on it is still being typed
        // into (a character a node, as some editors write), the others wait
        // for it, up to their own cap, as one node's text waits for its next
        // keystroke. A line elsewhere (a word counter) holds nothing back.
        if until.is_finite() {
            let edits = &mut self.edits;
            due.retain(|&(id, hold)| {
                let busy = edits.busy.get(&hold.line).copied().unwrap_or(f64::NEG_INFINITY);
                let cap = hold.first + MAX_HOLD_MS;
                if hold.capped || busy <= until || cap <= until || released.contains(&id) {
                    return true;
                }
                let parked = edits.parked.entry(hold.line).or_insert(Parked {
                    editor: hold.editor,
                    due: busy,
                    cap,
                    nodes: Vec::new(),
                });
                parked.cap = parked.cap.min(cap);
                parked.due = busy.min(parked.cap);
                parked.nodes.push((id, hold));
                edits.parked_at.insert(id, (hold.line, hold.first));
                false
            });
        }
        if due.is_empty() {
            self.edits.next_due = self.edits.first_due();
            return None;
        }
        // In a set order, so the event is the same whatever the map's.
        due.sort_unstable_by_key(|(id, _)| *id);
        due.dedup_by_key(|(id, _)| *id);
        // A node held too long that is still being typed into shows up to
        // its last space: the word after it stays held, as when typed.
        let mut partial = HashMap::new();
        for &(id, hold) in &due {
            if !hold.capped || !until.is_finite() {
                continue;
            }
            let at = self.edits.texts.get(&id).map_or(0, |text| held_from(text));
            let text_len = self.edits.texts.get(&id).map_or(0, String::len);
            if at < text_len {
                let rest = on_grid(hold.last + SETTLE_MS);
                let cap = hold.due + MAX_HOLD_MS;
                self.edits.pending.insert(
                    id,
                    Hold {
                        first: hold.due,
                        due: rest.min(cap),
                        capped: cap < rest,
                        ..hold
                    },
                );
                partial.insert(id, at);
            }
        }
        self.edits.next_due = self.edits.first_due();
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
            partial,
            ..Settling::default()
        };
        let mut read: HashSet<u64> = HashSet::new();
        let mut reader = Reader::default();
        for (id, hold) in due {
            if read.contains(&id) {
                continue;
            }
            let Some(text) = self.edits.texts.get(&id) else {
                continue;
            };
            if self.held_memo(id, &mut reader).is_none() {
                settling.masked.push((id, text.clone()));
                continue;
            }
            let chunk = self.read_around(id, hold.editor, &settling.changed, &read, &mut reader);
            read.extend(chunk.spans.iter().map(|(id, ..)| *id));
            settling.chunks.push(chunk);
        }
        settling.held = read
            .into_iter()
            .filter(|id| {
                !settling.changed.contains(id)
                    && (self.edits.pending.contains_key(id) || self.edits.parked_at.contains_key(id))
            })
            .collect();
        Some(settling)
    }

    /// The editor text of the text node `id`: what its element is, if its
    /// text is held (see [`is_held`]). What is found of the nodes above is
    /// noted in `reader`, so a settle walks each chain of parents once,
    /// whatever loops a malformed event made of them.
    fn held_memo(&self, id: u64, reader: &mut Reader) -> Option<Tag> {
        match self.nodes.get(&id)?.node {
            Node::Text(tag) if is_held(tag, self.masked_memo(id, reader)) => Some(tag),
            _ => None,
        }
    }

    /// [`ReplayPage::masked`], noting the answer for each node on the way up.
    fn masked_memo(&self, id: u64, reader: &mut Reader) -> bool {
        let mut chain = Vec::new();
        let mut at = id;
        let masked = loop {
            if let Some(&known) = reader.masked.get(&at) {
                break known;
            }
            if chain.len() >= super::MAX_DEPTH || self.marked.contains(&at) {
                break true;
            }
            let Some(placed) = self.nodes.get(&at) else {
                break true;
            };
            chain.push(at);
            match placed.parent {
                Some(parent) => at = parent,
                None => break false,
            }
        };
        for node in chain {
            reader.masked.insert(node, masked);
        }
        masked
    }

    /// The text of the editor `root` around its text node `id`, on its line
    /// (in the element that breaks it, see [`is_block`]): [`CONTEXT`] bytes
    /// or [`CONTEXT_NODES`] nodes with text, whichever comes first, each way
    /// past the last node of `changed` met that is not `read` already. Words
    /// on two lines are not one word, and the line is all that is read, so
    /// a change costs the same in a long document. Every node passed over
    /// uses up `reader`'s budget.
    fn read_around(
        &self,
        id: u64,
        root: u64,
        changed: &HashSet<u64>,
        read: &HashSet<u64>,
        reader: &mut Reader,
    ) -> Chunk {
        let extends = |node: u64| changed.contains(&node) && !read.contains(&node);
        let edits = &self.edits;
        // A malformed event can make the nodes a loop: each is read once.
        let mut seen = IdSet::default();
        seen.insert(id);
        let line = edits.line_of(id, root);
        let tag = self.held_memo(id, reader).unwrap_or(Tag::Other);
        let mut back = Vec::new();
        let mut on = Vec::new();
        // Back from the node, then on from it.
        for forward in [false, true] {
            let (mut left, mut nodes_left, mut at) = (CONTEXT, CONTEXT_NODES, id);
            for _ in 0..MAX_VISITS {
                if reader.visits == 0 {
                    break;
                }
                reader.visits -= 1;
                let next = if forward {
                    edits.after(at, root)
                } else {
                    edits.before(at, root)
                };
                let Some(node) = next else { break };
                if !seen.insert(node) {
                    break;
                }
                at = node;
                let Some(text) = edits.texts.get(&node).filter(|text| !text.is_empty()) else {
                    continue;
                };
                if edits.line_of(node, root) != line {
                    break;
                }
                if let Some(tag) = self.held_memo(node, reader) {
                    if forward { &mut on } else { &mut back }.push((node, tag, text));
                }
                (left, nodes_left) = if extends(node) {
                    (CONTEXT, CONTEXT_NODES)
                } else {
                    (left.saturating_sub(text.len()), nodes_left - 1)
                };
                if left == 0 || nodes_left == 0 {
                    break;
                }
            }
        }
        let mut joining = Joining::default();
        for (node, tag, text) in back.into_iter().rev() {
            joining.push(node, tag, text, line);
        }
        joining.push(id, tag, &edits.texts[&id], line);
        for (node, tag, text) in on {
            joining.push(node, tag, text, line);
        }
        joining.chunk()
    }

    /// The whole text of the editor `root`; `None` past [`MAX_JOINED`].
    fn read_whole(&self, root: u64) -> Option<Chunk> {
        let edits = &self.edits;
        let mut joining = Joining::default();
        let mut at = root;
        let mut seen = IdSet::default();
        let mut reader = Reader::default();
        for _ in 0..edits.links.len() + 1 {
            let Some(node) = edits.after(at, root) else { break };
            if !seen.insert(node) {
                break;
            }
            at = node;
            let Some(text) = edits.texts.get(&node) else {
                continue;
            };
            if let Some(tag) = self.held_memo(node, &mut reader) {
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
        let held = !page.edits.pending.is_empty() || !page.edits.parked.is_empty();
        if page.edits.lost.is_empty() && (!held || !page.has_snapshot) {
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
                for (id, text) in r.settled_texts(settling, &mut page.edits.sent_cuts) {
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
    /// with them that a secret read across nodes now touches. `sent_cuts`
    /// holds, and gets, the cuts each node was last sent with.
    fn settled_texts(&mut self, settling: Settling, sent_cuts: &mut ById<Vec<Cut>>) -> Vec<(u64, String)> {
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
                if !settling.changed.contains(id) && !cuts.contains_key(id) {
                    continue;
                }
                let node = nodes
                    .entry(*id)
                    .or_insert_with(|| (*tag, &chunk.joined[span.clone()], Vec::new()));
                node.2.extend(cuts.remove(id).unwrap_or_default());
            }
        }
        let mut nodes: Vec<_> = nodes.into_iter().collect();
        nodes.sort_unstable_by_key(|(id, _)| *id);
        for (id, (tag, raw, mut extra)) in nodes {
            if settling.changed.contains(&id) {
                // Changed, or put back: the cuts it had went with its text,
                // but for one held part way, whose text is the same.
                let Some(&held_from) = settling.partial.get(&id) else {
                    let base = self.text_in(tag, false, true, true, raw.to_string());
                    remember(sent_cuts, id, &extra);
                    out.push((id, self.masked_more(raw, base, extra)));
                    continue;
                };
                let shown = &raw[..held_from];
                extra.extend(sent_cuts.get(&id).cloned().unwrap_or_default());
                let extra: Vec<Cut> = extra
                    .into_iter()
                    .filter(|(range, _)| range.start < held_from)
                    .map(|(range, started)| (range.start..range.end.min(held_from), started))
                    .collect();
                let base = self.text_in(tag, false, true, true, shown.to_string());
                let text = self.masked_more(shown, base, extra);
                out.push((id, text + &held(&raw[held_from..])));
            } else if !extra.is_empty() && !settling.held.contains(&id) {
                // Shown already: sent again only if a secret read across
                // nodes masks more of it, with the masks it was sent with
                // kept, whatever the text read around it now. One still held
                // shows stars, and is read with these when it settles.
                let before = self.count;
                let base = self.text_in(tag, false, true, true, raw.to_string());
                let old = sent_cuts.get(&id).cloned().unwrap_or_default();
                let was = self.masked_more(raw, base.clone(), old.clone());
                extra.extend(old);
                let text = self.masked_more(raw, base, extra.clone());
                self.count = before;
                if text != was {
                    self.count += 1;
                    remember(sent_cuts, id, &extra);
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
        // Read as a node's text is ([`Redactor::editor_text_pass`]), and
        // placed back in the nodes. A pass that does more than put masks in
        // (JSON read and written again) cannot be placed: the token
        // prefixes still can.
        // Only finding out, not remembering: a value it remembered would mask
        // the node's own text pass from then on, so a node sent before with
        // the value in clear would look sent masked, and never be sent again.
        let (before, dry_run) = (self.count, self.dry_run);
        self.dry_run = true;
        let out = self.editor_text_pass(joined);
        let prefixes = || TOKEN_PREFIX.find_iter(joined).map(|m| m.range());
        // JSON read and written again cannot be placed: the other passes,
        // which only put masks in, can (a key and its value split across
        // spans, `{"password": ` and `"hunter2"}`), and so can the prefixes.
        let ranges = masked_ranges(joined, &out).unwrap_or_else(|| {
            let plain = self
                .redact_text_changed_not_json(joined, crate::redact::text::TextKind::Free)
                .unwrap_or_else(|| joined.clone());
            let mut ranges = masked_ranges(joined, &plain).unwrap_or_default();
            ranges.extend(prefixes());
            ranges
        });
        (self.count, self.dry_run) = (before, dry_run);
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
    pub(super) fn mask_snapshot_editors(&mut self, page: &mut ReplayPage, node: &mut Value) {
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
                remember(&mut page.edits.sent_cuts, *id, &extra);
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

/// Notes the cuts `extra` the node `id` was sent with (none: forgets them).
fn remember(sent_cuts: &mut ById<Vec<Cut>>, id: u64, extra: &[Cut]) {
    if extra.is_empty() {
        sent_cuts.remove(&id);
    } else {
        sent_cuts.insert(id, extra.to_vec());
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
