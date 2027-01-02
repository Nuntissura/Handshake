//! What a person can choose about searching, as plain data.

use std::cmp::Ordering;
use std::path::Path;
use std::time::Duration;

use crate::search::{FileFound, MAX_PLACES};

/// Which files the walk through a folder finds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Walk {
    /// What the `.gitignore` and `.ignore` files in the folder name is left out.
    pub ignore_files: bool,
    /// Those in the folders above count too.
    pub ignore_files_above: bool,
    /// The list that Git has for all folders of the person counts too.
    pub global_ignore_file: bool,
    /// Folders that are links are entered. Files that are links are never searched.
    pub linked_folders: bool,
    /// 0: as many as fit this computer.
    pub threads: usize,
}

impl Default for Walk {
    fn default() -> Self {
        Self { ignore_files: true, ignore_files_above: false, global_ignore_file: false, linked_folders: false, threads: 0 }
    }
}

/// The order of the files with a match.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Order {
    /// By folder and name.
    #[default]
    Path,
    /// By name, whatever the folder.
    Name,
    /// By the ending of the name.
    Ending,
    /// The file that was changed last comes first.
    Changed,
    MostFirst,
    FewestFirst,
}

impl Order {
    /// Files that are equal in this order stay in the order of their paths.
    pub fn compare(self, one: &FileFound, other: &FileFound) -> Ordering {
        let name = |file: &FileFound| file.path.file_name().map(|name| name.to_string_lossy().to_lowercase());
        let ending = |file: &FileFound| Path::new(&file.name).extension().map(|ending| ending.to_string_lossy().to_lowercase());
        match self {
            Self::Path => Ordering::Equal,
            Self::Name => name(one).cmp(&name(other)),
            Self::Ending => ending(one).cmp(&ending(other)),
            Self::Changed => other.changed.cmp(&one.changed),
            Self::MostFirst => other.places.len().cmp(&one.places.len()),
            Self::FewestFirst => one.places.len().cmp(&other.places.len()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choices {
    pub walk: Walk,
    /// The search ends after this many places.
    pub most: usize,
    /// A capital in the searched text makes capitals count.
    pub smart_case: bool,
    pub order: Order,
    /// The search begins this long after the last typed letter. `None`: only when it is asked for.
    pub on_type: Option<Duration>,
    /// The number of its line stands before each place.
    pub line_numbers: bool,
    /// The lines around each place, when the results go to a tab.
    pub context: usize,
    /// The quick search opens with what was typed the last time.
    pub keeps_quick: bool,
}

impl Default for Choices {
    fn default() -> Self {
        Self {
            walk: Walk::default(),
            most: MAX_PLACES,
            smart_case: false,
            order: Order::default(),
            on_type: Some(Duration::from_millis(300)),
            line_numbers: true,
            context: 2,
            keeps_quick: true,
        }
    }
}
