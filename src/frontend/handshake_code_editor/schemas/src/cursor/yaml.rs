//! By the indentation, as a person reads it. Inside `{}` or `[]`, and in a text over several lines, there is no answer.

use serde_json::Map;

use super::{Cursor, Step};
use crate::read::plain;

#[derive(Debug)]
enum Kind {
    Dash,
    /// With what stands behind the colon.
    Name(String, String),
}

#[derive(Debug)]
struct Entry {
    column: usize,
    kind: Kind,
}

/// The dashes and the name at the start of a line, and the column of what follows them.
fn entries(line: &str) -> (Vec<Entry>, usize) {
    let mut column = line.len() - line.trim_start_matches(' ').len();
    let mut found = Vec::new();
    while let Some(rest) = line[column..].strip_prefix('-').filter(|rest| rest.is_empty() || rest.starts_with(' ')) {
        found.push(Entry { column, kind: Kind::Dash });
        column = line.len() - rest.trim_start_matches(' ').len();
    }
    if let Some((name, value)) = name_and_value(&line[column..]) {
        found.push(Entry { column, kind: Kind::Name(name, value) });
    }
    (found, column)
}

fn name_and_value(text: &str) -> Option<(String, String)> {
    if text.starts_with(['#', '{', '[', '|', '>', '&', '*', '!']) {
        return None;
    }
    let (name, rest) = match text.chars().next().filter(|first| ['"', '\''].contains(first)) {
        Some(quote) => {
            let end = text[1..].find(quote)? + 1;
            (&text[1..end], text[end + 1..].trim_start().strip_prefix(':')?)
        }
        None => {
            let end = text.match_indices(':').map(|(at, _)| at).find(|at| {
                text[at + 1..].chars().next().is_none_or(|next| next == ' ')
            })?;
            (text[..end].trim_end(), &text[end + 1..])
        }
    };
    let value = rest.find(" #").map_or(rest, |comment| &rest[..comment]);
    Some((name.to_owned(), value.trim().to_owned()))
}

/// A text over several lines begins behind it.
fn begins_text(entries: &[Entry], line: &str) -> Option<usize> {
    let (column, value) = match entries.last()? {
        Entry { column, kind: Kind::Name(_, value) } => (*column, value.as_str()),
        Entry { column, kind: Kind::Dash } => (*column, line[column + 1..].trim()),
    };
    let sign = value.trim_start_matches(|letter: char| letter == '!' || letter.is_alphanumeric()).trim_start();
    (value.starts_with(['|', '>']) || (value.starts_with('!') && sign.starts_with(['|', '>']))).then_some(column)
}

pub(crate) fn find(text: &str, at: usize) -> Option<Cursor> {
    let line_start = text[..at].rfind('\n').map_or(0, |end| end + 1);
    let current = text[..line_start].matches('\n').count();
    let lines: Vec<&str> = text.split('\n').map(|line| line.trim_end_matches('\r')).collect();
    let separates = |line: &&str| line.starts_with("---") || line.starts_with("...");
    let first = lines[..current].iter().rposition(separates).map_or(0, |line| line + 1);
    let last = lines[current..].iter().position(separates).map_or(lines.len(), |line| line + current);

    // Every dash and name of this document, by line.
    let mut all: Vec<(usize, Entry)> = Vec::new();
    let mut in_text: Option<usize> = None;
    for (number, line) in lines.iter().enumerate().take(last).skip(first) {
        let empty = line.trim().is_empty();
        let indent = line.len() - line.trim_start_matches(' ').len();
        if let Some(column) = in_text {
            if (empty && number != current) || indent > column {
                if number == current {
                    return None;
                }
                continue;
            }
            in_text = None;
        }
        if empty || line.trim_start().starts_with('#') {
            continue;
        }
        let (found, _) = entries(line);
        in_text = begins_text(&found, line);
        all.extend(found.into_iter().map(|entry| (number, entry)));
    }

    let line = lines[current];
    let caret = at - line_start;
    let before = line.get(..caret)?;
    if before.contains('\t') || before.trim_start().starts_with('#') || before.contains(" #") {
        return None;
    }
    let (here, mut column) = entries(line);
    if caret < column {
        column = caret;
    }
    let behind = &line[column.min(caret)..caret];
    let in_value = match here.last() {
        Some(Entry { kind: Kind::Name(..), column: start }) if caret > *start => {
            name_and_value(behind).map(|_| behind.rfind(": ").map_or(behind.len(), |colon| colon + 2))
        }
        _ => None,
    };
    let word_start = column.min(caret) + in_value.unwrap_or(0);
    let typed = &line[word_start..caret];
    // Flow lists, tags and anchors: not by indentation.
    if typed.starts_with(['{', '[', '&', '*', '!', '|', '>']) || (in_value.is_some() && behind.ends_with(':')) {
        return None;
    }
    let word = typed.trim_start_matches(['"', '\'']);
    let rest = &line[caret..];
    let word_end = caret + rest.find(|letter: char| letter == ':' || letter == '#' || letter.is_whitespace()).unwrap_or(rest.len());
    let has_colon = in_value.is_none() && line[word_end..].trim_start().starts_with(':');

    let mut path = Vec::new();
    let mut beside = Map::new();
    if in_value.is_some() {
        if let Some(Entry { kind: Kind::Name(name, _), .. }) = here.last() {
            path.push(Step::Name(name.clone()));
        }
    }
    // Upwards: what is further left holds what is further right. A list may stand right below its name.
    let (mut limit, mut same_column, mut beside_it) = (column, false, true);
    for (number, entry) in all.iter().rev().filter(|(number, _)| *number <= current) {
        let is_self = *number == current && entry.column >= column;
        match &entry.kind {
            _ if is_self => {}
            Kind::Dash if entry.column < limit => {
                path.push(Step::Item(0));
                (limit, same_column, beside_it) = (entry.column, true, false);
            }
            Kind::Dash if same_column && entry.column == limit => {
                if let Some(Step::Item(item)) = path.last_mut() {
                    *item += 1;
                }
            }
            Kind::Name(name, _) if entry.column < limit || (same_column && entry.column == limit) => {
                path.push(Step::Name(name.clone()));
                (limit, same_column, beside_it) = (entry.column, false, false);
            }
            Kind::Name(name, value) if beside_it && entry.column == column => {
                beside.insert(name.clone(), plain(value.trim_matches(['"', '\''])));
            }
            _ => {}
        }
    }
    path.reverse();
    for (_, entry) in all.iter().filter(|(number, _)| *number > current) {
        match &entry.kind {
            _ if entry.column < column => break,
            Kind::Name(name, value) if entry.column == column => {
                beside.insert(name.clone(), plain(value.trim_matches(['"', '\''])));
            }
            _ => {}
        }
    }
    let name = in_value.is_none();
    Some(Cursor {
        path,
        name,
        // Without a name beside it, a simple value can stand here too, such as in a list.
        value: !name || beside.is_empty(),
        beside,
        replace: line_start + word_start..line_start + word_end.max(caret),
        typed: word.to_owned(),
        quoted: false,
        has_colon,
    })
}
