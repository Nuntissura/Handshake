//! What to offer while a person types a command: earlier commands, programs, files and folders.
//!
//! [`suggest`] reads one folder, so a host calls it outside its drawing thread. The options of single programs are not
//! known here.

use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf, Prefix};

use handshake_terminal_profiles::{quote_path, Shell};

/// Entries looked at in one folder.
const MOST_ENTRIES: usize = 5_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Earlier,
    Program,
    Folder,
    File,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Suggestion {
    pub kind: Kind,
    /// What to show.
    pub text: String,
    /// What to send to the shell to take it: deletes what it replaces and types the rest.
    pub keys: String,
}

/// The programs on PATH. Read it once; a program installed later is found after reading it again.
#[derive(Clone, Debug, Default)]
pub struct Programs(BTreeMap<String, String>);

impl Programs {
    pub fn read() -> Self {
        let endings: Vec<String> = std::env::var("PATHEXT")
            .unwrap_or_default()
            .split(';')
            .filter_map(|ending| Some(ending.strip_prefix('.')?.to_ascii_lowercase()))
            .collect();
        let mut names = BTreeMap::new();
        let path = std::env::var_os("PATH").unwrap_or_default();
        for folder in std::env::split_paths(&path).filter(|folder| folder.is_absolute() && on_this_computer(folder)) {
            for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
                let file = PathBuf::from(entry.file_name());
                let runs = !cfg!(windows)
                    || file
                        .extension()
                        .and_then(|ending| ending.to_str())
                        .is_some_and(|ending| endings.iter().any(|known| known.eq_ignore_ascii_case(ending)));
                let name = if cfg!(windows) { file.file_stem() } else { file.file_name() };
                if let Some(name) = name.and_then(|name| name.to_str()).filter(|_| runs) {
                    names.entry(name.to_lowercase()).or_insert_with(|| name.to_owned());
                }
            }
        }
        Self(names)
    }

    fn starting_with<'a>(&'a self, start: &'a str) -> impl Iterator<Item = &'a String> {
        self.0.range(start.to_owned()..).take_while(move |(key, _)| key.starts_with(start)).map(|(_, name)| name)
    }
}

pub struct Situation<'a> {
    /// What stands at the prompt up to the cursor.
    pub typed: &'a str,
    pub shell: Shell,
    /// The folder of the shell, as this computer names it.
    pub folder: Option<&'a Path>,
    /// Earlier commands, the last one first.
    pub earlier: &'a [String],
    pub programs: &'a Programs,
}

/// At most `most` suggestions, the most likely first.
pub fn suggest(now: &Situation<'_>, most: usize) -> Vec<Suggestion> {
    if now.typed.trim().is_empty() {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    let mut found: Vec<Suggestion> = now
        .earlier
        .iter()
        .filter(|line| line.len() > now.typed.len() && !line.contains(['\r', '\n']) && starts(line, now.typed))
        .filter(|line| seen.insert(line.as_str()))
        .take(most / 2 + 1)
        .map(|line| take(Kind::Earlier, line, now.typed, line))
        .collect();
    let (word, first) = last_word(now.typed);
    let is_path = word.contains(['/', '\\']);
    if first && !is_path && !word.is_empty() {
        let start = word.to_lowercase();
        let programs = now.programs.starting_with(&start).filter(|name| name.len() > word.len());
        found.extend(programs.take(most).map(|name| take(Kind::Program, name, word, name)));
    }
    if !first || is_path {
        found.extend(paths(now, word));
    }
    found.truncate(most);
    found
}

fn starts(text: &str, start: &str) -> bool {
    text.get(..start.len()).is_some_and(|begin| begin.eq_ignore_ascii_case(start))
}

fn take(kind: Kind, shown: &str, typed: &str, wanted: &str) -> Suggestion {
    let keys = wanted.strip_prefix(typed).map_or_else(|| "\x7f".repeat(typed.chars().count()) + wanted, str::to_owned);
    Suggestion { kind, text: shown.to_owned(), keys }
}

/// The word the cursor is in, and whether it is the place of a program.
fn last_word(typed: &str) -> (&str, bool) {
    let (mut start, mut first, mut quote, mut in_word) = (0, true, None, false);
    for (at, ch) in typed.char_indices() {
        match (quote, ch) {
            (Some(open), _) if ch == open => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => {
                quote = Some(ch);
                in_word = true;
            }
            (None, '|' | ';' | '&') => (start, first, in_word) = (at + 1, true, false),
            (None, ' ' | '\t') => {
                first = first && !in_word;
                (start, in_word) = (at + 1, false);
            }
            _ => in_word = true,
        }
    }
    (&typed[start..], first)
}

/// Files and folders that go on with a word.
fn paths(now: &Situation<'_>, word: &str) -> Vec<Suggestion> {
    let Some(folder) = now.folder else {
        return Vec::new();
    };
    let plain = word.trim_start_matches(['"', '\'']);
    let split = plain.rfind(['/', '\\']).map_or(0, |at| at + 1);
    let (above, start) = plain.split_at(split);
    let looked_in = folder.join(above);
    if !on_this_computer(&looked_in) {
        return Vec::new();
    }
    let mut found: Vec<(bool, String)> = std::fs::read_dir(looked_in)
        .into_iter()
        .flatten()
        .flatten()
        .take(MOST_ENTRIES)
        .filter_map(|entry| Some((entry.file_type().ok()?.is_dir(), entry.file_name().into_string().ok()?)))
        .filter(|(_, name)| starts(name, start) && (!name.starts_with('.') || start.starts_with('.')))
        .collect();
    found.sort_by_key(|(is_folder, name)| (!is_folder, name.to_lowercase()));
    found
        .into_iter()
        .filter_map(|(is_folder, name)| {
            let written = quote_path(now.shell, Path::new(&format!("{above}{name}")))?;
            let kind = if is_folder { Kind::Folder } else { Kind::File };
            (written != word).then(|| take(kind, &name, word, &written))
        })
        .collect()
}

/// Names of other computers are not read: Windows would sign the person in there.
fn on_this_computer(path: &Path) -> bool {
    match path.components().next() {
        Some(Component::Prefix(prefix)) => matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)),
        _ => !cfg!(windows),
    }
}
