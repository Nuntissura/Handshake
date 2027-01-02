//! Enter: the new line keeps the indent, goes a step deeper behind an open bracket, and goes on with a comment.

use std::ops::Range;

use handshake_code_editor_highlight::Deeper;
use handshake_code_editor_selection::lines::{
    indent_of, line_break, line_end, line_of, line_start, line_text,
};
use handshake_text_mechanics::cursor::Cursor;

use crate::apply::Change;
use crate::code::{closing, opens_by_rule, Code, Inside};
use crate::pairs::around;
use crate::{AutoIndent, Place, Typing};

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
        let ranges = cursors.iter().map(Cursor::range).collect();
        self.enter_at(ranges, place)
    }

    /// Ctrl+Enter: a new line below each line with a cursor, wherever in the line the cursor stands.
    pub(crate) fn line_below(&mut self, place: &mut Place) -> usize {
        let ends = self.head_lines(place).into_iter().map(|line| {
            let end = line_end(line, place.buffer);
            end..end
        });
        let ends = ends.collect();
        self.enter_at(ends, place)
    }

    fn enter_at(&mut self, ranges: Vec<Range<usize>>, place: &mut Place) -> usize {
        let first = ranges.iter().map(|range| range.start).min().unwrap_or(0);
        let last = ranges.iter().map(|range| range.start).max().unwrap_or(0);
        let first = line_start(line_of(first, place.buffer), place.buffer);
        let changes = match self.rules.indent {
            AutoIndent::None => {
                let new_line = line_break(place.buffer);
                let bare = |range| Change::typed(range, new_line);
                ranges.into_iter().map(bare).collect()
            }
            AutoIndent::Keep => ranges
                .into_iter()
                .map(|range| {
                    let (_, before, _) = around(range.start, place);
                    let text = format!("{}{}", line_break(place.buffer), indent_of(&before));
                    Change::typed(range, text)
                })
                .collect(),
            AutoIndent::Full => {
                let code = Code::of(first..last, place);
                let enter = |range| enter(range, &code, place);
                ranges.into_iter().map(enter).collect()
            }
        };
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

fn enter(range: Range<usize>, source: &Code, place: &Place) -> Change {
    let new_line = line_break(place.buffer);
    let (start, before, _) = around(range.start, place);
    let (_, _, after) = around(range.end, place);
    let mut indent = indent_of(&before).to_owned();
    let code = before.trim_end();
    let rest = after.trim_start_matches([' ', '\t']);
    let state = source.read(start..range.start);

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
    let tag = place.language.deeper == Deeper::Tags && opens_by_rule(code_part, place.language);
    let by_rule = opens_by_rule(code_part, place.language);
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
