//! Gives the elements their names, attributes and texts from the snippets and from where they stand.

use std::collections::BTreeMap;

use crate::abbreviation::{read, Quote};
use crate::lorem;
use crate::tree::{Attribute, Node, Turn, Unroll, Value};
use crate::{Settings, Syntax};

/// Elements that stand in a line of text.
const INLINE: &[&str] = &[
    "a", "abbr", "acronym", "applet", "b", "basefont", "bdo", "big", "br", "button", "cite", "code", "del", "dfn",
    "em", "font", "i", "iframe", "img", "input", "ins", "kbd", "label", "map", "object", "q", "s", "samp", "select",
    "small", "span", "strike", "strong", "sub", "sup", "textarea", "tt", "u", "var",
];

pub(crate) fn is_inline(name: &str) -> bool {
    INLINE.iter().any(|inline| inline.eq_ignore_ascii_case(name))
}

pub(crate) struct Resolver<'a> {
    pub snippets: &'a BTreeMap<String, String>,
    pub settings: &'a Settings,
    pub syntax: Syntax,
    pub bem: bool,
}

impl Resolver<'_> {
    pub fn all(&self, mut nodes: Vec<Node>) -> Vec<Node> {
        nodes = self.snippets(nodes, &mut Vec::new(), &mut Vec::new());
        for node in &mut nodes {
            self.finish(node, &mut Vec::new(), None);
        }
        if self.syntax != Syntax::Xml && self.syntax != Syntax::Xsl {
            nodes.iter_mut().for_each(free_labels);
        }
        nodes
    }

    /// Puts the elements of a snippet in the place of an element with its name. `open` are the snippets that are
    /// being resolved: one that names itself, such as `img`, is an element then.
    fn snippets<'s>(&'s self, nodes: Vec<Node>, open: &mut Vec<&'s str>, turns: &mut Vec<Turn>) -> Vec<Node> {
        let mut out = Vec::with_capacity(nodes.len());
        for mut node in nodes {
            let turn = node.turn;
            turns.extend(turn);
            let children = std::mem::take(&mut node.children);
            let snippet = node.name.as_ref().and_then(|name| self.snippets.get(name)).map(String::as_str);
            let found = snippet.filter(|snippet| !open.contains(snippet)).and_then(|snippet| {
                // A wrong snippet of the person leaves the element as it is.
                Some((snippet, read(snippet, self.syntax == Syntax::Jsx).ok()?))
            });
            let mut made = match found {
                None => vec![node],
                Some((snippet, items)) => {
                    let mut unroll = Unroll::new(&self.settings.variables, None, false);
                    unroll.turns.clone_from(turns);
                    open.push(snippet);
                    let mut made = self.snippets(unroll.all(&items), open, turns);
                    open.pop();
                    for top in &mut made {
                        if let Some(attributes) = &node.attributes {
                            let all = top.attributes.get_or_insert_default();
                            let at = if self.settings.typed_attributes_first { 0 } else { all.len() };
                            all.splice(at..at, attributes.iter().cloned());
                        }
                        top.closed |= node.closed;
                        top.turn = turn.or(top.turn);
                        if node.text.is_some() {
                            top.text.clone_from(&node.text);
                        }
                    }
                    made
                }
            };
            let children = self.snippets(children, open, turns);
            match made.last_mut() {
                Some(last) => last.deepest().children.extend(children),
                None => made = children,
            }
            out.append(&mut made);
            if turn.is_some() {
                turns.pop();
            }
        }
        out
    }

    /// `above` are the names and the block classes of the elements around it, the outermost first. `turn` is the
    /// nearest repetition.
    fn finish(&self, node: &mut Node, above: &mut Vec<(String, Option<String>)>, turn: Option<Turn>) {
        let turn = node.turn.or(turn);
        let parent = above.last().map_or("", |(name, _)| name.as_str()).to_owned();
        if let Some(words) = node.name.as_deref().and_then(lorem::Words::of) {
            let is_first = turn.is_none_or(|turn| turn.number == 0);
            node.text = Some(vec![Value::Text(words.write(is_first))]);
            node.attributes = None;
            node.name = (node.turn.is_some() && !above.is_empty()).then(|| implied(&parent).to_owned());
        } else if node.name.is_none() && node.attributes.is_some() {
            node.name = Some(implied(&parent).to_owned());
        }
        if let Some(attributes) = node.attributes.take() {
            node.attributes = Some(merge(attributes, self.settings.typed_attributes_first));
        }
        if self.syntax == Syntax::Xsl
            && matches!(node.name.as_deref(), Some("xsl:variable" | "xsl:with-param"))
            && (!node.children.is_empty() || node.text.is_some())
        {
            node.attributes.iter_mut().for_each(|attributes| attributes.retain(|own| own.name != "select"));
        }
        let block = if self.bem { bem(node, above, self.settings) } else { None };
        if node.children.is_empty() {
            return;
        }
        // A text between two elements does not count as an element around them.
        let named = node.name.clone().map(|name| above.push((name.to_lowercase(), block)));
        for child in &mut node.children {
            self.finish(child, above, turn);
        }
        if named.is_some() {
            above.pop();
        }
    }
}

/// The element that stands in another one without being named.
fn implied(parent: &str) -> &'static str {
    match parent {
        "p" => "span",
        "ul" | "ol" => "li",
        "table" | "tbody" | "thead" | "tfoot" => "tr",
        "tr" => "td",
        "colgroup" => "col",
        "select" | "optgroup" => "option",
        "audio" | "video" => "source",
        "object" => "param",
        "map" => "area",
        parent if is_inline(parent) => "span",
        _ => "div",
    }
}

/// One attribute for each name. The classes come together; else the last value counts, or with
/// `first_counts` the first.
fn merge(attributes: Vec<Attribute>, first_counts: bool) -> Vec<Attribute> {
    let mut out: Vec<Attribute> = Vec::with_capacity(attributes.len());
    for new in attributes.into_iter().filter(|attribute| !attribute.name.is_empty()) {
        let Some(old) = out.iter_mut().find(|old| old.name == new.name) else {
            out.push(new);
            continue;
        };
        match (&mut old.value, new.value) {
            (Some(value), Some(more)) if new.name == "class" && !value.is_empty() && !more.is_empty() => {
                value.push(Value::Text(" ".to_owned()));
                value.extend(more);
                // Neighbouring texts are one, so that a class can be looked at as a whole.
                *value = joined(std::mem::take(value));
            }
            (Some(_), _) if first_counts => {}
            (value, Some(new)) => *value = Some(new),
            (_, None) => {}
        }
        if old.quote != Quote::Braces {
            old.quote = new.quote;
        }
        old.boolean |= new.boolean;
        old.implied |= new.implied;
    }
    out
}

fn joined(values: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(values.len());
    for value in values {
        match (out.last_mut(), value) {
            (Some(Value::Text(last)), Value::Text(text)) => last.push_str(&text),
            (_, value) => out.push(value),
        }
    }
    out
}

/// A label around its field needs no `for`, and the field no `id` for it.
fn free_labels(node: &mut Node) {
    fn is_empty(attribute: &Attribute) -> bool {
        let named = |value: &Value| match value {
            Value::Text(text) | Value::Field { name: text, .. } => !text.is_empty(),
        };
        !attribute.value.iter().flatten().any(named)
    }
    fn drop_empty(node: &mut Node, name: &str) {
        if let Some(attributes) = &mut node.attributes {
            attributes.retain(|own| own.name != name || !is_empty(own));
        }
    }
    /// The first field in the label.
    fn field(nodes: &mut [Node]) -> Option<&mut Node> {
        nodes.iter_mut().find_map(|node| {
            if matches!(node.name.as_deref(), Some("input" | "textarea")) { Some(node) } else { field(&mut node.children) }
        })
    }
    if node.name.as_deref() == Some("label") {
        if let Some(field) = field(&mut node.children) {
            drop_empty(field, "id");
            drop_empty(node, "for");
        }
    }
    node.children.iter_mut().for_each(free_labels);
}

/// Cuts the marks of one kind and the name after them from the start of a class.
fn short(class: &str, mark: char) -> Option<(usize, &str, &str)> {
    let name = class.trim_start_matches(mark);
    let marks = class.len() - name.len();
    let letter = |ch: char| ch.is_ascii_alphanumeric() || ch == '-' || (mark == '_' && ch == '_');
    let end = name.find(|ch| !letter(ch)).unwrap_or(name.len());
    (marks > 0 && name.starts_with(|ch: char| ch.is_ascii_alphanumeric())).then(|| (marks, &name[..end], &name[end..]))
}

/// Writes out the classes of the BEM method: `-e` is an element and `_m` a modifier of the block around it. Returns
/// the block that the element opens.
fn bem(node: &mut Node, above: &[(String, Option<String>)], settings: &Settings) -> Option<String> {
    let class = node.attributes.iter_mut().flatten().find(|own| own.name == "class")?;
    let [Value::Text(text)] = &mut class.value.as_mut()?[..] else { return None };
    let mut classes: Vec<&str> = Vec::new();
    for class in text.split_whitespace() {
        match class.find('_') {
            // `b_m` is `b` with the modifier `_m`.
            Some(at) if at > 0 && !class.starts_with('-') => classes.extend([&class[..at], &class[at..]]),
            _ => classes.push(class),
        }
    }
    let own = || classes.iter().take_while(|class| short(class, '-').is_none() && short(class, '_').is_none());
    let letter = |class: &str| class.starts_with(|ch: char| ch.is_ascii_alphabetic());
    let block = own()
        .find(|class| letter(class) && class[1..].starts_with('-'))
        .or_else(|| own().find(|class| letter(class)))
        .map(|class| (*class).to_owned());
    // One mark is the nearest block, its own included; each further mark starts one element higher.
    let around = |marks: usize| {
        let blocks: Vec<_> = above.iter().map(|(_, block)| block.as_ref()).chain([block.as_ref()]).collect();
        let from = (blocks.len() + 1).saturating_sub(marks).clamp(1, blocks.len());
        blocks[..from].iter().rev().find_map(|block| *block).cloned().unwrap_or_default()
    };
    let mut out: Vec<String> = Vec::new();
    for class in &classes {
        let (mut rest, mut base) = (*class, None);
        if let Some((marks, name, after)) = short(rest, '-') {
            let element = format!("{}{}{name}", around(marks), settings.element_separator);
            out.push(element.clone());
            (base, rest) = (Some(element), after);
        }
        if let Some((marks, name, after)) = short(rest, '_') {
            let base = base.clone().unwrap_or_else(|| around(marks));
            out.push(base.clone());
            out.push(format!("{base}{}{name}", settings.modifier_separator));
            rest = after;
        }
        if rest == *class {
            out.push(rest.to_owned());
        }
    }
    let mut once: Vec<String> = Vec::new();
    for class in out.into_iter().filter(|class| !class.is_empty()) {
        if !once.contains(&class) {
            once.push(class);
        }
    }
    *text = once.join(" ");
    block
}
