//! Text with fields, on its way to the body of a snippet.

use std::fmt::Write;

use crate::tree::Value;

pub(crate) enum Piece {
    Text(String),
    Field { index: u32, name: String },
}

/// The text as it is written, with its indentation.
#[derive(Default)]
pub(crate) struct Output {
    pieces: Vec<Piece>,
    pub level: usize,
    pub lines: usize,
    /// The fields so far. Those of every value are counted on from them.
    next: u32,
}

impl Output {
    pub fn raw(&mut self, text: &str) {
        match self.pieces.last_mut() {
            Some(Piece::Text(last)) => last.push_str(text),
            _ => self.pieces.push(Piece::Text(text.to_owned())),
        }
    }

    pub fn line(&mut self, level: usize) {
        self.lines += 1;
        self.raw(&format!("\n{}", "\t".repeat(level)));
    }

    /// Text whose further lines stand under its first one.
    pub fn text(&mut self, text: &str) {
        for (at, line) in text.replace("\r\n", "\n").split(['\n', '\r']).enumerate() {
            if at > 0 {
                self.line(self.level);
            }
            self.raw(line);
        }
    }

    /// A field with its number as it is.
    pub fn field(&mut self, index: u32, name: &str) {
        self.pieces.push(Piece::Field { index, name: name.to_owned() });
    }

    /// Values whose fields are numbered by themselves.
    pub fn values(&mut self, values: &[Value]) {
        let mut highest = None;
        for value in values {
            match value {
                Value::Text(text) => self.text(text),
                Value::Field { index, name } => {
                    self.field(self.next + index + 1, name);
                    highest = highest.max(Some(*index));
                }
            }
        }
        if let Some(highest) = highest {
            self.next += highest + 1;
        }
    }

    /// A place to type.
    pub fn caret(&mut self) {
        self.values(&[Value::Field { index: 0, name: String::new() }]);
    }

    /// The body of a snippet. Its last field without a text is where the cursor ends, as in VS Code.
    pub fn body(self) -> String {
        let fields = || {
            self.pieces.iter().filter_map(|piece| match piece {
                Piece::Field { index, name } => Some((*index, name.is_empty())),
                Piece::Text(_) => None,
            })
        };
        let highest = fields().map(|(index, _)| index).max();
        let last = highest.filter(|highest| {
            fields().all(|(index, _)| index != 0) && fields().all(|(index, is_bare)| index != *highest || is_bare)
        });
        let mut out = String::new();
        for piece in &self.pieces {
            match piece {
                Piece::Text(text) => escape(text, false, &mut out),
                Piece::Field { index, name } => {
                    let index = if Some(*index) == last { 0 } else { *index };
                    if name.is_empty() {
                        let _ = write!(out, "${{{index}}}");
                    } else {
                        let _ = write!(out, "${{{index}:");
                        escape(name, true, &mut out);
                        out.push('}');
                    }
                }
            }
        }
        out
    }
}

/// In the name of a field a brace has a meaning too.
fn escape(text: &str, in_field: bool, out: &mut String) {
    for ch in text.chars() {
        if matches!(ch, '$' | '\\') || (in_field && ch == '}') {
            out.push('\\');
        }
        out.push(ch);
    }
}
