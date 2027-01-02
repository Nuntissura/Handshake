//! The tree while a person types a filter: only the files that fit, in their folders.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use handshake_code_editor_folder_search::Names;

use crate::{Kind, Row};

/// More rows than this say nothing to a person.
const MOST: usize = 2_000;

/// `names` are the files of each folder, in the order of the folders.
pub(crate) fn rows(names: &[(PathBuf, Option<Names>)], typed: &str, name_of: impl Fn(&Path) -> String) -> Vec<Row> {
    let mut rows = Vec::new();
    let depth = usize::from(names.len() > 1);
    for (root, names) in names {
        if depth == 1 {
            rows.push(row(Kind::Root { open: true }, root.clone(), name_of(root), 0, Vec::new()));
        }
        let Some(names) = names else {
            rows.push(row(Kind::Note, root.clone(), "Loading…".to_owned(), depth, Vec::new()));
            continue;
        };
        let found = names.find(typed, MOST);
        let marks: HashMap<&str, &[usize]> = found.iter().map(|found| (found.name.as_str(), &found.marks[..])).collect();
        let mut files: Vec<&str> = marks.keys().copied().collect();
        files.sort_unstable_by_key(|name| name.to_lowercase());
        below(root, "", &files, &marks, depth, &mut rows);
    }
    rows
}

fn row(kind: Kind, path: PathBuf, name: String, depth: usize, found: Vec<usize>) -> Row {
    Row { kind, top: path.clone(), path, name, depth, ignored: false, found }
}

fn below(root: &Path, folder: &str, files: &[&str], marks: &HashMap<&str, &[usize]>, depth: usize, rows: &mut Vec<Row>) {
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
        rows.push(row(Kind::Folder { open: true }, root.join(&whole), name.to_owned(), depth, found));
        below(root, &format!("{whole}/"), &files, marks, depth + 1, rows);
    }
    for file in own {
        let found = hits(folder.len(), file.len(), file);
        rows.push(row(Kind::File { nested: None }, root.join(file), file[folder.len()..].to_owned(), depth, found));
    }
}
