//! The changed lines of a file, to take or to put back.

use handshake_git::{lines, Change, FileChange, Risk, Side, TextState};
use handshake_page_view::{Act, Block, Look, Row, Words};

use crate::screen::{button, id, list, quiet, row, Screen};

const LINES: &str = "source-control.lines";
/// Unchanged lines around a change.
const AROUND: usize = 3;

/// A line of a comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Line {
    /// The start of a changed part, by its number.
    Part(usize),
    /// Its number in the old and in the new text, from 1.
    Text { old: Option<u32>, new: Option<u32>, text: String },
}

/// Two whole texts as changed parts with a few lines around them.
pub(crate) fn between(before: &str, after: &str) -> Vec<Line> {
    let (old, new) = (lines::split(before.as_bytes()), lines::split(after.as_bytes()));
    let text = |line: &[u8]| String::from_utf8_lossy(line).trim_end_matches(['\r', '\n']).to_owned();
    let same = |old_line: usize, new_line: usize| Line::Text {
        old: Some(old_line as u32 + 1),
        new: Some(new_line as u32 + 1),
        text: text(new[new_line]),
    };
    let blocks = lines::changed_blocks(&old, &new);
    let mut found = Vec::new();
    // The first line of the new text that is not shown yet.
    let mut at = 0;
    for (number, block) in blocks.iter().enumerate() {
        let first = block.new.start.saturating_sub(AROUND).max(at);
        if number == 0 || first > at {
            found.push(Line::Part(number));
        }
        found.extend((first..block.new.start).map(|line| same(block.old.start + line - block.new.start, line)));
        found.extend(block.old.clone().map(|line| Line::Text { old: Some(line as u32 + 1), new: None, text: text(old[line]) }));
        found.extend(block.new.clone().map(|line| Line::Text { old: None, new: Some(line as u32 + 1), text: text(new[line]) }));
        let next = blocks.get(number + 1).map_or(new.len(), |next| next.new.start);
        at = (block.new.end + AROUND).min(next);
        found.extend((block.new.end..at).map(|line| same(block.old.end + line - block.new.end, line)));
    }
    found
}

fn of_change(change: &FileChange) -> Vec<Line> {
    let parts = change.hunks.iter().enumerate();
    let lines = parts.flat_map(|(number, part)| {
        let lines = part.lines.iter().map(|line| Line::Text { old: line.old, new: line.new, text: line.text.clone() });
        std::iter::once(Line::Part(number)).chain(lines)
    });
    lines.collect()
}

pub(crate) fn words(line: &Line) -> Row {
    let Line::Text { old, new, text } = line else { return row([("Changed part".to_owned(), Look::Small)]) };
    let number = |number: &Option<u32>| number.map_or_else(|| "      ".to_owned(), |number| format!("{number:>5} "));
    let (sign, look) = match (old, new) {
        (Some(_), None) => ("- ", Look::Old),
        (None, Some(_)) => ("+ ", Look::New),
        _ => ("  ", Look::Code),
    };
    let text = text.trim_end_matches(['\r', '\n']).replace('\t', "    ");
    Row { words: vec![Words::new(number(old) + &number(new) + sign, Look::Code), Words::new(text, look)], ..Row::default() }
}

fn shown(screen: &Screen) -> Option<&FileChange> {
    screen.view()?.file_changes.get(screen.file.as_ref()?)
}

fn is_chosen(screen: &Screen, line: &Line) -> Option<bool> {
    match line {
        Line::Text { old: Some(old), new: None, .. } => Some(screen.chosen.removed.contains(old)),
        Line::Text { old: None, new: Some(new), .. } => Some(screen.chosen.added.contains(new)),
        _ => None,
    }
}

pub(crate) fn blocks(screen: &Screen) -> Vec<Block> {
    let Some((path, side)) = &screen.file else { return vec![quiet("Choose a file to see what changed in it.")] };
    let staged = *side == Side::Staged;
    let what = if staged { "Staged, against the last commit" } else { "Not staged yet" };
    let mut blocks = vec![Block::Heading(Words::new(path.clone(), Look::Strong)), quiet(what)];
    let Some(change) = shown(screen) else {
        blocks.push(quiet("There is no change to show here."));
        return blocks;
    };
    let why = match change.state {
        TextState::Text => None,
        TextState::Absent => Some("The file is not there."),
        TextState::Binary => Some("This file is no text. It can only be staged as a whole."),
        TextState::TooLarge => Some("This file is too large to show. It can only be staged as a whole."),
        TextState::Filtered => Some("Git keeps the text of this file elsewhere. It can only be staged as a whole."),
    };
    let held_up = screen.held_up();
    let none = held_up.clone().or_else(|| screen.chosen.is_empty().then(|| "Tick lines first.".to_owned()));
    let mut buttons = Vec::new();
    if why.is_none() && staged {
        buttons.push(button("lines.unstage", "Unstage ticked lines", none));
    } else if why.is_none() {
        buttons.push(button("lines.stage", "Stage ticked lines", none.clone()));
        buttons.push(button("lines.discard", "Discard ticked lines", none));
    }
    buttons.push(button("lines.history", "History of the file", None));
    buttons.push(button("lines.line-history", "History of the line", None));
    blocks.push(Block::Buttons(buttons));
    if let Some(why) = why {
        blocks.push(quiet(why));
        return blocks;
    }
    let label = if staged { "Unstage part" } else { "Stage part" };
    let lines = of_change(change);
    let rows = lines.iter().map(|line| match line {
        Line::Part(part) => {
            Row { button: Some(button(&format!("part-{part}"), label, held_up.clone())), ..words(line) }
        }
        line => Row { tick: is_chosen(screen, line), ..words(line) },
    });
    blocks.push(list(screen, LINES, "Changed lines", rows.collect(), 0));
    blocks
}

fn take(screen: &mut Screen, chosen: lines::Selection) {
    let Some(change) = shown(screen) else { return };
    let (path, base, new) = (change.path.clone(), change.base.clone(), change.new.clone());
    let change = match change.side {
        Side::Staged => Change::UnstageLines { path, base, new, lines: chosen },
        Side::Unstaged => Change::StageLines { path, base, new, lines: chosen },
    };
    screen.change(change);
}

pub(crate) fn act(screen: &mut Screen, act: &Act) {
    match act {
        Act::Tick(list, row, on) if list == LINES => {
            let line = shown(screen).and_then(|change| of_change(change).into_iter().nth(*row));
            let (set, number) = match line {
                Some(Line::Text { old: Some(old), new: None, .. }) => (&mut screen.chosen.removed, old),
                Some(Line::Text { old: None, new: Some(new), .. }) => (&mut screen.chosen.added, new),
                _ => return,
            };
            if *on {
                set.insert(number);
            } else {
                set.remove(&number);
            }
        }
        Act::Press(pressed) => {
            if let Some(part) = pressed.strip_prefix(&id("part-")).and_then(|part| part.parse::<usize>().ok()) {
                let lines = shown(screen).and_then(|change| change.hunks.get(part)).map(|part| part.selection());
                if let Some(lines) = lines {
                    take(screen, lines);
                }
                return;
            }
            let Some((path, _)) = screen.file.clone() else { return };
            match pressed.strip_prefix("source-control.lines.") {
                Some("stage" | "unstage") => take(screen, screen.chosen.clone()),
                Some("discard") => {
                    let Some(change) = shown(screen) else { return };
                    let (base, new) = (change.base.clone(), change.new.clone());
                    screen.risk(Risk::DiscardLines { path, base, new, lines: screen.chosen.clone() });
                }
                Some("history") => screen.show_file_history(path),
                Some("line-history") => {
                    let line = line_at(screen);
                    crate::history::of_line(screen, path, line);
                }
                _ => {}
            }
        }
        _ => {}
    }
}

/// The line that the keys are at, or the next one that the old text has: a new line has no history.
fn line_at(screen: &Screen) -> u32 {
    let lines = shown(screen).map(of_change).unwrap_or_default();
    let old = |line: &Line| match line {
        Line::Text { old, .. } => *old,
        Line::Part(_) => None,
    };
    lines.iter().skip(screen.row(LINES)).find_map(old).unwrap_or(1)
}
