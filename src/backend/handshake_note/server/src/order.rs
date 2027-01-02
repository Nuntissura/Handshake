//! Where notes and folders are, and what an action changes in that.

use std::collections::BTreeMap;

use handshake_note_interface::{Left, NoteError};
use handshake_note_links::{Named, Names};
use serde::{Deserialize, Serialize};

use crate::house::House;
use crate::store::{unavailable, Head};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Place {
    pub folder: String,
    pub title: String,
    pub deleted_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Placed {
    pub note: String,
    /// Nothing for a note that the action made.
    pub from: Option<Place>,
    pub to: Place,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Order {
    pub places: Vec<Placed>,
    pub folders_new: Vec<String>,
    pub folders_gone: Vec<String>,
    /// They were there, and stay when their last note leaves.
    pub folders_kept: Vec<String>,
}

pub(crate) fn place(head: &Head) -> Place {
    Place { folder: head.folder.clone(), title: head.title.clone(), deleted_at: head.deleted_at }
}

pub(crate) fn joined(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        name.to_owned()
    } else {
        format!("{folder}/{name}")
    }
}

/// The folder above, and the last part.
pub(crate) fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// The rest of `path` when it is `folder` or lies in it. Large and small letters are the same.
pub(crate) fn below<'p>(path: &'p str, folder: &str) -> Option<&'p str> {
    let mut rest = path;
    for part in folder.split('/') {
        let (first, more) = rest.split_once('/').unwrap_or((rest, ""));
        if first.to_lowercase() != part.to_lowercase() {
            return None;
        }
        rest = more;
    }
    Some(rest)
}

/// Why a title cannot be one; a note has to fit in a file and in a link.
pub(crate) fn wrong_title(title: &str) -> Option<&'static str> {
    if title.trim() != title || title.is_empty() || title.ends_with('.') {
        return Some("A title cannot be empty, begin or end with a blank, or end with a dot.");
    }
    let wrong = |letter: char| letter.is_control() || "\\/:*?\"<>|#^[]".contains(letter);
    title.chars().any(wrong).then_some("A title cannot have one of these: \\ / : * ? \" < > | # ^ [ ]")
}

/// Empty is the top.
pub(crate) fn check_folder(path: &str) -> Result<(), NoteError> {
    let wrong = path.split('/').filter(|_| !path.is_empty()).find_map(wrong_title);
    wrong.map_or(Ok(()), |why| Err(unavailable(why)))
}

pub(crate) fn left(name: impl Into<String>, reason: impl Into<String>) -> Left {
    Left { name: name.into(), reason: reason.into() }
}

/// What is where, without what is deleted.
#[derive(Clone)]
pub(crate) struct Shelf {
    pub heads: Vec<Head>,
    /// By path in small letters.
    pub folders: BTreeMap<String, String>,
}

impl Shelf {
    pub async fn read(house: &House, workspace: &str) -> Result<Self, NoteError> {
        let heads = house.store.all(workspace).await?;
        let mut shelf = Shelf { folders: BTreeMap::new(), heads };
        for path in house.store.kept_folders(workspace).await? {
            shelf.add_folder(&path);
        }
        for folder in shelf.heads.iter().map(|head| head.folder.clone()).collect::<Vec<_>>() {
            shelf.add_folder(&folder);
        }
        Ok(shelf)
    }

    /// With the folders above it.
    pub fn add_folder(&mut self, path: &str) {
        let ends = path.match_indices('/').map(|(at, _)| at).chain([path.len()]);
        for end in ends.filter(|end| *end > 0) {
            self.folders.entry(path[..end].to_lowercase()).or_insert_with(|| path[..end].to_owned());
        }
    }

    pub fn has_folder(&self, path: &str) -> bool {
        self.folders.contains_key(&path.to_lowercase())
    }

    pub fn has_note(&self, folder: &str, title: &str) -> bool {
        let (folder, title) = (folder.to_lowercase(), title.to_lowercase());
        self.heads.iter().any(|head| head.title.to_lowercase() == title && head.folder.to_lowercase() == folder)
    }

    pub fn head(&self, note: &str) -> Option<&Head> {
        self.heads.iter().find(|head| head.note == note)
    }

    /// The folder itself and those in it.
    pub fn folders_in(&self, folder: &str) -> Vec<String> {
        self.folders.values().filter(|path| below(path, folder).is_some()).cloned().collect()
    }

    pub fn notes_in(&self, folder: &str) -> Vec<Head> {
        self.heads.iter().filter(|head| below(&head.folder, folder).is_some()).cloned().collect()
    }

    /// A title that the folder does not have yet.
    pub fn free_title(&self, folder: &str, title: &str) -> String {
        free(title, |title| self.has_note(folder, title))
    }

    pub fn free_folder(&self, above: &str, name: &str) -> String {
        joined(above, &free(name, |name| self.has_folder(&joined(above, name))))
    }

    /// Moves, makes or takes away a note here too, so that the next one finds its name taken or free.
    pub fn put(&mut self, placed: &Placed, workspace: &str) {
        let old = self.head(&placed.note).map(|head| (joined(&head.folder, &head.title), head.former.clone()));
        let (path, mut former) = old.unwrap_or_default();
        if !path.is_empty() && path != joined(&placed.to.folder, &placed.to.title) {
            former.push(path);
        }
        self.heads.retain(|head| head.note != placed.note);
        if placed.to.deleted_at.is_none() {
            self.add_folder(&placed.to.folder);
            self.heads.push(Head {
                note: placed.note.clone(),
                workspace: workspace.to_owned(),
                folder: placed.to.folder.clone(),
                title: placed.to.title.clone(),
                number: 0,
                hash: String::new(),
                deleted_at: None,
                former,
            });
        }
    }

    pub fn has_title(&self, title: &str) -> bool {
        let title = title.to_lowercase();
        self.heads.iter().any(|head| head.title.to_lowercase() == title)
    }

    pub fn names(&self) -> Names {
        let named = |head: &Head| Named {
            id: head.note.clone(),
            folder: head.folder.clone(),
            title: head.title.clone(),
            others: Vec::new(),
            former: head.former.clone(),
        };
        Names::new(self.heads.iter().map(named).collect())
    }
}

fn free(name: &str, taken: impl Fn(&str) -> bool) -> String {
    let mut out = name.to_owned();
    let mut number = 0;
    while taken(&out) {
        number += 1;
        out = format!("{name} {number}");
    }
    out
}
