//! Finds the functions of a Rust crate in its files. The test programs tell only names, and not where a test stands.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use crate::state::Spot;

/// The functions of a crate by their full name without the name of the crate, such as `parser::tests::empty`.
pub(crate) fn functions(root: &Path) -> HashMap<String, Spot> {
    let mut all = HashMap::new();
    // The modules of the first file stand beside it, those of `a.rs` in the folder `a`.
    read(root, root.parent().unwrap_or(root), &mut Vec::new(), &mut all);
    all
}

fn read(file: &Path, folder: &Path, path: &mut Vec<String>, all: &mut HashMap<String, Spot>) {
    let Ok(text) = fs::read_to_string(file) else { return };
    let outer = path.len();
    // For each open brace: whether it belongs to a module.
    let mut braces: Vec<bool> = Vec::new();
    let mut words = Words::new(&text);
    let mut other_file = None;
    while let Some((line, word)) = words.next() {
        match word {
            "path" if words.peek() == Some("=") => {
                words.next();
                other_file = words.next().and_then(|(_, text)| text.strip_prefix('"')).map(|text| text.trim_end_matches('"').to_owned());
            }
            "mod" => {
                let Some((_, name)) = words.next() else { return };
                let name = name.trim_start_matches("r#");
                match words.next() {
                    Some((_, "{")) => {
                        path.push(name.to_owned());
                        braces.push(true);
                    }
                    Some((_, ";")) => {
                        let mut inside = folder.to_path_buf();
                        inside.extend(&path[outer..]);
                        let (beside, own) = (inside.join(format!("{name}.rs")), inside.join(name));
                        let file = match other_file.take() {
                            Some(other) => file.with_file_name(other),
                            None if beside.is_file() => beside,
                            None => own.join("mod.rs"),
                        };
                        path.push(name.to_owned());
                        // A file that includes itself would go on forever.
                        if path.len() < 64 {
                            read(&file, &own, path, all);
                        }
                        path.pop();
                    }
                    _ => {}
                }
            }
            "fn" => {
                if let Some((_, name)) = words.next().filter(|(_, name)| name.starts_with(|c: char| c.is_alphabetic() || c == '_')) {
                    path.push(name.trim_start_matches("r#").to_owned());
                    all.entry(path.join("::")).or_insert(Spot { file: file.to_path_buf(), line });
                    path.pop();
                }
            }
            "{" => braces.push(false),
            "}" => {
                if braces.pop() == Some(true) {
                    path.pop();
                }
            }
            _ => {}
        }
    }
    path.truncate(outer);
}

/// The words, texts and signs of Rust code with their lines, without comments.
struct Words<'a> {
    text: &'a str,
    at: usize,
    line: usize,
}

impl<'a> Words<'a> {
    fn new(text: &'a str) -> Self {
        Self { text, at: 0, line: 0 }
    }

    fn peek(&self) -> Option<&'a str> {
        Self { ..*self }.next().map(|(_, word)| word)
    }

    fn take(&mut self, length: usize) -> &'a str {
        let word = &self.text[self.at..self.at + length];
        self.line += word.matches('\n').count();
        self.at += length;
        word
    }

    fn next(&mut self) -> Option<(usize, &'a str)> {
        loop {
            let rest = &self.text[self.at..];
            let first = rest.chars().next()?;
            let line = self.line;
            let length = if first.is_whitespace() {
                first.len_utf8()
            } else if rest.starts_with("//") {
                rest.find('\n').unwrap_or(rest.len())
            } else if rest.starts_with("/*") {
                comment(rest)
            } else if let Some(length) = raw_text(rest) {
                return Some((line, self.take(length)));
            } else if first.is_alphanumeric() || first == '_' {
                let end = |c: char| !(c.is_alphanumeric() || c == '_');
                let name = rest.strip_prefix("r#").map_or(0, |_| 2);
                return Some((line, self.take(name + rest[name..].find(end).unwrap_or(rest.len() - name))));
            } else if first == '"' {
                return Some((line, self.take(quoted(rest, '"'))));
            } else if first == '\'' {
                // `'a'` and `'\n'` are signs, and `'a` is a lifetime.
                let sign = rest[1..].starts_with('\\') || rest[1..].chars().nth(1) == Some('\'');
                if sign { quoted(rest, '\'') } else { 1 }
            } else {
                return Some((line, self.take(first.len_utf8())));
            };
            self.take(length);
        }
    }
}

/// Comments of this kind can stand in each other.
fn comment(text: &str) -> usize {
    let (mut depth, mut at) = (0usize, 0);
    while let Some(next) = text[at..].find(['/', '*']) {
        at += next;
        if text[at..].starts_with("/*") {
            (depth, at) = (depth + 1, at + 2);
        } else if text[at..].starts_with("*/") {
            (depth, at) = (depth - 1, at + 2);
            if depth == 0 {
                return at;
            }
        } else {
            at += 1;
        }
    }
    text.len()
}

/// The length of a text such as `r#"..."#`.
fn raw_text(text: &str) -> Option<usize> {
    let rest = text.strip_prefix("br").or(text.strip_prefix("cr")).or(text.strip_prefix('r'))?;
    let marks = rest.len() - rest.trim_start_matches('#').len();
    let inside = rest[marks..].strip_prefix('"')?;
    let end = format!("\"{}", "#".repeat(marks));
    let start = text.len() - inside.len();
    Some(inside.find(&end).map_or(text.len(), |found| start + found + end.len()))
}

pub(crate) fn quoted(text: &str, mark: char) -> usize {
    let mut escaped = false;
    for (at, c) in text.char_indices().skip(1) {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            _ if c == mark => return at + mark.len_utf8(),
            _ => {}
        }
    }
    text.len()
}
