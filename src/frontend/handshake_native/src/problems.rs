//! What the code editor and the language servers report, as the problems of the list.

use handshake_app_state_problems::{File, Problem, Weight};

use crate::code_editor::gutter::{DiagnosticSeverity, GutterMarker, GutterMarkerKind};
use crate::code_editor::lsp_client::LspDiagnostic;

/// `None` when nothing is reported for this file.
pub fn read(content_id: String, path: String, markers: &[GutterMarker]) -> Option<File> {
    let problems = markers.iter().filter_map(|marker| {
        let weight = match &marker.kind {
            GutterMarkerKind::Diagnostic(DiagnosticSeverity::Error) => Weight::Error,
            GutterMarkerKind::Diagnostic(DiagnosticSeverity::Warning) => Weight::Warning,
            GutterMarkerKind::Diagnostic(DiagnosticSeverity::Info) => Weight::Info,
            GutterMarkerKind::Diagnostic(DiagnosticSeverity::Hint) => Weight::Hint,
            _ => return None,
        };
        Some(Problem { weight, line: marker.line, message: marker.message.clone() })
    });
    File::new(Some(content_id), path, problems)
}

/// What a language server says about a file that no tab shows.
pub fn reported(path: String, reports: &[LspDiagnostic]) -> Option<File> {
    let problems = reports.iter().map(|report| Problem {
        weight: Weight::from_severity(report.severity),
        line: report.line,
        message: report.message.clone(),
    });
    File::new(None, path, problems)
}
