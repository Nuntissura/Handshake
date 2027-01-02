//! The elements of an abbreviation after its repetitions, with their numbers and the wrapped text.

use std::collections::BTreeMap;

use crate::abbreviation::{AttributeRead, Element, Item, Part, Parts, Quote, Times};

/// A piece of a value that is written.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    Text(String),
    Field { index: u32, name: String },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Attribute {
    /// Empty for a value without a name.
    pub name: String,
    pub value: Option<Vec<Value>>,
    pub quote: Quote,
    pub boolean: bool,
    pub implied: bool,
    pub double: bool,
}

/// One repetition: its number from 0, and how many there are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Turn {
    pub number: usize,
    pub of: usize,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Node {
    /// `None` for a text.
    pub name: Option<String>,
    pub attributes: Option<Vec<Attribute>>,
    pub text: Option<Vec<Value>>,
    pub children: Vec<Node>,
    pub closed: bool,
    /// The repetition that this very element is in.
    pub turn: Option<Turn>,
}

impl Node {
    /// Has no name and no attributes, so that it is only a text.
    pub fn is_text(&self) -> bool {
        self.name.is_none() && self.attributes.is_none()
    }

    pub fn has_field(&self) -> bool {
        self.text.iter().flatten().any(|value| matches!(value, Value::Field { .. }))
    }

    /// The last element at the deepest level, which takes a wrapped text.
    pub fn deepest(&mut self) -> &mut Self {
        if self.children.is_empty() {
            return self;
        }
        let last = self.children.len() - 1;
        self.children[last].deepest()
    }
}

/// Elements that one abbreviation can make, as in VS Code.
const MOST: usize = 1000;

pub(crate) struct Unroll<'a> {
    pub variables: &'a BTreeMap<String, String>,
    /// The lines to wrap.
    pub lines: Option<&'a [String]>,
    /// A wrapped address becomes the `href` of an `a`.
    pub links: bool,
    /// The repetitions around the present place, the outermost first.
    pub turns: Vec<Turn>,
    left: usize,
    /// The wrapped text has a place.
    placed: bool,
}

impl<'a> Unroll<'a> {
    pub fn new(variables: &'a BTreeMap<String, String>, lines: Option<&'a [String]>, links: bool) -> Self {
        Self { variables, lines, links, turns: Vec::new(), left: MOST, placed: false }
    }

    /// All elements, with the wrapped text in them.
    pub fn all(mut self, items: &[Item]) -> Vec<Node> {
        let mut nodes = Vec::new();
        self.items(items, None, &mut nodes);
        if let (Some(lines), false) = (self.lines, self.placed) {
            match nodes.last_mut() {
                Some(last) => insert(last.deepest(), &lines.join("\n"), self.links),
                None => nodes.push(Node { text: Some(vec![Value::Text(lines.join("\n"))]), ..Node::default() }),
            }
        }
        nodes
    }

    fn items(&mut self, items: &[Item], line: Option<&str>, out: &mut Vec<Node>) {
        for item in items {
            let times = match item {
                Item::Element(element) => element.times,
                Item::Group { times, .. } => *times,
            };
            self.repeat(times, line, out, |unroll, line, turn, out| match item {
                Item::Element(element) => unroll.element(element, line, turn, out),
                Item::Group { items, .. } => {
                    let from = out.len();
                    unroll.items(items, line, out);
                    for node in &mut out[from..] {
                        node.turn = node.turn.or(turn);
                    }
                }
            });
        }
    }

    fn repeat(
        &mut self,
        times: Times,
        line: Option<&str>,
        out: &mut Vec<Node>,
        one: impl Fn(&mut Self, Option<&str>, Option<Turn>, &mut Vec<Node>),
    ) {
        let Some(times) = times else { return one(self, line, None, out) };
        let lines: Vec<&str> = match (times, self.lines) {
            (None, Some(lines)) => lines.iter().map(|line| line.trim()).filter(|line| !line.is_empty()).collect(),
            _ => Vec::new(),
        };
        let of = times.unwrap_or(lines.len().max(1));
        for number in 0..of {
            if self.left == 0 {
                return;
            }
            let (turn, from) = (Turn { number, of }, out.len());
            self.turns.push(turn);
            let own = lines.get(number).copied();
            let placed = std::mem::take(&mut self.placed);
            one(self, own.or(line), Some(turn), out);
            if let (Some(own), false) = (own, self.placed) {
                if let Some(last) = out[from..].last_mut() {
                    insert(last.deepest(), own, self.links);
                }
                self.placed = true;
            }
            self.placed |= placed;
            self.turns.pop();
            self.left = self.left.saturating_sub(1);
        }
    }

    fn element(&mut self, element: &Element, line: Option<&str>, turn: Option<Turn>, out: &mut Vec<Node>) {
        let name = element.name.as_ref().map(|name| self.plain(name, line));
        let attributes = element
            .attributes
            .as_ref()
            .map(|attributes| attributes.iter().map(|attribute| self.attribute(attribute, line)).collect());
        let text = element.text.as_ref().map(|text| self.values(text, line));
        let mut node = Node { name, attributes, text, children: Vec::new(), closed: element.closed, turn };
        let mut children = Vec::new();
        self.items(&element.children, line, &mut children);
        // What comes under a bare text stands after it, unless the text has a place for it.
        if node.is_text() && !node.has_field() {
            out.push(node);
            out.extend(children);
        } else {
            node.children = children;
            out.push(node);
        }
    }

    fn attribute(&mut self, read: &AttributeRead, line: Option<&str>) -> Attribute {
        Attribute {
            name: read.name.as_ref().map_or_else(String::new, |name| self.plain(name, line)),
            value: read.value.as_ref().map(|value| self.values(value, line)),
            quote: read.quote,
            boolean: read.boolean,
            implied: read.implied,
            double: read.double,
        }
    }

    fn plain(&mut self, parts: &Parts, line: Option<&str>) -> String {
        let text = |value| match value {
            Value::Text(text) | Value::Field { name: text, .. } => text,
        };
        self.values(parts, line).into_iter().map(text).collect()
    }

    fn values(&mut self, parts: &Parts, line: Option<&str>) -> Vec<Value> {
        let mut out: Vec<Value> = Vec::new();
        for part in parts {
            let text = match part {
                Part::Text(text) => text.clone(),
                Part::Variable(name) => self.variables.get(name).unwrap_or(name).clone(),
                Part::Number { digits, backwards, from, outer } => {
                    format!("{:0>digits$}", self.number(*backwards, *from, *outer), digits = *digits)
                }
                Part::Wrapped => match (line, self.lines) {
                    (Some(line), _) => {
                        self.placed = true;
                        line.to_owned()
                    }
                    (None, Some(lines)) => {
                        self.placed = true;
                        lines.join("\n")
                    }
                    (None, None) => String::new(),
                },
                Part::Field { index, name } => {
                    out.push(Value::Field { index: *index, name: name.clone() });
                    continue;
                }
            };
            match out.last_mut() {
                Some(Value::Text(last)) => last.push_str(&text),
                _ => out.push(Value::Text(text)),
            }
        }
        out
    }

    /// The number that `$` stands for. With `outer` it goes on over that many repetitions around the own one.
    fn number(&self, backwards: bool, from: usize, outer: usize) -> usize {
        let mut turns = self.turns.iter().rev();
        let Some(own) = turns.next() else { return from };
        let mut number = if backwards { own.of - own.number - 1 } else { own.number };
        let mut times = own.of;
        for turn in turns.take(outer) {
            number += turn.number * times;
            times *= turn.of;
        }
        number + from
    }
}

/// The address that a text is, for `href`.
fn address(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() || text.contains(char::is_whitespace) {
        return None;
    }
    if text.contains("://") || text.starts_with("mailto:") {
        return Some(text.to_owned());
    }
    if text.starts_with("www.") {
        return Some(format!("http://{text}"));
    }
    let (name, host) = text.split_once('@')?;
    let is_mail = !name.is_empty() && host.contains('.') && !host.contains('@') && !host.starts_with('.');
    is_mail.then(|| format!("mailto:{text}"))
}

fn insert(node: &mut Node, text: &str, links: bool) {
    // A text that is a tag of its own is not an address.
    if links && node.name.as_deref() == Some("a") && !text.starts_with('<') {
        if let Some(address) = address(text) {
            let value = Some(vec![Value::Text(address)]);
            let attributes = node.attributes.get_or_insert_default();
            match attributes.iter_mut().find(|attribute| attribute.name == "href") {
                Some(href) => {
                    if href.value.is_none() {
                        href.value = value;
                    }
                }
                None => attributes.push(Attribute {
                    name: "href".to_owned(),
                    value,
                    quote: Quote::Double,
                    boolean: false,
                    implied: false,
                    double: false,
                }),
            }
        }
    }
    let values = node.text.get_or_insert_default();
    match values.last_mut() {
        Some(Value::Text(last)) => last.push_str(text),
        _ => values.push(Value::Text(text.to_owned())),
    }
}
