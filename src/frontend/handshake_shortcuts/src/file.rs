//! The text of `keybindings.json`: a list of shortcuts, in which comments and a comma after the last one are allowed.
//! A change touches only its own lines, so the person's comments and order stay.

use std::ops::Range;

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

const EMPTY: &str = "// Place your key bindings in this file to override the defaults\n[\n]\n";

/// Something in the file that has no effect, with the line it stands on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub line: usize,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub(crate) struct Entry {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    #[serde(default)]
    pub command: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub when: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Json>,
}

#[derive(Clone, Debug)]
pub(crate) struct Placed {
    pub entry: Entry,
    pub line: usize,
    span: Range<usize>,
}

#[derive(Clone, Debug)]
pub(crate) struct File {
    text: String,
    /// The text with blanks for its comments: every byte stands where it stood.
    bare: String,
    entries: Vec<Placed>,
    end: usize,
}

impl File {
    /// An error when the text as a whole cannot be read. One bad entry is a problem of its own.
    pub fn read(text: &str) -> Result<(Self, Vec<Problem>), Problem> {
        let text = if text.trim().is_empty() { EMPTY } else { text }.to_owned();
        let bare = without_comments(&text);
        let strict = without_last_commas(&bare);
        serde_json::from_str::<Vec<Json>>(&strict)
            .map_err(|error| Problem { line: error.line(), text: "this cannot be read as a list of shortcuts".to_owned() })?;
        let (spans, end) = entries_of(&bare);
        let (mut entries, mut problems) = (Vec::new(), Vec::new());
        for span in spans {
            let line = 1 + text[..span.start].matches('\n').count();
            match serde_json::from_str(&strict[span.clone()]) {
                Ok(entry) => entries.push(Placed { entry, line, span }),
                Err(_) => problems.push(Problem { line, text: "a shortcut needs \"key\" and \"command\" as texts".to_owned() }),
            }
        }
        Ok((Self { text, bare, entries, end }, problems))
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn entries(&self) -> &[Placed] {
        &self.entries
    }

    /// The text with this entry at the end of the list.
    pub fn with(&self, entry: &Entry) -> String {
        let json = serde_json::to_string(entry).unwrap_or_default();
        let before = self.bare[..self.end].trim_end();
        // The last line before the "]" can hold a comment: that is not in `bare`.
        let kept = self.text[..self.end].trim_end().len();
        let mut text = self.text[..before.len()].to_owned();
        if before.ends_with('}') {
            text.push(',');
        }
        text.push_str(&self.text[before.len()..kept]);
        text.push_str("\n    ");
        text.push_str(&json);
        text.push('\n');
        text + &self.text[self.end..]
    }

    /// The text without the first entry for which `gone` holds, or `None` when there is none.
    pub fn without(&self, gone: impl Fn(&Entry) -> bool) -> Option<String> {
        let span = &self.entries.iter().find(|placed| gone(&placed.entry))?.span;
        let mut text = self.text.clone();
        let after = &self.bare[span.end..];
        let space = after.len() - after.trim_start().len();
        let line_start = self.text[..span.start].trim_end_matches([' ', '\t']).len();
        let start = if self.text[..line_start].ends_with('\n') { line_start - 1 } else { span.start };
        if after.trim_start().starts_with(',') {
            let comma = span.end + space;
            text.replace_range(comma..comma + 1, "");
            text.replace_range(start..span.end, "");
        } else {
            text.replace_range(start..span.end, "");
            if let Some(comma) = self.bare[..span.start].trim_end().strip_suffix(',') {
                text.replace_range(comma.len()..comma.len() + 1, "");
            }
        }
        Some(text)
    }
}

fn without_comments(text: &str) -> String {
    let mut bytes = text.as_bytes().to_vec();
    let (mut at, mut in_text) = (0, false);
    while at < bytes.len() {
        match bytes[at] {
            b'\\' if in_text => at += 1,
            b'"' => in_text = !in_text,
            b'/' if !in_text => {
                let end = match bytes.get(at + 1) {
                    Some(b'/') => text[at..].find('\n').map_or(bytes.len(), |end| at + end),
                    Some(b'*') => text[at + 2..].find("*/").map_or(bytes.len(), |end| at + end + 4),
                    _ => at,
                };
                bytes[at..end].iter_mut().filter(|byte| **byte != b'\n').for_each(|byte| *byte = b' ');
                at = end.max(at);
            }
            _ => {}
        }
        at += 1;
    }
    String::from_utf8(bytes).unwrap_or_default()
}

fn without_last_commas(bare: &str) -> String {
    let mut bytes = bare.as_bytes().to_vec();
    let (mut in_text, mut comma, mut at) = (false, None, 0);
    while at < bytes.len() {
        match bytes[at] {
            b'\\' if in_text => at += 1,
            b'"' => {
                in_text = !in_text;
                comma = None;
            }
            _ if in_text => {}
            b',' => comma = Some(at),
            b']' | b'}' => {
                if let Some(comma) = comma.take() {
                    bytes[comma] = b' ';
                }
            }
            byte if !byte.is_ascii_whitespace() => comma = None,
            _ => {}
        }
        at += 1;
    }
    String::from_utf8(bytes).unwrap_or_default()
}

/// Where the entries of the list stand, and its closing bracket. The text is known to be a list.
fn entries_of(bare: &str) -> (Vec<Range<usize>>, usize) {
    let (mut spans, mut depth, mut start, mut in_text, mut escaped) = (Vec::new(), 0, 0, false, false);
    for (at, byte) in bare.bytes().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match byte {
            b'\\' if in_text => escaped = true,
            b'"' => in_text = !in_text,
            _ if in_text => {}
            b'[' | b'{' => {
                if depth == 1 {
                    start = at;
                }
                depth += 1;
            }
            b']' | b'}' => {
                depth -= 1;
                match depth {
                    0 => return (spans, at),
                    1 => spans.push(start..at + 1),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    (spans, bare.len())
}
