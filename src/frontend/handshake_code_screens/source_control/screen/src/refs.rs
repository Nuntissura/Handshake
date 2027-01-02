//! Branches, tags, stashes, worktrees and remotes.

use std::path::{Path, PathBuf};

use handshake_git::{Branch, Change, MergeHow, Network, Read, Remote, Risk, StashWhat, SwitchTo};
use handshake_page_view::{Act, Block, Choice, Look, Row, Words};
use handshake_source_control::{ago, same_file_key};

use crate::screen::{button, field, id, list, now, quiet, row, text_button, Screen, Tab};

const BRANCHES: &str = "source-control.branches";
const TAGS: &str = "source-control.tags";
const STASHES: &str = "source-control.stashes";
const WORKTREES: &str = "source-control.worktrees";
const SUBMODULES: &str = "source-control.submodules";
const REMOTES: &str = "source-control.remotes";
/// The list of remotes to choose from, for tags and for publishing.
const TO: &str = "source-control.to-remote";

fn none(held_up: &Option<String>, missing: bool, what: &str) -> Option<String> {
    held_up.clone().or_else(|| missing.then(|| format!("Choose a {what} first.")))
}

fn branch(screen: &Screen) -> Option<&Branch> {
    screen.view()?.branches.get(screen.row(BRANCHES))
}

fn remote(screen: &Screen, chosen: &str) -> Option<String> {
    Some(screen.view()?.remotes.get(screen.row(chosen))?.name.clone())
}

/// `origin/work` as the remote and the name there. The name of a remote can hold a slash itself.
fn parts<'a>(name: &'a str, remotes: &[Remote]) -> Option<(String, &'a str)> {
    let found = remotes.iter().filter_map(|remote| {
        Some((remote.name.clone(), name.strip_prefix(&remote.name)?.strip_prefix('/')?))
    });
    found.max_by_key(|(remote, _)| remote.len())
}

fn choose_remote(screen: &Screen, name: &str) -> Option<Block> {
    let remotes = &screen.view()?.remotes;
    (remotes.len() > 1).then(|| {
        Block::Choice(Choice {
            id: TO.to_owned(),
            name: name.to_owned(),
            options: remotes.iter().map(|remote| remote.name.clone()).collect(),
            chosen: screen.row(TO).min(remotes.len() - 1),
        })
    })
}

pub(crate) fn push(screen: &mut Screen) -> Result<(), String> {
    let state = screen.view().and_then(|view| view.state.as_ref());
    let Some(name) = state.and_then(|state| state.branch.clone()) else {
        return Err("Switch to a branch first.".to_owned());
    };
    let follows = state.is_some_and(|state| state.upstream.is_some() && !state.upstream_gone);
    publish(screen, name, follows)
}

fn publish(screen: &mut Screen, branch: String, follows: bool) -> Result<(), String> {
    let remote = if follows {
        None
    } else {
        let found = remote(screen, TO).ok_or("This repository has no remote. Add one under Remotes first.")?;
        Some(found)
    };
    screen.network(Network::Push { branch, remote });
    Ok(())
}

pub(crate) fn branches(screen: &Screen) -> Vec<Block> {
    let Some(view) = screen.view() else { return Vec::new() };
    let held_up = screen.held_up();
    let at = branch(screen);
    let here = at.is_some_and(|branch| branch.current);
    let local = at.is_some_and(|branch| !branch.remote);
    let missing = none(&held_up, at.is_none(), "branch");
    let other = missing.clone().or_else(|| here.then(|| "This is the current branch.".to_owned()));
    let mine = missing.clone().or_else(|| (!local).then(|| "This branch is on a remote.".to_owned()));
    let mut blocks = vec![Block::Buttons(vec![
        button("branch.switch", "Switch to it", other.clone()),
        text_button("branch.new", "New branch from it", "Name of the new branch", missing),
        text_button("branch.rename", "Rename", "New name of the branch", mine.clone()),
        button("branch.merge", "Merge it into the current one", other.clone()),
        button("branch.rebase", "Put the current one on top of it", other.clone()),
        button("branch.compare", "Compare with the current one", other.clone()),
        button("branch.push", "Push it", mine),
        button("branch.delete", "Delete", other),
    ])];
    blocks.extend(choose_remote(screen, "Remote to publish on"));
    let rows = view.branches.iter().map(|branch| {
        let sign = if branch.current { "\u{25CF} " } else { "  " };
        let mut far = String::new();
        if branch.ahead > 0 {
            far += &format!("  {} ahead", branch.ahead);
        }
        if branch.behind > 0 {
            far += &format!("  {} behind", branch.behind);
        }
        if branch.upstream_gone {
            far += "  its remote branch is gone";
        }
        row([
            (sign.to_owned(), Look::Good),
            (branch.name.clone(), if branch.remote { Look::Quiet } else { Look::Strong }),
            (far, Look::Busy),
            (format!("  {}, {}", branch.subject, ago(branch.time, now())), Look::Small),
        ])
    });
    let rows: Vec<Row> = rows.collect();
    blocks.push(if rows.is_empty() {
        quiet("There is no branch yet. The first commit makes one.")
    } else {
        list(screen, BRANCHES, "Branches", rows, if view.compared.is_some() { 10 } else { 0 })
    });
    blocks.extend(crate::history::compared(screen));
    blocks
}

pub(crate) fn tags(screen: &Screen) -> Vec<Block> {
    let Some(view) = screen.view() else { return Vec::new() };
    let held_up = screen.held_up();
    let one = none(&held_up, view.tags.is_empty(), "tag");
    let there = one.clone().or_else(|| view.remotes.is_empty().then(|| "This repository has no remote.".to_owned()));
    let mut blocks = vec![
        field(screen, "tag.message", "Message of the new tag", "Empty for a simple tag"),
        Block::Buttons(vec![
            text_button("tag.new", "New tag at the last commit", "Name of the new tag", held_up),
            button("tag.switch", "Look at its state", one.clone()),
            button("tag.push", "Push it", there.clone()),
            button("tag.delete", "Delete", one),
            button("tag.delete-there", "Delete on the remote", there),
        ]),
    ];
    blocks.extend(choose_remote(screen, "Remote for tags"));
    let rows = view.tags.iter().map(|tag| {
        row([(tag.name.clone(), Look::Strong), (format!("  {}, {}", tag.subject, ago(tag.time, now())), Look::Small)])
    });
    blocks.push(if view.tags.is_empty() { quiet("There are no tags.") } else { list(screen, TAGS, "Tags", rows.collect(), 0) });
    blocks
}

pub(crate) fn stashes(screen: &Screen) -> Vec<Block> {
    let Some(view) = screen.view() else { return Vec::new() };
    let held_up = screen.held_up();
    let one = none(&held_up, view.stashes.is_empty(), "stash");
    let blocks = [
        quiet("A stash keeps changes aside and puts the files back as they were at the last commit."),
        field(screen, "stash.message", "What is in the new stash", "A few words, or empty"),
        Block::Buttons(vec![
            button("stash.changed", "Stash the changes", held_up.clone()),
            button("stash.with-new", "With new files too", held_up.clone()),
            button("stash.staged", "Only what is staged", held_up),
        ]),
        Block::Buttons(vec![
            button("stash.open", "Show it", (view.stashes.is_empty()).then(|| "Choose a stash first.".to_owned())),
            button("stash.apply", "Put it in the files", one.clone()),
            button("stash.pop", "Put it in the files and remove it", one.clone()),
            text_button("stash.branch", "New branch from it", "Name of the new branch", one.clone()),
            button("stash.drop", "Delete", one.clone()),
            button("stash.clear", "Delete all", one),
        ]),
    ];
    let mut blocks = Vec::from(blocks);
    let rows = view.stashes.iter().map(|stash| {
        row([(stash.message.clone(), Look::Normal), (format!("  {}", ago(stash.time, now())), Look::Small)])
    });
    let shown = if view.open_commit.is_some() { 6 } else { 0 };
    blocks.push(if view.stashes.is_empty() {
        quiet("There are no stashes.")
    } else {
        list(screen, STASHES, "Stashes", rows.collect(), shown)
    });
    blocks.extend(crate::history::open_commit(screen));
    blocks
}

pub(crate) fn worktrees(screen: &Screen) -> Vec<Block> {
    let Some(view) = screen.view() else { return Vec::new() };
    let held_up = screen.held_up();
    let at = view.worktrees.get(screen.row(WORKTREES));
    let one = none(&held_up, at.is_none(), "worktree");
    let other = one.clone().or_else(|| at.is_some_and(|at| at.current).then(|| "This is the one that is shown.".to_owned()));
    let extra = one.or_else(|| at.is_some_and(|at| at.main).then(|| "This one holds the repository.".to_owned()));
    let rows = view.worktrees.iter().map(|tree| {
        let branch = tree.branch.clone().unwrap_or_else(|| "no branch".to_owned());
        let state = match (&tree.locked, tree.missing) {
            (_, true) => "  its folder is gone".to_owned(),
            (Some(why), _) => format!("  locked {why}"),
            _ => String::new(),
        };
        row([(branch, Look::Strong), (format!("  {}", tree.path.display()), Look::Quiet), (state, Look::Bad)])
    });
    let mut blocks = vec![
        quiet("A worktree is another folder with another branch of the same repository."),
        list(screen, WORKTREES, "Worktrees", rows.collect(), view.worktrees.len().clamp(1, 8)),
        Block::Buttons(vec![
            button("worktree.open", "Show its changes", other.clone()),
            button("worktree.compare", "Compare with this one", other),
            button("worktree.remove", "Remove", extra),
        ]),
        field(screen, "worktree.branch", "Branch of the new worktree", "An existing branch, or a new name"),
        field(screen, "worktree.folder", "Folder of the new worktree", "In full, in a folder that is opened here"),
        Block::Switch {
            id: id("worktree.new-branch"),
            name: "Make this branch, from the last commit".to_owned(),
            on: screen.is_on("worktree.new-branch"),
        },
        Block::Buttons(vec![button("worktree.add", "Add the worktree", held_up)]),
    ];
    if !view.submodules.is_empty() {
        let rows = view.submodules.iter().map(|module| {
            let state = if module.present { "" } else { "  its files are not here" };
            row([(module.path.clone(), Look::Normal), (state.to_owned(), Look::Quiet)])
        });
        blocks.push(Block::Heading(Words::new("Repositories inside this one", Look::Strong)));
        blocks.push(list(screen, SUBMODULES, "Submodules", rows.collect(), view.submodules.len().clamp(1, 8)));
    }
    blocks
}

pub(crate) fn remotes(screen: &Screen) -> Vec<Block> {
    let Some(view) = screen.view() else { return Vec::new() };
    let held_up = screen.held_up();
    let one = none(&held_up, view.remotes.is_empty(), "remote");
    let rows = view.remotes.iter().map(|remote| {
        let push = if remote.push_url == remote.fetch_url { String::new() } else { format!("  pushes to {}", remote.push_url) };
        row([(remote.name.clone(), Look::Strong), (format!("  {}", remote.fetch_url), Look::Normal), (push, Look::Small)])
    });
    vec![
        quiet("Git itself asks for a sign-in, for GitHub too. Handshake never sees or keeps a password."),
        if view.remotes.is_empty() {
            quiet("There are no remotes.")
        } else {
            list(screen, REMOTES, "Remotes", rows.collect(), view.remotes.len().min(8))
        },
        Block::Buttons(vec![
            button("remote.fetch", "Fetch from it", one.clone()),
            button("remote.prune", "Fetch and forget branches that are gone", one.clone()),
            text_button("remote.rename", "Rename", "New name of the remote", one.clone()),
            text_button("remote.address", "Change its address", "New address of the remote", one.clone()),
            button("remote.remove", "Remove", one),
        ]),
        field(screen, "remote.name", "Name of the new remote", "origin"),
        field(screen, "remote.url", "Address of the new remote", "https://github.com/name/project.git"),
        Block::Buttons(vec![button("remote.add", "Add the remote", held_up)]),
    ]
}

pub(crate) fn act(screen: &mut Screen, act: &Act) -> Result<(), String> {
    match act {
        Act::Choose(list, at) if list == TO => screen.set_row(TO, *at),
        Act::Switch(switch, on) if *switch == id("worktree.new-branch") => {
            screen.switches.insert("worktree.new-branch", *on);
        }
        Act::Pick(list, at) if list == SUBMODULES => {
            let inner = screen.view().and_then(|view| view.submodules.get(*at)).map(|module| module.path.clone());
            return inner.map_or(Ok(()), |path| crate::changes::show_inner(screen, &path));
        }
        Act::Pick(list, _) if list == STASHES => press(screen, "stash.open")?,
        Act::Type(pressed, text) => named(screen, pressed.strip_prefix("source-control.").unwrap_or_default(), text.trim()),
        Act::Press(pressed) => press(screen, pressed.strip_prefix("source-control.").unwrap_or_default())?,
        _ => {}
    }
    Ok(())
}

/// A button that asked for a name.
fn named(screen: &mut Screen, pressed: &str, text: &str) {
    let text = text.to_owned();
    let change = match pressed {
        "branch.new" => {
            let from = branch(screen).map(|branch| branch.name.clone());
            Some(Change::CreateBranch { name: text, from, switch: true })
        }
        "branch.rename" => branch(screen).map(|branch| Change::RenameBranch { from: branch.name.clone(), to: text }),
        "tag.new" => Some(Change::CreateTag { name: text, at: None, message: screen.field("tag.message").to_owned() }),
        "stash.branch" => stash(screen).map(|id| Change::StashBranch { id, name: text }),
        "remote.rename" => remote(screen, REMOTES).map(|from| Change::RenameRemote { from, to: text }),
        "remote.address" => remote(screen, REMOTES).map(|name| Change::SetRemoteUrl { name, url: text }),
        _ => None,
    };
    if let Some(change) = change {
        screen.change(change);
    }
}

fn stash(screen: &Screen) -> Option<String> {
    Some(screen.view()?.stashes.get(screen.row(STASHES))?.id.clone())
}

fn press(screen: &mut Screen, pressed: &str) -> Result<(), String> {
    match pressed.split_once('.') {
        Some(("branch", what)) => branch_press(screen, what),
        Some(("tag", what)) => {
            tag_press(screen, what);
            Ok(())
        }
        Some(("stash", what)) => {
            stash_press(screen, what);
            Ok(())
        }
        Some(("worktree", what)) => worktree_press(screen, what),
        Some(("remote", what)) => remote_press(screen, what),
        _ => Ok(()),
    }
}

fn branch_press(screen: &mut Screen, what: &str) -> Result<(), String> {
    let Some(Branch { name, remote, commit, upstream, upstream_gone, .. }) = branch(screen).cloned() else { return Ok(()) };
    match what {
        "switch" if remote => screen.change(Change::Switch { to: SwitchTo::RemoteBranch(name) }),
        "switch" => screen.change(Change::Switch { to: SwitchTo::Branch(name) }),
        "merge" => screen.change(Change::Merge { from: name, how: MergeHow::Normal }),
        "rebase" => screen.change(Change::Rebase { onto: name }),
        "push" => return publish(screen, name, upstream.is_some() && !upstream_gone),
        "compare" => {
            let here = screen.view().and_then(|view| view.state.as_ref()?.commit.clone());
            if let Some(from) = here {
                screen.read(Read::Compare { from, to: commit });
            }
        }
        "delete" if remote => {
            let there = screen.view().and_then(|view| parts(&name, &view.remotes));
            let (remote, name) = there.ok_or("The remote of this branch is not known any more.")?;
            screen.risk(Risk::DeleteRemoteBranch { remote, name: name.to_owned() });
        }
        "delete" => screen.risk(Risk::DeleteBranch { name }),
        _ => {}
    }
    Ok(())
}

fn tag_press(screen: &mut Screen, what: &str) {
    let Some(name) = screen.view().and_then(|view| view.tags.get(screen.row(TAGS))).map(|tag| tag.name.clone()) else {
        return;
    };
    match (what, remote(screen, TO)) {
        ("switch", _) => screen.change(Change::Switch { to: SwitchTo::Commit(name) }),
        ("delete", _) => screen.risk(Risk::DeleteTag { name }),
        ("push", Some(remote)) => screen.network(Network::PushTag { remote, name }),
        ("delete-there", Some(remote)) => screen.risk(Risk::DeleteRemoteTag { remote, name }),
        _ => {}
    }
}

fn stash_press(screen: &mut Screen, what: &str) {
    let new = match what {
        "changed" => Some(StashWhat::Changed),
        "with-new" => Some(StashWhat::WithNew),
        "staged" => Some(StashWhat::StagedOnly),
        _ => None,
    };
    if let Some(what) = new {
        let message = screen.field("stash.message").to_owned();
        screen.fields.remove("stash.message");
        return screen.change(Change::StashPush { message, what, paths: Vec::new() });
    }
    if what == "clear" {
        return screen.risk(Risk::ClearStashes);
    }
    let Some(id) = stash(screen) else { return };
    match what {
        "open" => {
            screen.in_commit = None;
            screen.read(Read::Commit { id });
        }
        "apply" => screen.change(Change::StashApply { id }),
        "pop" => screen.change(Change::StashPop { id }),
        "drop" => screen.risk(Risk::DropStash { id }),
        _ => {}
    }
}

fn worktree_press(screen: &mut Screen, what: &str) -> Result<(), String> {
    if what == "add" {
        let (branch, path) = (screen.field("worktree.branch").to_owned(), PathBuf::from(screen.field("worktree.folder")));
        if branch.is_empty() || !path.is_absolute() {
            return Err("Fill in a branch, and the folder in full.".to_owned());
        }
        let new_from = screen.is_on("worktree.new-branch").then(|| "HEAD".to_owned());
        screen.change(Change::AddWorktree { path, branch, new_from });
        return Ok(());
    }
    let tree = screen.view().and_then(|view| view.worktrees.get(screen.row(WORKTREES))).cloned();
    let Some(tree) = tree else { return Ok(()) };
    match what {
        "open" => return show_root(screen, &tree.path),
        "compare" => {
            let here = screen.view().and_then(|view| view.state.as_ref()?.commit.clone());
            if let (Some(from), Some(to)) = (here, tree.commit) {
                screen.read(Read::Compare { from, to });
                screen.show(Tab::Branches);
            }
        }
        "remove" => screen.risk(Risk::RemoveWorktree { path: tree.path }),
        _ => {}
    }
    Ok(())
}

fn show_root(screen: &mut Screen, root: &Path) -> Result<(), String> {
    let key = same_file_key(root);
    let found = screen.git.repositories.iter().position(|view| same_file_key(&view.root) == key);
    let at = found.ok_or_else(|| format!("Open the folder {} in this workspace first.", root.display()))?;
    screen.show_repository(at);
    Ok(())
}

fn remote_press(screen: &mut Screen, what: &str) -> Result<(), String> {
    if what == "add" {
        let (name, url) = (screen.field("remote.name").to_owned(), screen.field("remote.url").to_owned());
        if name.is_empty() || url.is_empty() {
            return Err("Fill in a name and an address.".to_owned());
        }
        screen.change(Change::AddRemote { name, url });
        return Ok(());
    }
    let Some(name) = remote(screen, REMOTES) else { return Ok(()) };
    match what {
        "fetch" | "prune" => {
            screen.network(Network::Fetch { remote: Some(name), prune: what == "prune", unattended: false });
        }
        "remove" => screen.risk(Risk::RemoveRemote { name }),
        _ => {}
    }
    Ok(())
}
