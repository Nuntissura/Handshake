use crate::term::{Kind, Term};
use crate::{Node, Part, Query, Value};

/// A line of [`Query::explain`]. What belongs to the line above it is deeper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub depth: usize,
    pub text: String,
}

impl Query {
    /// What is looked for, in words, a line for each part of it.
    pub fn explain(&self) -> Vec<Line> {
        let mut lines = Vec::new();
        explain(&self.root, "Text or name", 0, &mut lines);
        lines
    }
}

fn named(term: &Term) -> String {
    let case = if term.match_case { ", with these capitals" } else { "" };
    match term.kind {
        Kind::Word => format!("\u{201c}{}\u{201d}{case}", term.text),
        Kind::Phrase => format!("exactly \u{201c}{}\u{201d}{case}", term.text),
        Kind::Pattern => format!("the pattern /{}/{case}", term.text),
    }
}

/// `place` is what the words are looked for in.
fn explain(node: &Node, place: &str, depth: usize, lines: &mut Vec<Line>) {
    let (title, inside, place): (&str, Vec<&Node>, &str) = match node {
        Node::Text(term) => {
            let text = if place == "Tag" {
                format!("Has the tag {}, or one below it", named(term))
            } else {
                format!("{place} has {}", named(term))
            };
            return lines.push(Line { depth, text });
        }
        Node::All(all) => ("All of these:", all.iter().collect(), place),
        Node::Any(any) => ("At least one of these:", any.iter().collect(), place),
        Node::Not(node) => ("Not this:", vec![&**node], place),
        Node::In(part, node) => {
            let (title, place) = match part {
                Part::File => return explain(node, "Name of the file", depth, lines),
                Part::Path => return explain(node, "Folder or name", depth, lines),
                Part::Content => return explain(node, "Text", depth, lines),
                Part::Tag => return explain(node, "Tag", depth, lines),
                Part::Line => ("In one line:", "Line"),
                Part::Block => ("In one block:", "Block"),
                Part::Section => ("Between two headings:", "Section"),
                Part::Task => ("In one task:", "Task"),
                Part::TaskTodo => ("In one task that is not done:", "Task"),
                Part::TaskDone => ("In one task that is done:", "Task"),
            };
            (title, vec![&**node], place)
        }
        Node::Property(name, value) => {
            explain(name, "Name of a property", depth, lines);
            let text = match value {
                Value::Anything => return,
                Value::Empty => "It has no value".to_owned(),
                Value::Less(limit) => format!("Its value is less than {limit}"),
                Value::Greater(limit) => format!("Its value is greater than {limit}"),
                Value::Fits(node) => return explain(node, "Its value", depth + 1, lines),
            };
            return lines.push(Line { depth: depth + 1, text });
        }
    };
    lines.push(Line { depth, text: title.to_owned() });
    for node in inside {
        explain(node, place, depth + 1, lines);
    }
}
