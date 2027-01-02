//! What the Problems tab lists: the problems that the language servers report, for the open code files and
//! for others.

/// The order is the order in the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Weight {
    Error,
    Warning,
    Info,
    Hint,
}

impl Weight {
    /// From the number that the language server protocol gives a problem.
    pub fn from_severity(severity: i32) -> Self {
        match severity {
            2 => Self::Warning,
            3 => Self::Info,
            4 => Self::Hint,
            _ => Self::Error,
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Self::Error => "Error",
            Self::Warning => "Warning",
            Self::Info => "Information",
            Self::Hint => "Hint",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub weight: Weight,
    /// Counted from zero, as the editor counts.
    pub line: usize,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    /// The identity of the open document; `None` when no tab shows the file.
    pub content_id: Option<String>,
    pub path: String,
    pub problems: Vec<Problem>,
}

impl File {
    /// `None` when nothing is reported for this file.
    pub fn new(content_id: Option<String>, path: String, problems: impl IntoIterator<Item = Problem>) -> Option<Self> {
        let mut problems: Vec<Problem> = problems.into_iter().collect();
        problems.sort_by_key(|problem| (problem.weight, problem.line));
        (!problems.is_empty()).then_some(Self { content_id, path, problems })
    }
}

/// One line of the list: a file, or a problem in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Line {
    File(usize),
    Problem(usize, usize),
}

/// The lines to draw. With `filter`, only problems whose message or path has that text.
pub fn lines(files: &[File], filter: &str) -> Vec<Line> {
    let filter = filter.trim().to_lowercase();
    let mut lines = Vec::new();
    for (at, file) in files.iter().enumerate() {
        let whole = file.path.to_lowercase().contains(&filter);
        let kept = file.problems.iter().enumerate();
        let mut kept = kept.filter(|(_, problem)| whole || problem.message.to_lowercase().contains(&filter)).peekable();
        if kept.peek().is_some() {
            lines.push(Line::File(at));
            lines.extend(kept.map(|(problem, _)| Line::Problem(at, problem)));
        }
    }
    lines
}

/// For the status bar; empty when nothing is reported.
pub fn summary(files: &[File]) -> String {
    let count = |weight| files.iter().flat_map(|file| &file.problems).filter(|problem| problem.weight == weight).count();
    let named = |count: usize, one: &str, many: &str| match count {
        0 => None,
        1 => Some(format!("1 {one}")),
        count => Some(format!("{count} {many}")),
    };
    let parts = [
        named(count(Weight::Error), "error", "errors"),
        named(count(Weight::Warning), "warning", "warnings"),
        named(count(Weight::Info) + count(Weight::Hint), "remark", "remarks"),
    ];
    parts.into_iter().flatten().collect::<Vec<_>>().join(", ")
}

/// The same file has the same key, however its path is written. Windows does not look at capitals.
pub fn same_file_key(path: &str) -> String {
    let path = path.replace('\\', "/");
    let path = path.trim_start_matches("//?/").trim_end_matches('/');
    if cfg!(windows) { path.to_lowercase() } else { path.to_owned() }
}

/// What the list was made from: the keys of the open files, their problems, and the count of reports that came in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sources {
    pub open: Vec<String>,
    pub files: Vec<File>,
    pub changes: u64,
}

/// A very long list is put together only when something changed.
#[derive(Debug, Default)]
pub struct List {
    files: Vec<File>,
    lines: Vec<Line>,
    filter: String,
    made_from: Option<Sources>,
}

impl List {
    pub fn files(&self) -> &[File] {
        &self.files
    }

    pub fn lines(&self) -> &[Line] {
        &self.lines
    }

    pub fn filter(&self) -> &str {
        &self.filter
    }

    pub fn set_filter(&mut self, filter: String) {
        self.filter = filter;
        self.lines = lines(&self.files, &self.filter);
    }

    /// `others` gives the files that the servers reported on; those that are open are in `sources` already. Whether the
    /// list is a new one.
    pub fn update<I: IntoIterator<Item = File>>(&mut self, sources: Sources, others: impl FnOnce() -> I) -> bool {
        if self.made_from.as_ref() == Some(&sources) {
            return false;
        }
        let mut files = sources.files.clone();
        files.extend(others().into_iter().filter(|file| !sources.open.contains(&same_file_key(&file.path))));
        files.sort_by(|a, b| a.path.cmp(&b.path));
        self.lines = lines(&files, &self.filter);
        self.files = files;
        self.made_from = Some(sources);
        true
    }
}
