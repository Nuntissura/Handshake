//! The lines of the part, from top to bottom.

use handshake_code_editor_explorer::{Edit, Explorer};

use crate::around::Around;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Line {
    /// The head of the list of open files.
    OpenHead,
    Open(usize),
    FoldersHead,
    /// A row of the tree, by its number.
    Row(usize),
    /// The name of a new file or folder is typed here.
    New { depth: usize, folder: bool },
    NoFolder,
    ChooseFolder,
    Recent(usize),
    /// No file fits what was typed in the filter.
    NothingFound,
}

pub(crate) fn lines(explorer: &mut Explorer, around: &Around, open_shown: bool) -> Vec<Line> {
    let mut lines = Vec::new();
    if !around.open.is_empty() && explorer.choices().lists_open {
        lines.push(Line::OpenHead);
        if open_shown {
            lines.extend((0..around.open.len()).map(Line::Open));
        }
        lines.push(Line::FoldersHead);
    }
    if explorer.roots().next().is_none() {
        lines.extend([Line::NoFolder, Line::ChooseFolder]);
        lines.extend((0..around.recent_folders.len()).map(Line::Recent));
        return lines;
    }
    let draft = explorer.draft();
    let folder = match explorer.editing() {
        Some(Edit::NewFile { .. }) => Some(false),
        Some(Edit::NewFolder { .. }) => Some(true),
        _ => None,
    };
    let rows = explorer.rows();
    if let (Some(draft), Some(folder)) = (draft, folder) {
        lines.extend((0..draft.row).map(Line::Row));
        lines.push(Line::New { depth: draft.depth, folder });
        lines.extend((draft.row..rows.len()).map(Line::Row));
    } else if rows.is_empty() && !explorer.typed().is_empty() {
        lines.push(Line::NothingFound);
    } else {
        lines.extend((0..explorer.rows().len()).map(Line::Row));
    }
    lines
}
