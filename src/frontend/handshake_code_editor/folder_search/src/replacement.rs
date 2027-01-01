//! What a match becomes.

use fancy_regex::Captures;

/// The typed replacement. With a regular expression it knows `$1`, `$&`, `$$`, `\n`, `\t`, `\\`, and `\u`, `\l`,
/// `\U`, `\L` for the letters of the next group, as in VS Code.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Replacement {
    pub text: String,
    /// Takes over the capitals of what it replaces.
    pub keep_case: bool,
}

fn with_first(text: &str, change: impl Fn(char) -> String) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| change(first) + chars.as_str())
}

/// `operations` holds the letters of `\u`, `\l`, `\U` and `\L`: a small one is for one letter, a capital one
/// for the rest.
fn change_case(text: &str, operations: &[char]) -> String {
    let mut operations = operations.iter().peekable();
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match operations.peek() {
            Some('U' | 'u') => out.extend(ch.to_uppercase()),
            Some(_) => out.extend(ch.to_lowercase()),
            None => out.push(ch),
        }
        operations.next_if(|operation| operation.is_lowercase());
    }
    out
}

fn expand(template: &str, captures: &Captures<'_, str>) -> String {
    let group = |index: usize| captures.get(index).map_or("", |group| group.as_str());
    let mut out = String::with_capacity(template.len());
    let mut operations = Vec::new();
    let mut rest = template;
    while let Some(ch) = rest.chars().next() {
        rest = &rest[ch.len_utf8()..];
        let next = rest.chars().next();
        match (ch, next) {
            ('\\', Some(letter @ ('n' | 't' | '\\'))) => {
                out.push(match letter {
                    'n' => '\n',
                    't' => '\t',
                    _ => '\\',
                });
                rest = &rest[1..];
            }
            ('\\', Some(letter @ ('u' | 'l' | 'U' | 'L'))) => {
                operations.push(letter);
                rest = &rest[1..];
            }
            ('$', Some('$')) => {
                out.push('$');
                rest = &rest[1..];
            }
            ('$', Some('&' | '0'..='9')) => {
                let digits = rest.bytes().take(2).take_while(u8::is_ascii_digit).count();
                // `$12` is group 1 and a 2 when there is no group 12.
                let known = (1..=digits)
                    .rev()
                    .filter_map(|length| Some((length, rest[..length].parse::<usize>().ok()?)))
                    .find(|(_, index)| *index < captures.len());
                let (length, text) = match known {
                    Some((length, index)) => (length, group(index)),
                    None if digits == 0 => (1, group(0)),
                    None => {
                        out.push('$');
                        continue;
                    }
                };
                out.push_str(&change_case(text, &std::mem::take(&mut operations)));
                rest = &rest[length..];
            }
            _ => out.push(ch),
        }
    }
    out
}

/// The replacement with the capitals of `old`: ALL, none, or only the First. Words joined by `-` or `_` are
/// done one by one.
fn like(old: &str, new: &str) -> String {
    for joint in ['-', '_'] {
        if old.contains(joint) && old.matches(joint).count() == new.matches(joint).count() {
            let words: Vec<_> = old.split(joint).zip(new.split(joint)).map(|(old, new)| like(old, new)).collect();
            return words.join(&joint.to_string());
        }
    }
    let Some(first) = old.chars().next() else { return new.to_owned() };
    let (upper, lower) = (old.to_uppercase(), old.to_lowercase());
    if upper == lower {
        new.to_owned()
    } else if old == upper {
        new.to_uppercase()
    } else if old == lower {
        new.to_lowercase()
    } else if first.is_uppercase() {
        with_first(new, |first| first.to_uppercase().collect())
    } else if first.is_lowercase() {
        with_first(new, |first| first.to_lowercase().collect())
    } else {
        new.to_owned()
    }
}

impl Replacement {
    /// The text in place of one match. `windows_lines`: the file ends its lines with `\r\n`.
    pub(crate) fn of(&self, captures: &Captures<'_, str>, is_regex: bool, windows_lines: bool) -> String {
        let mut text = if is_regex { expand(&self.text, captures) } else { self.text.clone() };
        if self.keep_case {
            text = like(captures.get(0).map_or("", |whole| whole.as_str()), &text);
        }
        if text.contains('\n') {
            text = text.replace("\r\n", "\n");
            if windows_lines {
                text = text.replace('\n', "\r\n");
            }
        }
        text
    }
}
