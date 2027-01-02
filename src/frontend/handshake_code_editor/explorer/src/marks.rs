//! What stands beside a name: changes that Git knows, problems, and text that is not saved.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use handshake_app_state_problems::{File, Weight};
use handshake_source_control::{same_file_key, Changes, Group};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Mark {
    /// The letter of Git, as in the list of changes; none for a folder.
    pub letter: Option<&'static str>,
    /// The state for Git in words: "changed", "new", "in conflict"; for a folder "contains changes".
    pub git: Option<&'static str>,
    /// The heaviest problem, and how many errors and warnings there are. A folder counts what is in it.
    pub problem: Option<Weight>,
    pub problems: usize,
    pub is_open: bool,
    pub unsaved: bool,
}

/// Make new ones when one of the lists changed, not for every drawing.
#[derive(Debug, Default)]
pub struct Marks(HashMap<String, Mark>);

impl Marks {
    /// `open`: the files in tabs, and whether their text is unsaved.
    pub fn new(changes: &[&Changes], problems: &[File], open: &[(PathBuf, bool)]) -> Self {
        let mut marks: HashMap<String, Mark> = HashMap::new();
        for changes in changes {
            let root = same_file_key(&changes.root);
            for path in changes.rows.iter().map(|row| row.path.as_str()) {
                let Some(row) = changes.mark(path) else { continue };
                let key = same_file_key(&changes.file(path));
                let mark = marks.entry(key.clone()).or_default();
                (mark.letter, mark.git) = (Some(row.letter()), Some(row.word()));
                for folder in above(&key).take_while(|folder| folder.len() >= root.len()) {
                    let mark = marks.entry(folder.to_owned()).or_default();
                    if row.group == Group::Merge {
                        mark.git = Some("contains conflicts");
                    } else {
                        mark.git.get_or_insert("contains changes");
                    }
                }
            }
        }
        for file in problems {
            let counted = || file.problems.iter().map(|problem| problem.weight).filter(|weight| *weight <= Weight::Warning);
            let Some(worst) = counted().min() else { continue };
            let key = same_file_key(Path::new(&file.path));
            for place in std::iter::once(key.as_str()).chain(above(&key)) {
                let mark = marks.entry(place.to_owned()).or_default();
                mark.problem = Some(mark.problem.map_or(worst, |known| known.min(worst)));
                mark.problems += counted().count();
            }
        }
        for (path, unsaved) in open {
            let mark = marks.entry(same_file_key(path)).or_default();
            (mark.is_open, mark.unsaved) = (true, *unsaved);
        }
        Self(marks)
    }

    pub fn of(&self, path: &Path) -> Option<&Mark> {
        self.0.get(&same_file_key(path))
    }
}

fn above(key: &str) -> impl Iterator<Item = &str> {
    key.rmatch_indices('/').map(|(at, _)| &key[..at])
}
