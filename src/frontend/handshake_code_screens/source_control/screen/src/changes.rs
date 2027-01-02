//! The page at the left: the repositories, the message, and the files that changed.

use std::path::Path;

use handshake_git::{Change, Network, Operation, Risk, Side};
use handshake_page_view::{Act, Area, Block, Button, Card, Look, Row, Words};
use handshake_source_control::{same_file_key, Changes, Group, Message, Question, RepositoryView, Row as File, TreeLine};

use crate::screen::{button, id, list, name_of, quiet, row, Screen, Tab};

pub(crate) const REPOSITORIES: &str = "source-control.repositories";
const FILES: &str = "source-control.files";
const MESSAGE: &str = "source-control.message";

/// A line of the list of files.
enum Line {
    Group(Group),
    Folder { path: String, name: String, level: u8 },
    File(File, u8),
}

fn lines(screen: &Screen, changes: &Changes) -> Vec<Line> {
    let mut lines = Vec::new();
    for group in Group::ALL {
        if changes.group(group).next().is_none() {
            continue;
        }
        lines.push(Line::Group(group));
        if !screen.as_tree {
            lines.extend(changes.group(group).map(|file| Line::File(file.clone(), 1)));
            continue;
        }
        let level = |depth: usize| u8::try_from(depth + 1).unwrap_or(u8::MAX);
        lines.extend(changes.tree(group, &screen.closed).into_iter().map(|line| match line {
            TreeLine::Folder { path, name, depth } => Line::Folder { path, name, level: level(depth) },
            TreeLine::File { row, depth } => Line::File(row.clone(), level(depth)),
        }));
    }
    lines
}

fn line_at(screen: &Screen, at: usize) -> Option<Line> {
    lines(screen, screen.view()?.changes.as_ref()?).into_iter().nth(at)
}

fn word(operation: Operation) -> &'static str {
    match operation {
        Operation::Merge => "merge",
        Operation::Rebase => "rebase",
        Operation::CherryPick => "cherry-pick",
        Operation::Revert => "revert",
    }
}

fn plural(count: usize, one: &str) -> String {
    if count == 1 { format!("1 {one}") } else { format!("{count} {one}s") }
}

/// The branch and how far it is from the remote.
fn place(view: &RepositoryView) -> String {
    let Some(state) = &view.state else { return "reading".to_owned() };
    let mut text = state.branch.clone().unwrap_or_else(|| "no branch".to_owned());
    if !state.outgoing.is_empty() {
        text += &format!("  {} to push", state.outgoing.len());
    }
    if !state.incoming.is_empty() {
        text += &format!("  {} to pull", state.incoming.len());
    }
    if state.branch.is_some() && state.upstream.is_none() {
        text += "  not published";
    } else if state.upstream_gone {
        text += "  its remote branch is gone";
    }
    text
}

fn file_row(screen: &Screen, view: &RepositoryView, (file, level): (&File, u8), at: usize, held_up: &Option<String>) -> Row {
    let (look, label) = match file.group {
        Group::Merge => (Look::Bad, "Solve"),
        Group::Staged => (Look::Good, "Unstage"),
        Group::Changes => (Look::Busy, "Stage"),
    };
    let folder = file.path.trim_end_matches('/').strip_suffix(file.name()).unwrap_or_default().trim_end_matches('/');
    let mut words = vec![(format!("{}  ", file.letter()), look), (file.name().to_owned(), Look::Normal)];
    if let Some(old) = &file.old_path {
        words.push((format!("  from {old}"), Look::Small));
    } else if !screen.as_tree && !folder.is_empty() {
        words.push((format!("  {folder}"), Look::Small));
    }
    let disabled = held_up.clone().filter(|_| file.group != Group::Merge);
    let name = format!("{label} {}, {}", file.path, file.word());
    let action = Button { name, ..button(&format!("file-{at}"), label, disabled) };
    Row { tick: Some(view.selection.contains(file)), level, button: Some(action), ..row(words) }
}

fn question(view: &RepositoryView) -> Option<Block> {
    const MOST: usize = 12;
    let normal = |text: String| Block::Text(Words::new(text, Look::Normal));
    let (title, mut blocks, yes) = match view.question.as_ref()? {
        Question::Loss(loss) => {
            let lost = loss.lost.iter().take(MOST);
            let mut blocks: Vec<Block> = lost.map(|lost| normal(format!("{} ({})", lost.name, lost.what))).collect();
            if loss.total > MOST {
                blocks.push(quiet(format!("and {} more", loss.total - MOST)));
            }
            blocks.extend(loss.notes.iter().map(quiet));
            (loss.question.clone(), blocks, "Yes, do it")
        }
        Question::Sure { text, confirm, .. } => {
            ("Is this what you want?".to_owned(), text.iter().cloned().map(normal).collect(), *confirm)
        }
    };
    blocks.insert(0, Block::Message { id: id("question.text"), words: Words::new(title.clone(), Look::Bad) });
    blocks.push(Block::Buttons(vec![button("question.no", "Cancel", None), button("question.yes", yes, None)]));
    Some(Block::Card(Card { id: id("question"), name: title, value: String::new(), blocks }))
}

/// A merge, rebase, cherry-pick or revert that waits for the person.
fn operation(view: &RepositoryView, held_up: &Option<String>) -> Option<Block> {
    let state = view.state.as_ref()?;
    let what = word(state.operation?);
    let open = match state.conflicts {
        0 => "No file is in conflict any more.".to_owned(),
        count => format!("{} in conflict.", plural(count, "file")),
    };
    let wait = (state.conflicts > 0).then(|| "Solve the files in conflict first.".to_owned());
    let mut buttons = vec![
        button("operation.continue", &format!("Finish the {what}"), held_up.clone().or(wait)),
        button("operation.stop", &format!("Stop the {what}"), held_up.clone()),
    ];
    if state.operation == Some(Operation::Rebase) {
        buttons.push(button("operation.skip", "Leave this commit out", held_up.clone()));
    }
    let name = format!("A {what} is going on");
    let blocks = vec![
        Block::Text(Words::new(name.clone(), Look::Strong)),
        Block::Text(Words::new(open.clone(), Look::Normal)),
        Block::Buttons(buttons),
    ];
    Some(Block::Card(Card { id: id("operation"), name, value: open, blocks }))
}

pub(crate) fn blocks(screen: &Screen) -> Vec<Block> {
    let mut blocks = Vec::new();
    if let Some(trouble) = &screen.trouble {
        blocks.push(Block::Message { id: id("trouble-outside"), words: Words::new(trouble, Look::Bad) });
    }
    if !screen.host.is_ready() {
        blocks.push(quiet("Sign in and open a workspace to work with Git in the opened folders."));
        return blocks;
    }
    let Some(view) = screen.view() else {
        blocks.push(quiet("No repository is in the folders that are opened."));
        blocks.push(Block::Buttons(vec![button("to-new", "New repository", None)]));
        return blocks;
    };
    if screen.git.repositories.len() > 1 {
        let rows = screen.git.repositories.iter().map(|view| {
            let count = view.changes.as_ref().map_or(0, Changes::count);
            let changed = if count == 0 { String::new() } else { format!("  {} changed", plural(count, "file")) };
            row([(name_of(&view.root), Look::Strong), (format!("  {}", place(view)), Look::Quiet), (changed, Look::Busy)])
        });
        let shown = screen.git.repositories.len().min(5);
        blocks.push(list(screen, REPOSITORIES, "Repositories", rows.collect(), shown));
    }
    let held_up = screen.held_up();
    let title = vec![Words::new(name_of(&view.root), Look::Strong), Words::new(place(view), Look::Quiet)];
    blocks.push(Block::Line(title, None));
    if let Some(trouble) = &view.trouble {
        blocks.push(Block::Message { id: id("trouble"), words: Words::new(trouble, Look::Bad) });
    }
    if let Some(trouble) = &view.fetch_trouble {
        blocks.push(quiet(format!("Fetching by itself does not work: {trouble}")));
    }
    if view.needs_trust {
        if let Some(folder) = screen.opened_folder_of(&view.root) {
            let folder = folder.display();
            blocks.push(quiet(format!(
                "Git can start programs that a repository names. Trust {folder} only when you know who made everything in it."
            )));
            blocks.push(Block::Buttons(vec![button("trust", &format!("Trust {folder}"), None)]));
        }
    }
    blocks.extend(question(view));
    if let Some(busy) = &view.busy {
        let words = Words::new(format!("{} {}", busy.what, busy.progress), Look::Busy);
        blocks.push(Block::Message { id: id("busy"), words });
        if busy.can_stop {
            blocks.push(Block::Buttons(vec![button("stop", "Stop", None)]));
        }
    } else if let Some(told) = &view.told {
        blocks.push(Block::Message { id: id("told"), words: Words::new(told, Look::Good) });
    }
    blocks.extend(operation(view, &held_up));
    blocks.push(Block::Buttons(vec![
        button("fetch", "Fetch", held_up.clone()),
        button("pull", "Pull", held_up.clone()),
        button("push", "Push", held_up.clone()),
        button("sync", "Pull and push", held_up.clone()),
        button("look", "Look again", None),
    ]));
    blocks.extend(message(screen, view, &held_up));
    let Some(changes) = &view.changes else {
        blocks.push(quiet("Reading the changes."));
        return blocks;
    };
    if changes.rows.is_empty() {
        blocks.push(quiet("Nothing changed since the last commit."));
        return blocks;
    }
    let ticked = changes.rows.iter().any(|file| view.selection.contains(file));
    let which = if ticked { "ticked" } else { "all" };
    let none = held_up.clone().or_else(|| (!ticked).then(|| "Tick files first.".to_owned()));
    blocks.push(Block::Buttons(vec![
        button("stage", &format!("Stage {which}"), held_up.clone()),
        button("unstage", &format!("Unstage {which}"), held_up.clone()),
        button("discard", "Discard ticked", none),
    ]));
    blocks.push(Block::Switch { id: id("as-tree"), name: "As a tree".to_owned(), on: screen.as_tree });
    let rows = lines(screen, changes).into_iter().enumerate().map(|(at, line)| match line {
        Line::Group(group) => {
            row([(group.title().to_owned(), Look::Strong), (format!("  {}", changes.group(group).count()), Look::Quiet)])
        }
        Line::Folder { path, name, level } => {
            let sign = if screen.closed.contains(&path) { "\u{25B8} " } else { "\u{25BE} " };
            Row { level, ..row([(format!("{sign}{name}"), Look::Quiet)]) }
        }
        Line::File(file, level) => file_row(screen, view, (&file, level), at, &held_up),
    });
    blocks.push(list(screen, FILES, "Changed files", rows.collect(), 0));
    blocks
}

fn message(screen: &Screen, view: &RepositoryView, held_up: &Option<String>) -> Vec<Block> {
    let text = screen.git.drafts.get(&view.root);
    let mut blocks = vec![Block::Area(Area {
        id: MESSAGE.to_owned(),
        name: "Message of the commit".to_owned(),
        value: text.to_owned(),
        hint: "What did you change? Ctrl+Enter commits.".to_owned(),
        shown: 3,
        ..Area::default()
    })];
    let message = Message(text);
    if message.too_long() > 0 {
        blocks.push(quiet(format!("The first line is {} too long for lists of commits.", plural(message.too_long(), "letter"))));
    }
    if message.needs_empty_line() {
        blocks.push(quiet("Leave the second line empty, or Git joins it to the first."));
    }
    let nothing = view.state.as_ref().is_some_and(|state| state.commit.is_none());
    let no_commit = held_up.clone().or_else(|| nothing.then(|| "There is no commit yet.".to_owned()));
    blocks.push(Block::Buttons(vec![
        button("commit", "Commit", held_up.clone()),
        button("amend", "Add to the last commit", no_commit.clone()),
        button("undo", "Undo the last commit", no_commit),
        button("older", "Earlier message", None),
        button("newer", "Later message", None),
    ]));
    blocks
}

/// The ticked files of a group, or all of it when no file is ticked.
fn files(screen: &Screen, group: Group) -> Vec<File> {
    let Some((view, changes)) = screen.view().and_then(|view| Some((view, view.changes.as_ref()?))) else {
        return Vec::new();
    };
    let any = changes.rows.iter().any(|file| view.selection.contains(file));
    changes.group(group).filter(|file| !any || view.selection.contains(file)).cloned().collect()
}

fn stage(screen: &mut Screen, files: &[File]) {
    let unsaved = screen.host.unsaved();
    let files: Vec<&File> = files.iter().collect();
    if !files.is_empty() {
        let requests = screen.git.stage(screen.git.shown, &files, &unsaved);
        screen.send(requests);
    }
}

fn unstage(screen: &mut Screen, files: &[File]) {
    let files: Vec<&File> = files.iter().collect();
    if !files.is_empty() {
        let requests = screen.git.unstage(screen.git.shown, &files);
        screen.send(requests);
    }
}

fn open(screen: &mut Screen, file: File) -> Result<(), String> {
    match file.group {
        Group::Merge => screen.show_conflict(file.path),
        Group::Staged => screen.show_file(file.path, Side::Staged),
        // It has no lines of its own here.
        Group::Changes if file.is_repository() => return show_inner(screen, &file.path),
        Group::Changes => screen.show_file(file.path, Side::Unstaged),
    }
    Ok(())
}

/// Go to a repository that lies in the one that is shown, or to another folder.
pub(crate) fn show_inner(screen: &mut Screen, path: &str) -> Result<(), String> {
    let Some(inner) = screen.view().map(|view| view.root.join(path.trim_end_matches('/'))) else { return Ok(()) };
    let key = same_file_key(&inner);
    let found = screen.git.repositories.iter().position(|view| same_file_key(&view.root) == key);
    let at = found.ok_or_else(|| format!("Open the folder {} in this workspace first.", inner.display()))?;
    screen.show_repository(at);
    Ok(())
}

pub(crate) fn act(screen: &mut Screen, act: &Act) -> Result<(), String> {
    match act {
        Act::Pick(list, at) | Act::Move(list, at) if list == REPOSITORIES => screen.show_repository(*at),
        Act::Pick(list, at) if list == FILES => match line_at(screen, *at) {
            Some(Line::File(file, _)) => return open(screen, file),
            Some(Line::Folder { path, .. }) => {
                if !screen.closed.remove(&path) {
                    screen.closed.insert(path);
                }
            }
            _ => {}
        },
        Act::Tick(list, at, _) if list == FILES => {
            let line = line_at(screen, *at);
            if let (Some(Line::File(file, _)), Some(view)) = (line, screen.git.repositories.get_mut(screen.git.shown)) {
                view.selection.click(&file, &[], true, false);
            }
        }
        Act::Switch(switch, on) if *switch == id("as-tree") => screen.as_tree = *on,
        Act::Type(area, text) if area == MESSAGE => {
            if let Some(root) = screen.view().map(|view| view.root.clone()) {
                screen.git.drafts.set(&root, text);
            }
        }
        Act::Enter(area) if area == MESSAGE => return press(screen, "commit"),
        Act::Press(pressed) => return press(screen, pressed.strip_prefix("source-control.").unwrap_or_default()),
        _ => {}
    }
    Ok(())
}

fn press(screen: &mut Screen, pressed: &str) -> Result<(), String> {
    let at = screen.git.shown;
    if let Some(line) = pressed.strip_prefix("file-").and_then(|line| line.parse().ok()) {
        let Some(Line::File(file, _)) = line_at(screen, line) else { return Ok(()) };
        match file.group {
            Group::Merge => screen.show_conflict(file.path),
            Group::Staged => unstage(screen, &[file]),
            Group::Changes => stage(screen, &[file]),
        }
        return Ok(());
    }
    match pressed {
        "to-new" => screen.show(Tab::New),
        "trust" => {
            let folder = screen.view().and_then(|view| screen.opened_folder_of(&view.root)).map(Path::to_path_buf);
            if let Some(folder) = folder {
                screen.host.trust(folder);
            }
        }
        "question.yes" | "question.no" => {
            let requests = screen.git.answer(at, pressed == "question.yes");
            screen.send(requests);
        }
        "stop" => {
            if let Some(ticket) = screen.view().and_then(|view| view.busy.as_ref()).map(|busy| busy.ticket) {
                screen.host.stop(ticket);
            }
        }
        "operation.continue" => screen.change(Change::Continue),
        "operation.stop" => screen.risk(Risk::Abort),
        "operation.skip" => screen.risk(Risk::SkipRebaseStep),
        "fetch" => screen.network(Network::Fetch { remote: None, prune: false, unattended: false }),
        "pull" => {
            let how = screen.host.choices().pull;
            screen.network(Network::Pull { how });
        }
        "push" => return crate::refs::push(screen),
        "sync" => {
            let how = screen.host.choices().pull;
            let requests = screen.git.sync(at, how);
            screen.send(requests);
        }
        "look" => {
            let requests = screen.git.refresh(at);
            screen.send(requests);
        }
        "commit" => {
            let unsaved = screen.host.unsaved();
            let requests = screen.git.commit(at, &unsaved);
            screen.send(requests);
        }
        "amend" => {
            let requests = screen.git.amend(at);
            screen.send(requests);
        }
        "undo" => screen.change(Change::UndoLastCommit),
        "older" | "newer" => recall(screen, pressed == "older"),
        "stage" => {
            let mut all = files(screen, Group::Changes);
            // A conflict only counts as solved when the person ticked that file.
            let solved = files(screen, Group::Merge);
            all.extend(solved.into_iter().filter(|file| screen.view().is_some_and(|view| view.selection.contains(file))));
            stage(screen, &all);
        }
        "unstage" => unstage(screen, &files(screen, Group::Staged)),
        "discard" => {
            let ticked = files(screen, Group::Changes);
            if ticked.is_empty() {
                return Err("Only changes that are not staged can be discarded. Unstage these files first.".to_owned());
            }
            screen.risk(Risk::Discard { paths: ticked.iter().flat_map(File::git_paths).collect() });
        }
        _ => {}
    }
    Ok(())
}

/// Puts an earlier message in the field, or goes back towards what was typed.
fn recall(screen: &mut Screen, older: bool) {
    let Some(view) = screen.git.repositories.get_mut(screen.git.shown) else { return };
    let typed = screen.git.drafts.get(&view.root).to_owned();
    let found = if older { view.recall.older(&typed).map(str::to_owned) } else { view.recall.newer() };
    match found {
        Some(text) => screen.git.drafts.set(&view.root, &text),
        None if older => screen.recall_when_read(),
        None => {}
    }
}
