//! A new repository, one from elsewhere, and what Git said.

use std::path::PathBuf;

use handshake_page_view::{Act, Block, Choice, Look, Words};

use crate::host::New;
use crate::screen::{button, field, id, list, quiet, row, Screen, Tab};

const FOLDERS: &str = "source-control.new-folder";

fn folder(screen: &Screen) -> Option<PathBuf> {
    let at = screen.row(FOLDERS).min(screen.folders.len().checked_sub(1)?);
    screen.folders.get(at).map(|folder| folder.path.clone())
}

pub(crate) fn blocks(screen: &Screen) -> Vec<Block> {
    if screen.folders.is_empty() {
        return vec![quiet("Open a folder in this workspace first. A repository can only be made in an opened folder.")];
    }
    let wait = screen.making.then(|| "Git is still working on the last one.".to_owned());
    let mut blocks = vec![
        Block::Choice(Choice {
            id: FOLDERS.to_owned(),
            name: "Opened folder".to_owned(),
            options: screen.folders.iter().map(|folder| folder.path.display().to_string()).collect(),
            chosen: screen.row(FOLDERS).min(screen.folders.len() - 1),
        }),
        Block::Heading(Words::new("Start a repository in this folder", Look::Strong)),
        Block::Buttons(vec![button("new.start", "Start here", wait.clone())]),
        Block::Heading(Words::new("Clone a repository into this folder", Look::Strong)),
        field(screen, "new.url", "Address of the repository", "https://github.com/name/project.git"),
        field(screen, "new.name", "Name of the new folder", "Empty: the name in the address"),
        Block::Buttons(vec![button("new.clone", "Clone", wait)]),
        quiet("Git itself asks for a sign-in, for GitHub too. Handshake never sees or keeps a password."),
    ];
    if screen.making {
        blocks.push(Block::Message { id: id("new.busy"), words: Words::new("Git is working.", Look::Busy) });
    }
    blocks
}

pub(crate) fn output(screen: &Screen) -> Vec<Block> {
    let rows = screen.output.iter().map(|line| {
        row([(line.text.clone(), if line.worked { Look::Code } else { Look::Bad })])
    });
    let again = Block::Buttons(vec![button("new.output", "Read again", None)]);
    let rows: Vec<_> = rows.collect();
    let said = if rows.is_empty() { quiet("Git did nothing yet.") } else { list(screen, "source-control.output", "Git output", rows, 0) };
    vec![again, said]
}

pub(crate) fn act(screen: &mut Screen, act: &Act) -> Result<(), String> {
    match act {
        Act::Choose(list, at) if list == FOLDERS => screen.set_row(FOLDERS, *at),
        Act::Press(pressed) if *pressed == id("new.output") => screen.show(Tab::Output),
        Act::Press(pressed) if *pressed == id("new.start") => {
            if let Some(root) = folder(screen) {
                make(screen, New::Start { root });
            }
        }
        Act::Press(pressed) if *pressed == id("new.clone") => {
            let Some(parent) = folder(screen) else { return Ok(()) };
            let url = screen.field("new.url").to_owned();
            if url.is_empty() {
                return Err("Fill in the address of the repository.".to_owned());
            }
            let last = url.trim_end_matches('/').rsplit(['/', ':', '\\']).next().unwrap_or_default();
            let name = Some(screen.field("new.name")).filter(|name| !name.is_empty()).unwrap_or(last.trim_end_matches(".git"));
            let name = name.to_owned();
            make(screen, New::Clone { parent, name, url });
        }
        _ => {}
    }
    Ok(())
}

fn make(screen: &mut Screen, new: New) {
    screen.making = true;
    screen.trouble = None;
    screen.host.make(new);
}
