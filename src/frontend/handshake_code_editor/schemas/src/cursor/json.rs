use std::ops::Range;

use serde_json::{Map, Value};

use super::{Cursor, Step};

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Kind {
    /// One of `{}[],:`.
    Sign(u8),
    /// With whether it has its second quote.
    Text(bool),
    Word,
    Comment,
}

/// The parts of a text, also of one with errors.
pub(crate) struct Tokens<'a> {
    text: &'a str,
    at: usize,
}

impl<'a> Tokens<'a> {
    pub(crate) fn of(text: &'a str) -> Self {
        Self { text, at: 0 }
    }

    /// The text that stands under `name` in the outermost object, and its place.
    pub(crate) fn top_value(self, name: &str) -> Option<(String, Range<usize>)> {
        let text = self.text;
        let mut depth = 0;
        let mut before: [Option<String>; 2] = [None, None];
        for (kind, range) in self {
            match kind {
                Kind::Sign(b'{' | b'[') => depth += 1,
                Kind::Sign(b'}' | b']') => depth -= 1,
                Kind::Sign(b':') => {
                    before = [before[1].take(), Some(":".to_owned())];
                    continue;
                }
                Kind::Text(true) => {
                    let value = serde_json::from_str::<String>(&text[range.clone()]).ok();
                    if depth == 1 && before[0].as_deref() == Some(name) && before[1].as_deref() == Some(":") {
                        return Some((value?, range));
                    }
                    before = [None, value];
                    continue;
                }
                Kind::Comment => continue,
                _ => {}
            }
            before = [None, None];
        }
        None
    }
}

impl Iterator for Tokens<'_> {
    type Item = (Kind, Range<usize>);

    fn next(&mut self) -> Option<Self::Item> {
        let bytes = self.text.as_bytes();
        while bytes.get(self.at).is_some_and(|byte| byte.is_ascii_whitespace()) {
            self.at += 1;
        }
        let start = self.at;
        let rest = &self.text[start..];
        let (kind, length) = match *bytes.get(start)? {
            sign @ (b'{' | b'}' | b'[' | b']' | b',' | b':') => (Kind::Sign(sign), 1),
            b'"' => {
                let mut length = 1;
                loop {
                    match bytes.get(start + length) {
                        Some(b'"') => break (Kind::Text(true), length + 1),
                        // A text that is not closed ends with its line.
                        None | Some(b'\r' | b'\n') => break (Kind::Text(false), length),
                        Some(b'\\') if !matches!(bytes.get(start + length + 1), None | Some(b'\r' | b'\n')) => length += 2,
                        Some(_) => length += 1,
                    }
                }
            }
            _ if rest.starts_with("//") => (Kind::Comment, rest.find(['\r', '\n']).unwrap_or(rest.len())),
            _ if rest.starts_with("/*") => (Kind::Comment, rest.find("*/").map_or(rest.len(), |end| end + 2)),
            _ => {
                let ends = |letter: char| letter.is_whitespace() || "{}[],:\"/".contains(letter);
                // At least one letter, so that it goes on after a lone slash.
                let first = rest.chars().next()?.len_utf8();
                (Kind::Word, rest[first..].find(ends).map_or(rest.len(), |end| end + first))
            }
        };
        self.at = (start + length).min(self.text.len());
        while !self.text.is_char_boundary(self.at) {
            self.at += 1;
        }
        Some((kind, start..self.at))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Expect {
    Name,
    Colon,
    Value,
    Comma,
}

#[derive(Debug)]
struct Frame {
    object: bool,
    expect: Expect,
    /// The last name, or the number of the item.
    name: String,
    item: usize,
    values: Map<String, Value>,
}

pub(crate) fn find(text: &str, at: usize) -> Option<Cursor> {
    // The outermost value is the one item of a frame of its own.
    let mut frames = vec![Frame { object: false, expect: Expect::Value, name: String::new(), item: 0, values: Map::new() }];
    let mut found: Option<(Cursor, usize)> = None;
    let mut waits_for_colon = false;
    for (kind, range) in Tokens::of(text) {
        let holds = match kind {
            Kind::Sign(_) => false,
            Kind::Text(true) => range.start < at && at < range.end,
            Kind::Text(false) | Kind::Word => range.start <= at && at <= range.end,
            Kind::Comment => range.start < at && at <= range.end,
        };
        if found.is_none() && (holds || range.start >= at) {
            if kind == Kind::Comment && holds {
                return None;
            }
            let token = holds.then(|| (range.clone(), kind.clone()));
            found = Some((cursor(text, at, &frames, token)?, frames.len()));
            waits_for_colon = holds;
            if !holds && kind == Kind::Sign(b':') {
                found.as_mut()?.0.has_colon = true;
            }
        } else if waits_for_colon && kind != Kind::Comment {
            waits_for_colon = false;
            found.as_mut()?.0.has_colon = kind == Kind::Sign(b':');
        }
        let depth = frames.len();
        let frame = frames.last_mut()?;
        match kind {
            Kind::Comment => {}
            Kind::Sign(sign @ (b'{' | b'[')) => {
                frame.expect = Expect::Comma;
                let object = sign == b'{';
                let expect = if object { Expect::Name } else { Expect::Value };
                frames.push(Frame { object, expect, name: String::new(), item: 0, values: Map::new() });
            }
            Kind::Sign(b'}' | b']') => {
                if let Some((cursor, _)) = found.take_if(|(_, level)| *level == depth) {
                    return Some(cursor);
                }
                if depth > 1 {
                    frames.pop();
                }
            }
            Kind::Sign(b':') => frame.expect = Expect::Value,
            Kind::Sign(_) => {
                frame.expect = if frame.object { Expect::Name } else { Expect::Value };
                frame.item += 1;
            }
            Kind::Text(_) | Kind::Word => {
                let value = serde_json::from_str::<Value>(&text[range]).unwrap_or_default();
                if frame.object && frame.expect == Expect::Name {
                    frame.name = value.as_str().unwrap_or_default().to_owned();
                    frame.expect = Expect::Colon;
                    if !holds {
                        frame.values.insert(frame.name.clone(), Value::Null);
                        if let Some((cursor, _)) = found.as_mut().filter(|(_, level)| *level == depth) {
                            cursor.beside.insert(frame.name.clone(), Value::Null);
                        }
                    }
                } else {
                    frame.expect = Expect::Comma;
                    if frame.object && !holds {
                        frame.values.insert(frame.name.clone(), value.clone());
                        if let Some((cursor, _)) = found.as_mut().filter(|(_, level)| *level == depth) {
                            cursor.beside.insert(frame.name.clone(), value);
                        }
                    }
                }
            }
        }
    }
    match found {
        Some((cursor, _)) => Some(cursor),
        None => cursor(text, at, &frames, None),
    }
}

fn cursor(text: &str, at: usize, frames: &[Frame], token: Option<(Range<usize>, Kind)>) -> Option<Cursor> {
    let (frame, around) = frames.split_last()?;
    let name = frame.object && frame.expect == Expect::Name;
    if !name && frame.expect != Expect::Value {
        return None;
    }
    let step = |frame: &Frame| if frame.object { Step::Name(frame.name.clone()) } else { Step::Item(frame.item) };
    // The frame around the outermost value is no step.
    let mut path: Vec<Step> = around.iter().skip(1).map(step).collect();
    if !name && !around.is_empty() {
        path.push(step(frame));
    }
    let (replace, typed, quoted) = match token {
        Some((range, Kind::Text(true))) => (range.start + 1..range.end - 1, &text[range.start + 1..at], true),
        Some((range, Kind::Text(false))) => (range.start..at.max(range.start), text[range.start..at].trim_start_matches('"'), false),
        Some((range, _)) => (range.clone(), &text[range.start..at], false),
        None => (at..at, "", false),
    };
    Some(Cursor {
        path,
        name,
        value: !name,
        beside: frame.values.clone(),
        replace,
        typed: typed.to_owned(),
        quoted,
        has_colon: false,
    })
}
