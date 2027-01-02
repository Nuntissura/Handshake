//! The list of all commands that Handshake can run now, without a screen.
//!
//! [`entries`] finds and orders them: first the pinned ones, then those that were used last, then the rest by name.
//! [`Recent`] is what was used last; its text holds only the names of commands.

use std::collections::HashSet;
use std::ops::Range;

use handshake_shortcuts::{Command, Context, Shortcuts, COMMANDS};

/// What the settings say about the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choices {
    /// Names of commands, in the order of the person.
    pub pinned: Vec<String>,
    /// How many commands stay in the list of those that were used last. 0: none.
    pub history: usize,
    /// What was typed stands there again when the list opens.
    pub keep_typed: bool,
}

impl Default for Choices {
    fn default() -> Self {
        Self { pinned: Vec::new(), history: 50, keep_typed: false }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Group {
    Pinned,
    Recent,
    Other,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub command: &'static Command,
    /// The keys that work where the person is.
    pub keys: Option<String>,
    pub group: Group,
    /// The parts of the title that were searched for, in bytes and in order.
    pub found: Vec<Range<usize>>,
}

/// The commands that were used last, the newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recent(Vec<&'static str>);

impl Recent {
    /// From [`Recent::text`]. Names that Handshake no longer has are left out, and so is a text that cannot be read.
    pub fn read(text: &str) -> Self {
        let names: Vec<String> = serde_json::from_str(text).unwrap_or_default();
        Self(names.iter().filter_map(|name| named(name)).map(|command| command.name).collect())
    }

    pub fn text(&self) -> String {
        serde_json::to_string(&self.0).unwrap_or_default()
    }

    pub fn ran(&mut self, command: &str, history: usize) {
        let Some(command) = named(command) else { return };
        self.0.retain(|name| *name != command.name);
        self.0.insert(0, command.name);
        self.0.truncate(history);
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}

/// The command with this lasting name.
pub fn named(name: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|command| command.name == name)
}

/// Every typed word has to be in the title, the name or the name in VS Code. A word at the start of a word of the title
/// counts most.
fn find(command: &Command, words: &[String]) -> Option<(usize, Vec<Range<usize>>)> {
    let title = command.title.to_ascii_lowercase();
    let (mut far, mut found) = (0, Vec::new());
    for word in words {
        let starts_word = |at: &usize| !title[..*at].ends_with(|before: char| before.is_alphanumeric());
        let places: Vec<usize> = title.match_indices(word).map(|(at, _)| at).collect();
        match places.iter().copied().find(starts_word).or(places.first().copied()) {
            Some(at) => {
                far += usize::from(!starts_word(&at)) * 2 + usize::from(at > 0);
                found.push(at..at + word.len());
            }
            None if command.name.contains(word) || command.vscode.to_ascii_lowercase().contains(word) => far += 8,
            None => return None,
        }
    }
    found.sort_by_key(|range| (range.start, range.end));
    let mut joined: Vec<Range<usize>> = Vec::new();
    for range in found {
        match joined.last_mut().filter(|last| last.end >= range.start) {
            Some(last) => last.end = last.end.max(range.end),
            None => joined.push(range),
        }
    }
    Some((far, joined))
}

/// The commands with every typed word. Only those that the app runs are in it.
pub fn entries(shortcuts: &Shortcuts, context: &Context, typed: &str, choices: &Choices, recent: &Recent) -> Vec<Entry> {
    let words: Vec<String> = typed.split_whitespace().map(str::to_ascii_lowercase).collect();
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for row in shortcuts.rows() {
        let command = row.command;
        if !seen.insert(command.name) {
            continue;
        }
        let Some((far, found)) = find(command, &words) else { continue };
        let pinned = choices.pinned.iter().position(|name| name == command.name);
        let used = recent.0.iter().take(choices.history).position(|name| *name == command.name);
        let (group, rank) = match (pinned, used) {
            (Some(at), _) => (Group::Pinned, at),
            (None, Some(at)) => (Group::Recent, at),
            (None, None) => (Group::Other, 0),
        };
        // While the person searches, what fits best goes first; the groups decide between equals.
        entries.push(((far, group, rank, command.title), Entry { command, keys: None, group, found }));
    }
    entries.sort_by(|(one, _), (other, _)| one.cmp(other));
    let with_keys = |(_, entry): (_, Entry)| Entry { keys: shortcuts.label(entry.command.name, context), ..entry };
    entries.into_iter().map(with_keys).collect()
}
