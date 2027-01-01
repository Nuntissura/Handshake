//! The commit message that is being typed.

use std::{collections::BTreeMap, path::Path};

use serde::{Deserialize, Serialize};

use crate::same_file_key;

/// Typed messages that are not used yet, for each repository. The screen writes them to disk as they are, so that
/// none is lost when the app closes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Drafts(BTreeMap<String, String>);

impl Drafts {
    pub fn get(&self, root: &Path) -> &str {
        self.0.get(&same_file_key(root)).map_or("", String::as_str)
    }

    pub fn set(&mut self, root: &Path, text: &str) {
        let key = same_file_key(root);
        if text.is_empty() {
            self.0.remove(&key);
        } else {
            self.0.insert(key, text.to_owned());
        }
    }
}

/// What the message field can say about its text.
pub struct Message<'a>(pub &'a str);

impl Message<'_> {
    /// Longer first lines are cut off in lists of commits.
    pub const FIRST_LINE: usize = 72;

    pub fn is_empty(&self) -> bool {
        self.0.trim().is_empty()
    }

    /// Letters by which the first line is too long; 0 when it fits.
    pub fn too_long(&self) -> usize {
        self.0.lines().next().unwrap_or_default().chars().count().saturating_sub(Self::FIRST_LINE)
    }

    /// The second line should be empty, or Git joins it to the first.
    pub fn needs_empty_line(&self) -> bool {
        self.0.lines().nth(1).is_some_and(|line| !line.trim().is_empty())
    }
}

/// Going through earlier messages with the arrow keys. What was typed comes back at the end.
#[derive(Debug, Default)]
pub struct Recall {
    earlier: Vec<String>,
    /// How far back, and the text that was typed before.
    at: Option<(usize, String)>,
}

impl Recall {
    /// `earlier` is the answer to `Read::Messages`, newest first.
    pub fn set(&mut self, earlier: Vec<String>) {
        *self = Self { earlier, at: None };
    }

    pub fn older(&mut self, typed: &str) -> Option<&str> {
        let next = self.at.as_ref().map_or(0, |(at, _)| at + 1);
        let text = self.earlier.get(next)?;
        match &mut self.at {
            Some((at, _)) => *at = next,
            None => self.at = Some((0, typed.to_owned())),
        }
        Some(text)
    }

    pub fn newer(&mut self) -> Option<String> {
        match self.at.take()? {
            (0, typed) => Some(typed),
            (at, typed) => {
                self.at = Some((at - 1, typed));
                self.earlier.get(at - 1).cloned()
            }
        }
    }
}
