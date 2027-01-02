//! What stands in the menus, without a screen. A menu shows only commands that the app runs, each with the keys that
//! work where the person is.

mod contents;

use std::collections::HashSet;

use handshake_shortcuts::{Context, Shortcuts, COMMANDS};

use contents::Entry;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Menu {
    pub title: &'static str,
    /// The letter that opens it together with Alt.
    pub letter: char,
    pub items: Vec<Item>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    Command { name: &'static str, title: &'static str, keys: Option<String> },
    Menu { title: &'static str, items: Vec<Item> },
    /// A line between groups.
    Line,
}

/// Where the right mouse button or the three dots were pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spot {
    CodeText,
    NoteText,
    /// A table in a note.
    NoteTable,
    Tab,
    /// The three dots beside the tabs.
    TabsMore,
    /// A row of the tree of files.
    FileTree,
    Terminal,
}

/// The menu bar, with the groups of VS Code.
pub fn bar(shortcuts: &Shortcuts, context: &Context) -> Vec<Menu> {
    let runs = runs(shortcuts);
    let menus = contents::BAR.iter().map(|(title, letter, entries)| Menu {
        title,
        letter: *letter,
        items: items(entries, &runs, shortcuts, context),
    });
    menus.filter(|menu| !menu.items.is_empty()).collect()
}

/// What can be done at this place. `without`: commands that do not fit what is there now.
pub fn at(spot: Spot, without: &[&str], shortcuts: &Shortcuts, context: &Context) -> Vec<Item> {
    let runs = runs(shortcuts).into_iter().filter(|name| !without.contains(name)).collect();
    items(contents::spot(spot), &runs, shortcuts, context)
}

fn runs(shortcuts: &Shortcuts) -> HashSet<&'static str> {
    shortcuts.rows().iter().map(|row| row.command.name).collect()
}

fn items(entries: &[Entry], runs: &HashSet<&str>, shortcuts: &Shortcuts, context: &Context) -> Vec<Item> {
    let mut items = Vec::new();
    for entry in entries {
        match entry {
            Entry::Line if matches!(items.last(), None | Some(Item::Line)) => {}
            Entry::Line => items.push(Item::Line),
            Entry::Menu(title, entries) => {
                let inside = self::items(entries, runs, shortcuts, context);
                if !inside.is_empty() {
                    items.push(Item::Menu { title, items: inside });
                }
            }
            Entry::Command(name) => {
                let Some(command) = COMMANDS.iter().find(|command| command.name == *name && runs.contains(name)) else { continue };
                items.push(Item::Command { name, title: command.title, keys: shortcuts.label(name, context) });
            }
        }
    }
    if items.last() == Some(&Item::Line) {
        items.pop();
    }
    items
}

/// When the menu bar is there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Shown {
    #[default]
    Always,
    /// After Alt was pressed and let go, until a menu was used.
    WithAlt,
    Never,
}

/// How the person wants the menu bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bar {
    pub shown: Shown,
    /// Alt with its letter opens a menu, unless that is a shortcut.
    pub letters: bool,
    /// Alt alone gives the keyboard to the bar.
    pub alt: bool,
}

impl Default for Bar {
    fn default() -> Self {
        Self { shown: Shown::Always, letters: true, alt: true }
    }
}
