//! Writes elements as Pug, Haml or Slim, where the indentation stands for the end of an element.

use crate::html::{shown, BOOLEAN};
use crate::look::Look;
use crate::pieces::Output;
use crate::tree::{Attribute, Node, Value};
use crate::{Closing, Syntax};

/// The signs of one of the languages.
struct Signs {
    name: &'static str,
    /// Around the attributes and between them.
    attributes: [&'static str; 3],
    /// Around each line of a text with several lines.
    line: [&'static str; 2],
    closed: &'static str,
}

const PUG: Signs = Signs { name: "", attributes: ["(", ", ", ")"], line: ["| ", ""], closed: "" };
const HAML: Signs = Signs { name: "%", attributes: ["(", " ", ")"], line: ["", " |"], closed: "/" };
const SLIM: Signs = Signs { name: "", attributes: [" ", " ", ""], line: ["| ", ""], closed: "/" };

pub(crate) fn write(nodes: &[Node], syntax: Syntax, look: &Look) -> Output {
    let signs = match syntax {
        Syntax::Haml => &HAML,
        Syntax::Slim => &SLIM,
        _ => &PUG,
    };
    let mut out = Output::default();
    siblings(nodes, true, signs, look, &mut out);
    out
}

fn siblings(nodes: &[Node], is_top: bool, signs: &Signs, look: &Look, out: &mut Output) {
    for (at, node) in nodes.iter().enumerate() {
        out.level += usize::from(!is_top);
        if !node.is_text() && !(is_top && at == 0) {
            out.line(out.level);
        }
        element(node, signs, look, out);
        out.level -= usize::from(!is_top);
    }
}

fn element(node: &Node, signs: &Signs, look: &Look, out: &mut Output) {
    let attributes = || node.attributes.iter().flatten();
    let is_short = |own: &&Attribute| matches!(own.name.as_str(), "id" | "class");
    if let Some(name) = &node.name {
        // `div` goes without saying before a class or an id.
        if name != "div" || !attributes().any(|own| is_short(&own)) {
            out.raw(&format!("{}{name}", signs.name));
        }
    }
    for own in attributes().filter(is_short) {
        let Some(value) = &own.value else { continue };
        out.raw(if own.name == "class" { "." } else { "#" });
        let dotted = value.iter().map(|value| match value {
            Value::Text(text) => Value::Text(text.split_whitespace().collect::<Vec<_>>().join(".")),
            field => field.clone(),
        });
        out.values(&dotted.collect::<Vec<_>>());
    }
    let others: Vec<&Attribute> = attributes().filter(|own| !is_short(own) && shown(own)).collect();
    let [open, between, close] = signs.attributes;
    for (at, own) in others.iter().enumerate() {
        out.raw(if at == 0 { open } else { between });
        out.raw(&look.attribute_case.write(&own.name));
        if own.value.is_none() && (own.boolean || BOOLEAN.contains(&own.name.to_ascii_lowercase().as_str())) {
            // Haml has no attribute without a value.
            out.raw(if signs.name == "%" && !look.short_booleans { "=true" } else { "" });
            continue;
        }
        let quote = if look.single_quotes { "='" } else { "=\"" };
        out.raw(quote);
        match &own.value {
            Some(value) => out.values(value),
            None => out.caret(),
        }
        out.raw(&quote[1..]);
    }
    if !others.is_empty() {
        out.raw(close);
    }
    if node.closed && node.text.is_none() && node.children.is_empty() {
        // Pug knows by itself which elements of HTML are empty, but not those of XML.
        out.raw(if look.closing == Closing::Xml { "/" } else { signs.closed });
        return;
    }
    content(node, signs, out);
    siblings(&node.children, false, signs, look, out);
}

fn content(node: &Node, signs: &Signs, out: &mut Output) {
    let space = if node.is_text() { "" } else { " " };
    let Some(text) = &node.text else {
        if node.children.is_empty() {
            out.raw(space);
            out.caret();
        }
        return;
    };
    let mut lines: Vec<Vec<Value>> = vec![Vec::new()];
    for value in text {
        let Value::Text(text) = value else {
            lines.last_mut().into_iter().for_each(|line| line.push(value.clone()));
            continue;
        };
        for (at, part) in text.lines().chain(text.ends_with('\n').then_some("")).enumerate() {
            if at > 0 {
                lines.push(Vec::new());
            }
            lines.last_mut().into_iter().for_each(|line| line.push(Value::Text(part.to_owned())));
        }
    }
    if lines.len() == 1 {
        out.raw(space);
        out.values(text);
        return;
    }
    let length = |line: &[Value]| -> usize {
        let one = |value: &Value| match value {
            Value::Text(text) | Value::Field { name: text, .. } => text.chars().count(),
        };
        line.iter().map(one).sum()
    };
    let longest = lines.iter().map(|line| length(line)).max().unwrap_or(0);
    out.level += 1;
    for line in &lines {
        out.line(out.level);
        out.raw(signs.line[0]);
        out.values(line);
        if !signs.line[1].is_empty() {
            out.raw(&format!("{}{}", " ".repeat(longest - length(line)), signs.line[1]));
        }
    }
    out.level -= 1;
}
