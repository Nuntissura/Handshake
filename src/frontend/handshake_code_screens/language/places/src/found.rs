//! Places in files, with the line that each stands in.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use handshake_code_documents::OpenFiles;
use handshake_code_editor_panels_model::{normalized_path_key, path_from_lsp_uri};
use handshake_text_view_session::TextBuffer;
use lsp_types::{Location, Range};

/// A place in a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub path: PathBuf,
    /// As the server counts.
    pub range: Range,
    /// Line and column of its start, from 1, as the editor counts them.
    pub line: u32,
    pub column: u32,
    /// What stands in its line before it, the place itself, and after it.
    pub words: [String; 3],
}

/// The texts of the open files as they are now. Other files are read from disk.
#[derive(Default)]
pub(crate) struct Texts(HashMap<String, TextBuffer>);

impl Texts {
    pub fn of(files: &OpenFiles) -> Self {
        let open = files.files().into_iter().filter_map(|file| {
            Some((normalized_path_key(&file.path?), files.text(file.id)?.text().0))
        });
        Self(open.collect())
    }

    fn lines(&self, path: &Path) -> Vec<String> {
        let text = match self.0.get(&normalized_path_key(path)) {
            Some(text) => text.to_string(),
            // A file that cannot be read still is a place to go to.
            None => std::fs::read(path).map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).unwrap_or_default(),
        };
        text.lines().map(str::to_owned).collect()
    }

    /// Reads files: not for the thread of the window. The places come in the order of their files and lines.
    pub fn targets(&self, mut places: Vec<Location>) -> Vec<Target> {
        places.sort_by(|a, b| (a.uri.as_str(), a.range.start).cmp(&(b.uri.as_str(), b.range.start)));
        places.dedup();
        let mut last: Option<(PathBuf, Vec<String>)> = None;
        let target = |place: Location| {
            let path = path_from_lsp_uri(&place.uri).filter(|path| path.is_absolute())?;
            if last.as_ref().is_none_or(|(of, _)| *of != path) {
                last = Some((path.clone(), self.lines(&path)));
            }
            let lines = last.as_ref().map_or(&[][..], |(_, lines)| lines);
            let line = lines.get(place.range.start.line as usize).map_or("", String::as_str);
            let start = byte(line, place.range.start.character);
            let end = match place.range.end.line == place.range.start.line {
                true => byte(line, place.range.end.character).max(start),
                false => line.len(),
            };
            Some(Target {
                path,
                range: place.range,
                line: place.range.start.line + 1,
                column: line[..start].chars().count() as u32 + 1,
                words: [line[..start].trim_start().to_owned(), line[start..end].to_owned(), line[end..].to_owned()],
            })
        };
        places.into_iter().filter_map(target).collect()
    }
}

/// The byte at a column of the protocol.
fn byte(line: &str, character: u32) -> usize {
    let mut units = 0;
    let before = line.chars().take_while(|letter| {
        units += letter.len_utf16() as u32;
        units <= character
    });
    before.map(char::len_utf8).sum()
}

/// As short as the person knows it: from the opened folder on.
pub(crate) fn short(path: &Path, folders: &[PathBuf]) -> String {
    let inside = folders.iter().find_map(|folder| path.strip_prefix(folder).ok());
    inside.unwrap_or(path).display().to_string()
}
