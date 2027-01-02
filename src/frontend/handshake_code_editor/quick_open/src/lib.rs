//! Quick open: what the prefixes stand for, and the best rows for what is typed.

use std::cmp::Reverse;
use std::ops::Range;

use frizbee::{CaseMatching, Config, Matcher, Pattern};

/// One list that quick open can show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct List {
    /// What the host knows it by.
    pub id: String,
    /// What the person types before the name. Empty for the files.
    pub prefix: String,
    /// What it does, for the list of all prefixes.
    pub title: String,
    /// Shown in the field while nothing is typed.
    pub hint: String,
}

/// The lists by prefix. The host leaves out what it does not have and adds its own.
#[derive(Debug, Clone, Default)]
pub struct Lists(Vec<List>);

/// The id of the list of all prefixes, `?`.
pub const HELP: &str = "help";

const STANDARD: &[(&str, &str, &str, &str)] = &[
    ("files", "", "Go to File", "Search files by name (append : to go to a line or @ to go to a symbol)"),
    (HELP, "?", "Show All Prefixes", "Type '?' to see what you can do here"),
    ("commands", ">", "Show and Run Commands", "Type the name of a command to run"),
    ("line", ":", "Go to Line/Column", "Type a line number, and a column after ':'"),
    ("symbols", "@", "Go to Symbol in Editor", "Type the name of a symbol in this file"),
    ("symbols_by_kind", "@:", "Go to Symbol in Editor by Category", "Type the name of a symbol in this file"),
    ("folder_symbols", "#", "Go to Symbol in Workspace", "Type the name of a symbol to open"),
    ("text", "%", "Search for Text", "Search for text in the files"),
    ("editors", "edt ", "Show All Opened Editors By Appearance", "Type the name of an editor to open it"),
    ("group_editors", "edt active ", "Show Editors in Active Group By Most Recently Used", "Type the name of an editor"),
    ("recent_editors", "edt mru ", "Show All Opened Editors By Most Recently Used", "Type the name of an editor"),
    ("views", "view ", "Open View", "Type the name of a view, output or terminal to open"),
    ("terminals", "term ", "Show All Opened Terminals", "Type the name of a terminal to open"),
    ("tasks", "task ", "Run Task", "Type the name of a task to run"),
    ("debug", "debug ", "Start Debugging", "Type the name of a launch configuration to run"),
    ("extensions", "ext ", "Manage Extensions", "Type the name of an extension to find"),
    ("install_extensions", "ext install ", "Install Extensions", "Type the name of an extension to install"),
];

impl Lists {
    /// The prefixes of VS Code. `has` says which of them the host can fill, by id.
    pub fn standard(has: impl Fn(&str) -> bool) -> Self {
        Self(
            STANDARD
                .iter()
                .filter(|(id, ..)| *id == HELP || has(id))
                .map(|(id, prefix, title, hint)| List {
                    id: (*id).to_owned(),
                    prefix: (*prefix).to_owned(),
                    title: (*title).to_owned(),
                    hint: (*hint).to_owned(),
                })
                .collect(),
        )
    }

    /// Adds a list, in the place of one with the same prefix.
    pub fn add(&mut self, list: List) {
        self.0.retain(|other| other.prefix != list.prefix);
        self.0.push(list);
    }

    pub fn all(&self) -> &[List] {
        &self.0
    }

    /// The list for what is typed, and what to look for in it. The longest prefix counts.
    pub fn read<'t>(&self, typed: &'t str) -> Option<(&List, &'t str)> {
        let typed = typed.trim_start();
        self.0
            .iter()
            .filter_map(|list| Some((list, typed.strip_prefix(list.prefix.as_str())?)))
            .max_by_key(|(list, _)| list.prefix.len())
            .map(|(list, rest)| (list, rest.trim_start()))
    }
}

/// A row that fits what is typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Its place in the rows.
    pub index: usize,
    /// The bytes in its text at which the matching letters start.
    pub marks: Vec<usize>,
}

/// The best rows for what is typed, in which letters may be left out. Every word has to match. `main` is the
/// part of a text that counts most, such as the name of a file in its path: a match in it comes before one that
/// needs the rest. Without a word all rows come, in their own order.
pub fn best(rows: &[impl AsRef<str>], main: impl Fn(&str) -> Range<usize>, query: &str, limit: usize) -> Vec<Found> {
    let words: Vec<Pattern> = query.split_whitespace().map(Pattern::from).collect();
    if words.is_empty() {
        return (0..rows.len().min(limit)).map(|index| Found { index, marks: Vec::new() }).collect();
    }
    let mut matcher = Matcher::from_patterns(&words, &Config::default().casing(CaseMatching::Ignore));
    let texts: Vec<&str> = rows.iter().map(AsRef::as_ref).collect();
    let mains: Vec<&str> = texts.iter().map(|text| &text[main(text)]).collect();
    let mut order: Vec<(bool, Reverse<u16>, usize, usize)> = Vec::new();
    let mut taken = vec![false; rows.len()];
    for found in matcher.match_list(&mains) {
        let index = found.index as usize;
        taken[index] = true;
        order.push((false, Reverse(found.score), texts[index].len(), index));
    }
    for found in matcher.match_list(&texts) {
        let index = found.index as usize;
        if !taken[index] {
            order.push((true, Reverse(found.score), texts[index].len(), index));
        }
    }
    // Short texts before long ones with the same score.
    order.sort_unstable();
    order.truncate(limit);
    order
        .into_iter()
        .map(|(whole, _, _, index)| {
            let text = texts[index];
            let part = if whole { 0..text.len() } else { main(text) };
            let from = part.start;
            let mut marks: Vec<usize> = matcher
                .match_one_indices(&text[part], 0)
                .map_or_else(Vec::new, |found| found.indices)
                .into_iter()
                .map(|at| at as usize + from)
                .filter(|at| text.is_char_boundary(*at))
                .collect();
            marks.sort_unstable();
            marks.dedup();
            Found { index, marks }
        })
        .collect()
}
