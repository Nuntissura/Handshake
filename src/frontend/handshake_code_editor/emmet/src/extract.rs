//! Finds the abbreviation before the cursor.

use std::ops::Range;

/// What may follow an abbreviation as `|c`, `|bem` and `|t`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Filters {
    /// Adds a comment with the id and the classes after each element.
    pub comments: bool,
    /// Writes out short classes of the BEM method.
    pub bem: bool,
    /// Takes the marks of a list from the lines that are wrapped.
    pub trim: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    pub abbreviation: String,
    /// The bytes in the line that the result takes the place of, with the filters.
    pub range: Range<usize>,
    pub filters: Filters,
}

/// Reads the filters at the end of a typed abbreviation, and what comes before them.
pub(crate) fn filters(text: &str) -> (&str, Filters) {
    let (mut text, mut filters) = (text, Filters::default());
    loop {
        text = if let Some(rest) = text.strip_suffix("|bem") {
            filters.bem = true;
            rest
        } else if let Some(rest) = text.strip_suffix("|c") {
            filters.comments = true;
            rest
        } else if let Some(rest) = text.strip_suffix("|t") {
            filters.trim = true;
            rest
        } else {
            return (text, filters);
        };
    }
}

fn in_abbreviation(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || "#.*:$-_!@%^+>/".contains(ch)
}

/// The start of the quoted text that ends right before `end`.
fn quoted(text: &[char], end: usize) -> Option<usize> {
    let quote = *text.get(end.checked_sub(1)?)?;
    if !matches!(quote, '"' | '\'') {
        return None;
    }
    (0..end - 1).rev().find(|at| text[*at] == quote && (*at == 0 || text[*at - 1] != '\\'))
}

/// The place of the sign that opens the pair that closes right before `end`. Quotes are passed over except in `{}`,
/// where they are text.
fn opening(text: &[char], end: usize, open: char, close: char) -> Option<usize> {
    let (mut at, mut depth) = (end - 1, 1);
    while at > 0 {
        if open != '{' {
            if let Some(start) = quoted(text, at) {
                at = start;
                continue;
            }
        }
        at -= 1;
        if text[at] == close {
            depth += 1;
        } else if text[at] == open {
            depth -= 1;
            if depth == 0 {
                return Some(at);
            }
        }
    }
    None
}

/// Whether the text ends with a whole tag, such as `<div a="b">`.
fn ends_with_tag(text: &[char]) -> bool {
    let mut at = text.len() - 1;
    let start = loop {
        if let Some(start) = quoted(text, at) {
            at = start;
            continue;
        }
        if at == 0 {
            return false;
        }
        at -= 1;
        match text[at] {
            '<' => break at,
            '>' => return false,
            _ => {}
        }
    };
    let inner = &text[start + 1..text.len() - 1];
    let inner = inner.strip_prefix(&['/']).or_else(|| inner.strip_suffix(&['/'])).unwrap_or(inner);
    let letter = |ch: &char| ch.is_ascii_alphanumeric() || matches!(ch, '-' | ':' | '_');
    let mut rest = &inner[inner.iter().take_while(|ch| letter(ch)).count()..];
    if rest.len() == inner.len() || !inner[0].is_ascii_alphabetic() {
        return false;
    }
    loop {
        let spaces = rest.iter().take_while(|ch| ch.is_whitespace()).count();
        rest = &rest[spaces..];
        if rest.is_empty() {
            return true;
        }
        let name = rest.iter().take_while(|ch| letter(ch) || matches!(ch, '@' | '.' | '(' | ')' | '[' | ']' | '#' | '*')).count();
        if spaces == 0 || name == 0 {
            return false;
        }
        rest = &rest[name..];
        if let Some((&'=', value)) = rest.split_first() {
            let length = match value.first() {
                Some(quote @ ('"' | '\'')) => value[1..].iter().position(|ch| ch == quote).map(|end| end + 2),
                _ => Some(value.iter().take_while(|ch| !ch.is_whitespace()).count()),
            };
            match length {
                Some(length) if length > 0 => rest = &value[length..],
                _ => return false,
            }
        }
    }
}

/// The abbreviation that ends at `column`, in bytes, of a line. In HTML the closing signs that an editor has put after
/// the cursor belong to it.
pub fn extract(line: &str, column: usize, is_style: bool) -> Option<Extracted> {
    let typed = line.get(..column)?;
    let (head, filters) = filters(typed);
    let mut text: Vec<char> = head.chars().collect();
    let mut end = column;
    if !is_style && head.len() == column {
        let mut after = line[column..].chars().peekable();
        if let Some(quote) = after.next_if(|ch| matches!(ch, '"' | '\'')) {
            text.push(quote);
        }
        while let Some(close) = after.next_if(|ch| matches!(ch, ')' | ']' | '}')) {
            text.push(close);
        }
        // Only when what was typed opens them.
        let added: String = text[head.chars().count()..].iter().collect();
        end += added.len();
        if start_of(&text, is_style).is_none() {
            text.truncate(head.chars().count());
            end = column;
        }
    }
    let mut start = start_of(&text, is_style)?;
    while start < text.len() && matches!(text[start], '*' | '+' | '>' | '^') {
        start += 1;
    }
    let abbreviation: String = text[start..].iter().collect();
    if abbreviation.is_empty() {
        return None;
    }
    let from = text[..start].iter().map(|ch| ch.len_utf8()).sum();
    Some(Extracted { abbreviation, range: from..end, filters })
}

/// Where the abbreviation at the end of the text starts; `None` when a pair in it is not whole.
fn start_of(text: &[char], is_style: bool) -> Option<usize> {
    let mut at = text.len();
    // The groups that are open, seen from the end.
    let mut groups = 0_usize;
    while at > 0 {
        let ch = text[at - 1];
        match ch {
            ')' if is_style => at = opening(text, at, '(', ')')?,
            '}' if !is_style => at = opening(text, at, '{', '}')?,
            ']' if !is_style => at = opening(text, at, '[', ']')?,
            ')' => {
                groups += 1;
                at -= 1;
            }
            '(' if !is_style && groups > 0 => {
                groups -= 1;
                at -= 1;
            }
            '"' | '\'' if !is_style => match quoted(text, at) {
                // A class in quotes: `."a b"`.
                Some(start) if start > 0 && text[start - 1] == '.' => at = start,
                _ => break,
            },
            '>' if !is_style && ends_with_tag(&text[..at]) => break,
            _ if in_abbreviation(ch) => at -= 1,
            _ => break,
        }
    }
    (groups == 0).then_some(at)
}
