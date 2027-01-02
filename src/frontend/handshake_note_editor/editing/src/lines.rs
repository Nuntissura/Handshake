//! Commands for whole lines: headings, quotes, lists, tasks, callouts, and a new line.

use std::ops::Range;
use std::sync::Arc;

use handshake_note_structure::{Block, Kind, Line, Sign, Signs, Structure};

use crate::{Change, Selection};

/// What [`toggle_lines`] puts before lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prefix {
    Quote,
    Bullet,
    Number,
    Task,
}

/// A line of the note with its block.
struct At {
    start: usize,
    block: Arc<Block>,
    number: usize,
}

impl At {
    fn line(&self) -> &Line {
        &self.block.lines[self.number]
    }

    fn here(&self, range: &Range<usize>) -> Range<usize> {
        self.start + range.start..self.start + range.end
    }

    fn range(&self) -> Range<usize> {
        self.here(&self.line().range)
    }

    fn content(&self) -> usize {
        self.start + self.line().content
    }

    fn sign(&self, is: impl Fn(&Signs) -> bool) -> Option<&Sign> {
        self.line().signs.iter().rfind(|sign| is(&sign.what))
    }

    /// The bullet or number that begins an item here.
    fn marker(&self) -> Option<Range<usize>> {
        self.sign(|what| matches!(what, Signs::Bullet | Signs::Number)).map(|sign| self.here(&sign.range))
    }

    fn task(&self) -> Option<(Range<usize>, char)> {
        self.line().task().map(|(range, status)| (self.here(&range), status))
    }

    /// Where the line begins behind the quotes and the spaces.
    fn inside(&self) -> usize {
        let outer = self.line().signs.iter().take_while(|sign| matches!(sign.what, Signs::Quote | Signs::Indent));
        self.start + outer.last().map_or(self.line().range.start, |sign| sign.range.end)
    }
}

fn line_at(note: &Structure, at: usize) -> Option<At> {
    let (start, block) = note.block_at(at)?;
    let number = block.lines.partition_point(|line| start + line.range.start <= at).checked_sub(1)?;
    Some(At { start, block: block.clone(), number })
}

/// The lines that the selections touch, each once.
fn lines(note: &Structure, selections: &[Selection]) -> Vec<At> {
    let mut found: Vec<At> = Vec::new();
    let mut ranges: Vec<_> = selections.iter().map(|one| one.range()).collect();
    ranges.sort_by_key(|range| range.start);
    for range in ranges {
        let mut at = range.start;
        while let Some(line) = line_at(note, at) {
            let end = line.range().end;
            if found.last().is_none_or(|last| last.range().start < line.range().start) {
                found.push(line);
            }
            let Some(next) = note.text()[end..].find('\n').map(|found| end + found + 1) else { break };
            // A selection that ends at the start of a line does not touch it.
            if next > range.end || (next == range.end && next > range.start) {
                break;
            }
            at = next;
        }
    }
    found
}

fn line_break(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

/// Makes the lines headings of a level, or plain text for 0.
pub fn set_heading(note: &Structure, selections: &[Selection], level: u8) -> Option<Change> {
    let sign = if level == 0 { String::new() } else { format!("{} ", "#".repeat(level.min(6).into())) };
    let mut edits = Vec::new();
    for line in lines(note, selections) {
        if matches!(line.line().kind, Kind::Code(_) | Kind::Fence(_) | Kind::Properties) {
            continue;
        }
        let old = line.sign(|what| *what == Signs::Heading).map(|sign| line.here(&sign.range));
        edits.push((old.unwrap_or(line.content()..line.content()), sign.clone()));
        // A heading with a line under it loses that line.
        let under = line.block.lines.get(line.number + 1).filter(|next| next.kind == Kind::HeadingUnderline);
        if let Some(under) = under {
            edits.push((line.range().end..line.start + under.range.end, String::new()));
        }
    }
    edits.retain(|(range, text)| note.text()[range.clone()] != **text);
    Some(Change::new("Heading", edits)?.keep(selections))
}

/// Puts a sign before every line, or takes it away when all have it.
pub fn toggle_lines(note: &Structure, selections: &[Selection], prefix: Prefix) -> Option<Change> {
    let all = lines(note, selections);
    let several = all.len() > 1;
    let all: Vec<At> = all.into_iter().filter(|line| !several || line.line().kind != Kind::Blank || prefix == Prefix::Quote).collect();
    let number_sign = |line: &At| line.sign(|what| *what == Signs::Number).is_some();
    let has = |line: &At| match prefix {
        Prefix::Quote => !line.line().frames.is_empty(),
        Prefix::Bullet => line.marker().is_some() && !number_sign(line) && line.task().is_none(),
        Prefix::Number => number_sign(line),
        Prefix::Task => line.task().is_some(),
    };
    let take_away = all.iter().all(has);
    let mut edits = Vec::new();
    for (index, line) in all.iter().enumerate() {
        if prefix == Prefix::Quote {
            let first = line.sign(|what| *what == Signs::Quote).map(|sign| line.here(&sign.range));
            match first {
                Some(sign) if take_away => edits.push((sign, String::new())),
                _ if take_away => {}
                _ => edits.push((line.range().start..line.range().start, "> ".to_owned())),
            }
            continue;
        }
        let (marker, task) = (line.marker(), line.task().map(|(range, _)| range));
        if take_away {
            edits.extend([marker, task].into_iter().flatten().map(|range| (range, String::new())));
            continue;
        }
        let sign = match prefix {
            Prefix::Number => format!("{}. ", index + 1),
            // A numbered task stays numbered.
            Prefix::Task => marker.clone().map_or_else(|| "- ".to_owned(), |range| note.text()[range].to_owned()),
            _ => "- ".to_owned(),
        };
        let place = marker.unwrap_or(line.inside()..line.inside());
        match (prefix, task) {
            (Prefix::Task, None) => edits.push((place, format!("{sign}[ ] "))),
            (Prefix::Bullet, Some(task)) => edits.extend([(place, sign), (task, String::new())]),
            _ => edits.push((place, sign)),
        }
    }
    let what = match prefix {
        Prefix::Quote => "Quote",
        Prefix::Bullet => "Bullet List",
        Prefix::Number => "Numbered List",
        Prefix::Task => "Checklist",
    };
    edits.retain(|(range, text)| note.text()[range.clone()] != **text);
    Some(Change::new(what, edits)?.keep(selections))
}

/// Ticks the tasks of the lines, or takes the tick away. A line without a task becomes an open one.
pub fn tick(note: &Structure, selections: &[Selection]) -> Option<Change> {
    let edits = lines(note, selections).into_iter().filter(|line| line.line().kind != Kind::Blank || selections.len() == 1);
    let edits = edits.map(|line| match line.task() {
        Some((range, status)) => status_edit(&range, status),
        None => match line.marker() {
            Some(marker) => (marker.end..marker.end, "[ ] ".to_owned()),
            None => (line.inside()..line.inside(), "- [ ] ".to_owned()),
        },
    });
    Some(Change::new("Check or Uncheck Item", edits.collect())?.keep(selections))
}

/// The same for one task, whose sign holds the byte `at`, for a click on its box. The selections stay.
pub fn tick_at(note: &Structure, at: usize, selections: &[Selection]) -> Option<Change> {
    let (range, status) = line_at(note, at)?.task()?;
    Some(Change::new("Check or Uncheck Item", vec![status_edit(&range, status)])?.keep(selections))
}

fn status_edit(sign: &Range<usize>, status: char) -> (Range<usize>, String) {
    let at = sign.start + 1;
    (at..at + status.len_utf8(), if status == ' ' { "x" } else { " " }.to_owned())
}

/// Puts list items one level deeper, or one less deep. None: no line is in a list.
pub fn shift_item(note: &Structure, selections: &[Selection], deeper: bool) -> Option<Change> {
    let mut edits = Vec::new();
    for line in lines(note, selections).iter().filter(|line| line.line().depth > 0) {
        // Behind the quotes around the list.
        let quotes = line.line().signs.iter().take_while(|sign| sign.what == Signs::Quote);
        let at = line.start + quotes.last().map_or(line.line().range.start, |sign| sign.range.end);
        if deeper {
            edits.push((at..at, "\t".to_owned()));
            continue;
        }
        let own = &note.text()[at..line.range().end];
        let wide = if own.starts_with('\t') { 1 } else { own.bytes().take(4).take_while(|byte| *byte == b' ').count() };
        if wide > 0 {
            edits.push((at..at + wide, String::new()));
        }
    }
    Some(Change::new(if deeper { "Indent List Item" } else { "Outdent List Item" }, edits)?.keep(selections))
}

/// A new line at the cursor. A list, a quote or a callout goes on in it; in an empty item or quote line it ends instead.
pub fn enter(note: &Structure, selection: Selection) -> Option<Change> {
    let text = note.text();
    let range = selection.range();
    let line = line_at(note, range.start)?;
    let own = line.range();
    let end = line_break(text);
    let here = |change: Change, at: usize| change.select(vec![Selection::caret(at)]);
    let plain = |before: &str| {
        let new = format!("{end}{before}");
        let caret = range.start + new.len();
        Change::new("New Line", vec![(range.clone(), new)]).map(|change| here(change, caret))
    };
    let code = matches!(line.line().kind, Kind::Code(_) | Kind::Fence(_));
    if range.start < line.content().min(own.end) && !code {
        return plain("");
    }
    let empty = range.is_empty() && text[line.content()..own.end].trim().is_empty();
    if empty && !code {
        let item = line.marker().map(|marker| {
            // A nested item goes one level out first.
            let indent = line.line().signs.iter().find(|sign| sign.what == Signs::Indent && line.line().depth > 1);
            (marker, indent.map(|sign| line.here(&sign.range)))
        });
        if let Some((marker, indent)) = item {
            if indent.is_some() {
                if let Some(change) = shift_item(note, &[selection], false) {
                    return Some(change);
                }
            }
            return Change::new("End List", vec![(marker.start..own.end, String::new())]).map(|change| here(change, marker.start));
        }
        let quote = line.sign(|what| *what == Signs::Quote).filter(|_| !matches!(line.line().kind, Kind::CalloutTitle(_)));
        if let Some(quote) = quote.map(|sign| line.here(&sign.range)) {
            let change = Change::new("End Quote", vec![(quote.start..own.end, String::new())]);
            return change.map(|change| here(change, quote.start));
        }
    }
    let (mut before, mut edits) = (String::new(), Vec::new());
    for sign in &line.line().signs {
        let there = &text[line.here(&sign.range)];
        match &sign.what {
            Signs::Quote => before.push_str(if there.ends_with([' ', '\t']) { there.trim_start() } else { "> " }),
            Signs::Indent | Signs::Bullet => before.push_str(there),
            Signs::Number => {
                let digits = there.bytes().take_while(u8::is_ascii_digit).count();
                let next = there[..digits].parse::<u64>().ok()?.saturating_add(1);
                before.push_str(&format!("{next}{}", &there[digits..]));
                edits = renumbered(text, &line, next);
            }
            Signs::Task(_) => before.push_str("[ ] "),
            _ => {}
        }
    }
    if code {
        let own = &text[line.content()..own.end];
        before.push_str(&own[..own.len() - own.trim_start().len()]);
    }
    let caret = range.start + end.len() + before.len();
    edits.push((range, format!("{end}{before}")));
    Change::new("New Line", edits).map(|change| here(change, caret))
}

/// The items after `line` in the same list, when they count on from it, each with the next number.
fn renumbered(text: &str, line: &At, mut expected: u64) -> Vec<(Range<usize>, String)> {
    let mut edits = Vec::new();
    for next in &line.block.lines[line.number + 1..] {
        if next.depth < line.line().depth || next.frames != line.line().frames {
            break;
        }
        let Some(sign) = next.signs.iter().rfind(|sign| sign.what == Signs::Number).filter(|_| next.depth == line.line().depth) else {
            continue;
        };
        let sign = line.here(&sign.range);
        let digits = text[sign.clone()].bytes().take_while(u8::is_ascii_digit).count();
        if text[sign.start..sign.start + digits].parse() != Ok(expected) {
            break;
        }
        expected += 1;
        edits.push((sign.start..sign.start + digits, expected.to_string()));
    }
    edits
}

/// Puts the selected lines in a callout, or begins one. The type is selected, to type another.
pub fn insert_callout(note: &Structure, selection: Selection, kind: &str) -> Option<Change> {
    let all = lines(note, &[selection]);
    let (first, last) = (all.first()?, all.last()?);
    let end = line_break(note.text());
    let start = first.range().start;
    let title = format!("> [!{kind}]{end}> ");
    let name = Selection { anchor: start + 4, head: start + 4 + kind.len() };
    if first.line().kind == Kind::Blank && all.len() == 1 {
        return Some(Change::new("Insert Callout", vec![(first.range(), title)])?.select(vec![name]));
    }
    let more = all[1..].iter().map(|line| (line.range().start..line.range().start, "> ".to_owned()));
    let mut edits: Vec<_> = std::iter::once((start..start, title)).chain(more).collect();
    // What follows directly would belong to the callout.
    let follows = last.block.lines.get(last.number + 1).is_some_and(|line| line.kind != Kind::Blank);
    if follows {
        edits.push((last.range().end..last.range().end, end.to_owned()));
    }
    Some(Change::new("Insert Callout", edits)?.select(vec![name]))
}

/// Gives the innermost callout around `at` another type. Its title stays.
pub fn change_callout_type(note: &Structure, at: usize, kind: &str, selections: &[Selection]) -> Option<Change> {
    let line = line_at(note, at)?;
    let around = line.block.callouts.iter().rfind(|callout| callout.lines.contains(&line.number))?;
    let name = line.here(&around.name_at);
    Some(Change::new("Change Callout Type", vec![(name, kind.to_owned())])?.keep(selections))
}

/// Puts fences around the selected lines. The cursor goes behind the opening one, to type the language.
pub fn set_code_block(note: &Structure, selection: Selection) -> Option<Change> {
    let all = lines(note, &[selection]);
    let (start, stop) = (all.first()?.range().start, all.last()?.range().end);
    let end = line_break(note.text());
    let edits = if start == stop {
        vec![(start..start, format!("```{end}{end}```"))]
    } else {
        vec![(start..start, format!("```{end}")), (stop..stop, format!("{end}```"))]
    };
    Some(Change::new("Code Block", edits)?.select(vec![Selection::caret(start + 3)]))
}

pub fn insert_rule(note: &Structure, selection: Selection) -> Option<Change> {
    let line = line_at(note, selection.head)?;
    let end = line_break(note.text());
    let own = line.range();
    // Directly under text three dashes would make it a heading.
    let (place, text) = if line.line().kind == Kind::Blank {
        let under_text = line.number > 0 && line.block.lines[line.number - 1].kind != Kind::Blank;
        (own, format!("{}---{end}", if under_text { end } else { "" }))
    } else {
        (own.end..own.end, format!("{end}{end}---{end}"))
    };
    let caret = place.start + text.len();
    Some(Change::new("Horizontal Rule", vec![(place, text)])?.select(vec![Selection::caret(caret)]))
}

/// Removes the lines of the selections with their line breaks.
pub fn delete_lines(note: &Structure, selections: &[Selection]) -> Option<Change> {
    let text = note.text();
    let mut gone: Vec<Range<usize>> = Vec::new();
    for line in lines(note, selections) {
        let own = line.range();
        let end = text[own.end..].find('\n').map_or(text.len(), |found| own.end + found + 1);
        match gone.last_mut() {
            Some(last) if last.end == own.start => last.end = end,
            _ => gone.push(own.start..end),
        }
    }
    // The last line takes the line break before it along.
    if let Some(last) = gone.last_mut().filter(|last| last.end == text.len() && !text.ends_with('\n') && last.start > 0) {
        last.start -= if text[..last.start].ends_with("\r\n") { 2 } else { 1 };
    }
    let gone = gone.into_iter().filter(|range| !range.is_empty()).map(|range| (range, String::new()));
    Some(Change::new("Delete Paragraph", gone.collect())?.keep(selections))
}
