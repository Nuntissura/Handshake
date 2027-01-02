//! The lines of the part, from top to bottom.

use handshake_code_editor_explorer::Explorer;

use crate::around::Around;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Line {
    /// The head of the list of open files.
    OpenHead,
    Open(usize),
    FoldersHead,
    /// A row of the tree, by its number.
    Row(usize),
    NoFolder,
    ChooseFolder,
    Recent(usize),
}

pub(crate) fn lines(explorer: &mut Explorer, around: &Around, open_shown: bool) -> Vec<Line> {
    let mut lines = Vec::new();
    if !around.open.is_empty() {
        lines.push(Line::OpenHead);
        if open_shown {
            lines.extend((0..around.open.len()).map(Line::Open));
        }
        lines.push(Line::FoldersHead);
    }
    if around.folders.is_empty() {
        lines.extend([Line::NoFolder, Line::ChooseFolder]);
        lines.extend((0..around.recent_folders.len()).map(Line::Recent));
    } else {
        lines.extend((0..explorer.rows().len()).map(Line::Row));
    }
    lines
}
