use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// A note, and everything that a link can call it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Named {
    pub id: String,
    /// With `/` between the parts; empty for the top.
    pub folder: String,
    pub title: String,
    /// The other names that its properties give it.
    pub others: Vec<String>,
    /// The paths that it had before, the newest last. A link that could not be changed still finds it by them.
    pub former: Vec<String>,
}

impl Named {
    /// `folder/title`
    pub fn path(&self) -> String {
        if self.folder.is_empty() { self.title.clone() } else { format!("{}/{}", self.folder, self.title) }
    }
}

/// How a link found its note.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found {
    ByTitle,
    ByOtherName,
    /// By a name that the note does not have any more.
    ByFormerName,
}

/// The notes of a workspace by their names.
#[derive(Clone, Debug, Default)]
pub struct Names {
    notes: Vec<Named>,
    by_id: HashMap<String, usize>,
    titles: HashMap<String, Vec<usize>>,
    others: HashMap<String, Vec<usize>>,
    /// With the whole former path.
    former: HashMap<String, Vec<(String, usize)>>,
}

/// What all links to a note with this path have in common: the title in small letters. An index of links needs only this.
pub fn title_key(path: &str) -> String {
    last(path.trim()).to_lowercase()
}

fn last(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Whether `path` ends with the whole parts of `end`; both in small letters.
fn ends_with(path: &str, end: &str) -> bool {
    path.strip_suffix(end).is_some_and(|rest| rest.is_empty() || rest.ends_with('/'))
}

impl Names {
    pub fn new(notes: Vec<Named>) -> Self {
        let mut names = Self::default();
        for (index, note) in notes.iter().enumerate() {
            names.by_id.insert(note.id.clone(), index);
            names.titles.entry(note.title.to_lowercase()).or_default().push(index);
            for other in &note.others {
                names.others.entry(other.trim().to_lowercase()).or_default().push(index);
            }
            for path in &note.former {
                names.former.entry(title_key(path)).or_default().push((path.to_lowercase(), index));
            }
        }
        names.notes = notes;
        names
    }

    pub fn all(&self) -> &[Named] {
        &self.notes
    }

    pub fn get(&self, id: &str) -> Option<&Named> {
        self.by_id.get(id).map(|index| &self.notes[*index])
    }

    /// The same notes with other paths, each an id, a folder and a title. The path that a note had is a former one then.
    pub fn renamed(&self, new: &[(&str, &str, &str)]) -> Self {
        let mut notes = self.notes.clone();
        for (id, folder, title) in new {
            if let Some(index) = self.by_id.get(*id) {
                let note = &mut notes[*index];
                note.former.push(note.path());
                (note.folder, note.title) = ((*folder).to_owned(), (*title).to_owned());
            }
        }
        Self::new(notes)
    }

    /// The note that `path` means in a link of the note `from`. An empty path is that note itself. Of several with the
    /// title the one in the same folder comes first, then the one nearest to the top.
    pub fn find(&self, path: &str, from: &str) -> Option<(&Named, Found)> {
        let path = path.trim().to_lowercase();
        if path.is_empty() {
            return Some((self.get(from)?, Found::ByTitle));
        }
        let folder = self.get(from).map(|note| note.folder.to_lowercase()).unwrap_or_default();
        let whole = match path.strip_prefix('/') {
            Some(whole) => Some(whole.to_owned()),
            None if path.starts_with("./") || path.starts_with("../") => Some(joined(&folder, &path)?),
            None => None,
        };
        let wanted = whole.as_deref().unwrap_or(&path);
        let fits = |own: &str| if whole.is_some() { own == wanted } else { ends_with(own, wanted) };
        let best = |found: &[usize], any: bool| {
            let found = found.iter().map(|index| &self.notes[*index]);
            let found = found.map(|note| (note, note.path().to_lowercase(), note.folder.to_lowercase()));
            let found = found.filter(|(_, own, _)| any || fits(own));
            let found = found.min_by_key(|(note, own, its)| {
                let exact = wanted.contains('/') && own == wanted;
                (!exact, *its != folder, own.matches('/').count(), own.clone(), note.id.clone())
            });
            found.map(|(note, ..)| note)
        };
        let titled = self.titles.get(last(wanted)).and_then(|found| best(found, false));
        if let Some(note) = titled {
            return Some((note, Found::ByTitle));
        }
        if let Some(note) = self.others.get(&path).and_then(|found| best(found, true)) {
            return Some((note, Found::ByOtherName));
        }
        let former = self.former.get(last(wanted))?.iter().rev().find(|(own, _)| fits(own))?;
        Some((&self.notes[former.1], Found::ByFormerName))
    }

    fn means(&self, path: &str, from: &str, id: &str) -> bool {
        self.find(path, from).is_some_and(|(note, found)| note.id == id && found == Found::ByTitle)
    }

    /// The shortest path that means the note `id` in the note `from`.
    pub fn shortest(&self, id: &str, from: &str) -> Option<String> {
        let whole = self.get(id)?.path();
        let starts = whole.rmatch_indices('/').map(|(at, _)| at + 1).chain([0]);
        let short = starts.map(|start| &whole[start..]).find(|path| self.means(path, from, id));
        Some(short.map_or_else(|| format!("/{whole}"), str::to_owned))
    }

    /// The path from the folder of `from`, with `../` for each folder up.
    pub fn relative(&self, id: &str, from: &str) -> Option<String> {
        let (to, from_note) = (self.get(id)?.path(), self.get(from)?);
        let base: Vec<&str> = from_note.folder.split('/').filter(|part| !part.is_empty()).collect();
        let parts: Vec<&str> = to.split('/').collect();
        let beside = base.iter().zip(&parts[..parts.len() - 1]);
        let same = beside.take_while(|(a, b)| a.to_lowercase() == b.to_lowercase()).count();
        let path = format!("{}{}", "../".repeat(base.len() - same), parts[same..].join("/"));
        // Without dots in front a path is also found by its end alone, and that may be another note.
        Some(if self.means(&path, from, id) { path } else { format!("./{path}") })
    }
}

/// A path with `./` and `../` from a folder on. `None`: it leaves the workspace.
fn joined(folder: &str, path: &str) -> Option<String> {
    let mut parts: Vec<&str> = folder.split('/').filter(|part| !part.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "." | "" => {}
            ".." => drop(parts.pop()?),
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}
