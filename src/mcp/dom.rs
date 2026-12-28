//! The page's DOM at a moment of a session, for `get_dom_at`, rebuilt from
//! the session's replay (`replay.jsonl`). The host redacted every event
//! before it wrote the file, so what comes out is masked as the report's
//! replay is; nothing else the page sent is read.
//!
//! The replay holds rrweb events: a full snapshot of each document the tab
//! showed, then the changes to it (mutations, and what was typed into
//! fields). The DOM at a moment is the last full snapshot before it, with
//! the changes recorded after it, up to that moment, applied in the order
//! they were saved. A change to a node the page does not have is left out,
//! as rrweb's player leaves it out.
//!
//! The tree is walked without recursion: mutations can nest the page
//! deeper than the stack would allow.

use crate::host::files::open_regular;
use crate::host::replay::REPLAY_FILE;
use crate::json;
use crate::protocol::Millis;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader};
use std::path::Path;

/// rrweb's event types, and the incremental sources read here.
const FULL_SNAPSHOT: u64 = 2;
const INCREMENTAL_SNAPSHOT: u64 = 3;
const META: u64 = 4;
const MUTATION: u64 = 0;
const INPUT: u64 = 5;

/// rrweb-snapshot's node types.
const DOCUMENT_NODE: u64 = 0;
const DOCUMENT_TYPE_NODE: u64 = 1;
const ELEMENT_NODE: u64 = 2;
const TEXT_NODE: u64 = 3;
const CDATA_NODE: u64 = 4;
const COMMENT_NODE: u64 = 5;

/// Elements that have no end tag.
const VOID: [&str; 14] = [
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track",
    "wbr",
];

/// What the replay holds at a moment: the page as `D`.
#[derive(Debug)]
pub enum DomAt<D = Dom> {
    /// The session has no replay.
    NoReplay,
    /// The replay has no page by then: it starts at `first`, if it has one at all.
    NotYet {
        first: Option<Millis>,
    },
    Dom(D),
}

/// The page's DOM at a moment.
#[derive(Debug)]
pub struct Dom {
    /// The page as HTML.
    pub html: String,
    /// The page's address, as the replay saved it (redacted).
    pub url: Option<String>,
    /// When the full snapshot the DOM starts from was taken.
    pub snapshot_at: Millis,
    /// When the last change applied was made; the snapshot's time if none was.
    pub last_at: Millis,
    /// Changes applied after the snapshot.
    pub changes: usize,
}

/// What is read of an event before deciding whether to read it whole.
#[derive(Deserialize)]
struct Head {
    #[serde(rename = "type")]
    kind: Option<u64>,
    timestamp: Option<f64>,
    data: Option<DataHead>,
}

#[derive(Deserialize)]
struct DataHead {
    source: Option<u64>,
}

/// The DOM in the replay of the session in `dir` at `until` (milliseconds
/// since the Unix epoch, as rrweb times events). `styles` keeps the text of
/// stylesheets, which is left out otherwise.
pub fn dom_at(dir: &Path, until: Millis, styles: bool) -> io::Result<DomAt> {
    let file = match open_regular(&dir.join(REPLAY_FILE)) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(DomAt::NoReplay),
        Err(err) => return Err(err),
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut first = None;
    let mut href: Option<String> = None;
    let mut page: Option<(Tree, Dom)> = None;
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        let event = line.trim_ascii();
        // A line that does not parse is left out, as the report leaves it
        // out: the last one may have been cut off when the host stopped.
        let Ok(head) = json::from_slice::<Head>(event) else {
            continue;
        };
        let Some(at) = head.timestamp.filter(|t| t.is_finite()) else {
            continue;
        };
        let kind = head.kind.unwrap_or(u64::MAX);
        let source = head.data.and_then(|d| d.source);
        if kind == FULL_SNAPSHOT {
            first = Some(first.map_or(at, |f: Millis| f.min(at)));
        }
        // Batches are saved as they arrive, so a late one can follow an
        // event of a later time: each is placed by its own.
        if at > until {
            continue;
        }
        let wanted = match kind {
            META | FULL_SNAPSHOT => true,
            INCREMENTAL_SNAPSHOT => page.is_some() && matches!(source, Some(MUTATION | INPUT)),
            _ => false,
        };
        if !wanted {
            continue;
        }
        let Ok(event) = json::from_slice::<Value>(event) else {
            continue;
        };
        let data = &event["data"];
        match kind {
            META => href = data["href"].as_str().map(str::to_owned),
            FULL_SNAPSHOT => {
                let mut tree = Tree::default();
                if let Some(root) = tree.insert(&data["node"], None, None) {
                    tree.root = Some(root);
                    let dom = Dom {
                        html: String::new(),
                        url: href.clone(),
                        snapshot_at: at,
                        last_at: at,
                        changes: 0,
                    };
                    page = Some((tree, dom));
                }
            }
            _ => {
                if let Some((tree, dom)) = &mut page {
                    if source == Some(MUTATION) {
                        tree.mutate(data);
                    } else {
                        tree.input(data);
                    }
                    dom.changes += 1;
                    dom.last_at = dom.last_at.max(at);
                }
            }
        }
    }
    Ok(match page {
        Some((tree, mut dom)) => {
            dom.html = tree.html(styles);
            DomAt::Dom(dom)
        }
        None if first.is_none() && href.is_none() => DomAt::NoReplay,
        None => DomAt::NotYet { first },
    })
}

#[derive(Debug)]
enum Kind {
    Document,
    Doctype(String),
    Element {
        tag: String,
        attrs: Vec<(String, String)>,
    },
    Text(String),
    Cdata,
    Comment(String),
}

#[derive(Debug)]
struct Node {
    kind: Kind,
    parent: Option<i64>,
    children: Vec<i64>,
    /// It is in its parent's shadow root.
    shadow: bool,
}

#[derive(Debug, Default)]
struct Tree {
    nodes: HashMap<i64, Node>,
    root: Option<i64>,
    /// The id the next node made here (a textarea's typed text) takes:
    /// below any rrweb gives.
    next_own_id: i64,
}

/// One part of the HTML still to write.
enum Part {
    Open(i64),
    Close(i64),
    Text(String),
}

impl Tree {
    /// Adds the serialized node `value` and everything in it under
    /// `parent`, before its child `before` (at the end without one, or when
    /// `before` is not its child). Returns the node's id; `None`, adding
    /// nothing, when it is no node or its id is taken.
    fn insert(&mut self, value: &Value, parent: Option<i64>, before: Option<i64>) -> Option<i64> {
        let (id, _, _) = read_node(value)?;
        if self.nodes.contains_key(&id) {
            return None;
        }
        let mut stack = vec![(value, parent, true)];
        while let Some((value, parent, top)) = stack.pop() {
            let Some((id, kind, shadow)) = read_node(value) else {
                continue;
            };
            if self.nodes.contains_key(&id) {
                continue;
            }
            self.nodes.insert(
                id,
                Node {
                    kind,
                    parent,
                    children: Vec::new(),
                    shadow,
                },
            );
            if let Some(parent) = parent.and_then(|p| self.nodes.get_mut(&p)) {
                let at = before
                    .filter(|_| top)
                    .and_then(|b| parent.children.iter().position(|&c| c == b));
                match at {
                    Some(at) => parent.children.insert(at, id),
                    None => parent.children.push(id),
                }
            }
            // In reverse, so the children are taken, and appended, in order.
            if let Some(children) = value["childNodes"].as_array() {
                stack.extend(children.iter().rev().map(|child| (child, Some(id), false)));
            }
        }
        Some(id)
    }

    /// Takes node `id` and everything in it out of the tree.
    fn remove(&mut self, id: i64) {
        let Some(node) = self.nodes.get(&id) else {
            return;
        };
        if let Some(parent) = node.parent.and_then(|p| self.nodes.get_mut(&p)) {
            parent.children.retain(|&c| c != id);
        }
        let mut stack = vec![id];
        while let Some(id) = stack.pop() {
            if let Some(node) = self.nodes.remove(&id) {
                stack.extend(node.children);
            }
        }
        if self.root == Some(id) {
            self.root = None;
        }
    }

    /// Applies a mutation as rrweb's player does: removes, then adds, then
    /// text, then attributes.
    fn mutate(&mut self, data: &Value) {
        for removed in data["removes"].as_array().into_iter().flatten() {
            if let Some(id) = removed["id"].as_i64() {
                self.remove(id);
            }
        }
        // An add can name a parent or a next sibling added later in the same
        // mutation: it waits for them, and is left out if they never come.
        let mut pending: Vec<&Value> = data["adds"].as_array().into_iter().flatten().collect();
        loop {
            let before = pending.len();
            pending.retain(|add| {
                let Some(parent) = add["parentId"].as_i64() else {
                    return false;
                };
                let next = add["nextId"].as_i64();
                let ready =
                    self.nodes.contains_key(&parent) && next.is_none_or(|n| self.nodes.contains_key(&n));
                if ready {
                    self.insert(&add["node"], Some(parent), next);
                }
                !ready
            });
            if pending.is_empty() || pending.len() == before {
                break;
            }
        }
        for text in data["texts"].as_array().into_iter().flatten() {
            if let Some(Node {
                kind: Kind::Text(now),
                ..
            }) = text["id"].as_i64().and_then(|id| self.nodes.get_mut(&id))
            {
                *now = text["value"].as_str().unwrap_or_default().to_owned();
            }
        }
        for change in data["attributes"].as_array().into_iter().flatten() {
            let Some(Node {
                kind: Kind::Element { attrs, .. },
                ..
            }) = change["id"].as_i64().and_then(|id| self.nodes.get_mut(&id))
            else {
                continue;
            };
            for (name, value) in change["attributes"].as_object().into_iter().flatten() {
                match value {
                    Value::String(value) => set_attr(attrs, name, value.clone()),
                    Value::Object(diff) if name == "style" => {
                        let style = merge_style(get_attr(attrs, "style").unwrap_or_default(), diff);
                        set_attr(attrs, name, style);
                    }
                    _ => attrs.retain(|(n, _)| n != name),
                }
            }
        }
    }

    /// Applies what was typed into a field: its value, and whether a
    /// checkbox or radio button is checked.
    fn input(&mut self, data: &Value) {
        let Some(id) = data["id"].as_i64() else {
            return;
        };
        let text = data["text"].as_str();
        let Some(Node {
            kind: Kind::Element { tag, attrs },
            children,
            ..
        }) = self.nodes.get_mut(&id)
        else {
            return;
        };
        if tag != "textarea" {
            if let Some(text) = text {
                set_attr(attrs, "value", text.to_owned());
            }
            let checkable = matches!(get_attr(attrs, "type"), Some("checkbox" | "radio"));
            match data["isChecked"].as_bool() {
                Some(true) if checkable => set_attr(attrs, "checked", String::new()),
                Some(false) if checkable => attrs.retain(|(n, _)| n != "checked"),
                _ => {}
            }
            return;
        }
        // A textarea shows what was typed as its text.
        let Some(text) = text else {
            return;
        };
        self.next_own_id -= 1;
        let own_id = self.next_own_id;
        for child in std::mem::replace(children, vec![own_id]) {
            self.remove(child);
        }
        self.nodes.insert(
            own_id,
            Node {
                kind: Kind::Text(text.to_owned()),
                parent: Some(id),
                children: Vec::new(),
                shadow: false,
            },
        );
    }

    /// The tree as HTML. A shadow root's children go in a declarative
    /// `<template shadowrootmode="open">` before the host's own children.
    fn html(&self, styles: bool) -> String {
        let mut out = String::new();
        let mut parts: Vec<Part> = self.root.map(Part::Open).into_iter().collect();
        while let Some(part) = parts.pop() {
            let id = match part {
                Part::Text(text) => {
                    out.push_str(&text);
                    continue;
                }
                Part::Close(id) => {
                    if let Some(Node {
                        kind: Kind::Element { tag, .. },
                        ..
                    }) = self.nodes.get(&id)
                    {
                        let _ = write!(out, "</{tag}>");
                    }
                    continue;
                }
                Part::Open(id) => id,
            };
            let Some(node) = self.nodes.get(&id) else {
                continue;
            };
            match &node.kind {
                Kind::Document => {}
                Kind::Doctype(name) => {
                    let _ = write!(out, "<!DOCTYPE {}>", escape(name, false));
                }
                Kind::Text(text) => {
                    if styles || !self.in_style(node) {
                        out.push_str(&escape(text, false));
                    }
                }
                Kind::Cdata => out.push_str("<![CDATA[]]>"),
                Kind::Comment(text) => {
                    let _ = write!(out, "<!--{}-->", text.replace("--", "- -"));
                }
                Kind::Element { tag, attrs } => {
                    let _ = write!(out, "<{tag}");
                    let mut css = None;
                    for (name, value) in attrs {
                        if name == "_cssText" {
                            css = Some(value);
                        } else if !name.starts_with("rr_") {
                            let _ = write!(out, " {name}=\"{}\"", escape(value, true));
                        }
                    }
                    out.push('>');
                    // A stylesheet rrweb read into the page: shown as one.
                    if let Some(css) = css.filter(|_| styles) {
                        parts.push(Part::Text(format!("<style>{}</style>", escape(css, false))));
                    }
                    if VOID.contains(&tag.as_str()) {
                        continue;
                    }
                    parts.push(Part::Close(id));
                    let (shadow, light): (Vec<i64>, Vec<i64>) = node
                        .children
                        .iter()
                        .partition(|c| self.nodes.get(c).is_some_and(|c| c.shadow));
                    parts.extend(light.iter().rev().map(|&c| Part::Open(c)));
                    if !shadow.is_empty() {
                        parts.push(Part::Text("</template>".into()));
                        parts.extend(shadow.iter().rev().map(|&c| Part::Open(c)));
                        parts.push(Part::Text("<template shadowrootmode=\"open\">".into()));
                    }
                    continue;
                }
            }
            parts.extend(node.children.iter().rev().map(|&c| Part::Open(c)));
        }
        out
    }

    /// Whether `node` is the text of a `<style>`.
    fn in_style(&self, node: &Node) -> bool {
        matches!(
            node.parent.and_then(|p| self.nodes.get(&p)),
            Some(Node { kind: Kind::Element { tag, .. }, .. }) if tag == "style"
        )
    }
}

/// A serialized node's id, what it is, and whether it is in a shadow root.
fn read_node(value: &Value) -> Option<(i64, Kind, bool)> {
    let id = value["id"].as_i64()?;
    let text = |key: &str| value[key].as_str().unwrap_or_default().to_owned();
    let kind = match value["type"].as_u64()? {
        DOCUMENT_NODE => Kind::Document,
        DOCUMENT_TYPE_NODE => Kind::Doctype(text("name")),
        ELEMENT_NODE => {
            let tag = value["tagName"].as_str()?.to_owned();
            let attrs = value["attributes"]
                .as_object()
                .map(attributes)
                .unwrap_or_default();
            Kind::Element { tag, attrs }
        }
        TEXT_NODE => Kind::Text(text("textContent")),
        CDATA_NODE => Kind::Cdata,
        COMMENT_NODE => Kind::Comment(text("textContent")),
        _ => return None,
    };
    Some((id, kind, value["isShadow"] == true))
}

/// A snapshot's attributes as text: rrweb gives some as numbers or `true`.
fn attributes(map: &Map<String, Value>) -> Vec<(String, String)> {
    map.iter()
        .filter_map(|(name, value)| {
            let value = match value {
                Value::String(s) => s.clone(),
                Value::Bool(true) => String::new(),
                Value::Number(n) => n.to_string(),
                _ => return None,
            };
            Some((name.clone(), value))
        })
        .collect()
}

fn get_attr<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
}

fn set_attr(attrs: &mut Vec<(String, String)>, name: &str, value: String) {
    match attrs.iter_mut().find(|(n, _)| n == name) {
        Some((_, now)) => *now = value,
        None => attrs.push((name.to_owned(), value)),
    }
}

/// `style` with rrweb's change to it: each property set to a value, a
/// `[value, priority]` pair, or `false` to take it away.
fn merge_style(style: &str, diff: &Map<String, Value>) -> String {
    let mut props: Vec<(String, String)> = style
        .split(';')
        .filter_map(|decl| {
            let (name, value) = decl.split_once(':')?;
            Some((name.trim().to_owned(), value.trim().to_owned()))
        })
        .filter(|(name, _)| !name.is_empty())
        .collect();
    for (name, change) in diff {
        let value = match change {
            Value::String(value) => Some(value.clone()),
            Value::Array(pair) => pair.first().and_then(Value::as_str).map(|value| {
                match pair.get(1).and_then(Value::as_str).filter(|p| !p.is_empty()) {
                    Some(priority) => format!("{value} !{priority}"),
                    None => value.to_owned(),
                }
            }),
            _ => None,
        };
        match value {
            Some(value) => set_attr(&mut props, name, value),
            None => props.retain(|(n, _)| n != name),
        }
    }
    props
        .iter()
        .map(|(name, value)| format!("{name}: {value};"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn escape(text: &str, attribute: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if attribute => out.push_str("&quot;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn write(dir: &Path, events: &[Value]) {
        let lines: String = events.iter().map(|e| format!("{e}\n")).collect();
        fs::write(dir.join(REPLAY_FILE), lines).unwrap();
    }

    fn page(t: u64) -> Vec<Value> {
        vec![
            json!({"type": 4, "timestamp": t, "data": {"href": "https://app.test/", "width": 800, "height": 600}}),
            json!({"type": 2, "timestamp": t, "data": {"initialOffset": {"top": 0, "left": 0}, "node":
                {"type": 0, "id": 1, "childNodes": [
                    {"type": 1, "id": 2, "name": "html", "publicId": "", "systemId": ""},
                    {"type": 2, "id": 3, "tagName": "html", "attributes": {}, "childNodes": [
                        {"type": 2, "id": 4, "tagName": "head", "attributes": {}, "childNodes": [
                            {"type": 2, "id": 5, "tagName": "style", "attributes": {}, "childNodes": [
                                {"type": 3, "id": 6, "textContent": "body { color: red }", "isStyle": true}]}]},
                        {"type": 2, "id": 7, "tagName": "body", "attributes": {"class": "a\"b"}, "childNodes": [
                            {"type": 2, "id": 8, "tagName": "p", "attributes": {}, "childNodes": [
                                {"type": 3, "id": 9, "textContent": "Hello <you>"}]},
                            {"type": 2, "id": 10, "tagName": "input", "attributes": {"type": "checkbox"}, "childNodes": []}]}]}]}}}),
        ]
    }

    fn mutation(t: u64, data: Value) -> Value {
        let mut data = data;
        data["source"] = json!(MUTATION);
        json!({"type": 3, "timestamp": t, "data": data})
    }

    fn dom(dir: &Path, until: Millis, styles: bool) -> Dom {
        match dom_at(dir, until, styles).unwrap() {
            DomAt::Dom(dom) => dom,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_snapshot_is_written_as_html() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), &page(10));
        let dom = dom(tmp.path(), f64::INFINITY, false);
        assert_eq!(
            dom.html,
            "<!DOCTYPE html><html><head><style></style></head><body class=\"a&quot;b\">\
             <p>Hello &lt;you&gt;</p><input type=\"checkbox\"></body></html>"
        );
        assert_eq!(dom.url.as_deref(), Some("https://app.test/"));
        assert_eq!((dom.snapshot_at, dom.last_at, dom.changes), (10.0, 10.0, 0));
        let styled = super::tests::dom(tmp.path(), f64::INFINITY, true);
        assert!(
            styled.html.contains("<style>body { color: red }</style>"),
            "{}",
            styled.html
        );
    }

    #[test]
    fn changes_up_to_the_moment_are_applied_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let mut events = page(10);
        events.extend([
            // Added before the paragraph; the span's parent comes later in the same mutation.
            mutation(20, json!({"removes": [], "texts": [], "attributes": [], "adds": [
                {"parentId": 11, "nextId": null, "node": {"type": 3, "id": 12, "textContent": "new"}},
                {"parentId": 7, "nextId": 8, "node": {"type": 2, "id": 11, "tagName": "span", "attributes": {}, "childNodes": []}}]})),
            mutation(30, json!({"removes": [], "adds": [], "texts": [{"id": 9, "value": "Bye"}],
                "attributes": [{"id": 7, "attributes": {"class": null, "style": {"color": "blue", "margin": ["0", "important"]}}}]})),
            json!({"type": 3, "timestamp": 35, "data": {"source": INPUT, "id": 10, "text": "on", "isChecked": true}}),
            mutation(40, json!({"removes": [{"parentId": 7, "id": 8}], "adds": [], "texts": [], "attributes": []})),
        ]);
        write(tmp.path(), &events);
        let at = |t| dom(tmp.path(), t, false);
        assert!(
            at(20.0)
                .html
                .contains("<body class=\"a&quot;b\"><span>new</span><p>Hello"),
            "{}",
            at(20.0).html
        );
        let later = at(35.0);
        assert!(
            later.html.contains(
                "<body style=\"color: blue; margin: 0 !important;\"><span>new</span><p>Bye</p>\
                 <input type=\"checkbox\" value=\"on\" checked=\"\">"
            ),
            "{}",
            later.html
        );
        assert_eq!((later.changes, later.last_at), (3, 35.0));
        assert!(!at(f64::INFINITY).html.contains("<p>"));
    }

    #[test]
    fn a_later_page_starts_over_and_a_moment_before_any_page_has_none() {
        let tmp = tempfile::tempdir().unwrap();
        let mut events = page(10);
        events.push(json!({"type": 4, "timestamp": 50, "data": {"href": "https://app.test/next", "width": 800, "height": 600}}));
        events.push(json!({"type": 2, "timestamp": 50, "data": {"initialOffset": {"top": 0, "left": 0}, "node":
            {"type": 0, "id": 1, "childNodes": [{"type": 2, "id": 2, "tagName": "main", "attributes": {}, "childNodes": []}]}}}));
        // A late batch of the first page, saved after the second, is placed by its time.
        events.push(mutation(
            15,
            json!({"removes": [], "adds": [], "attributes": [], "texts": [{"id": 9, "value": "late"}]}),
        ));
        events.push(json!({"type": 5, "timestamp": 12, "data": {"tag": "stepcast-asset", "payload": {}}}));
        write(tmp.path(), &events);
        let next = dom(tmp.path(), 60.0, false);
        assert_eq!(next.html, "<main></main>");
        assert_eq!(next.url.as_deref(), Some("https://app.test/next"));
        assert!(dom(tmp.path(), 20.0, false).html.contains("<p>late</p>"));
        assert!(matches!(
            dom_at(tmp.path(), 5.0, false).unwrap(),
            DomAt::NotYet { first: Some(10.0) }
        ));
        let none = tempfile::tempdir().unwrap();
        assert!(matches!(
            dom_at(none.path(), 5.0, false).unwrap(),
            DomAt::NoReplay
        ));
    }

    #[test]
    fn shadow_roots_textareas_and_deep_pages() {
        let tmp = tempfile::tempdir().unwrap();
        // A page that mutations nest far deeper than any one event.
        let mut events = vec![
            json!({"type": 2, "timestamp": 1, "data": {"initialOffset": {"top": 0, "left": 0}, "node":
            {"type": 0, "id": 1, "childNodes": [{"type": 2, "id": 2, "tagName": "div", "attributes": {}, "childNodes": [
                {"type": 2, "id": 3, "tagName": "b", "attributes": {}, "isShadow": true, "childNodes": []},
                {"type": 2, "id": 4, "tagName": "textarea", "attributes": {}, "childNodes": [{"type": 3, "id": 5, "textContent": "old"}]}]}]}}}),
        ];
        let levels = 100_000;
        for id in 0..levels {
            events.push(mutation(
                2,
                json!({"removes": [], "texts": [], "attributes": [], "adds": [
                {"parentId": if id == 0 { 2 } else { 99 + id }, "nextId": null,
                 "node": {"type": 2, "id": 100 + id, "tagName": "i", "attributes": {}, "childNodes": []}}]}),
            ));
        }
        events.push(json!({"type": 3, "timestamp": 3, "data": {"source": INPUT, "id": 4, "text": "*****"}}));
        write(tmp.path(), &events);
        let dom = dom(tmp.path(), f64::INFINITY, false);
        assert!(
            dom.html.starts_with(
                "<div><template shadowrootmode=\"open\"><b></b></template><textarea>*****</textarea><i><i>"
            ),
            "{}",
            &dom.html[..200]
        );
        assert_eq!(dom.html.matches("<i>").count(), levels as usize);
    }
}
