//! Writes elements as HTML, with line breaks and indentation.

use crate::abbreviation::Quote;
use crate::look::Look;
use crate::pieces::Output;
use crate::resolve::is_inline;
use crate::tree::{Attribute, Node, Value};
use crate::{Closing, Settings, Syntax};

/// Attributes that stand without a value.
pub(crate) const BOOLEAN: &[&str] = &[
    "contenteditable", "seamless", "async", "autofocus", "autoplay", "checked", "controls", "defer", "disabled",
    "formnovalidate", "hidden", "ismap", "loop", "multiple", "muted", "novalidate", "readonly", "required", "reversed",
    "selected", "typemustmatch",
];
/// Words that cannot follow the dot in `styles.name`.
const RESERVED: &[&str] = &[
    "for", "while", "of", "async", "await", "const", "let", "var", "continue", "break", "debugger", "do", "export",
    "import", "in", "instanceof", "new", "return", "switch", "this", "throw", "try", "catch", "typeof", "void", "with",
    "yield",
];

pub(crate) struct Writer<'a> {
    pub settings: &'a Settings,
    pub look: Look,
    pub syntax: Syntax,
    /// Adds a comment with the id and the classes after an element.
    pub comments: bool,
}

/// Stands in a line of text, like an inline element.
fn inline(node: &Node) -> bool {
    match &node.name {
        Some(name) => is_inline(name),
        None => node.text.is_some() && node.attributes.is_none(),
    }
}

fn has_lines(values: &[Value]) -> bool {
    values.iter().any(|value| matches!(value, Value::Text(text) if text.contains(['\n', '\r'])))
}

/// Starts with a tag that is not inline.
fn starts_with_block(values: &[Value]) -> bool {
    let Some(Value::Text(text)) = values.first() else { return false };
    let Some(rest) = text.strip_prefix('<') else { return false };
    let end = rest.find(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '-' | ':' | '_'))).unwrap_or(rest.len());
    end > 0 && rest[end..].starts_with(|ch: char| ch == '>' || ch.is_whitespace()) && !is_inline(&rest[..end])
}

/// An implied attribute is written only when it has something.
pub(crate) fn shown(attribute: &Attribute) -> bool {
    !attribute.implied || attribute.quote != Quote::None || attribute.value.is_some()
}

impl Writer<'_> {
    pub fn all(&self, nodes: &[Node]) -> Output {
        let mut out = Output::default();
        self.siblings(nodes, None, &mut out);
        out
    }

    fn siblings(&self, nodes: &[Node], parent: Option<&Node>, out: &mut Output) {
        for at in 0..nodes.len() {
            self.node(nodes, at, parent, out);
        }
    }

    /// Whether an element starts on a line of its own.
    fn own_line(&self, nodes: &[Node], at: usize, parent: Option<&Node>) -> bool {
        let node = &nodes[at];
        if self.look.one_line || at == 0 && parent.is_none() || nodes.len() == 1 && parent.is_some_and(Node::is_text) {
            return false;
        }
        let beside = |at: Option<usize>| at.and_then(|at| nodes.get(at));
        let (before, after) = (beside(at.checked_sub(1)), beside(Some(at + 1)));
        if node.is_text() {
            let wraps = node.has_field() && !node.children.is_empty();
            let is_text = |other: Option<&Node>| other.is_some_and(Node::is_text);
            if is_text(before) || is_text(after) || wraps || node.text.as_deref().is_some_and(has_lines) {
                return true;
            }
        }
        if !inline(node) {
            return true;
        }
        let beside_block = match before {
            Some(before) => !inline(before),
            None => nodes.iter().any(|node| !inline(node)),
        };
        if beside_block {
            return true;
        }
        let most = self.look.inline_break;
        if most > 0 {
            let row = nodes[..at].iter().rev().take_while(|node| inline(node)).count()
                + nodes[at..].iter().take_while(|node| inline(node)).count();
            if row >= most {
                return true;
            }
        }
        (0..node.children.len()).any(|at| self.own_line(&node.children, at, Some(node)))
    }

    fn node(&self, nodes: &[Node], at: usize, parent: Option<&Node>, out: &mut Output) {
        let node = &nodes[at];
        let own_line = self.own_line(nodes, at, parent);
        // The content of a text is not indented, and neither is that of `html` as a rule.
        let is_indented = |parent: &Node| {
            !parent.is_text() && !parent.name.as_ref().is_some_and(|name| self.settings.not_indented.contains(name))
        };
        let deeper = usize::from(parent.is_some_and(is_indented));
        out.level += deeper;
        if own_line {
            out.line(out.level);
        }
        match &node.name {
            Some(name) => self.element(node, name, out),
            None => self.content(node, false, out),
        }
        if let Some(parent) = parent.filter(|_| own_line && at + 1 == nodes.len()) {
            out.line(out.level - usize::from(!parent.is_text()).min(out.level));
        }
        out.level -= deeper;
    }

    fn element(&self, node: &Node, name: &str, out: &mut Output) {
        let tag = self.look.tag_case.write(name);
        if self.comments {
            self.comment(node, &self.settings.comment.before, out);
        }
        out.raw(&format!("<{tag}"));
        for attribute in node.attributes.iter().flatten() {
            if shown(attribute) {
                self.attribute(attribute, out);
            }
        }
        if node.closed && node.children.is_empty() && node.text.is_none() {
            out.raw(match self.look.closing {
                Closing::Html => ">",
                Closing::Xhtml => " />",
                Closing::Xml => "/>",
            });
            return;
        }
        out.raw(">");
        self.content(node, self.settings.always_opened.iter().any(|own| own == name), out);
        out.raw(&format!("</{tag}>"));
        if self.comments {
            self.comment(node, &self.settings.comment.after, out);
        }
    }

    /// `open`: an empty element gets a line for its content.
    fn content(&self, node: &Node, open: bool, out: &mut Output) {
        let text = node.text.as_deref().unwrap_or_default();
        let field = text.iter().position(|value| matches!(value, Value::Field { .. }));
        if let (Some(field), false) = (field, node.children.is_empty()) {
            // The children stand in the place of the first field.
            out.values(&text[..field]);
            let lines = out.lines;
            self.siblings(&node.children, Some(node), out);
            let mut rest = text[field + 1..].to_vec();
            if let (Some(Value::Text(first)), true) = (rest.first_mut(), out.lines != lines) {
                *first = first.trim_start().to_owned();
            }
            out.values(&rest);
            return;
        }
        let is_empty = node.text.is_none() && node.children.is_empty();
        let on_lines = node.name.is_some() && (is_empty && open || has_lines(text) || starts_with_block(text));
        if on_lines {
            out.level += 1;
            out.line(out.level);
        }
        if is_empty {
            out.caret();
        } else {
            out.values(text);
        }
        if on_lines {
            out.level -= 1;
            out.line(out.level);
        }
        self.siblings(&node.children, Some(node), out);
    }

    fn attribute(&self, attribute: &Attribute, out: &mut Output) {
        let jsx = self.syntax == Syntax::Jsx;
        let name = self.look.attribute(&attribute.name, attribute.double);
        let mut value = attribute.value.clone();
        let mut in_braces = jsx && attribute.double;
        if let (Some(prefix), Some([Value::Text(text)])) =
            (self.look.prefix(&attribute.name, attribute.double), value.as_deref_mut())
        {
            let letter = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '$');
            let is_name = text.chars().all(letter)
                && !text.starts_with(|ch: char| ch.is_ascii_digit())
                && !RESERVED.contains(&text.as_str());
            *text = if is_name { format!("{prefix}.{text}") } else { format!("{prefix}['{text}']") };
            in_braces |= jsx;
        }
        out.raw(&format!(" {name}"));
        let is_boolean = attribute.boolean || BOOLEAN.contains(&attribute.name.to_ascii_lowercase().as_str());
        if value.is_none() && is_boolean {
            if self.look.short_booleans {
                // XML has no attribute without a value.
                if self.look.closing != Closing::Html {
                    out.raw(if self.look.single_quotes { "=''" } else { "=\"\"" });
                }
                return;
            }
            value = Some(vec![Value::Text(name)]);
        }
        let (open, close) = match attribute.quote {
            Quote::Braces => ("{", "}"),
            _ if in_braces => ("{", "}"),
            _ if self.look.single_quotes => ("'", "'"),
            _ => ("\"", "\""),
        };
        out.raw(&format!("={open}"));
        match &value {
            Some(value) => out.values(value),
            None => out.caret(),
        }
        out.raw(close);
    }

    fn comment(&self, node: &Node, text: &str, out: &mut Output) {
        let attributes = || node.attributes.iter().flatten();
        if !attributes().any(|own| self.settings.comment.triggers.contains(&own.name)) {
            return;
        }
        for part in parts(text) {
            match part {
                Part::Text(text) => out.text(text),
                Part::ValueOf { before, name, after } => {
                    let own = attributes().filter(|own| own.name.to_uppercase() == name);
                    if let Some(value) = own.filter_map(|own| own.value.as_deref()).last() {
                        out.text(before);
                        out.values(value);
                        out.text(after);
                    }
                }
            }
        }
    }
}

/// A part of the text of a comment.
enum Part<'t> {
    Text(&'t str),
    /// `[#ID]`
    ValueOf { before: &'t str, name: &'t str, after: &'t str },
}

fn parts(text: &str) -> Vec<Part<'_>> {
    let (mut out, mut from, mut at) = (Vec::new(), 0, 0);
    while let Some(open) = text[at..].find('[').map(|found| at + found) {
        at = open + 1;
        let Some((length, part)) = value_of(&text[at..]) else { continue };
        if from < open {
            out.push(Part::Text(&text[from..open]));
        }
        out.push(part);
        at += length;
        from = at;
    }
    if from < text.len() {
        out.push(Part::Text(&text[from..]));
    }
    out
}

/// Reads up to the bracket that closes, and gives how far that is. The name is the last one in capitals.
fn value_of(text: &str) -> Option<(usize, Part<'_>)> {
    let (mut depth, mut name, mut in_name) = (1, 0..0, false);
    for (at, ch) in text.char_indices() {
        let goes_on = ch.is_ascii_uppercase() || in_name && (ch.is_ascii_digit() || matches!(ch, '_' | '-'));
        if goes_on {
            name = if in_name { name.start..at + 1 } else { at..at + 1 };
        }
        in_name = goes_on;
        depth += i32::from(ch == '[') - i32::from(ch == ']');
        if depth == 0 {
            let (before, after) = (&text[..name.start], &text[name.end..at]);
            return Some((at + 1, Part::ValueOf { before, name: &text[name], after }));
        }
    }
    None
}
