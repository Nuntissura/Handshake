//! The tree while a person types a filter: only the files that fit, in their folders.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use cabinet::ChildrenState;
use handshake_code_editor_folder_search::Names;

use crate::shown::{Line, Lines, What};

/// More rows than this say nothing to a person.
const MOST: usize = 2_000;

/// `names` are the files of each folder, in the order of the folders. Cabinet only finds names that are loaded and that
/// hold the text just as it is typed, so the finding is done here, and Cabinet shows what was found.
pub(crate) fn lines(names: &[(PathBuf, Option<Names>)], typed: &str, name_of: impl Fn(&Path) -> String) -> Lines {
    let mut lines = Lines::default();
    let several = names.len() > 1;
    for (root, names) in names {
        let under = several.then(|| lines.add(None, name_of(root), line(What::Root, root.clone(), Vec::new())));
        let Some(names) = names else {
            lines.state(under, root, ChildrenState::Loading);
            continue;
        };
        let found = names.find(typed, MOST);
        let marks: HashMap<&str, &[usize]> = found.iter().map(|found| (found.name.as_str(), &found.marks[..])).collect();
        let mut files: Vec<&str> = marks.keys().copied().collect();
        files.sort_unstable_by_key(|name| name.to_lowercase());
        below(root, "", &files, &marks, under, &mut lines);
    }
    lines
}

fn line(what: What, path: PathBuf, found: Vec<usize>) -> Line {
    Line { what, path, dirs: Vec::new(), ignored: false, found }
}

fn below(root: &Path, folder: &str, files: &[&str], marks: &HashMap<&str, &[usize]>, under: Option<usize>, lines: &mut Lines) {
    let mut folders: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut own = Vec::new();
    for file in files {
        match file[folder.len()..].split_once('/') {
            Some((name, _)) => folders.entry(name).or_default().push(file),
            None => own.push(*file),
        }
    }
    let hits = |from: usize, to: usize, file: &str| -> Vec<usize> {
        marks[file].iter().filter(|at| (from..to).contains(*at)).map(|at| at - from).collect()
    };
    for (name, files) in folders {
        let whole = format!("{folder}{name}");
        let found = files.first().map_or_else(Vec::new, |file| hits(folder.len(), whole.len(), file));
        let at = lines.add(under, name.to_owned(), line(What::Folder, root.join(&whole), found));
        below(root, &format!("{whole}/"), &files, marks, Some(at), lines);
    }
    for file in own {
        let found = hits(folder.len(), file.len(), file);
        lines.add(under, file[folder.len()..].to_owned(), line(What::File { nests: false }, root.join(file), found));
    }
}
