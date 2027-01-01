use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fancy_regex::{Captures, Regex};
use serde_json::Value;

/// Something a task reported about a file. Lines and columns start at 0.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Problem {
    pub file: PathBuf,
    pub line: usize,
    pub column: usize,
    pub end_line: usize,
    pub end_column: usize,
    pub severity: Severity,
    pub message: String,
    pub code: Option<String>,
    /// Which tool says so, such as `rustc`.
    pub source: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Warning,
    Info,
}

/// How to find problems in the output of a task.
#[derive(Debug, Clone)]
pub struct Matcher {
    source: String,
    severity: Option<Severity>,
    location: Location,
    patterns: Arc<[Pattern]>,
    background: Option<Background>,
}

#[derive(Debug, Clone)]
enum Location {
    Absolute,
    /// To this folder, or to the one of the task.
    Relative(Option<PathBuf>),
}

#[derive(Debug, Clone)]
struct Pattern {
    regex: Regex,
    file: Option<usize>,
    line: Option<usize>,
    column: Option<usize>,
    end_line: Option<usize>,
    end_column: Option<usize>,
    /// `line`, `line,column` or `line,column,endLine,endColumn` in one group.
    location: Option<usize>,
    severity: Option<usize>,
    code: Option<usize>,
    message: Option<usize>,
    repeats: bool,
    whole_file: bool,
}

/// For a task that never ends, such as a watcher: how to see that it works and that it waits.
#[derive(Debug, Clone)]
struct Background {
    active_on_start: bool,
    begins: Option<Regex>,
    ends: Option<Regex>,
}

/// The groups of a built-in pattern, in the order of the fields of [`Pattern`] from `file` to `message`; 0 is none.
type Groups = [usize; 9];

struct BuiltIn {
    name: &'static str,
    source: &'static str,
    severity: Option<Severity>,
    patterns: &'static [(&'static str, Groups, bool)],
    background: Option<(bool, &'static str, &'static str)>,
}

const fn built_in(name: &'static str, source: &'static str, patterns: &'static [(&'static str, Groups, bool)]) -> BuiltIn {
    BuiltIn { name, source, severity: None, patterns, background: None }
}

const TSC: &[(&str, Groups, bool)] =
    &[(r"^(\S.*?)\((\d+(?:,\d+){0,3})\):\s+(error|warning|info)\s+(TS\d+)\s*:\s*(.*)$", [1, 0, 0, 0, 0, 2, 3, 4, 5], false)];
/// The same compiler when it writes for a terminal.
const TSC_PRETTY: &[(&str, Groups, bool)] =
    &[(r"^(\S.*?):(\d+):(\d+)\s+-\s+(error|warning|info)\s+(TS\d+)\s*:\s*(.*)$", [1, 2, 3, 0, 0, 0, 4, 5, 6], false)];
const TSC_WATCH: Option<(bool, &str, &str)> = Some((
    true,
    r"(?:Starting compilation in watch mode|File change detected\. Starting incremental compilation)",
    r"(?:Compilation complete\.|Found \d+ errors?\.) Watching for file changes\.",
));
const RUSTC: &[(&str, Groups, bool)] = &[
    (r"^(warning|error)(?:\[(.+?)\])?: (.*)$", [0, 0, 0, 0, 0, 0, 1, 2, 3], false),
    (r"^\s*--> (.+?):(\d+):(\d+)\s*$", [1, 2, 3, 0, 0, 0, 0, 0, 0], false),
];

/// Written here after the output of the tools. The names are those of VS Code and of its usual Rust extension.
const BUILT_IN: &[BuiltIn] = &[
    built_in("$rustc", "rustc", RUSTC),
    BuiltIn {
        background: Some((false, r"^\s*(?:Checking|Compiling|\[Running) ", r"^(?:\[Finished|\s*Finished)|could not compile")),
        ..built_in("$rustc-watch", "rustc", RUSTC)
    },
    BuiltIn {
        severity: Some(Severity::Error),
        ..built_in(
            "$rust-panic",
            "rust",
            &[
                (r"^thread '.*?' (?:\(\d+\) )?panicked at (.+?):(\d+):(\d+):\s*$", [1, 2, 3, 0, 0, 0, 0, 0, 0], false),
                (r"^(.+)$", [0, 0, 0, 0, 0, 0, 0, 0, 1], false),
            ],
        )
    },
    built_in("$tsc", "ts", TSC),
    built_in("$tsc", "ts", TSC_PRETTY),
    BuiltIn { background: TSC_WATCH, ..built_in("$tsc-watch", "ts", TSC) },
    built_in("$tsc-watch", "ts", TSC_PRETTY),
    built_in(
        "$eslint-compact",
        "eslint",
        &[(r"^(.+): line (\d+), col (\d+), (Error|Warning|Info) - (.+) \((.+)\)$", [1, 2, 3, 0, 0, 0, 4, 6, 5], false)],
    ),
    built_in(
        "$eslint-stylish",
        "eslint",
        &[
            (r"^(\S.*)$", [1, 0, 0, 0, 0, 0, 0, 0, 0], false),
            (r"^\s+(\d+):(\d+)\s+(error|warning|info)\s+(.+?)(?:\s\s+(\S+))?$", [0, 1, 2, 0, 0, 0, 3, 5, 4], true),
        ],
    ),
    built_in(
        "$gcc",
        "gcc",
        &[(r"^(.+?):(\d+):(\d+):\s+(?:fatal )?(error|warning|note):\s+(.*)$", [1, 2, 3, 0, 0, 0, 4, 0, 5], false)],
    ),
    built_in(
        "$msCompile",
        "cpp",
        &[(
            r"^\s*(?:\d+>)?\s*(\S.*?)\((\d+(?:,\d+){0,3})\)\s*:\s+(?:fatal )?(error|warning|info|note)(?:\s+(\w+\d+))?\s*:\s*(.*)$",
            [1, 0, 0, 0, 0, 2, 3, 4, 5],
            false,
        )],
    ),
    BuiltIn {
        severity: Some(Severity::Error),
        ..built_in("$go", "go", &[(r"^\s*(\S[^:]*\.go|[A-Za-z]:\S[^:]*\.go):(\d+)(?::(\d+))?: (.*)$", [1, 2, 3, 0, 0, 0, 0, 0, 4], false)])
    },
    BuiltIn {
        severity: Some(Severity::Error),
        ..built_in("$lessCompile", "less", &[(r"^\s*(.*) in file (.*) line no\. (\d+)$", [2, 3, 0, 0, 0, 0, 0, 0, 1], false)])
    },
    BuiltIn {
        severity: Some(Severity::Warning),
        ..built_in("$jshint", "jshint", &[(r"^(.*): line (\d+), col (\d+), (.+?)(?:\s+\((\w\d+)\))?$", [1, 2, 3, 0, 0, 0, 0, 5, 4], false)])
    },
    BuiltIn {
        severity: Some(Severity::Warning),
        ..built_in(
            "$jshint-stylish",
            "jshint",
            &[
                (r"^(\S.*)$", [1, 0, 0, 0, 0, 0, 0, 0, 0], false),
                (r"^\s+line (\d+)\s+col (\d+)\s+(.+?)(?:\s+\((\w\d+)\))?$", [0, 1, 2, 0, 0, 0, 0, 4, 3], true),
            ],
        )
    },
];

impl Matcher {
    /// Reads `problemMatcher` of a task: a name, a description or a list of both.
    pub(crate) fn read(value: &Value) -> Result<Vec<Self>, String> {
        match value {
            Value::Null => Ok(Vec::new()),
            Value::String(name) => Self::named(name),
            Value::Array(list) => Ok(list.iter().map(Self::read).collect::<Result<Vec<_>, _>>()?.concat()),
            Value::Object(_) => Self::described(value),
            _ => Err("problemMatcher must be a name, an object or a list".to_owned()),
        }
    }

    fn named(name: &str) -> Result<Vec<Self>, String> {
        let found = BUILT_IN.iter().filter(|known| known.name == name).map(|known| {
            let patterns = known.patterns.iter().map(|(regex, groups, repeats)| {
                let group = |index: usize| Some(groups[index]).filter(|group| *group > 0);
                Ok(Pattern {
                    regex: compile(regex)?,
                    file: group(0),
                    line: group(1),
                    column: group(2),
                    end_line: group(3),
                    end_column: group(4),
                    location: group(5),
                    severity: group(6),
                    code: group(7),
                    message: group(8),
                    repeats: *repeats,
                    whole_file: false,
                })
            });
            let background = known.background.map(|(active_on_start, begins, ends)| {
                Ok::<_, String>(Background { active_on_start, begins: Some(compile(begins)?), ends: Some(compile(ends)?) })
            });
            Ok(Self {
                source: known.source.to_owned(),
                severity: known.severity,
                location: Location::Relative(None),
                patterns: patterns.collect::<Result<_, String>>()?,
                background: background.transpose()?,
            })
        });
        let found: Vec<_> = found.collect::<Result<_, String>>()?;
        if found.is_empty() {
            return Err(format!("there is no problem matcher named {name}"));
        }
        Ok(found)
    }

    fn described(value: &Value) -> Result<Vec<Self>, String> {
        let text = |name: &str| value[name].as_str().map(str::to_owned);
        let mut matchers = match (value["base"].as_str(), value["pattern"].as_str()) {
            (Some(name), _) | (None, Some(name)) => Self::named(name)?,
            (None, None) => vec![Self {
                source: "task".to_owned(),
                severity: None,
                location: Location::Relative(None),
                patterns: Arc::new([]),
                background: None,
            }],
        };
        if let pattern @ (Value::Object(_) | Value::Array(_)) = &value["pattern"] {
            let list = pattern.as_array().map_or(std::slice::from_ref(pattern), Vec::as_slice);
            let patterns: Arc<[Pattern]> = list.iter().map(Pattern::read).collect::<Result<_, _>>()?;
            matchers.truncate(1);
            matchers[0].patterns = patterns;
        }
        let location = match &value["fileLocation"] {
            Value::Null => None,
            Value::String(kind) => Some((kind.as_str(), None)),
            Value::Array(list) => Some((list.first().and_then(Value::as_str).unwrap_or_default(), list.get(1))),
            _ => return Err("fileLocation must be a name or a list".to_owned()),
        };
        let location = match location {
            None => None,
            Some(("absolute", _)) => Some(Location::Absolute),
            // An absolute path in the output is taken as it is in all cases.
            Some(("relative" | "autoDetect", folder)) => {
                Some(Location::Relative(folder.and_then(Value::as_str).map(PathBuf::from)))
            }
            Some((other, _)) => return Err(format!("fileLocation {other} is not supported")),
        };
        // `background`, or how older files wrote it.
        let background = [&value["background"], &value["watching"]].into_iter().find(|background| background.is_object());
        let background = background.map(Background::read).transpose()?;
        for (index, matcher) in matchers.iter_mut().enumerate() {
            matcher.source = text("source").or(text("owner").filter(|_| value["base"].is_null())).unwrap_or(std::mem::take(&mut matcher.source));
            matcher.severity = value["severity"].as_str().map(severity).or(matcher.severity);
            matcher.location = location.clone().unwrap_or(matcher.location.clone());
            if index == 0 {
                matcher.background = background.clone().or(matcher.background.take());
            }
        }
        if matchers.iter().any(|matcher| matcher.patterns.is_empty() && matcher.background.is_none()) {
            return Err("a problem matcher has no pattern".to_owned());
        }
        Ok(matchers)
    }

    pub(crate) fn watches(&self) -> bool {
        self.background.is_some()
    }
}

impl Pattern {
    fn read(value: &Value) -> Result<Self, String> {
        let group = |name: &str| value[name].as_u64().map(|group| group as usize);
        let regex = compile(value["regexp"].as_str().ok_or("a pattern has no regexp")?)?;
        let whole_file = value["kind"] == "file";
        // Without any group these are the usual ones.
        let none = ["file", "line", "column", "location", "message"].iter().all(|name| value[*name].is_null());
        Ok(Self {
            regex,
            file: group("file").or(none.then_some(1)),
            line: group("line").or((none && !whole_file).then_some(2)),
            column: group("column").or((none && !whole_file).then_some(3)),
            end_line: group("endLine"),
            end_column: group("endColumn"),
            location: group("location"),
            severity: group("severity"),
            code: group("code"),
            message: group("message").or(none.then_some(if whole_file { 2 } else { 4 })),
            repeats: value["loop"] == true,
            whole_file,
        })
    }
}

impl Background {
    fn read(value: &Value) -> Result<Self, String> {
        let pattern = |name: &str| {
            let text = value[name].as_str().or(value[name]["regexp"].as_str());
            text.map(compile).transpose()
        };
        Ok(Self {
            active_on_start: value["activeOnStart"] == true,
            begins: pattern("beginsPattern")?,
            ends: pattern("endsPattern")?,
        })
    }
}

fn compile(regex: &str) -> Result<Regex, String> {
    Regex::new(regex).map_err(|error| format!("the pattern {regex} is wrong: {error}"))
}

fn severity(word: &str) -> Severity {
    match word.to_lowercase().chars().next() {
        Some('w') => Severity::Warning,
        Some('i' | 'n' | 'h') => Severity::Info,
        _ => Severity::Error,
    }
}

/// What a line of output meant for a task that never ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Work {
    Begins,
    Ends,
}

/// Reads the lines of one stream of one task and finds the problems in them.
#[derive(Debug)]
pub struct ProblemReader {
    folder: PathBuf,
    matchers: Vec<(Matcher, Progress)>,
}

/// How far a matcher of several lines is.
#[derive(Debug, Default)]
struct Progress {
    /// The lines that fit until now, to try again from the second one when the next does not fit.
    lines: VecDeque<String>,
    found: Found,
    /// The last pattern repeats and has fitted at least once.
    repeating: bool,
}

#[derive(Debug, Clone, Default)]
struct Found {
    file: Option<String>,
    line: Option<usize>,
    column: Option<usize>,
    end_line: Option<usize>,
    end_column: Option<usize>,
    severity: Option<Severity>,
    code: Option<String>,
    message: Option<String>,
    whole_file: bool,
}

impl ProblemReader {
    /// `folder` is the one the task runs in.
    pub fn new(matchers: &[Matcher], folder: &Path) -> Self {
        let matchers = matchers.iter().map(|matcher| (matcher.clone(), Progress::default())).collect();
        Self { folder: folder.to_path_buf(), matchers }
    }

    /// Whether a task with these matchers works from its first moment.
    pub fn active_on_start(&self) -> bool {
        self.matchers.iter().any(|(matcher, _)| matcher.background.as_ref().is_some_and(|background| background.active_on_start))
    }

    /// One line, with or without colour codes.
    pub fn line(&mut self, line: &str) -> (Option<Work>, Vec<Problem>) {
        let line = strip_ansi_escapes::strip_str(line);
        let line = line.trim_end();
        let mut work = None;
        let mut problems = Vec::new();
        for (matcher, progress) in &mut self.matchers {
            let fits = |regex: &Option<Regex>| regex.as_ref().is_some_and(|regex| regex.is_match(line).unwrap_or(false));
            if let Some(background) = &matcher.background {
                if fits(&background.begins) {
                    work = Some(Work::Begins);
                } else if fits(&background.ends) {
                    work = Some(Work::Ends);
                }
            }
            let mut next = VecDeque::from([line.to_owned()]);
            while let Some(line) = next.pop_front() {
                match progress.take(matcher, line) {
                    Taken::Nothing => {}
                    Taken::Problem(found) => problems.extend(found.problem(matcher, &self.folder)),
                    Taken::Again(lines) => {
                        for line in lines.into_iter().rev() {
                            next.push_front(line);
                        }
                    }
                }
            }
        }
        // Two matchers may know the same line.
        let mut seen = HashSet::new();
        problems.retain(|problem| seen.insert(problem.clone()));
        (work, problems)
    }
}

enum Taken {
    Nothing,
    Problem(Found),
    /// These lines have to be looked at again from the first pattern on.
    Again(Vec<String>),
}

impl Progress {
    fn take(&mut self, matcher: &Matcher, line: String) -> Taken {
        let last = matcher.patterns.len().saturating_sub(1);
        let index = if self.repeating { last } else { self.lines.len() };
        let Some(pattern) = matcher.patterns.get(index) else { return Taken::Nothing };
        // A pattern that takes too long on a line does not fit it.
        if let Ok(Some(groups)) = pattern.regex.captures(line.as_str()) {
            let mut found = self.found.clone();
            found.add(pattern, &groups);
            if index < last {
                self.found = found;
                self.lines.push_back(line);
                return Taken::Nothing;
            }
            if pattern.repeats {
                // The first lines stay for the next one.
                self.repeating = true;
            } else {
                *self = Self::default();
            }
            return Taken::Problem(found);
        }
        if index == 0 {
            return Taken::Nothing;
        }
        let Self { mut lines, repeating, .. } = std::mem::take(self);
        if repeating {
            // They were used for the problems before.
            lines.clear();
        }
        lines.pop_front();
        lines.push_back(line);
        Taken::Again(lines.into())
    }
}

impl Found {
    fn add(&mut self, pattern: &Pattern, groups: &Captures<str>) {
        let text = |group: Option<usize>| group.and_then(|group| groups.get(group)).map(|text| text.as_str().trim().to_owned());
        let number = |group| text(group).and_then(|text| text.parse::<usize>().ok());
        if let Some(message) = text(pattern.message) {
            match &mut self.message {
                // The same pattern again is another problem; a later one goes on with the message.
                Some(known) if !pattern.repeats => {
                    known.push('\n');
                    known.push_str(&message);
                }
                known => *known = Some(message),
            }
        }
        self.file = text(pattern.file).or(self.file.take());
        self.line = number(pattern.line).or(self.line);
        self.column = number(pattern.column).or(self.column);
        self.end_line = number(pattern.end_line).or(self.end_line);
        self.end_column = number(pattern.end_column).or(self.end_column);
        self.severity = text(pattern.severity).map(|word| severity(&word)).or(self.severity);
        self.code = text(pattern.code).or(self.code.take());
        self.whole_file |= pattern.whole_file;
        if let Some(location) = text(pattern.location) {
            let mut numbers = location.split(',').map(|number| number.trim().parse().ok());
            self.line = numbers.next().flatten();
            self.column = numbers.next().flatten();
            self.end_line = numbers.next().flatten();
            self.end_column = numbers.next().flatten();
        }
    }

    fn problem(self, matcher: &Matcher, folder: &Path) -> Option<Problem> {
        let file = self.file.filter(|file| !file.is_empty())?;
        let line = match self.line {
            Some(line) => line.saturating_sub(1),
            None if self.whole_file => 0,
            None => return None,
        };
        let file = file.strip_prefix("file://").unwrap_or(&file);
        let file = match &matcher.location {
            Location::Absolute => PathBuf::from(file),
            // `join` keeps an absolute path as it is.
            Location::Relative(None) => folder.join(file),
            Location::Relative(Some(base)) => folder.join(base).join(file),
        };
        let column = self.column.map_or(0, |column| column.saturating_sub(1));
        let end_line = self.end_line.map_or(line, |line| line.saturating_sub(1)).max(line);
        let end_column = self.end_column.map_or(column, |column| column.saturating_sub(1));
        Some(Problem {
            file: std::path::absolute(&file).unwrap_or(file),
            line,
            column,
            end_line,
            end_column: if end_line == line { end_column.max(column) } else { end_column },
            severity: self.severity.or(matcher.severity).unwrap_or(Severity::Error),
            message: self.message.unwrap_or_default(),
            code: self.code,
            source: matcher.source.clone(),
        })
    }
}
