//! Selected rows of the list of changes.

use std::collections::HashSet;

use crate::{Group, Row};

type Key = (Group, String);

fn key(row: &Row) -> Key {
    (row.group, row.path.clone())
}

#[derive(Debug, Default)]
pub struct Selection {
    chosen: HashSet<Key>,
    /// Where a range starts.
    anchor: Option<Key>,
}

impl Selection {
    /// `shown` are the rows in the order of the screen. `add` is Ctrl, `range` is Shift.
    pub fn click(&mut self, row: &Row, shown: &[&Row], add: bool, range: bool) {
        let clicked = key(row);
        let place = |wanted: &Key| shown.iter().position(|row| row.group == wanted.0 && row.path == wanted.1);
        if range {
            if let (Some(from), Some(to)) = (self.anchor.as_ref().and_then(place), place(&clicked)) {
                if !add {
                    self.chosen.clear();
                }
                self.chosen.extend(shown[from.min(to)..=from.max(to)].iter().map(|row| key(row)));
                return;
            }
        }
        if add {
            if !self.chosen.remove(&clicked) {
                self.chosen.insert(clicked.clone());
            }
        } else {
            self.chosen = HashSet::from([clicked.clone()]);
        }
        self.anchor = Some(clicked);
    }

    pub fn contains(&self, row: &Row) -> bool {
        self.chosen.contains(&key(row))
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// The rows for an action that was started on `row`: the whole selection when it is part of it, else only
    /// itself. Only rows of the same group, because staged and unstaged files have other actions.
    pub fn rows_for<'a>(&self, row: &'a Row, all: &'a [Row]) -> Vec<&'a Row> {
        if !self.contains(row) {
            return vec![row];
        }
        all.iter().filter(|other| other.group == row.group && self.contains(other)).collect()
    }

    /// After the list was read again, forget what is no longer in it.
    pub(crate) fn keep(&mut self, rows: &[Row]) {
        let present: HashSet<Key> = rows.iter().map(key).collect();
        self.chosen.retain(|key| present.contains(key));
        self.anchor.take_if(|key| !present.contains(key));
    }
}
