//! Enter: the new line keeps the indent, goes a step deeper behind an open bracket, and goes on with a comment.

use handshake_code_editor_highlight::Deeper;
use handshake_code_editor_selection::lines::{
    indent_of, line_break, line_end, line_of, line_start, line_text,
};

use crate::apply::Change;
use crate::code::{closing, read, Inside};
use crate::pairs::around;
use crate::{Place, Typing};

/// HTML elements without an end.
const VOID: [&str; 13] = [
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track",
    "wbr",
];

/// Whether `code` ends with a tag that opens an element.
fn ends_with_opening_tag(code: &str) -> bool {
    let Some(start) = code.strip_suffix('>').and_then(|tag| tag.rfind('<')) else {
        return false;
    };
    let tag = &code[start + 1..code.len() - 1];
    let name = tag.split(|c: char| c.is_whitespace()).next().unwrap_or("");
    // `Array<string>` is a type.
    let is_type = code[..start].ends_with(|c: char| c.is_alphanumeric() || c == '_');
    let fragment = tag.is_empty();
    !is_type
        && !tag.ends_with('/')
        && (fragment || name.starts_with(|c: char| c.is_alphabetic()))
        && !VOID.contains(&name.to_ascii_lowercase().as_str())
}

/// Inside a comment between `/*` and `*/`, what the next line starts with behind its indent, and what goes under
/// it when the end stands right behind the caret.
fn in_doc_comment(
    before: &str,
    after: &str,
    above: Option<String>,
) -> Option<(&'static str, Option<&'static str>)> {
    let text = before.trim_start();
    if before.contains("*/") {
        return None;
    }
    if text.starts_with("/**") {
        let closes = after.trim_start().starts_with("*/");
        return Some((" * ", closes.then_some(" ")));
    }
    let goes_on = above.is_some_and(|above| {
        let above = above.trim_start();
        (above.starts_with("/**") || above.starts_with('*')) && !above.contains("*/")
    });
    (goes_on && (text == "*" || text.starts_with("* "))).then_some(("* ", None))
}

impl Typing {
    pub(crate) fn new_line(&mut self, place: &mut Place) -> usize {
        let cursors = place.selections.cursors.cursors();
        let changes = cursors
            .iter()
            .map(|cursor| enter(cursor.range(), place))
            .collect();
        self.change_all(changes, place)
    }

    /// Ctrl+Enter: a new line below each line with a cursor, wherever in the line the cursor stands.
    pub(crate) fn line_below(&mut self, place: &mut Place) -> usize {
        let changes = self
            .head_lines(place)
            .into_iter()
            .map(|line| {
                let end = line_end(line, place.buffer);
                enter(end..end, place)
            })
            .collect();
        self.change_all(changes, place)
    }

    /// Ctrl+Shift+Enter: a new line above each line with a cursor, with its indent.
    pub(crate) fn line_above(&mut self, place: &mut Place) -> usize {
        let new_line = line_break(place.buffer);
        let changes = self
            .head_lines(place)
            .into_iter()
            .map(|line| {
                let start = line_start(line, place.buffer);
                let indent = indent_of(&line_text(line, place.buffer)).to_owned();
                let head = indent.len();
                Change::with_caret(start..start, indent + new_line, head)
            })
            .collect();
        self.change_all(changes, place)
    }

    /// The lines that hold the head of a cursor, each once, in order.
    pub(crate) fn head_lines(&self, place: &Place) -> Vec<usize> {
        let cursors = place.selections.cursors.cursors();
        let mut lines: Vec<usize> = cursors
            .iter()
            .map(|cursor| line_of(cursor.head, place.buffer))
            .collect();
        lines.sort_unstable();
        lines.dedup();
        lines
    }
}

fn enter(range: std::ops::Range<usize>, place: &Place) -> Change {
    let new_line = line_break(place.buffer);
    let (start, before, _) = around(range.start, place);
    let (_, _, after) = around(range.end, place);
    let mut indent = indent_of(&before).to_owned();
    let code = before.trim_end();
    let rest = after.trim_start_matches([' ', '\t']);
    let state = read(&before, place.language);

    if place
        .language
        .comments
        .block
        .is_some_and(|(open, _)| open == "/*")
    {
        let line = line_of(range.start, place.buffer);
        let above = line
            .checked_sub(1)
            .map(|line| line_text(line, place.buffer));
        if let Some((lead, under)) = in_doc_comment(&before, &after, above) {
            let mut text = format!("{new_line}{indent}{lead}");
            let head = text.len();
            if let Some(under) = under {
                text.push_str(&format!("{new_line}{indent}{under}"));
            }
            return Change::with_caret(
                range.start..range.end + after.len() - rest.len(),
                text,
                head,
            );
        }
        // The line of `*/` stands one space further in than the comment.
        if code.trim_start() == "*/" && indent.ends_with(' ') {
            indent.pop();
        }
    }
    // A comment that is split goes on as a comment.
    if let Inside::LineComment(at) = state.inside {
        let comment = &before[at..];
        let marks = comment.len() - comment.trim_start_matches(['/', '!']).len();
        if comment.starts_with("//") && !rest.is_empty() && before.len() >= at + marks {
            let lead = &comment[..marks];
            let text = format!("{new_line}{indent}{lead} ");
            return Change::typed(range.start..range.end + after.len() - rest.len(), text);
        }
    }

    // A comment at the end of the line does not change what the code before it opens.
    let (code_part, in_code) = match state.inside {
        Inside::Code => (code, true),
        Inside::LineComment(at) => (before[..at].trim_end(), true),
        Inside::String | Inside::BlockComment => (code, false),
    };
    let tag = place.language.deeper == Deeper::Tags && ends_with_opening_tag(code_part);
    let by_rule = match place.language.deeper {
        Deeper::Brackets => false,
        Deeper::Colon => code_part.ends_with(':'),
        Deeper::Words(words) => {
            let word = code_part
                .rsplit(|c: char| !c.is_alphanumeric())
                .next()
                .unwrap_or("");
            words.contains(&word)
        }
        Deeper::Tags => tag,
    };
    // What closes right behind the caret stands under the line that opened it, and behind `{|}` the caret gets a
    // line between the two.
    let closer = state.open.last().copied().and_then(closing);
    let closes = closer.is_some() && rest.chars().next() == closer;
    let split = (closes && code_part.chars().next_back().and_then(closing) == closer)
        || (tag && rest.starts_with("</"));
    let deeper = in_code && (split || by_rule || (closer.is_some() && !closes));

    // Before the first character of a line, the indent behind the caret goes down with the text.
    let taken = if code.is_empty() && !rest.is_empty() {
        0
    } else {
        after.len() - rest.len()
    };
    // A line of spaces only is left empty.
    let from = if code.is_empty() && rest.is_empty() {
        start
    } else {
        range.start
    };
    let mut text = format!("{new_line}{indent}");
    if deeper {
        text.push_str(&place.indent.unit());
    }
    let head = text.len();
    if deeper && split {
        text.push_str(new_line);
        text.push_str(&indent);
    }
    Change::with_caret(from..range.end + taken, text, head)
}
