//! The lines of the part, from top to bottom.

use std::path::Path;

use handshake_code_editor_explorer::{Edit, Explorer, Kind};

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
    let new = match explorer.editing() {
        Some(Edit::NewFile { dir }) => Some((dir.clone(), false)),
        Some(Edit::NewFolder { dir }) => Some((dir.clone(), true)),
        _ => None,
    };
    let rows = explorer.rows();
    if let Some((dir, folder)) = new {
        let is_dir = |path: &Path, kind: Kind| path == dir && matches!(kind, Kind::Root { .. } | Kind::Folder { .. });
        // One opened folder has no row of its own: the new name stands first.
        let at = rows.iter().position(|row| is_dir(&row.path, row.kind));
        let line = Line::New { depth: at.map_or(0, |at| rows[at].depth + 1), folder };
        let before = at.map_or(0, |at| at + 1);
        lines.extend((0..before).map(Line::Row));
        lines.push(line);
        lines.extend((before..rows.len()).map(Line::Row));
    } else if rows.is_empty() && !explorer.typed().is_empty() {
        lines.push(Line::NothingFound);
    } else {
        lines.extend((0..explorer.rows().len()).map(Line::Row));
    }
    lines
}
