//! Commits: the graph of all branches, the history of a file or line, and what one commit changed.

use handshake_git::{Change, ChangedFile, Commit, FileChangeKind, Read, RefKind, Risk, SwitchTo};
use handshake_page_view::{Act, Block, Card, Lanes, Look, Row, Words};
use handshake_source_control::{ago, Graph, GraphRow, Segment, Travel};

use crate::screen::{button, id, list, now, quiet, row, short, text_button, InCommit, Screen, Tab, PAGE};

const COMMITS: &str = "source-control.commits";
const ENTRIES: &str = "source-control.entries";
const FILES: &str = "source-control.commit-files";
const COMPARED: &str = "source-control.compared";
const TEXT: &str = "source-control.commit-lines";

pub(crate) fn of_line(screen: &mut Screen, path: String, line: u32) {
    screen.history_of = Some(path.clone());
    screen.in_commit = None;
    screen.tab = Tab::FileHistory;
    if let Some(view) = screen.git.repositories.get_mut(screen.git.shown) {
        view.line_history = None;
        view.file_histories.remove(&path);
    }
    screen.read(Read::LineHistory { path, first: line, last: line, limit: PAGE });
}

/// `width`: of the widest row, so that the words of all rows begin at one place.
fn lanes(graph: &GraphRow, width: usize) -> Lanes {
    let small = |number: usize| u8::try_from(number).unwrap_or(u8::MAX);
    // Colours go round and round, so any part of the number will do.
    let color = |number: usize| (number % 240) as u8;
    let line = |line: &Segment| (small(line.from), small(line.to), color(line.color));
    Lanes {
        width: small(width),
        dot: (small(graph.lane), color(graph.color)),
        above: graph.above.iter().map(line).collect(),
        below: graph.below.iter().map(line).collect(),
    }
}

fn words(commit: &Commit) -> Vec<(String, Look)> {
    let mut words = Vec::new();
    for one in &commit.refs {
        let look = match one.kind {
            RefKind::Head | RefKind::CurrentBranch => Look::Good,
            RefKind::Branch | RefKind::RemoteBranch => Look::Busy,
            RefKind::Tag => Look::Strong,
        };
        words.push((format!("[{}] ", one.name), look));
    }
    words.push((commit.subject.clone(), Look::Normal));
    words.push((format!("   {}, {}", commit.author, ago(commit.time, now())), Look::Small));
    words
}

pub(crate) fn graph(screen: &Screen) -> Vec<Block> {
    let Some(view) = screen.view() else { return Vec::new() };
    if !view.graph.is_read() {
        return vec![quiet("Reading the history.")];
    }
    let held_up = screen.held_up();
    let width = view.graph.rows.iter().map(GraphRow::width).max().unwrap_or(1);
    let rows = view.graph.commits.iter().zip(&view.graph.rows).map(|(commit, lane)| {
        let mut all = Vec::new();
        match view.state.as_ref().and_then(|state| Graph::travel(&commit.id, state)) {
            Some(Travel::Outgoing) => all.push(("to push  ".to_owned(), Look::Busy)),
            Some(Travel::Incoming) => all.push(("to pull  ".to_owned(), Look::Busy)),
            None => {}
        }
        all.extend(words(commit));
        Row { lanes: Some(lanes(lane, width)), ..row(all) }
    });
    let first = screen.compare_from.as_deref();
    let compare = first.map_or("Compare from here".to_owned(), |from| format!("Compare with {}", short(from)));
    let mut buttons = vec![
        button("commit.open", "Show the commit", None),
        button("commit.take", "Take it over here", held_up.clone()),
        button("commit.revert", "Undo it with a new commit", held_up.clone()),
        button("commit.switch", "Look at this state", held_up.clone()),
        text_button("commit.branch", "New branch here", "Name of the new branch", held_up.clone()),
        text_button("commit.tag", "New tag here", "Name of the new tag", held_up),
        button("commit.compare", &compare, None),
    ];
    if view.graph.more {
        buttons.push(button("commit.more", "Older commits", None));
    }
    let small = view.open_commit.is_some() || view.compared.is_some();
    let rows = list(screen, COMMITS, "Commits", rows.collect(), if small { 10 } else { 0 });
    let mut blocks = vec![Block::Buttons(buttons), rows];
    blocks.extend(open_commit(screen));
    blocks.extend(compared(screen));
    blocks
}

fn changed(file: &ChangedFile) -> Row {
    let (letter, look) = match file.kind {
        FileChangeKind::Added => ("A  ", Look::Good),
        FileChangeKind::Modified => ("M  ", Look::Busy),
        FileChangeKind::Deleted => ("D  ", Look::Bad),
        FileChangeKind::Renamed => ("R  ", Look::Busy),
        FileChangeKind::Copied => ("C  ", Look::Busy),
    };
    let from = file.old_path.as_ref().map_or(String::new(), |old| format!("  from {old}"));
    row([(letter.to_owned(), look), (file.path.clone(), Look::Normal), (from, Look::Small)])
}

/// The commit or stash that is open, with its files and the lines of the chosen one.
pub(crate) fn open_commit(screen: &Screen) -> Vec<Block> {
    let Some(open) = screen.view().and_then(|view| view.open_commit.as_ref()) else { return Vec::new() };
    let commit = &open.commit;
    let who = format!("{}  {} <{}>, {}", short(&commit.id), commit.author, commit.mail, ago(commit.time, now()));
    let message = Block::Text(Words::new(open.message.trim(), Look::Normal));
    let inside = vec![quiet(who.clone()), message];
    let rows = open.files.iter().map(changed).collect();
    let mut blocks = vec![
        Block::Card(Card { id: id("commit-card"), name: "Commit".to_owned(), value: who, blocks: inside }),
        Block::Buttons(vec![button("commit.close", "Close the commit", None)]),
        list(screen, FILES, "Files of the commit", rows, open.files.len().clamp(1, 8)),
    ];
    if screen.in_commit.as_ref().is_some_and(|(file, _)| file.from.is_none()) {
        blocks.extend(lines(screen));
    }
    blocks
}

pub(crate) fn compared(screen: &Screen) -> Vec<Block> {
    let Some(files) = screen.view().and_then(|view| view.compared.as_ref()) else { return Vec::new() };
    let mut blocks = vec![
        Block::Heading(Words::new(format!("Files that differ: {}", files.len()), Look::Strong)),
        Block::Buttons(vec![button("commit.close-compared", "Close the comparison", None)]),
        list(screen, COMPARED, "Files that differ", files.iter().map(changed).collect(), files.len().clamp(1, 8)),
    ];
    if screen.in_commit.as_ref().is_some_and(|(file, _)| file.from.is_some()) {
        blocks.extend(lines(screen));
    }
    blocks
}

fn lines(screen: &Screen) -> Vec<Block> {
    let Some((file, lines)) = &screen.in_commit else { return Vec::new() };
    let title = Block::Heading(Words::new(format!("{} in {}", file.path, short(&file.commit)), Look::Strong));
    let back = button("commit.restore", "Put the file back as it was then", screen.held_up());
    let lines = match lines {
        Ok(lines) => list(screen, TEXT, "Changed lines", lines.iter().map(crate::difference::words).collect(), 0),
        Err(why) => quiet(*why),
    };
    vec![title, Block::Buttons(vec![back]), lines]
}

/// The commits of the file or line whose history is shown, each with the file as it was called then.
fn entries(screen: &Screen) -> Vec<(Commit, Option<ChangedFile>)> {
    let Some((view, path)) = screen.view().zip(screen.history_of.as_ref()) else { return Vec::new() };
    match (view.file_histories.get(path), &view.line_history) {
        (Some(page), _) => page.entries.iter().map(|(commit, file)| (commit.clone(), Some(file.clone()))).collect(),
        (None, Some((of, commits))) if of == path => commits.iter().map(|commit| (commit.clone(), None)).collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn of_file(screen: &Screen) -> Vec<Block> {
    let Some(path) = &screen.history_of else { return vec![quiet("Choose a file, then its history.")] };
    let page = screen.view().and_then(|view| view.file_histories.get(path));
    let title = if page.is_some() { format!("History of {path}") } else { format!("History of a line in {path}") };
    let mut blocks = vec![Block::Heading(Words::new(title, Look::Strong))];
    let entries = entries(screen);
    if entries.is_empty() {
        blocks.push(quiet("No commit is known for this yet."));
        return blocks;
    }
    if page.is_some_and(|page| page.more) {
        blocks.push(Block::Buttons(vec![button("commit.more-of-file", "Older commits", None)]));
    }
    let rows = entries.iter().map(|(commit, _)| row(words(commit))).collect();
    blocks.push(list(screen, ENTRIES, "Commits", rows, if screen.in_commit.is_some() { 8 } else { 0 }));
    blocks.extend(lines(screen));
    blocks
}

fn at_commit(screen: &Screen) -> Option<String> {
    Some(screen.view()?.graph.commits.get(screen.row(COMMITS))?.id.clone())
}

pub(crate) fn act(screen: &mut Screen, act: &Act) {
    match act {
        Act::Pick(list, _) if list == COMMITS => show(screen),
        Act::Pick(list, at) if list == FILES => {
            let open = screen.view().and_then(|view| view.open_commit.as_ref());
            let file = open.and_then(|open| Some((open.commit.id.clone(), open.files.get(*at)?.clone())));
            if let Some((commit, file)) = file {
                screen.open_in_commit(InCommit { commit, path: file.path, old_path: file.old_path, from: None });
            }
        }
        Act::Pick(list, at) if list == COMPARED => {
            let file = screen.view().and_then(|view| view.compared.as_ref()?.get(*at)).cloned();
            if let (Some(file), Some((from, commit))) = (file, screen.compared.clone()) {
                screen.open_in_commit(InCommit { commit, path: file.path, old_path: file.old_path, from: Some(from) });
            }
        }
        Act::Pick(list, at) if list == ENTRIES => {
            let Some((commit, file)) = entries(screen).into_iter().nth(*at) else { return };
            let named = file.map(|file| (file.path, file.old_path));
            let Some((path, old_path)) = named.or_else(|| Some((screen.history_of.clone()?, None))) else { return };
            screen.open_in_commit(InCommit { commit: commit.id, path, old_path, from: None });
        }
        Act::Type(pressed, name) if *pressed == id("commit.branch") => {
            if let Some(from) = at_commit(screen) {
                screen.change(Change::CreateBranch { name: name.trim().to_owned(), from: Some(from), switch: false });
            }
        }
        Act::Type(pressed, name) if *pressed == id("commit.tag") => {
            if let Some(at) = at_commit(screen) {
                screen.change(Change::CreateTag { name: name.trim().to_owned(), at: Some(at), message: String::new() });
            }
        }
        Act::Press(pressed) => press(screen, pressed.strip_prefix("source-control.commit.").unwrap_or_default()),
        _ => {}
    }
}

fn show(screen: &mut Screen) {
    if let Some(id) = at_commit(screen) {
        screen.in_commit = None;
        screen.read(Read::Commit { id });
    }
}

fn press(screen: &mut Screen, pressed: &str) {
    match pressed {
        "open" => show(screen),
        "take" | "revert" | "switch" => {
            let Some(commit) = at_commit(screen) else { return };
            screen.change(match pressed {
                "take" => Change::CherryPick { commit },
                "revert" => Change::Revert { commit },
                _ => Change::Switch { to: SwitchTo::Commit(commit) },
            });
        }
        "compare" => match (screen.compare_from.take(), at_commit(screen)) {
            (Some(from), Some(to)) => screen.compare(from, to),
            (None, at) => screen.compare_from = at,
            _ => {}
        },
        "more" => {
            let request = screen.git.read_graph(screen.git.shown, false);
            screen.send(request);
        }
        "more-of-file" => {
            let Some(path) = screen.history_of.clone() else { return };
            let skip = entries(screen).len();
            screen.read(Read::FileHistory { path, skip, limit: PAGE });
        }
        "close" | "close-compared" => {
            screen.in_commit = None;
            let Some(view) = screen.git.repositories.get_mut(screen.git.shown) else { return };
            if pressed == "close" {
                view.open_commit = None;
            } else {
                view.compared = None;
            }
        }
        "restore" => {
            let file = screen.in_commit.as_ref().map(|(file, _)| file.clone());
            if let Some(InCommit { path, commit, .. }) = file {
                screen.risk(Risk::RestoreFile { path, commit });
            }
        }
        _ => {}
    }
}
