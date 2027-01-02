//! A file in conflict: what both sides made of it, what it was before, and what it becomes.

use std::rc::Rc;

use handshake_git::{MergeSide, Risk};
use handshake_page_view::{Act, Block, Head, Look, Table, Words};
use handshake_source_control::{Choice, Merge, RegionKind};

use crate::screen::{button, id, quiet, Screen};

const PARTS: &str = "source-control.merge";
/// Of a longer part that both sides left alone, this many lines are shown at its start and at its end.
const KEPT: usize = 3;
const RESULT: usize = 4;

struct Shown {
    region: usize,
    /// Of the lines of the region.
    line: usize,
    cells: [String; 5],
}

fn rows(merge: &Merge) -> Vec<Shown> {
    let split = |text: &str| -> Vec<String> { text.split_inclusive('\n').map(|line| line.trim_end_matches(['\r', '\n']).to_owned()).collect() };
    let (base, current, incoming) = (split(merge.base()), split(merge.current()), split(merge.incoming()));
    let mut rows = Vec::new();
    for (number, region) in merge.regions.iter().enumerate() {
        let result = split(&merge.text_of(region));
        let sides = [&current[region.current.clone()], &base[region.base.clone()], &incoming[region.incoming.clone()], &result[..]];
        let long = sides.iter().map(|side| side.len()).max().unwrap_or_default().max(1);
        let what = match (region.kind, &region.choice) {
            (RegionKind::Same, _) => "",
            (RegionKind::Conflict, None) => "Conflict",
            (RegionKind::Conflict, Some(_)) => "Solved",
            (RegionKind::OnlyCurrent, _) => "Only current",
            (RegionKind::OnlyIncoming, _) => "Only incoming",
            (RegionKind::BothSame, _) => "Both the same",
        };
        for line in 0..long {
            if region.kind == RegionKind::Same && long > 2 * KEPT + 1 && (KEPT..long - KEPT).contains(&line) {
                if line == KEPT {
                    let dots = || "\u{2026}".to_owned();
                    rows.push(Shown { region: number, line, cells: [String::new(), dots(), dots(), dots(), dots()] });
                }
                continue;
            }
            let cell = |side: usize| sides[side].get(line).cloned().unwrap_or_default();
            let result = match (&region.choice, line) {
                (None, 0) => "choose".to_owned(),
                (None, _) => String::new(),
                _ => cell(3),
            };
            let first = if line == 0 { what.to_owned() } else { String::new() };
            rows.push(Shown { region: number, line, cells: [first, cell(0), cell(1), cell(2), result] });
        }
    }
    rows
}

fn merge(screen: &Screen) -> Option<&Merge> {
    screen.view()?.merges.get(screen.conflict.as_ref()?)?.as_ref().ok()
}

pub(crate) fn blocks(screen: &Screen) -> Vec<Block> {
    let Some(path) = &screen.conflict else { return vec![quiet("Choose a file in conflict.")] };
    let mut blocks = vec![Block::Heading(Words::new(path.clone(), Look::Strong))];
    let held_up = screen.held_up();
    let sides = Block::Buttons(vec![
        button("whole.current", "Take the whole current file", held_up.clone()),
        button("whole.incoming", "Take the whole incoming file", held_up.clone()),
    ]);
    let merge = match screen.view().and_then(|view| view.merges.get(path)) {
        None => {
            blocks.push(quiet("There is no conflict to show for this file."));
            return blocks;
        }
        Some(Err(_)) => {
            blocks.extend([quiet("One side deleted this file, or it is no text. Take one side as a whole."), sides]);
            return blocks;
        }
        Some(Ok(merge)) => merge,
    };
    let open = merge.open();
    let words = match open {
        0 => Words::new("Every conflict has a choice.", Look::Good),
        1 => Words::new("1 conflict is open.", Look::Bad),
        open => Words::new(format!("{open} conflicts are open."), Look::Bad),
    };
    let rows = rows(merge);
    let kind = rows.get(screen.row(PARTS)).map(|row| merge.regions[row.region].kind);
    let same = kind.is_none_or(|kind| kind == RegionKind::Same);
    let no_part = same.then(|| "Go to a part that changed first.".to_owned());
    let wait = held_up.or_else(|| (open > 0).then(|| "Choose for every conflict first.".to_owned()));
    let heads = [
        "Part".to_owned(),
        format!("Current: {}", merge.current_name),
        "Before".to_owned(),
        format!("Incoming: {}", merge.incoming_name),
        "Result".to_owned(),
    ];
    blocks.extend([
        Block::Message { id: id("merge-state"), words },
        Block::Buttons(vec![
            button("merge.next", "Next conflict", (open == 0).then(|| "No conflict is open.".to_owned())),
            button("merge.current", "Current", no_part.clone()),
            button("merge.incoming", "Incoming", no_part.clone()),
            button("merge.both", "Current, then incoming", no_part.clone()),
            button("merge.both-turned", "Incoming, then current", no_part.clone()),
            button("merge.before", "As before", no_part.clone()),
            button("merge.open-again", "Choose again", no_part),
            button("merge.done", "Solved: write the file", wait),
        ]),
        quiet("The buttons are for the part that the keys are at. A line under Result can be changed with Enter."),
        Block::Table(Table {
            id: PARTS.to_owned(),
            name: format!("Three versions of {path} and the result"),
            heads: heads.into_iter().map(|label| Head { label, sorted: None }).collect(),
            rows: rows.len(),
            shown: 0,
            selected: Some(screen.row(PARTS)),
            edits: true,
            cell: Rc::new(move |row, column| rows.get(row).map_or(String::new(), |row| row.cells[column].clone())),
        }),
        sides,
    ]);
    blocks
}

pub(crate) fn act(screen: &mut Screen, act: &Act) -> Result<(), String> {
    match act {
        Act::Edit(table, row, column, text) if table == PARTS => return edit(screen, *row, *column, text),
        Act::Press(pressed) => press(screen, pressed.strip_prefix("source-control.").unwrap_or_default()),
        _ => {}
    }
    Ok(())
}

/// `None` opens the conflict again.
fn choose(screen: &mut Screen, region: usize, choice: Option<Choice>) {
    let Some(path) = screen.conflict.clone() else { return };
    let view = screen.git.repositories.get_mut(screen.git.shown);
    if let Some(Ok(merge)) = view.and_then(|view| view.merges.get_mut(&path)) {
        match choice {
            Some(choice) => merge.choose(region, choice),
            None => merge.take_back(region),
        }
    }
}

fn edit(screen: &mut Screen, row: usize, column: usize, text: &str) -> Result<(), String> {
    let Some(merge) = merge(screen) else { return Ok(()) };
    let Some(Shown { region, line, .. }) = rows(merge).into_iter().nth(row) else { return Ok(()) };
    let part = &merge.regions[region];
    if column != RESULT {
        return Err("Only the result can be changed.".to_owned());
    }
    if part.kind == RegionKind::Same {
        return Err("Both sides left this part alone. Change it in the editor after the merge.".to_owned());
    }
    if part.choice.is_none() {
        return Err("Choose a side for this part first; then its lines can be changed.".to_owned());
    }
    let end = if merge.current().contains("\r\n") { "\r\n" } else { "\n" };
    let result = merge.text_of(part);
    let mut lines: Vec<String> = result.split_inclusive('\n').map(str::to_owned).collect();
    match lines.get_mut(line) {
        Some(old) => {
            let kept = old.trim_end_matches(['\r', '\n']).len();
            *old = format!("{text}{}", &old[kept..]);
        }
        None => {
            if let Some(last) = lines.last_mut().filter(|last| !last.ends_with('\n')) {
                last.push_str(end);
            }
            lines.push(format!("{text}{end}"));
        }
    }
    choose(screen, region, Some(Choice::Text(lines.concat())));
    Ok(())
}

fn press(screen: &mut Screen, pressed: &str) {
    let Some(path) = screen.conflict.clone() else { return };
    let choice = match pressed {
        "whole.current" => return screen.risk(Risk::TakeSide { path, side: MergeSide::Current }),
        "whole.incoming" => return screen.risk(Risk::TakeSide { path, side: MergeSide::Incoming }),
        "merge.done" => {
            let requests = screen.git.resolve(screen.git.shown, &path);
            return screen.send(requests);
        }
        "merge.next" => return next_open(screen),
        "merge.current" => Some(Choice::Current),
        "merge.incoming" => Some(Choice::Incoming),
        "merge.both" => Some(Choice::CurrentThenIncoming),
        "merge.both-turned" => Some(Choice::IncomingThenCurrent),
        "merge.before" => Some(Choice::Base),
        "merge.open-again" => None,
        _ => return,
    };
    let region = merge(screen).and_then(|merge| rows(merge).get(screen.row(PARTS)).map(|row| row.region));
    if let Some(region) = region {
        choose(screen, region, choice);
    }
}

fn next_open(screen: &mut Screen) {
    let Some(merge) = merge(screen) else { return };
    let rows = rows(merge).into_iter().enumerate();
    let open = rows.filter(|(_, row)| row.line == 0 && merge.regions[row.region].choice.is_none());
    let open: Vec<usize> = open.map(|(at, _)| at).collect();
    let at = screen.row(PARTS);
    if let Some(next) = open.iter().find(|row| **row > at).or(open.first()) {
        screen.set_row(PARTS, *next);
    }
}
