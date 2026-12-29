//! `get_element`: one element of the page replay at a moment, for an agent.
//!
//! The replay (`replay.jsonl`) holds the page's DOM as rrweb wrote it: a
//! full snapshot of each document, then its changes. [`Dom`] applies them up
//! to the moment asked for, and [`Selector`] finds the element by a CSS
//! selector (a common subset: see [`Selector::parse`]). Only what the DOM
//! itself holds comes back: tag, attributes, text, value, where it is in the
//! tree, and the accessibility basics read from its attributes. Layout and
//! computed styles need a browser: the report's Inspect pane has them, and a
//! step's own element carries the style and box recorded as it happened.
//!
//! Everything here was redacted when it was recorded; what was masked stays
//! masked.

use crate::host::files::open_regular;
use crate::host::replay::REPLAY_FILE;
use crate::json;
use crate::protocol::Millis;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::Path;

/// rrweb's event types and sources, as in `crate::redact::replay`.
const FULL_SNAPSHOT: u64 = 2;
const INCREMENTAL_SNAPSHOT: u64 = 3;
const MUTATION: u64 = 0;
const INPUT: u64 = 5;

/// rrweb's node types.
const DOCUMENT_NODE: u64 = 0;
const ELEMENT_NODE: u64 = 2;
const TEXT_NODE: u64 = 3;

/// The most nodes a document is rebuilt with; a larger one stops there.
const MAX_NODES: usize = 1_000_000;

#[derive(Debug, Clone)]
enum Kind {
    Document,
    Element {
        tag: String,
        attrs: Vec<(String, String)>,
    },
    Text(String),
    Other,
}

#[derive(Debug, Clone)]
struct Node {
    kind: Kind,
    parent: Option<u64>,
    children: Vec<u64>,
    /// A shadow root's top nodes: a selector does not reach into them.
    shadow: bool,
    /// What was typed into a field, as input events left it.
    value: Option<String>,
    checked: Option<bool>,
}

/// The replayed document at one moment.
#[derive(Debug, Default)]
pub struct Dom {
    nodes: HashMap<u64, Node>,
    root: Option<u64>,
}

impl Dom {
    /// The document as the replay in `session_dir` shows it at `at` (ms
    /// since the epoch, as rrweb times events): every event up to it
    /// applied. `None` when the replay has no snapshot by then.
    pub fn at(session_dir: &Path, at: Millis) -> Result<Option<Dom>, String> {
        let file = match open_regular(&session_dir.join(REPLAY_FILE)) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err("the session has no page replay".into());
            }
            Err(err) => return Err(format!("{REPLAY_FILE} could not be opened ({})", err.kind())),
        };
        let mut dom: Option<Dom> = None;
        let mut line = Vec::new();
        let mut reader = BufReader::new(file);
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(err) => return Err(format!("{REPLAY_FILE} could not be read ({})", err.kind())),
            }
            let text = line.trim_ascii();
            if text.is_empty() {
                continue;
            }
            let Ok(event) = json::from_slice::<Value>(text) else {
                continue;
            };
            let time = event["timestamp"].as_f64().unwrap_or(0.0);
            if time > at {
                break;
            }
            match event["type"].as_u64() {
                Some(FULL_SNAPSHOT) => {
                    let mut fresh = Dom::default();
                    fresh.root = fresh.build(&event["data"]["node"], None, false);
                    dom = Some(fresh);
                }
                Some(INCREMENTAL_SNAPSHOT) => {
                    if let Some(dom) = dom.as_mut() {
                        dom.apply(&event["data"]);
                    }
                }
                _ => {}
            }
        }
        Ok(dom)
    }

    /// Adds the serialized node and its children; returns its id.
    fn build(&mut self, node: &Value, parent: Option<u64>, shadow: bool) -> Option<u64> {
        let id = node["id"].as_u64()?;
        if self.nodes.len() >= MAX_NODES {
            return None;
        }
        let kind = match node["type"].as_u64() {
            Some(DOCUMENT_NODE) => Kind::Document,
            Some(ELEMENT_NODE) => Kind::Element {
                tag: node["tagName"].as_str().unwrap_or_default().to_ascii_lowercase(),
                attrs: attributes(&node["attributes"]),
            },
            Some(TEXT_NODE) => Kind::Text(node["textContent"].as_str().unwrap_or_default().to_string()),
            _ => Kind::Other,
        };
        // A node added again under a new parent leaves its old one.
        self.detach(id);
        self.nodes.insert(
            id,
            Node {
                kind,
                parent,
                children: Vec::new(),
                shadow: shadow || node["isShadow"].as_bool() == Some(true),
                value: None,
                checked: None,
            },
        );
        if let Some(children) = node["childNodes"].as_array() {
            for child in children {
                let shadow_child = child["isShadow"].as_bool() == Some(true);
                if let Some(child_id) = self.build(child, Some(id), shadow_child)
                    && let Some(me) = self.nodes.get_mut(&id)
                {
                    me.children.push(child_id);
                }
            }
        }
        Some(id)
    }

    /// Takes `id` out of its parent's children.
    fn detach(&mut self, id: u64) {
        let parent = self.nodes.get(&id).and_then(|n| n.parent);
        if let Some(parent) = parent.and_then(|p| self.nodes.get_mut(&p)) {
            parent.children.retain(|c| *c != id);
        }
    }

    /// Takes `id` and everything inside it out of the document.
    fn remove(&mut self, id: u64) {
        self.detach(id);
        let mut stack = vec![id];
        while let Some(next) = stack.pop() {
            if let Some(node) = self.nodes.remove(&next) {
                stack.extend(node.children);
            }
        }
    }

    fn apply(&mut self, data: &Value) {
        match data["source"].as_u64() {
            Some(MUTATION) => {
                for remove in data["removes"].as_array().into_iter().flatten() {
                    if let Some(id) = remove["id"].as_u64() {
                        self.remove(id);
                    }
                }
                // rrweb adds a node once its parent is there: the adds
                // whose parent comes later in the list wait for it.
                let mut waiting: Vec<&Value> = data["adds"].as_array().into_iter().flatten().collect();
                while !waiting.is_empty() {
                    let before = waiting.len();
                    waiting.retain(|add| !self.add(add));
                    if waiting.len() == before {
                        break;
                    }
                }
                for change in data["texts"].as_array().into_iter().flatten() {
                    if let (Some(id), Some(value)) = (change["id"].as_u64(), change["value"].as_str())
                        && let Some(node) = self.nodes.get_mut(&id)
                        && let Kind::Text(text) = &mut node.kind
                    {
                        *text = value.to_string();
                    }
                }
                for change in data["attributes"].as_array().into_iter().flatten() {
                    let Some(id) = change["id"].as_u64() else { continue };
                    let Some(Node {
                        kind: Kind::Element { attrs, .. },
                        ..
                    }) = self.nodes.get_mut(&id)
                    else {
                        continue;
                    };
                    for (name, value) in change["attributes"].as_object().into_iter().flatten() {
                        let name = name.to_ascii_lowercase();
                        match value {
                            Value::Null => attrs.retain(|(n, _)| *n != name),
                            Value::String(text) => set(attrs, &name, text.clone()),
                            Value::Object(diff) if name == "style" => {
                                let old = attrs.iter().find(|(n, _)| n == "style").map(|(_, v)| v.clone());
                                set(attrs, "style", style_diff(old.as_deref().unwrap_or(""), diff));
                            }
                            other => set(attrs, &name, other.to_string()),
                        }
                    }
                }
            }
            Some(INPUT) => {
                if let Some(node) = data["id"].as_u64().and_then(|id| self.nodes.get_mut(&id)) {
                    if let Some(text) = data["text"].as_str() {
                        node.value = Some(text.to_string());
                    }
                    if let Some(checked) = data["isChecked"].as_bool() {
                        node.checked = Some(checked);
                    }
                }
            }
            _ => {}
        }
    }

    /// Applies one add; false when its parent is not there yet.
    fn add(&mut self, add: &Value) -> bool {
        let Some(parent) = add["parentId"].as_u64() else {
            return true;
        };
        if !self.nodes.contains_key(&parent) {
            return false;
        }
        let shadow = add["node"]["isShadow"].as_bool() == Some(true);
        let Some(id) = self.build(&add["node"], Some(parent), shadow) else {
            return true;
        };
        let next = add["nextId"].as_u64();
        if let Some(parent) = self.nodes.get_mut(&parent) {
            let at = next
                .and_then(|next| parent.children.iter().position(|c| *c == next))
                .unwrap_or(parent.children.len());
            parent.children.insert(at, id);
        }
        true
    }

    fn tag(&self, id: u64) -> Option<&str> {
        match &self.nodes.get(&id)?.kind {
            Kind::Element { tag, .. } => Some(tag),
            _ => None,
        }
    }

    fn attr(&self, id: u64, name: &str) -> Option<&str> {
        match &self.nodes.get(&id)?.kind {
            Kind::Element { attrs, .. } => attrs.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str()),
            _ => None,
        }
    }

    /// The element children of `id`, in order.
    fn elements(&self, id: u64) -> impl Iterator<Item = u64> + '_ {
        self.nodes
            .get(&id)
            .into_iter()
            .flat_map(|n| n.children.iter().copied())
            .filter(|c| self.tag(*c).is_some() && !self.nodes[c].shadow)
    }

    fn parent_element(&self, id: u64) -> Option<u64> {
        let node = self.nodes.get(&id)?;
        if node.shadow {
            return None;
        }
        node.parent.filter(|p| self.tag(*p).is_some())
    }

    /// Every element of the document, in document order, shadow roots left out.
    fn all(&self) -> Vec<u64> {
        let mut out = Vec::new();
        let mut stack: Vec<u64> = self.root.into_iter().collect();
        while let Some(id) = stack.pop() {
            let Some(node) = self.nodes.get(&id) else { continue };
            if node.shadow && Some(id) != self.root {
                continue;
            }
            if self.tag(id).is_some() {
                out.push(id);
            }
            stack.extend(node.children.iter().rev());
        }
        out
    }

    /// The text inside `id`, as `textContent` reads it.
    fn text(&self, id: u64) -> String {
        let mut out = String::new();
        let mut stack = vec![id];
        while let Some(next) = stack.pop() {
            let Some(node) = self.nodes.get(&next) else {
                continue;
            };
            match &node.kind {
                Kind::Text(text) => out.push_str(text),
                Kind::Element { tag, .. } if tag == "script" || tag == "style" => {}
                _ => stack.extend(node.children.iter().rev()),
            }
            if out.len() > 100_000 {
                break;
            }
        }
        out
    }

    fn masked_area(&self, id: u64) -> bool {
        let mut at = Some(id);
        while let Some(node) = at {
            if self.attr(node, "data-stepcast-mask").is_some() {
                return true;
            }
            at = self.parent_element(node);
        }
        false
    }

    /// Whether the element with rrweb's id `id` is in the document.
    pub fn contains(&self, id: u64) -> bool {
        self.tag(id).is_some()
    }

    /// The elements `selector` matches, in document order.
    pub fn select(&self, selector: &Selector) -> Vec<u64> {
        self.all()
            .into_iter()
            .filter(|id| {
                selector
                    .alternatives
                    .iter()
                    .any(|complex| self.matches(*id, complex))
            })
            .collect()
    }

    fn matches(&self, id: u64, complex: &[(Combinator, Compound)]) -> bool {
        let Some(((_, last), rest)) = complex.split_last() else {
            return false;
        };
        if !self.matches_compound(id, last) {
            return false;
        }
        // Each entry carries how to step left from it to the one before.
        let Some((combinator, _)) = rest.last() else {
            return true;
        };
        let combinator = *combinator;
        match combinator {
            Combinator::Child => self.parent_element(id).is_some_and(|p| self.matches(p, rest)),
            Combinator::Descendant => {
                let mut at = self.parent_element(id);
                while let Some(p) = at {
                    if self.matches(p, rest) {
                        return true;
                    }
                    at = self.parent_element(p);
                }
                false
            }
            Combinator::Adjacent => self.previous_sibling(id).is_some_and(|s| self.matches(s, rest)),
            Combinator::Sibling => {
                let mut at = self.previous_sibling(id);
                while let Some(s) = at {
                    if self.matches(s, rest) {
                        return true;
                    }
                    at = self.previous_sibling(s);
                }
                false
            }
            Combinator::None => true,
        }
    }

    fn siblings(&self, id: u64) -> Vec<u64> {
        match self.nodes.get(&id).and_then(|n| n.parent) {
            Some(parent) => self.elements(parent).collect(),
            None => vec![id],
        }
    }

    fn previous_sibling(&self, id: u64) -> Option<u64> {
        let siblings = self.siblings(id);
        let at = siblings.iter().position(|s| *s == id)?;
        at.checked_sub(1).map(|i| siblings[i])
    }

    fn matches_compound(&self, id: u64, compound: &Compound) -> bool {
        let Some(tag) = self.tag(id) else { return false };
        if let Some(want) = &compound.tag
            && want != tag
        {
            return false;
        }
        for test in &compound.tests {
            let ok = match test {
                Test::Id(want) => self.attr(id, "id") == Some(want),
                Test::Class(want) => self
                    .attr(id, "class")
                    .is_some_and(|c| c.split_ascii_whitespace().any(|c| c == want)),
                Test::Attr(name, op, want) => match (self.attr(id, name), op) {
                    (None, _) => false,
                    (Some(_), AttrOp::Exists) => true,
                    (Some(v), AttrOp::Equals) => v == want,
                    (Some(v), AttrOp::Prefix) => !want.is_empty() && v.starts_with(want.as_str()),
                    (Some(v), AttrOp::Suffix) => !want.is_empty() && v.ends_with(want.as_str()),
                    (Some(v), AttrOp::Contains) => !want.is_empty() && v.contains(want.as_str()),
                    (Some(v), AttrOp::Word) => v.split_ascii_whitespace().any(|w| w == want),
                    (Some(v), AttrOp::Dash) => v == want || v.starts_with(&format!("{want}-")),
                },
                Test::NthChild(n) => self.siblings(id).iter().position(|s| *s == id) == Some(n - 1),
                Test::NthOfType(n) => {
                    let same: Vec<u64> = self
                        .siblings(id)
                        .into_iter()
                        .filter(|s| self.tag(*s) == Some(tag))
                        .collect();
                    same.iter().position(|s| *s == id) == Some(n - 1)
                }
                Test::LastChild => self.siblings(id).last() == Some(&id),
            };
            if !ok {
                return false;
            }
        }
        true
    }

    /// The element `id` as `get_element` returns it.
    pub fn describe(&self, id: u64) -> Value {
        let tag = self.tag(id).unwrap_or_default().to_string();
        let attrs = match &self.nodes[&id].kind {
            Kind::Element { attrs, .. } => attrs.clone(),
            _ => Vec::new(),
        };
        let mut attributes = Map::new();
        for (name, value) in &attrs {
            if name.starts_with("rr_") || name == "_csstext" {
                continue;
            }
            attributes.insert(
                name.clone(),
                json!(super::session_view::clip(value, MAX_ATTRIBUTE)),
            );
        }
        let text = squash(&self.text(id));
        let node = &self.nodes[&id];
        let mut path = Vec::new();
        let mut at = Some(id);
        while let Some(p) = at {
            let name = self.tag(p).unwrap_or("*");
            let same: Vec<u64> = self
                .siblings(p)
                .into_iter()
                .filter(|s| self.tag(*s) == Some(name))
                .collect();
            path.push(if same.len() > 1 {
                format!("{name}[{}]", same.iter().position(|s| *s == p).unwrap_or(0) + 1)
            } else {
                name.to_string()
            });
            at = self.parent_element(p);
        }
        path.reverse();
        let role = self.role(id);
        let disabled = self.disabled(id);
        let aria: Map<String, Value> = attrs
            .iter()
            .filter(|(n, _)| n.starts_with("aria-"))
            .map(|(n, v)| (n.clone(), json!(super::session_view::clip(v, MAX_ATTRIBUTE))))
            .collect();
        let mut out = json!({
            "node_id": id,
            "tag": tag,
            "attributes": attributes,
            "text": super::session_view::clip(&text, MAX_ELEMENT_TEXT),
            "xpath": format!("/{}", path.join("/")),
            "children": self.elements(id).count(),
            "masked_area": self.masked_area(id),
            "accessibility": {
                "role": role,
                "name": super::session_view::clip(&self.name(id, &role), MAX_ATTRIBUTE),
                "focusable": !disabled && self.focusable(id),
                "disabled": disabled,
                "aria": aria,
            },
        });
        if let Some(value) = &node.value {
            out["value"] = json!(super::session_view::clip(value, MAX_ATTRIBUTE));
        }
        if let Some(checked) = node.checked {
            out["checked"] = json!(checked);
        }
        out
    }

    fn role(&self, id: u64) -> String {
        if let Some(role) = self
            .attr(id, "role")
            .and_then(|r| r.split_ascii_whitespace().next())
        {
            return role.to_string();
        }
        let tag = self.tag(id).unwrap_or_default();
        let has = |name: &str| self.attr(id, name).is_some();
        let input = self.attr(id, "type").unwrap_or("text").to_ascii_lowercase();
        match tag {
            "a" | "area" if has("href") => "link",
            "button" | "summary" => "button",
            "input" => match input.as_str() {
                "button" | "submit" | "reset" | "image" => "button",
                "checkbox" => "checkbox",
                "radio" => "radio",
                "range" => "slider",
                "number" => "spinbutton",
                "search" => "searchbox",
                "hidden" | "file" | "color" | "date" => "",
                _ => "textbox",
            },
            "select" => "combobox",
            "textarea" => "textbox",
            "img" if self.attr(id, "alt") == Some("") => "presentation",
            "img" => "img",
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => "heading",
            "nav" => "navigation",
            "main" => "main",
            "header" => "banner",
            "footer" => "contentinfo",
            "aside" => "complementary",
            "form" => "form",
            "ul" | "ol" | "menu" => "list",
            "li" => "listitem",
            "table" => "table",
            "tr" => "row",
            "td" => "cell",
            "th" => "columnheader",
            "dialog" => "dialog",
            "option" => "option",
            "progress" => "progressbar",
            "hr" => "separator",
            "article" => "article",
            _ => "",
        }
        .to_string()
    }

    fn name(&self, id: u64, role: &str) -> String {
        if let Some(ids) = self.attr(id, "aria-labelledby") {
            let all = self.all();
            let text: Vec<String> = ids
                .split_ascii_whitespace()
                .filter_map(|want| all.iter().find(|e| self.attr(**e, "id") == Some(want)))
                .map(|e| squash(&self.text(*e)))
                .filter(|t| !t.is_empty())
                .collect();
            if !text.is_empty() {
                return text.join(" ");
            }
        }
        if let Some(label) = self.attr(id, "aria-label").map(squash).filter(|l| !l.is_empty()) {
            return label;
        }
        let tag = self.tag(id).unwrap_or_default();
        if tag == "img"
            && let Some(alt) = self.attr(id, "alt").map(squash).filter(|a| !a.is_empty())
        {
            return alt;
        }
        if matches!(tag, "input" | "select" | "textarea") {
            if let Some(own) = self.attr(id, "id") {
                let label = self
                    .all()
                    .into_iter()
                    .find(|e| self.tag(*e) == Some("label") && self.attr(*e, "for") == Some(own));
                if let Some(label) = label.map(|l| squash(&self.text(l))).filter(|t| !t.is_empty()) {
                    return label;
                }
            }
            let mut at = self.parent_element(id);
            while let Some(p) = at {
                if self.tag(p) == Some("label") {
                    let text = squash(&self.text(p));
                    if !text.is_empty() {
                        return text;
                    }
                }
                at = self.parent_element(p);
            }
        }
        if matches!(
            role,
            "button"
                | "link"
                | "heading"
                | "option"
                | "tab"
                | "menuitem"
                | "cell"
                | "columnheader"
                | "listitem"
                | "checkbox"
                | "radio"
        ) {
            let text = squash(&self.text(id));
            if !text.is_empty() {
                return text;
            }
        }
        self.attr(id, "title")
            .or_else(|| self.attr(id, "placeholder"))
            .map(squash)
            .unwrap_or_default()
    }

    fn disabled(&self, id: u64) -> bool {
        let tag = self.tag(id).unwrap_or_default();
        let control = matches!(
            tag,
            "button" | "input" | "select" | "textarea" | "option" | "fieldset"
        );
        if self.attr(id, "aria-disabled") == Some("true") {
            return true;
        }
        if !control {
            return false;
        }
        let mut at = Some(id);
        while let Some(p) = at {
            if matches!(
                self.tag(p),
                Some("button" | "input" | "select" | "textarea" | "option" | "fieldset")
            ) && self.attr(p, "disabled").is_some()
            {
                return true;
            }
            at = self.parent_element(p);
        }
        false
    }

    fn focusable(&self, id: u64) -> bool {
        if let Some(index) = self.attr(id, "tabindex") {
            return index.trim().parse::<i64>().is_ok();
        }
        let tag = self.tag(id).unwrap_or_default();
        match tag {
            "button" | "select" | "textarea" | "summary" | "iframe" => true,
            "input" => self.attr(id, "type") != Some("hidden"),
            "a" | "area" => self.attr(id, "href").is_some(),
            _ => self.attr(id, "contenteditable").is_some_and(|v| v != "false"),
        }
    }
}

const MAX_ATTRIBUTE: usize = 500;
const MAX_ELEMENT_TEXT: usize = 1_000;

fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// An element's attributes as rrweb serialized them; a style it sent as
/// an object is written back as text.
fn attributes(value: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (name, value) in value.as_object().into_iter().flatten() {
        let text = match value {
            Value::String(text) => text.clone(),
            Value::Bool(true) => String::new(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        out.push((name.to_ascii_lowercase(), text));
    }
    out
}

fn set(attrs: &mut Vec<(String, String)>, name: &str, value: String) {
    match attrs.iter_mut().find(|(n, _)| n == name) {
        Some(slot) => slot.1 = value,
        None => attrs.push((name.to_string(), value)),
    }
}

/// A `style` attribute after rrweb's change of some of its properties: a
/// value (or `[value, priority]`) sets one, `false` takes it out.
fn style_diff(old: &str, diff: &Map<String, Value>) -> String {
    let mut decls: Vec<(String, String)> = old
        .split(';')
        .filter_map(|d| d.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .filter(|(k, _)| !k.is_empty())
        .collect();
    for (property, value) in diff {
        decls.retain(|(k, _)| k != property);
        let value =
            match value {
                Value::String(v) => Some(v.clone()),
                Value::Array(parts) => parts.first().and_then(Value::as_str).map(|v| {
                    match parts.get(1).and_then(Value::as_str) {
                        Some(priority) if !priority.is_empty() => format!("{v} !{priority}"),
                        _ => v.to_string(),
                    }
                }),
                _ => None,
            };
        if let Some(value) = value {
            decls.push((property.clone(), value));
        }
    }
    decls
        .iter()
        .map(|(k, v)| format!("{k}: {v};"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A CSS selector, of the subset `get_element` understands.
#[derive(Debug)]
pub struct Selector {
    alternatives: Vec<Vec<(Combinator, Compound)>>,
}

/// How a compound relates to the one before it (on its left).
#[derive(Debug, Clone, Copy, PartialEq)]
enum Combinator {
    None,
    Descendant,
    Child,
    Adjacent,
    Sibling,
}

#[derive(Debug, Default)]
struct Compound {
    tag: Option<String>,
    tests: Vec<Test>,
}

#[derive(Debug)]
enum Test {
    Id(String),
    Class(String),
    Attr(String, AttrOp, String),
    NthChild(usize),
    NthOfType(usize),
    LastChild,
}

#[derive(Debug, Clone, Copy)]
enum AttrOp {
    Exists,
    Equals,
    Prefix,
    Suffix,
    Contains,
    Word,
    Dash,
}

impl Selector {
    /// Parses `text`: type and universal selectors, `#id`, `.class`,
    /// attribute selectors (`[a]`, `=`, `^=`, `$=`, `*=`, `~=`, `|=`, with an
    /// optional ` i`), `:nth-child(n)`, `:nth-of-type(n)`, `:first-child`,
    /// `:last-child`, `:first-of-type`, the four combinators and lists with
    /// commas. Anything else is an error that says so.
    pub fn parse(text: &str) -> Result<Selector, String> {
        let mut p = Parser {
            chars: text.trim().chars().collect(),
            at: 0,
        };
        let mut alternatives = Vec::new();
        loop {
            alternatives.push(p.complex()?);
            p.spaces();
            if p.eat(',') {
                continue;
            }
            if p.done() {
                break;
            }
            return Err(format!(
                "unexpected {:?} in the selector",
                p.peek().unwrap_or(' ')
            ));
        }
        Ok(Selector { alternatives })
    }
}

struct Parser {
    chars: Vec<char>,
    at: usize,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }
    fn done(&self) -> bool {
        self.at >= self.chars.len()
    }
    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.at += 1;
            true
        } else {
            false
        }
    }
    fn spaces(&mut self) -> bool {
        let from = self.at;
        while self.peek().is_some_and(char::is_whitespace) {
            self.at += 1;
        }
        self.at > from
    }

    fn complex(&mut self) -> Result<Vec<(Combinator, Compound)>, String> {
        self.spaces();
        let mut out = vec![(Combinator::None, self.compound()?)];
        loop {
            let spaced = self.spaces();
            let combinator = match self.peek() {
                Some('>') => Combinator::Child,
                Some('+') => Combinator::Adjacent,
                Some('~') => Combinator::Sibling,
                Some(',') | None => break,
                _ if spaced => Combinator::Descendant,
                Some(c) => return Err(format!("unexpected {c:?} in the selector")),
            };
            if combinator != Combinator::Descendant {
                self.at += 1;
                self.spaces();
            }
            // The combinator belongs to the compound on its right, saying how
            // the one on its left relates to it.
            let next = self.compound()?;
            out.push((combinator, next));
        }
        // Stored as (how this compound's left neighbour relates, compound),
        // shifted so each entry says how to step left from it.
        let mut shifted = Vec::with_capacity(out.len());
        for i in 0..out.len() {
            let step = out.get(i + 1).map_or(Combinator::None, |(c, _)| *c);
            shifted.push((step, std::mem::take(&mut out[i].1)));
        }
        Ok(shifted)
    }

    fn ident(&mut self) -> String {
        let mut out = String::new();
        while let Some(c) = self.peek() {
            if c == '\\' {
                self.at += 1;
                // A hex escape and its optional space, or one character.
                let mut hex = String::new();
                while hex.len() < 6 && self.peek().is_some_and(|c| c.is_ascii_hexdigit()) {
                    hex.push(self.peek().unwrap_or('0'));
                    self.at += 1;
                }
                if hex.is_empty() {
                    if let Some(c) = self.peek() {
                        out.push(c);
                        self.at += 1;
                    }
                } else {
                    out.push(
                        u32::from_str_radix(&hex, 16)
                            .ok()
                            .and_then(char::from_u32)
                            .unwrap_or('\u{fffd}'),
                    );
                    if self.peek() == Some(' ') {
                        self.at += 1;
                    }
                }
            } else if c.is_alphanumeric() || c == '-' || c == '_' || !c.is_ascii() {
                out.push(c);
                self.at += 1;
            } else {
                break;
            }
        }
        out
    }

    fn compound(&mut self) -> Result<Compound, String> {
        let mut compound = Compound::default();
        if self.eat('*') {
        } else if self
            .peek()
            .is_some_and(|c| c.is_alphabetic() || c == '\\' || c == '_' || c == '-')
        {
            compound.tag = Some(self.ident().to_ascii_lowercase());
        }
        let start = self.at;
        loop {
            match self.peek() {
                Some('#') => {
                    self.at += 1;
                    compound.tests.push(Test::Id(self.ident()));
                }
                Some('.') => {
                    self.at += 1;
                    compound.tests.push(Test::Class(self.ident()));
                }
                Some('[') => {
                    self.at += 1;
                    self.spaces();
                    let name = self.ident().to_ascii_lowercase();
                    self.spaces();
                    let op = match self.peek() {
                        Some(']') => AttrOp::Exists,
                        Some('=') => AttrOp::Equals,
                        Some('^') => AttrOp::Prefix,
                        Some('$') => AttrOp::Suffix,
                        Some('*') => AttrOp::Contains,
                        Some('~') => AttrOp::Word,
                        Some('|') => AttrOp::Dash,
                        _ => return Err("an attribute selector it cannot read".into()),
                    };
                    let mut value = String::new();
                    if !matches!(op, AttrOp::Exists) {
                        if !matches!(op, AttrOp::Equals) {
                            self.at += 1;
                        }
                        if !self.eat('=') {
                            return Err("an attribute selector it cannot read".into());
                        }
                        self.spaces();
                        value = match self.peek() {
                            Some(q @ ('"' | '\'')) => {
                                self.at += 1;
                                let mut text = String::new();
                                while let Some(c) = self.peek() {
                                    self.at += 1;
                                    if c == q {
                                        break;
                                    }
                                    if c == '\\' {
                                        if let Some(next) = self.peek() {
                                            text.push(next);
                                            self.at += 1;
                                        }
                                    } else {
                                        text.push(c);
                                    }
                                }
                                text
                            }
                            _ => self.ident(),
                        };
                        self.spaces();
                        // Case-insensitive matching is not offered; a plain flag is ignored.
                        if self.peek().is_some_and(|c| c == 'i' || c == 's') {
                            self.at += 1;
                            self.spaces();
                        }
                    }
                    if !self.eat(']') {
                        return Err("an attribute selector without its closing ]".into());
                    }
                    compound.tests.push(Test::Attr(name, op, value));
                }
                Some(':') => {
                    self.at += 1;
                    let name = self.ident().to_ascii_lowercase();
                    let test = match name.as_str() {
                        "first-child" => Test::NthChild(1),
                        "first-of-type" => Test::NthOfType(1),
                        "last-child" => Test::LastChild,
                        "nth-child" | "nth-of-type" => {
                            if !self.eat('(') {
                                return Err(format!(":{name} without its number"));
                            }
                            let number: String = std::iter::from_fn(|| {
                                let c = self.peek().filter(|c| *c != ')')?;
                                self.at += 1;
                                Some(c)
                            })
                            .collect();
                            if !self.eat(')') {
                                return Err(format!(":{name} without its closing )"));
                            }
                            let n = number
                                .trim()
                                .parse::<usize>()
                                .ok()
                                .filter(|n| *n > 0)
                                .ok_or_else(|| {
                                    format!(":{name}() takes a plain number here, not {:?}", number.trim())
                                })?;
                            if name == "nth-child" {
                                Test::NthChild(n)
                            } else {
                                Test::NthOfType(n)
                            }
                        }
                        other => {
                            return Err(format!(
                                ":{other} is not supported here; use tags, ids, classes, attributes and :nth-child(n) or :nth-of-type(n)"
                            ));
                        }
                    };
                    compound.tests.push(test);
                }
                _ => break,
            }
        }
        if compound.tag.is_none()
            && compound.tests.is_empty()
            && self.at == start
            && self.chars.get(start.wrapping_sub(1)) != Some(&'*')
        {
            return Err(match self.peek() {
                Some(c) => format!("unexpected {c:?} in the selector"),
                None => "an empty selector".into(),
            });
        }
        Ok(compound)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dom(events: &[Value]) -> Dom {
        let tmp = tempfile::tempdir().unwrap();
        let text: String = events.iter().map(|e| format!("{e}\n")).collect();
        std::fs::write(tmp.path().join(REPLAY_FILE), text).unwrap();
        Dom::at(tmp.path(), f64::MAX).unwrap().unwrap()
    }

    fn el(id: u64, tag: &str, attrs: Value, children: Vec<Value>) -> Value {
        json!({"type": 2, "id": id, "tagName": tag, "attributes": attrs, "childNodes": children})
    }
    fn text(id: u64, value: &str) -> Value {
        json!({"type": 3, "id": id, "textContent": value})
    }

    fn page() -> Value {
        json!({"type": 2, "timestamp": 10, "data": {"node": {"type": 0, "id": 1, "childNodes": [
            el(2, "html", json!({}), vec![el(3, "body", json!({}), vec![
                el(4, "ul", json!({"class": "list main"}), vec![
                    el(5, "li", json!({"id": "a"}), vec![text(6, "One")]),
                    el(7, "li", json!({"data-testid": "two"}), vec![text(8, "Two")]),
                ]),
                el(9, "button", json!({"aria-label": "Pay now"}), vec![text(10, "Pay")]),
            ])]),
        ]}}})
    }

    fn select(dom: &Dom, selector: &str) -> Vec<u64> {
        dom.select(&Selector::parse(selector).unwrap())
    }

    #[test]
    fn selectors_of_the_common_subset_find_their_elements() {
        let dom = dom(&[page()]);
        assert_eq!(select(&dom, "li"), [5, 7]);
        assert_eq!(select(&dom, "#a"), [5]);
        assert_eq!(select(&dom, "ul.list.main > li:nth-of-type(2)"), [7]);
        assert_eq!(select(&dom, "[data-testid=\"two\"]"), [7]);
        assert_eq!(select(&dom, "body li:last-child"), [7]);
        assert_eq!(select(&dom, "li + li"), [7]);
        assert_eq!(select(&dom, "ul ~ button"), [9]);
        assert_eq!(select(&dom, "button[aria-label^='Pay']"), [9]);
        assert_eq!(select(&dom, "#a, button"), [5, 9]);
        assert_eq!(select(&dom, "html > li"), Vec::<u64>::new());
        assert!(
            Selector::parse("li:hover")
                .unwrap_err()
                .contains(":hover is not supported")
        );
        assert!(Selector::parse("li[").is_err());
    }

    #[test]
    fn changes_up_to_the_moment_are_applied_and_none_after() {
        let events = [
            page(),
            // Removes the first item, adds a third, renames the list, changes a text.
            json!({"type": 3, "timestamp": 20, "data": {"source": 0,
                "removes": [{"parentId": 4, "id": 5}],
                "adds": [{"parentId": 4, "nextId": null, "node": el(11, "li", json!({"class": "new"}), vec![text(12, "Three")])}],
                "texts": [{"id": 8, "value": "Deux"}],
                "attributes": [{"id": 4, "attributes": {"class": "list", "style": {"color": "red"}}}]}}),
            json!({"type": 3, "timestamp": 30, "data": {"source": 0, "removes": [{"parentId": 3, "id": 9}], "adds": [], "texts": [], "attributes": []}}),
        ];
        let tmp = tempfile::tempdir().unwrap();
        let text: String = events.iter().map(|e| format!("{e}\n")).collect();
        std::fs::write(tmp.path().join(REPLAY_FILE), text).unwrap();
        let before = Dom::at(tmp.path(), 15.0).unwrap().unwrap();
        assert_eq!(select(&before, "li"), [5, 7]);
        let between = Dom::at(tmp.path(), 25.0).unwrap().unwrap();
        assert_eq!(select(&between, "li"), [7, 11]);
        assert_eq!(select(&between, "ul.main"), Vec::<u64>::new());
        assert_eq!(between.describe(7)["text"], "Deux");
        assert_eq!(between.describe(4)["attributes"]["style"], "color: red;");
        assert_eq!(select(&between, "button").len(), 1);
        let after = Dom::at(tmp.path(), 35.0).unwrap().unwrap();
        assert_eq!(select(&after, "button").len(), 0);
        assert!(Dom::at(tmp.path(), 5.0).unwrap().is_none(), "no snapshot yet");
    }

    #[test]
    fn an_element_is_described_with_its_accessibility_basics() {
        let dom = dom(&[page()]);
        let button = dom.describe(9);
        assert_eq!(button["tag"], "button");
        assert_eq!(button["text"], "Pay");
        assert_eq!(button["xpath"], "/html/body/button");
        assert_eq!(button["accessibility"]["role"], "button");
        assert_eq!(button["accessibility"]["name"], "Pay now");
        assert_eq!(button["accessibility"]["focusable"], true);
        assert_eq!(button["accessibility"]["aria"]["aria-label"], "Pay now");
        let item = dom.describe(7);
        assert_eq!(item["xpath"], "/html/body/ul/li[2]");
        assert_eq!(item["accessibility"]["role"], "listitem");
        assert_eq!(item["accessibility"]["focusable"], false);
    }

    #[test]
    fn typed_values_and_masked_areas_are_reported_as_recorded() {
        let snapshot = json!({"type": 2, "timestamp": 1, "data": {"node": {"type": 0, "id": 1, "childNodes": [
            el(2, "html", json!({}), vec![el(3, "body", json!({}), vec![
                el(4, "div", json!({"data-stepcast-mask": ""}), vec![el(5, "input", json!({"type": "text", "value": "****"}), vec![])]),
            ])]),
        ]}}});
        let typed = json!({"type": 3, "timestamp": 2, "data": {"source": 5, "id": 5, "text": "*****", "isChecked": false}});
        let dom = dom(&[snapshot, typed]);
        let input = dom.describe(5);
        assert_eq!(input["masked_area"], true);
        assert_eq!(input["value"], "*****");
        assert_eq!(input["attributes"]["value"], "****");
    }
}
