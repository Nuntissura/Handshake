use std::ops::Range;

use serde_json::Value as Json;

use crate::note::Note;
use crate::term::{Kind, Term};
use crate::{Node, Part, Query, Value};

/// Where a note fits, in order and without doubles.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Found {
    /// In the text.
    pub text: Vec<Range<usize>>,
    /// In `folder/title.md`.
    pub path: Vec<Range<usize>>,
}

/// What a word is looked for in.
#[derive(Clone)]
enum In<'a> {
    /// The text and the name.
    Note,
    /// This part of the name.
    Path(Range<usize>),
    Text(Range<usize>),
    /// The tags that stand here.
    Tags(Range<usize>),
    Values(&'a [String]),
    /// The name of a property.
    Name(&'a str),
}

impl Query {
    /// `None` when the note does not fit.
    pub fn find(&self, note: &Note) -> Option<Found> {
        let mut found = Found::default();
        if !look(note, &self.root, &In::Note, &mut found) {
            return None;
        }
        tidy(&mut found.text);
        tidy(&mut found.path);
        Some(found)
    }
}

fn tidy(places: &mut Vec<Range<usize>>) {
    places.sort_by_key(|place| (place.start, std::cmp::Reverse(place.end)));
    places.dedup_by(|next, before| {
        let inside = next.start < before.end;
        if inside {
            before.end = before.end.max(next.end);
        }
        inside
    });
}

fn look(note: &Note, node: &Node, place: &In, found: &mut Found) -> bool {
    match node {
        Node::Text(term) => look_for(note, term, place, found),
        Node::All(all) => {
            let before = (found.text.len(), found.path.len());
            let fits = all.iter().all(|node| look(note, node, place, found));
            if !fits {
                found.text.truncate(before.0);
                found.path.truncate(before.1);
            }
            fits
        }
        Node::Any(any) => any.iter().fold(false, |fits, node| look(note, node, place, found) || fits),
        Node::Not(node) => !look(note, node, place, &mut Found::default()),
        Node::In(part, node) => look_in(note, *part, node, place, found),
        Node::Property(name, value) => look_at_properties(note, name, value, found),
    }
}

fn look_for(note: &Note, term: &Term, place: &In, found: &mut Found) -> bool {
    match place {
        In::Note => {
            let in_text = term.places(note.text(), 0, &mut found.text);
            // Without `.md`, or the word "md" would find every note.
            let name = &note.path()[..note.path().len() - ".md".len()];
            term.places(name, 0, &mut found.path) || in_text
        }
        In::Path(range) => term.places(&note.path()[range.clone()], range.start, &mut found.path),
        In::Text(range) => term.places(&note.text()[range.clone()], range.start, &mut found.text),
        In::Tags(range) => {
            let tags = note.structure().tags.iter();
            let fit = tags.filter(|(at, tag)| range.start <= at.start && at.end <= range.end && term.is_tag(tag));
            let before = found.text.len();
            found.text.extend(fit.map(|(at, _)| at.clone()));
            found.text.len() > before
        }
        In::Values(values) => values.iter().any(|value| match term.kind {
            Kind::Phrase => term.is(value),
            _ => term.is_in(value),
        }),
        In::Name(name) => term.is(name),
    }
}

fn look_in(note: &Note, part: Part, node: &Node, place: &In, found: &mut Found) -> bool {
    let (all, title) = (0..note.text().len(), note.title_at()..note.path().len());
    let within = match place {
        In::Text(range) | In::Tags(range) => range.clone(),
        _ => all,
    };
    let parts: Vec<Range<usize>> = match part {
        Part::File => return look(note, node, &In::Path(title), found),
        Part::Path => return look(note, node, &In::Path(0..note.path().len()), found),
        Part::Content => return look(note, node, &In::Text(within), found),
        Part::Tag => return look(note, node, &In::Tags(within), found),
        Part::Line => lines(note.text(), within.clone()),
        Part::Block => note.structure().blocks.clone(),
        Part::Section => note.structure().sections.clone(),
        Part::Task | Part::TaskTodo | Part::TaskDone => {
            let tasks = note.structure().tasks.iter();
            let wanted = tasks.filter(|(_, done)| match part {
                Part::TaskTodo => !done,
                Part::TaskDone => *done,
                _ => true,
            });
            wanted.map(|(range, _)| range.clone()).collect()
        }
    };
    let mut fits = false;
    for range in parts.into_iter().filter(|range| within.start <= range.start && range.end <= within.end) {
        let before = found.text.len();
        if look(note, node, &In::Text(range.clone()), found) {
            fits = true;
            // It fits without a word of its own, as `task-todo:""` does: then its first line is the place.
            if found.text.len() == before {
                found.text.extend(first_line(note.text(), range));
            }
        }
    }
    fits
}

fn lines(text: &str, within: Range<usize>) -> Vec<Range<usize>> {
    let mut at = within.start;
    let line = |line: &str| {
        let start = at;
        at += line.len();
        start..start + line.trim_end_matches(['\n', '\r']).len()
    };
    text[within].split_inclusive('\n').map(line).collect()
}

fn first_line(text: &str, range: Range<usize>) -> Option<Range<usize>> {
    let part = &text[range.clone()];
    let start = range.start + part.len() - part.trim_start().len();
    let line = part.trim_start().lines().next()?.trim_end();
    (!line.is_empty()).then(|| start..start + line.len())
}

fn look_at_properties(note: &Note, name: &Node, value: &Value, found: &mut Found) -> bool {
    let mut fits = false;
    for (place, its_name, its_value) in &note.structure().properties {
        if look(note, name, &In::Name(its_name), &mut Found::default()) && holds(note, value, its_value) {
            fits = true;
            found.text.push(place.clone());
        }
    }
    fits
}

fn holds(note: &Note, wanted: &Value, value: &Json) -> bool {
    match wanted {
        Value::Anything => true,
        Value::Empty => value.is_null(),
        Value::Less(limit) => words(value).iter().any(|value| compare(value, limit).is_some_and(|order| order.is_lt())),
        Value::Greater(limit) => words(value).iter().any(|value| compare(value, limit).is_some_and(|order| order.is_gt())),
        Value::Fits(node) => look(note, node, &In::Values(&words(value)), &mut Found::default()),
    }
}

/// The value, or each one of a list, as the person reads it.
fn words(value: &Json) -> Vec<String> {
    match value {
        Json::Null => Vec::new(),
        Json::String(text) => vec![text.clone()],
        Json::Array(all) => all.iter().flat_map(words).collect(),
        other => vec![other.to_string()],
    }
}

/// As numbers, or as dates, which are written from the year to the second.
fn compare(value: &str, limit: &str) -> Option<std::cmp::Ordering> {
    if let (Ok(value), Ok(limit)) = (value.trim().parse::<f64>(), limit.parse::<f64>()) {
        return value.partial_cmp(&limit);
    }
    let is_date = |text: &str| {
        let bytes = text.as_bytes();
        bytes.len() >= 7 && bytes[4] == b'-' && bytes[..4].iter().all(u8::is_ascii_digit)
    };
    (is_date(value) && is_date(limit)).then(|| value.replace(' ', "T").cmp(&limit.replace(' ', "T")))
}
