//! What the Problems tab lists: the problems that the language servers report, for the open code files and
//! for others.
//! No screen toolkit here; `app/problems_view.rs` draws it.
use crate::code_editor::gutter::{DiagnosticSeverity, GutterMarker, GutterMarkerKind};
use crate::code_editor::lsp_client::LspDiagnostic;

/// The order is the order in the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Weight {
    Error,
    Warning,
    Info,
    Hint,
}

impl Weight {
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
    pub fn read(content_id: String, path: String, markers: &[GutterMarker]) -> Option<Self> {
        let problems = markers
            .iter()
            .filter_map(|marker| {
                let weight = match &marker.kind {
                    GutterMarkerKind::Diagnostic(DiagnosticSeverity::Error) => Weight::Error,
                    GutterMarkerKind::Diagnostic(DiagnosticSeverity::Warning) => Weight::Warning,
                    GutterMarkerKind::Diagnostic(DiagnosticSeverity::Info) => Weight::Info,
                    GutterMarkerKind::Diagnostic(DiagnosticSeverity::Hint) => Weight::Hint,
                    _ => return None,
                };
                Some(Problem { weight, line: marker.line, message: marker.message.clone() })
            })
            .collect();
        Self::sorted(Some(content_id), path, problems)
    }

    /// What a language server says about a file that no tab shows.
    pub fn reported(path: String, reports: &[LspDiagnostic]) -> Option<Self> {
        let problems = reports.iter().map(|report| Problem {
            weight: match report.severity {
                2 => Weight::Warning,
                3 => Weight::Info,
                4 => Weight::Hint,
                _ => Weight::Error,
            },
            line: report.line,
            message: report.message.clone(),
        });
        Self::sorted(None, path, problems.collect())
    }

    fn sorted(content_id: Option<String>, path: String, mut problems: Vec<Problem>) -> Option<Self> {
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
