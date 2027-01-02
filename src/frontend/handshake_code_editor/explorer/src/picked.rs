//! Which rows are selected.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::{Kind, Row};

/// The keys that are down with a click or an arrow.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Keys {
    pub ctrl: bool,
    pub shift: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Picked {
    pub paths: BTreeSet<PathBuf>,
    /// The row with the keyboard.
    pub focus: Option<PathBuf>,
    /// Where a selection with Shift starts.
    anchor: Option<PathBuf>,
}

impl Picked {
    pub fn only(&mut self, path: PathBuf) {
        self.paths = BTreeSet::from([path.clone()]);
        self.focus = Some(path.clone());
        self.anchor = Some(path);
    }

    pub fn pick(&mut self, path: &Path, keys: Keys, rows: &[Row]) {
        if keys.shift {
            let place = |path: &Path| rows.iter().position(|row| row.kind != Kind::Note && row.path == path);
            let Some(to) = place(path) else { return };
            let from = self.anchor.as_deref().and_then(place).unwrap_or(to);
            if !keys.ctrl {
                self.paths.clear();
            }
            let picked = rows[from.min(to)..=from.max(to)].iter().filter(|row| row.kind != Kind::Note);
            self.paths.extend(picked.map(|row| row.path.clone()));
            self.anchor = Some(rows[from].path.clone());
            self.focus = Some(path.to_owned());
        } else if keys.ctrl {
            if !self.paths.remove(path) {
                self.paths.insert(path.to_owned());
            }
            self.focus = Some(path.to_owned());
            self.anchor = Some(path.to_owned());
        } else {
            self.only(path.to_owned());
        }
    }

    pub fn all(&mut self, rows: &[Row]) {
        self.paths = rows.iter().filter(|row| row.kind != Kind::Note).map(|row| row.path.clone()).collect();
    }

    /// What a command on the row `at` is about: the whole selection when the row is in it, else only the row. What lies
    /// in a selected folder goes with that folder.
    pub fn meant(&self, at: Option<&Path>) -> Vec<PathBuf> {
        let paths = match at {
            Some(at) if !self.paths.contains(at) => return vec![at.to_owned()],
            _ => &self.paths,
        };
        let covered = |path: &PathBuf| path.ancestors().skip(1).any(|above| paths.contains(above));
        paths.iter().filter(|path| !covered(path)).cloned().collect()
    }

    /// Paths that are gone are selected no more; those that moved stay selected.
    pub fn follow(&mut self, moved: &[(PathBuf, Option<PathBuf>)]) {
        let new = |path: &PathBuf| match moved.iter().find(|(from, _)| path.starts_with(from)) {
            None => Some(path.clone()),
            Some((from, to)) => to.as_ref().map(|to| match path.strip_prefix(from) {
                Ok(rest) if !rest.as_os_str().is_empty() => to.join(rest),
                _ => to.clone(),
            }),
        };
        self.paths = self.paths.iter().filter_map(new).collect();
        self.focus = self.focus.as_ref().and_then(new);
        self.anchor = self.anchor.as_ref().and_then(new);
    }
}
