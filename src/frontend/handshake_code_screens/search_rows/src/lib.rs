//! What every page with search results is made of: the line with the marked match, and short ways to write a field, a
//! button and a list of `handshake_page_view`.

use std::ops::Range;
use std::rc::Rc;

use handshake_page_view::{Block, Button, Field, List, Look, Row, Words};

pub fn many(count: usize, one: &str, more: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { more })
}

/// On one line.
fn flat(text: &str) -> String {
    text.replace("\r\n", "\u{23ce}").replace('\n', "\u{23ce}").replace('\t', "    ")
}

/// A line of a text with a match in it: its number, counted from 1, when that is shown, the shown text, the bytes of the match in that, and
/// what comes instead of it.
pub fn match_words(line: Option<usize>, shown: &str, found: Range<usize>, new: Option<&str>) -> Vec<Words> {
    let (before, rest) = shown.split_at(found.start);
    let (matched, after) = rest.split_at(found.len());
    let mut words: Vec<_> = line.map(|line| Words::new(format!("{line}  "), Look::Quiet)).into_iter().collect();
    words.extend([
        Words::new(flat(before.trim_start()), Look::Code),
        Words::new(flat(matched), if new.is_some() { Look::Old } else { Look::Found }),
    ]);
    words.extend(new.map(|new| Words::new(flat(new), Look::New)));
    words.push(Words::new(flat(after.trim_end()), Look::Code));
    words
}

pub fn button(id: &str, label: &str, disabled: Option<&str>) -> Button {
    Button {
        id: id.to_owned(),
        label: label.to_owned(),
        name: label.to_owned(),
        ask: None,
        disabled: disabled.map(str::to_owned),
        on: None,
    }
}

pub fn toggle(id: &str, label: &str, name: &str, on: bool) -> Button {
    Button { name: name.to_owned(), on: Some(on), ..button(id, label, None) }
}

pub fn field(id: &str, name: &str, value: &str, hint: &str) -> Block {
    Block::Field(Field {
        id: id.to_owned(),
        name: name.to_owned(),
        value: value.to_owned(),
        hint: hint.to_owned(),
        error: None,
    })
}

pub fn list(id: &str, name: &str, rows: Rc<Vec<Row>>, selected: Option<usize>, shown: usize) -> Block {
    Block::List(List {
        id: id.to_owned(),
        name: name.to_owned(),
        rows: rows.len(),
        selected,
        shown,
        field: None,
        row: Rc::new(move |row| rows.get(row).cloned().unwrap_or_default()),
    })
}
