//! The results as one text that can be edited and saved, in the form of a `.code-search` file of VS Code.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write;
use std::ops::Range;
use std::path::PathBuf;

use handshake_code_editor_files::Hash;
use handshake_code_editor_text_encoding::Form;

use crate::change::{Edit, FileChange, LeftAlone};
use crate::pattern::Query;
use crate::read::{read_same, Kind};
use crate::scope::Scope;
use crate::search::{excerpt, FileFound, Place};

/// Letters of a line that are shown. A longer line is cut and cannot be changed here.
const LONGEST_ROW: usize = 10_000;
/// Stands for a lone carriage return, which an editor would take for a line break.
const RETURN: &str = "\u{240d}";

/// The settings of the search in the first lines of the text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Header {
    pub query: Query,
    pub include: String,
    pub exclude: String,
    pub also_hidden: bool,
    pub context: usize,
}

const FLAGS: [&str; 4] = ["CaseSensitive", "WordMatch", "RegExp", "IgnoreExcludeSettings"];

impl Header {
    fn write(&self) -> String {
        let mut out = String::new();
        let mut line = |name: &str, value: &str| {
            if !value.is_empty() {
                let _ = writeln!(out, "# {name}: {value}");
            }
        };
        let Query { text, case_sensitive, whole_word, is_regex } = &self.query;
        line("Query", &text.replace('\\', r"\\").replace('\n', r"\n"));
        let set = [*case_sensitive, *whole_word, *is_regex, self.also_hidden];
        let flags: Vec<_> = FLAGS.into_iter().zip(set).filter(|(_, set)| *set).map(|(name, _)| name).collect();
        line("Flags", &flags.join(" "));
        line("Including", &self.include);
        line("Excluding", &self.exclude);
        line("ContextLines", &if self.context > 0 { self.context.to_string() } else { String::new() });
        out
    }

    /// Reads the settings back, also after a person changed them.
    pub fn read(text: &str) -> Self {
        let mut header = Self::default();
        for line in text.lines().map_while(|line| line.strip_prefix('#')) {
            let Some((name, value)) = line.split_once(':') else { continue };
            let value = value.strip_prefix(' ').unwrap_or(value);
            let flag = |index: usize| value.split_whitespace().any(|flag| flag == FLAGS[index]);
            match name.trim() {
                "Query" => {
                    let mut letters = value.chars();
                    let typed = &mut header.query.text;
                    while let Some(ch) = letters.next() {
                        match (ch, if ch == '\\' { letters.next() } else { None }) {
                            ('\\', Some('n')) => typed.push('\n'),
                            ('\\', Some('\\') | None) => typed.push('\\'),
                            ('\\', Some(other)) => typed.extend(['\\', other]),
                            (other, _) => typed.push(other),
                        }
                    }
                }
                "Flags" => {
                    header.query.case_sensitive = flag(0);
                    header.query.whole_word = flag(1);
                    header.query.is_regex = flag(2);
                    header.also_hidden = flag(3);
                }
                "Including" => header.include = value.to_owned(),
                "Excluding" => header.exclude = value.to_owned(),
                "ContextLines" => header.context = value.trim().parse().unwrap_or(0),
                _ => {}
            }
        }
        header
    }
}

/// One shown line of a file.
#[derive(Debug, Clone)]
struct Row {
    /// Bytes of the line in the text of the file, without its line break.
    range: Range<usize>,
    shown: String,
    /// Is shown as it is in the file, so an edit of it can be written.
    exact: bool,
    found: bool,
}

/// The shown lines of one file, by their number from 0.
#[derive(Debug, Clone)]
pub(crate) struct Rows {
    path: PathBuf,
    name: String,
    hash: Hash,
    /// `None` for a file that is too large to change.
    form: Option<Form>,
    lines: BTreeMap<usize, Row>,
}

impl Rows {
    pub fn of(file: &FileFound, context: usize) -> Result<Self, String> {
        let mut lines = BTreeMap::new();
        let form = match file.kind {
            Kind::Large => {
                for place in &file.places {
                    let shown = place.shown.replace('\r', RETURN);
                    lines.insert(place.line, Row { range: 0..0, shown, exact: false, found: true });
                }
                None
            }
            Kind::Text(form) => {
                let text = read_same(&file.path, file.hash, form)?;
                let starts: Vec<usize> =
                    std::iter::once(0).chain(text.match_indices('\n').map(|(at, _)| at + 1)).collect();
                let line_of = |at: usize| starts.partition_point(|start| *start <= at) - 1;
                let (mut found, mut wanted) = (BTreeSet::new(), BTreeSet::new());
                for place in &file.places {
                    // A line break at the end of a match does not make the next line part of it.
                    let last = line_of(place.range.end - 1);
                    found.extend(place.line..=last);
                    wanted.extend(place.line.saturating_sub(context)..=(last + context).min(starts.len() - 1));
                }
                for line in wanted {
                    let start = starts[line];
                    let end = starts.get(line + 1).map_or(text.len(), |next| next - 1);
                    let own = &text[start..end];
                    let own = own.strip_suffix('\r').unwrap_or(own);
                    let cut = own.char_indices().nth(LONGEST_ROW).map(|(at, _)| at);
                    let mut shown = own[..cut.unwrap_or(own.len())].replace('\r', RETURN);
                    if cut.is_some() {
                        shown.push('\u{2026}');
                    }
                    let exact = cut.is_none() && !own.contains('\r');
                    let range = start..start + own.len();
                    lines.insert(line, Row { range, shown, exact, found: found.contains(&line) });
                }
                Some(form)
            }
        };
        Ok(Self { path: file.path.clone(), name: file.name.clone(), hash: file.hash, form, lines })
    }

    fn write(&self, out: &mut String) {
        let width = self.lines.keys().last().map_or(1, |line| (line + 1).to_string().len());
        let _ = writeln!(out, "\n{}:", self.name);
        let mut expected = None;
        for (line, row) in &self.lines {
            if expected.is_some_and(|expected| expected != *line) {
                out.push('\n');
            }
            expected = Some(line + 1);
            let colon = if row.found { ':' } else { ' ' };
            let _ = writeln!(out, "  {:>width$}{colon} {}", line + 1, row.shown);
        }
    }
}

/// What a line of the text is.
enum Read<'t> {
    Nothing,
    File(&'t str),
    /// The number of a line from 0, its text, and where that starts.
    Row(usize, &'t str, usize),
    Unknown,
}

fn read(line: &str) -> Read<'_> {
    if line.trim().is_empty() {
        return Read::Nothing;
    }
    let inner = line.trim_start();
    if inner.len() == line.len() {
        return line.trim_end().strip_suffix(':').map_or(Read::Unknown, Read::File);
    }
    let digits = inner.bytes().take_while(u8::is_ascii_digit).count();
    let after = &inner[digits..];
    let text = match after.strip_prefix([':', ' ']) {
        Some(text) => text.strip_prefix(' ').unwrap_or(text),
        // An editor can take the spaces at the end of an empty line away.
        None if after.is_empty() => "",
        None => return Read::Unknown,
    };
    match inner[..digits].parse::<usize>() {
        Ok(number) if number > 0 => Read::Row(number - 1, text, line.len() - text.len()),
        _ => Read::Unknown,
    }
}

/// The lines after the settings and the counts, with their numbers from 0.
fn body(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut started = false;
    text.lines().enumerate().filter(move |(_, line)| {
        started |= !line.starts_with('#') && matches!(read(line), Read::File(_));
        started
    })
}

/// The place in a file that a place in the text stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// The path inside the searched folder, with `/`.
    pub name: String,
    /// Counted from 0.
    pub line: usize,
    /// Bytes from the start of the line.
    pub column: usize,
}

/// Where a line and a column in bytes, both from 0, of the text of results lead to.
pub fn target(text: &str, line: usize, column: usize) -> Option<Target> {
    let mut name = None;
    for (at, own) in body(text).take_while(|(at, _)| *at <= line) {
        match read(own) {
            Read::File(file) => name = Some(file),
            Read::Row(number, _, start) if at == line => {
                return Some(Target { name: name?.to_owned(), line: number, column: column.saturating_sub(start) });
            }
            _ => {}
        }
        if at == line {
            return name.map(|name| Target { name: name.to_owned(), line: 0, column: 0 });
        }
    }
    None
}

/// The results of one search as text, and the lines that they came from.
#[derive(Debug, Clone)]
pub struct ResultsText {
    head: String,
    files: Vec<Rows>,
    /// Files that could not be read again, and why.
    pub left: Vec<LeftAlone>,
}

impl ResultsText {
    pub(crate) fn new(scope: &Scope, query: &Query, context: usize, found: &[FileFound]) -> Self {
        let header = Header {
            query: query.clone(),
            include: scope.include.clone(),
            exclude: scope.exclude.clone(),
            also_hidden: scope.also_hidden,
            context,
        };
        let count = |number: usize, one: &str| format!("{number} {one}{}", if number == 1 { "" } else { "s" });
        let places = found.iter().map(|file| file.places.len()).sum();
        let head = format!("{}\n{} - {}\n", header.write(), count(places, "result"), count(found.len(), "file"));
        Self { head, files: Vec::new(), left: Vec::new() }
    }

    pub(crate) fn add(&mut self, rows: Rows) {
        self.files.push(rows);
    }

    /// The text to show in a tab.
    pub fn text(&self) -> String {
        let mut out = self.head.clone();
        for file in &self.files {
            file.write(&mut out);
        }
        out
    }

    /// The lines that were changed in `edited`. A line that was taken away there stays in its file.
    pub(crate) fn changes(&self, edited: &str) -> Result<Vec<FileChange>, Vec<String>> {
        let files: HashMap<&str, &Rows> = self.files.iter().map(|file| (file.name.as_str(), file)).collect();
        let (mut problems, mut file) = (Vec::new(), None);
        // The new text by file and line.
        let mut typed: BTreeMap<(&str, usize), &str> = BTreeMap::new();
        for (at, line) in body(edited) {
            let mut wrong = |why: &str| problems.push(format!("Row {}: {why}", at + 1));
            match read(line) {
                Read::Nothing => {}
                Read::Unknown => wrong("it has no line number. A line cannot be split or added here."),
                Read::File(name) => {
                    file = files.get(name).copied();
                    if file.is_none() {
                        wrong("this file is not in the results.");
                    }
                }
                Read::Row(number, text, _) => {
                    // The name of an unknown file is already a problem.
                    let Some(file) = file else { continue };
                    let Some(row) = file.lines.get(&number) else {
                        wrong("this line of the file is not in the results.");
                        continue;
                    };
                    let same = text == row.shown || (text.is_empty() && row.shown.trim().is_empty());
                    if !same && !row.exact {
                        wrong("this line is too long or has signs that cannot be changed here. Open the file for it.");
                    } else if typed.insert((&file.name, number), text).is_some_and(|other| other != text) {
                        wrong("this line of the file is here twice with different text.");
                    }
                }
            }
        }
        if !problems.is_empty() {
            return Err(problems);
        }
        let mut changes = Vec::new();
        for file in &self.files {
            let Some(form) = file.form else { continue };
            let edits: Vec<Edit> = typed
                .range((file.name.as_str(), 0)..=(file.name.as_str(), usize::MAX))
                .filter_map(|((_, number), text)| {
                    let row = &file.lines[number];
                    if *text == row.shown || (text.is_empty() && row.shown.trim().is_empty()) {
                        return None;
                    }
                    let (shown, shown_match) = excerpt(&row.shown, 0..row.shown.len());
                    let range = row.range.clone();
                    let place = Place { range, line: *number, column: 0, shown, shown_match, ticked: true };
                    Some(Edit { place, new: (*text).to_owned() })
                })
                .collect();
            if !edits.is_empty() {
                let (path, name, hash) = (file.path.clone(), file.name.clone(), file.hash);
                changes.push(FileChange { path, name, edits, hash, form });
            }
        }
        Ok(changes)
    }
}
