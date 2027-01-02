//! From the typed text to a [`Node`]. It is read while the person types, so a quote or bracket that is still open ends at
//! the end of the text.

use crate::term::{Kind, Term};
use crate::{Node, Part, Value};

const PARTS: [(&str, Part); 10] = [
    ("file:", Part::File),
    ("path:", Part::Path),
    ("content:", Part::Content),
    ("tag:", Part::Tag),
    ("line:", Part::Line),
    ("block:", Part::Block),
    ("section:", Part::Section),
    ("task:", Part::Task),
    ("task-todo:", Part::TaskTodo),
    ("task-done:", Part::TaskDone),
];

/// Brackets inside brackets; nobody types more.
const DEEPEST: usize = 64;

pub(crate) fn read(typed: &str, match_case: bool) -> Result<Node, String> {
    let mut reader = Reader { rest: typed, depth: 0 };
    let mut all = Vec::new();
    loop {
        all.push(reader.any(match_case, None)?);
        // A bracket that closes nothing.
        match reader.rest.strip_prefix([')', ']']) {
            Some(rest) => reader.rest = rest,
            None => break,
        }
    }
    Ok(one(all, Node::All))
}

struct Reader<'a> {
    rest: &'a str,
    depth: usize,
}

/// Several as one; without the ones that say nothing.
fn one(mut nodes: Vec<Node>, several: fn(Vec<Node>) -> Node) -> Node {
    nodes.retain(|node| !matches!(node, Node::All(all) if all.is_empty()));
    match nodes.len() {
        0 => Node::All(nodes),
        1 => nodes.remove(0),
        _ => several(nodes),
    }
}

impl Reader<'_> {
    fn skip_blanks(&mut self) {
        self.rest = self.rest.trim_start();
    }

    /// A word that stands alone, such as OR.
    fn takes_word(&mut self, word: &str) -> bool {
        let after = self.rest.strip_prefix(word);
        let after = after.filter(|after| after.is_empty() || after.starts_with([' ', '\t', '\n', '(', ')', '"', ']']));
        if let Some(after) = after {
            self.rest = after;
        }
        after.is_some()
    }

    /// Until `close`, or a bracket that closes something around it. OR binds less than words beside each other.
    fn any(&mut self, match_case: bool, close: Option<char>) -> Result<Node, String> {
        let (mut any, mut all) = (Vec::new(), Vec::new());
        loop {
            self.skip_blanks();
            if self.rest.is_empty() || self.rest.starts_with(')') || (close == Some(']') && self.rest.starts_with(']')) {
                break;
            }
            if self.takes_word("OR") {
                any.push(one(std::mem::take(&mut all), Node::All));
            } else if !self.takes_word("AND") {
                all.push(self.one(match_case, close)?);
            }
        }
        any.push(one(all, Node::All));
        Ok(one(any, Node::Any))
    }

    fn inside(&mut self, match_case: bool, close: char) -> Result<Node, String> {
        if self.depth >= DEEPEST {
            return Err("There are too many brackets inside each other.".to_owned());
        }
        self.depth += 1;
        let inside = self.any(match_case, Some(close))?;
        self.depth -= 1;
        self.rest = self.rest.strip_prefix(close).unwrap_or(self.rest);
        Ok(inside)
    }

    fn one(&mut self, match_case: bool, close: Option<char>) -> Result<Node, String> {
        let mut denied = false;
        while let Some(rest) = self.rest.strip_prefix('-').filter(|rest| !rest.is_empty() && !rest.starts_with(char::is_whitespace)) {
            (self.rest, denied) = (rest, !denied);
        }
        let node = self.plain(match_case, close)?;
        let says_nothing = matches!(&node, Node::All(all) if all.is_empty());
        Ok(if denied && !says_nothing { Node::Not(Box::new(node)) } else { node })
    }

    fn plain(&mut self, match_case: bool, close: Option<char>) -> Result<Node, String> {
        if let Some(rest) = self.rest.strip_prefix('(') {
            self.rest = rest;
            return self.inside(match_case, ')');
        }
        if self.rest.starts_with('[') && !self.rest.starts_with("[[") {
            self.rest = &self.rest[1..];
            return self.property(match_case);
        }
        if let Some(case) = self.operator("match-case:").then_some(true).or(self.operator("ignore-case:").then_some(false)) {
            return self.of_operator(case, close);
        }
        if let Some((_, part)) = PARTS.into_iter().find(|(name, _)| self.operator(name)) {
            let inside = self.of_operator(match_case, close)?;
            let says_nothing = matches!(&inside, Node::All(all) if all.is_empty());
            return Ok(if says_nothing { inside } else { Node::In(part, Box::new(inside)) });
        }
        self.term(match_case, close).map(Node::Text)
    }

    fn operator(&mut self, name: &str) -> bool {
        let is_it = self.rest.get(..name.len()).is_some_and(|start| start.eq_ignore_ascii_case(name));
        if is_it {
            self.rest = &self.rest[name.len()..];
        }
        is_it
    }

    /// What an operator is about: one word, phrase, pattern or bracket.
    fn of_operator(&mut self, match_case: bool, close: Option<char>) -> Result<Node, String> {
        self.skip_blanks();
        if self.rest.is_empty() || self.rest.starts_with([')', ']']) {
            return Ok(Node::All(Vec::new()));
        }
        self.one(match_case, close)
    }

    fn term(&mut self, match_case: bool, close: Option<char>) -> Result<Term, String> {
        if let Some(rest) = self.rest.strip_prefix('"') {
            let (phrase, rest) = until(rest, '"').unwrap_or_else(|| (rest.to_owned(), ""));
            self.rest = rest;
            return Term::new(phrase, Kind::Phrase, match_case);
        }
        if let Some((pattern, rest)) = self.rest.strip_prefix('/').and_then(|rest| until(rest, '/')) {
            let ends = rest.is_empty() || rest.starts_with(|next: char| next.is_whitespace() || ")]".contains(next));
            if ends && !pattern.is_empty() {
                self.rest = rest;
                return Term::new(pattern, Kind::Pattern, match_case);
            }
        }
        // The name of a link can have blanks in it.
        let link = self.rest.starts_with("[[").then(|| self.rest.find("]]")).flatten().map(|end| end + 2);
        let ends = |letter: char| {
            letter.is_whitespace() || "()\"".contains(letter) || (close == Some(']') && letter == ']')
        };
        let end = link.or_else(|| self.rest.find(ends)).unwrap_or(self.rest.len());
        // A letter that begins nothing here.
        let end = end.max(self.rest.chars().next().map_or(0, char::len_utf8));
        let (word, rest) = self.rest.split_at(end);
        let word = word.to_owned();
        self.rest = rest;
        Term::new(word, Kind::Word, match_case)
    }

    /// After the `[`: a name, and perhaps a colon and what it has to hold.
    fn property(&mut self, match_case: bool) -> Result<Node, String> {
        self.skip_blanks();
        let name = match self.rest.chars().next() {
            Some('"' | '/' | '(') => self.one(match_case, Some(']'))?,
            // A name can have blanks in it.
            _ => {
                let end = self.rest.find([':', ']']).unwrap_or(self.rest.len());
                let (name, rest) = self.rest.split_at(end);
                let name = name.trim().to_owned();
                self.rest = rest;
                Node::Text(Term::new(name, Kind::Word, match_case)?)
            }
        };
        self.skip_blanks();
        let value = match self.rest.strip_prefix(':') {
            Some(rest) => {
                self.rest = rest.trim_start();
                self.value(match_case)?
            }
            None => Value::Anything,
        };
        let end = self.rest.find(']').map_or(self.rest.len(), |end| end + 1);
        self.rest = &self.rest[end..];
        Ok(Node::Property(Box::new(name), value))
    }

    fn value(&mut self, match_case: bool) -> Result<Value, String> {
        let end = self.rest.find(']').unwrap_or(self.rest.len());
        let whole = self.rest[..end].trim();
        let value = match whole.chars().next() {
            None => Value::Anything,
            Some('<') => Value::Less(whole[1..].trim().to_owned()),
            Some('>') => Value::Greater(whole[1..].trim().to_owned()),
            _ if whole.eq_ignore_ascii_case("null") => Value::Empty,
            _ => {
                let mut all = Vec::new();
                // A colon in a value, as in a time, is a letter like another.
                while !self.rest.is_empty() && !self.rest.starts_with(']') {
                    all.push(self.any(match_case, Some(']'))?);
                    self.rest = self.rest.strip_prefix(')').unwrap_or(self.rest);
                }
                return Ok(Value::Fits(Box::new(one(all, Node::All))));
            }
        };
        self.rest = &self.rest[end..];
        Ok(value)
    }
}

/// The text before `close`, and what comes after it. A backslash before `close` makes it a letter
/// like another; before anything else it stays.
fn until(text: &str, close: char) -> Option<(String, &str)> {
    let (mut out, mut letters) = (String::new(), text.char_indices());
    while let Some((at, letter)) = letters.next() {
        if letter == close {
            return Some((out, &text[at + close.len_utf8()..]));
        }
        if letter != '\\' {
            out.push(letter);
            continue;
        }
        match letters.next() {
            Some((_, next)) if next == close => out.push(next),
            Some((_, next)) => {
                out.push(letter);
                out.push(next);
            }
            None => out.push(letter),
        }
    }
    None
}
