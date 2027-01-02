//! Finds the tests in a file of JavaScript or TypeScript. No runner tells them in a form for programs without running the
//! file.

use std::iter;

use crate::rust_source::quoted;

/// Stands in a name for a part that only the running program knows.
pub(crate) const UNKNOWN: char = '\u{2}';

pub(crate) struct Found {
    /// The names of the groups around it, and its own.
    pub names: Vec<String>,
    pub is_group: bool,
    pub line: usize,
}

const GROUPS: [&str; 3] = ["describe", "suite", "context"];
const TESTS: [&str; 3] = ["test", "it", "specify"];

pub(crate) fn tests(text: &str) -> Vec<Found> {
    let tokens = tokens(text);
    let mut found = Vec::new();
    // The open calls: how many brackets were open before each, and its name.
    let mut around: Vec<(usize, String)> = Vec::new();
    let mut depth = 0usize;
    let mut at = 0;
    while let Some(&(line, token)) = tokens.get(at) {
        let start = starts_test(&tokens, at);
        if let Some((name, next)) = start {
            around.push((depth, name));
            found.push(Found { names: around.iter().map(|(_, name)| name.clone()).collect(), is_group: GROUPS.contains(&token), line });
            // Its own bracket stands right before its name.
            depth += 1;
            at = next;
            continue;
        }
        match token {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => {
                depth = depth.saturating_sub(1);
                around.retain(|(before, _)| *before < depth);
            }
            _ => {}
        }
        at += 1;
    }
    found
}

/// `test("name", ..)`, `it.only(..)`, `describe.each(..)("name", ..)`, `t.test(..)`: its name, and where to read on.
fn starts_test(tokens: &[(usize, &str)], mut at: usize) -> Option<(String, usize)> {
    let word = |at: usize| tokens.get(at).map_or("", |(_, token)| *token);
    if !GROUPS.contains(&word(at)) && !TESTS.contains(&word(at)) {
        return None;
    }
    match at.checked_sub(1).map_or("", word) {
        // Something else has a function of this name, such as a regular expression.
        "." if at < 2 || !["t", "test", "ctx"].contains(&word(at - 2)) => return None,
        "function" => return None,
        _ => {}
    }
    let mut several = false;
    at += 1;
    while word(at) == "." {
        several |= ["each", "for"].contains(&word(at + 1));
        at += 2;
        if ["each", "for", "skipIf", "runIf"].contains(&word(at - 1)) {
            at = after_group(tokens, at);
        }
    }
    if word(at) != "(" {
        return None;
    }
    let end = (at + 1..tokens.len()).scan(0i32, |depth, at| {
        match word(at) {
            "(" | "[" | "{" => *depth += 1,
            ")" | "]" | "}" => *depth -= 1,
            "," if *depth == 0 => *depth = -1,
            _ => {}
        }
        Some((at, *depth))
    });
    let end = end.into_iter().find(|(_, depth)| *depth < 0)?.0;
    // Without something after its name it is no test, or one that is still to be written.
    if word(end) != "," {
        return None;
    }
    let name = match &tokens[at + 1..end] {
        [(_, text)] if text.starts_with(['"', '\'', '`']) => name_in(text, several),
        [(_, first), ..] if *first == "async" || *first == "function" || *first == "(" => return None,
        [] => return None,
        _ => UNKNOWN.to_string(),
    };
    Some((name, end))
}

/// Behind a template, or behind what stands in brackets.
fn after_group(tokens: &[(usize, &str)], start: usize) -> usize {
    let mut depth = 0;
    for (at, (_, token)) in tokens.iter().enumerate().skip(start) {
        match *token {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => depth -= 1,
            _ => {}
        }
        if depth <= 0 {
            return at + 1;
        }
    }
    tokens.len()
}

/// The text between the quotes, with a sign for each part that is filled in later.
fn name_in(text: &str, several: bool) -> String {
    let inside = text.get(1..text.len() - 1).unwrap_or_default();
    let mut name = String::new();
    let mut rest = inside.chars().peekable();
    while let Some(c) = rest.next() {
        match c {
            '\\' => match rest.next() {
                Some('n') => name.push('\n'),
                Some('t') => name.push('\t'),
                Some('\n') | None => {}
                Some(other) => name.push(other),
            },
            '$' if text.starts_with('`') && rest.peek() == Some(&'{') => {
                let mut depth = 0;
                for c in rest.by_ref() {
                    depth += i32::from(c == '{') - i32::from(c == '}');
                    if depth == 0 {
                        break;
                    }
                }
                name.push(UNKNOWN);
            }
            // `%s` and `$name` of `each`.
            '%' if several && rest.peek() == Some(&'%') => name.extend(rest.next()),
            '%' if several => {
                rest.next();
                name.push(UNKNOWN);
            }
            '$' if several => {
                while rest.next_if(|c| c.is_alphanumeric() || "_.#".contains(*c)).is_some() {}
                name.push(UNKNOWN);
            }
            other => name.push(other),
        }
    }
    name
}

/// Words, texts and signs with their lines, without comments.
fn tokens(text: &str) -> Vec<(usize, &str)> {
    let (mut at, mut line) = (0, 0);
    let mut before = "";
    iter::from_fn(|| loop {
        let rest = &text[at..];
        let first = rest.chars().next()?;
        let (length, counts) = if first.is_whitespace() {
            (first.len_utf8(), false)
        } else if rest.starts_with("//") {
            (rest.find('\n').unwrap_or(rest.len()), false)
        } else if rest.starts_with("/*") {
            (rest.find("*/").map_or(rest.len(), |end| end + 2), false)
        } else if first == '/' && starts_expression(before) {
            (regular_expression(rest), true)
        } else if first == '"' || first == '\'' {
            (quoted(rest, first), true)
        } else if first == '`' {
            (template(rest), true)
        } else if is_word(first) {
            (rest.find(|c| !is_word(c)).unwrap_or(rest.len()), true)
        } else {
            (first.len_utf8(), true)
        };
        let (token, start) = (&rest[..length], line);
        at += length;
        line += token.matches('\n').count();
        if counts {
            before = token;
            return Some((start, token));
        }
    })
    .collect()
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Whether a `/` after this starts a regular expression and is not a division.
fn starts_expression(before: &str) -> bool {
    let word = before.starts_with(is_word) || before.starts_with(['"', '\'', '`', ')', ']', '}']);
    !word || ["return", "typeof", "case", "in", "of", "await", "yield"].contains(&before)
}

fn regular_expression(text: &str) -> usize {
    let (mut escaped, mut in_class) = (false, false);
    for (at, c) in text.char_indices().skip(1) {
        match c {
            '\n' => return 1,
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '[' => in_class = true,
            ']' => in_class = false,
            '/' if !in_class => return at + 1,
            _ => {}
        }
    }
    1
}

/// The length of a template. Code in it can hold other templates.
fn template(text: &str) -> usize {
    let mut at = 1;
    while let Some(c) = text[at..].chars().next() {
        if c == '`' {
            return at + 1;
        }
        if c == '\\' {
            at += 1 + text[at + 1..].chars().next().map_or(0, char::len_utf8);
        } else if text[at..].starts_with("${") {
            let mut depth = 0;
            while let Some(c) = text[at..].chars().next() {
                at += match c {
                    '`' => template(&text[at..]),
                    '"' | '\'' => quoted(&text[at..], c),
                    _ => c.len_utf8(),
                };
                depth += i32::from(c == '{') - i32::from(c == '}');
                if c == '}' && depth == 0 {
                    break;
                }
            }
        } else {
            at += c.len_utf8();
        }
    }
    text.len()
}
