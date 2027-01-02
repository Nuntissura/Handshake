//! The notes of a workspace in the file tree, which shows them beside the folders on disk. A note is the file
//! `folder/title.md` below [`ROOT`]; nothing of it is on the disk.

mod media;
mod order;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use handshake_code_editor_explorer::{Back, Done, Entry, Place, Work};
use handshake_note_media::Media;
use handshake_note_interface::{Acted, AllNotes, Arrange, NoteError, NoteId, NoteInfo};

pub use media::{MediaPlace, Using};
pub use order::Order;

/// The kind of a note for the rest of the app.
pub const KIND: &str = "note";
/// Begins the paths of the notes. No file on Windows can have such a name.
pub const ROOT: &str = "notes:";

/// Where files go that are dropped on a folder of notes, and how a note names one.
#[derive(Clone)]
pub struct Files {
    pub media: Media,
    pub naming: fn(&str) -> String,
}

/// A clone is the same place.
#[derive(Clone)]
pub struct NotePlace(Arc<Shared>);

struct Shared {
    notes: Arc<dyn AllNotes>,
    /// Stands first, also while there is nothing in it, and keeps its place and name.
    first: &'static str,
    files: Option<Files>,
    shown: Mutex<Shown>,
}

#[derive(Default)]
struct Shown {
    order: Order,
    /// The notes in each folder, in order. Every folder has an entry, also without notes; its name as written is beside
    /// them. The key is in small letters.
    folders: BTreeMap<String, (String, Vec<NoteInfo>)>,
    paths: HashMap<String, PathBuf>,
    /// The revision at the backend that this is of.
    read: Option<u64>,
    /// Goes up when the tree would look different.
    revision: u64,
}

impl NotePlace {
    /// `notes` are those of the open workspace, for one sign-in. `first` is the folder of the quick notes.
    /// Without `files` nothing can be dropped here from the disk.
    pub fn new(notes: Arc<dyn AllNotes>, order: Order, first: &'static str, files: Option<Files>) -> Self {
        let shown = Mutex::new(Shown { order, ..Shown::default() });
        NotePlace(Arc::new(Shared { notes, first, files, shown }))
    }

    pub fn root() -> PathBuf {
        PathBuf::from(ROOT)
    }

    /// The folder of a path in the tree, as the notes name it: that of a note, or the folder itself.
    pub fn folder_at(&self, path: &Path) -> String {
        match self.record(path) {
            Some(_) => inside(path.parent().unwrap_or(path)),
            None => inside(path),
        }
    }

    pub fn set_order(&self, order: Order) {
        let mut shown = self.shown();
        if shown.order != order {
            shown.order = order;
            shown.folders.values_mut().for_each(|(_, notes)| order.sort(notes));
            shown.revision += 1;
        }
    }

    /// Notes and folders without those that lie in another one of the folders.
    pub fn split(&self, paths: &[PathBuf]) -> (Vec<NoteId>, Vec<String>) {
        let (mut notes, mut folders) = (Vec::new(), Vec::new());
        for path in paths {
            match self.record(path) {
                Some((_, id)) => notes.push(NoteId(id)),
                None => folders.push(inside(path)),
            }
        }
        (notes, folders)
    }

    fn shown(&self) -> MutexGuard<'_, Shown> {
        self.0.shown.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes over what the backend has now. Without an answer everything stays as it was.
    fn read(&self) -> Result<(), NoteError> {
        let notes = &self.0.notes;
        // Asked first: what changes meanwhile is read the next time.
        let revision = notes.revision()?;
        if self.shown().read == Some(revision) {
            return Ok(());
        }
        let (infos, folders) = (notes.list()?, notes.folders()?);
        let mut now: BTreeMap<String, (String, Vec<NoteInfo>)> = BTreeMap::new();
        now.insert(String::new(), (String::new(), Vec::new()));
        now.insert(self.0.first.to_lowercase(), (self.0.first.to_owned(), Vec::new()));
        for folder in folders {
            now.insert(folder.to_lowercase(), (folder, Vec::new()));
        }
        let mut paths = HashMap::new();
        for info in infos {
            let (folder, inside) = now.entry(info.folder.to_lowercase()).or_insert_with(|| (info.folder.clone(), Vec::new()));
            paths.insert(info.id.0.clone(), path_in(folder).join(format!("{}.md", info.title)));
            inside.push(info);
        }
        let mut shown = self.shown();
        let order = shown.order;
        now.values_mut().for_each(|(_, notes)| order.sort(notes));
        let looks_the_same = shown.paths == paths
            && now.len() == shown.folders.len()
            && now.iter().zip(&shown.folders).all(|((key, (name, notes)), (own, (old_name, old)))| {
                key == own && name == old_name && notes.iter().map(|note| &note.id).eq(old.iter().map(|note| &note.id))
            });
        shown.revision += u64::from(!looks_the_same);
        (shown.folders, shown.paths, shown.read) = (now, paths, Some(revision));
        Ok(())
    }

    fn arrange(&self, what: &Arrange) -> Result<Acted, String> {
        let acted = self.0.notes.arrange(what).map_err(why)?;
        self.read().map_err(why)?;
        Ok(acted)
    }

    fn folder_is_there(&self, folder: &str) -> bool {
        self.shown().folders.contains_key(&folder.to_lowercase())
    }

    /// Where the notes of an action are now.
    fn moved(&self, from: Vec<PathBuf>, ids: &HashMap<PathBuf, String>, into: Option<&str>, done: &mut Done) {
        for path in from {
            let now = match ids.get(&path) {
                Some(id) => self.path_of(KIND, id),
                None if self.folder_is_there(&inside(&path)) => Some(path.clone()),
                None => into.map(|into| path_in(into).join(path.file_name().unwrap_or_default())),
            };
            if now.as_ref() != Some(&path) {
                done.moved.push((path, now));
            }
        }
    }

    /// Makes a note in the folder of each file: of a Markdown file the note has the text, of another file it shows the one
    /// that was copied into Notes Media. Taking it back takes the notes away, and the files stay there.
    fn take_files(&self, from: &[PathBuf], into: &str, done: &mut Done) {
        let Some(files) = &self.0.files else {
            return done.failed.push("Files cannot be copied to the notes now.".to_owned());
        };
        let mut actions = Vec::new();
        for file in from {
            match self.take_file(files, file, into) {
                Ok(acted) => {
                    done.made.extend(acted.made.iter().filter_map(|id| self.path_of(KIND, &id.0)));
                    done.failed.extend(acted.left.into_iter().map(|left| format!("{}: {}", left.name, left.reason)));
                    actions.push(acted.action);
                }
                Err(why) => done.failed.push(why),
            }
        }
        actions.retain(|action| !action.is_empty());
        if !actions.is_empty() {
            done.undo.push(Back::InPlace { root: Self::root(), action: actions.join("\n") });
        }
    }

    fn take_file(&self, files: &Files, file: &Path, into: &str) -> Result<Acted, String> {
        let name = file.file_name().and_then(|name| name.to_str()).ok_or("The name of this file cannot be used.")?;
        if file.is_dir() {
            return Err(format!("“{name}” is a folder. Drop the files in it."));
        }
        let is_note = file.extension().is_some_and(|ending| ending.eq_ignore_ascii_case("md"));
        let text = if is_note {
            std::fs::read_to_string(file).map_err(|error| format!("“{name}” cannot be read as text: {error}"))?
        } else {
            (files.naming)(&files.media.take_in(file)?)
        };
        let stem = file.file_stem().and_then(|stem| stem.to_str()).unwrap_or(name);
        let title = stem.replace(['#', '^', '[', ']', '|'], "-").trim().trim_end_matches('.').trim_end().to_owned();
        self.arrange(&Arrange::New { folder: into.to_owned(), title, text })
    }

    fn is_first(&self, path: &Path) -> bool {
        inside(path).to_lowercase() == self.0.first.to_lowercase()
    }

    fn done(&self, work: Work) -> Result<Done, String> {
        let mut done = Done::default();
        let leaves = match &work {
            Work::Rename { path, .. } => self.is_first(path),
            Work::Move { from, .. } => from.iter().any(|path| self.is_first(path)),
            _ => false,
        };
        if leaves {
            return Err(format!("The folder “{}” keeps its name and its place.", self.0.first));
        }
        let acted = match work {
            Work::NewFile { dir, name } => {
                let title = name.strip_suffix(".md").unwrap_or(&name).to_owned();
                let acted = self.arrange(&Arrange::New { folder: inside(&dir), title, text: String::new() })?;
                done.to_open = acted.made.first().and_then(|id| self.path_of(KIND, &id.0));
                done.made.extend(done.to_open.clone());
                acted
            }
            Work::NewFolder { dir, name } => {
                let path = dir.join(name);
                let acted = self.arrange(&Arrange::NewFolder { folder: inside(&path) })?;
                done.made.push(path);
                acted
            }
            Work::Rename { path, name } => {
                let id = self.record(&path).map(|(_, id)| id);
                let acted = match &id {
                    Some(id) => {
                        let title = name.strip_suffix(".md").unwrap_or(&name);
                        let acted = self.0.notes.rename(&NoteId(id.clone()), title).map_err(why)?;
                        self.read().map_err(why)?;
                        acted
                    }
                    None => self.arrange(&Arrange::RenameFolder { folder: inside(&path), name: name.clone() })?,
                };
                let now = match &id {
                    Some(id) => self.path_of(KIND, id),
                    None => Some(path.with_file_name(name)),
                };
                done.moved.push((path, now));
                acted
            }
            Work::Copy { from, into } if from.iter().any(|path| !path.starts_with(ROOT)) => {
                self.take_files(&from, &inside(&into), &mut done);
                return Ok(done);
            }
            Work::Copy { from, into } => {
                let (notes, folders) = self.split(&from);
                let acted = self.arrange(&Arrange::Copy { notes, folders, into: inside(&into) })?;
                done.made.extend(acted.made.iter().filter_map(|id| self.path_of(KIND, &id.0)));
                acted
            }
            Work::Move { from, into } => {
                let (ids, into) = (self.ids(&from), inside(&into));
                let (notes, folders) = self.split(&from);
                let acted = self.arrange(&Arrange::Move { notes, folders, into: into.clone() })?;
                self.moved(from, &ids, Some(&into), &mut done);
                acted
            }
            Work::Delete { paths } => {
                let ids = self.ids(&paths);
                let (notes, folders) = self.split(&paths);
                let acted = self.arrange(&Arrange::Delete { notes, folders })?;
                self.moved(paths, &ids, None, &mut done);
                acted
            }
        };
        // Without an action nothing was changed.
        if !acted.action.is_empty() {
            done.undo.push(Back::InPlace { root: Self::root(), action: acted.action });
        }
        done.failed.extend(acted.left.into_iter().map(|left| format!("{}: {}", left.name, left.reason)));
        Ok(done)
    }

    fn taken_back(&self, action: &str) -> Result<Done, String> {
        let before = self.shown().paths.clone();
        let mut done = Done::default();
        // The last one first.
        for action in action.lines().rev() {
            match self.0.notes.take_back(action) {
                Ok(acted) => done.failed.extend(acted.left.into_iter().map(|left| format!("{}: {}", left.name, left.reason))),
                Err(error) => done.failed.push(why(error)),
            }
        }
        self.read().map_err(why)?;
        let after = self.shown().paths.clone();
        done.made.extend(after.iter().filter(|(id, _)| !before.contains_key(*id)).map(|(_, path)| path.clone()));
        let moved = before.into_iter().map(|(id, path)| (path, after.get(&id).cloned()));
        done.moved.extend(moved.filter(|(from, to)| to.as_ref() != Some(from)));
        Ok(done)
    }

    fn ids(&self, paths: &[PathBuf]) -> HashMap<PathBuf, String> {
        paths.iter().filter_map(|path| Some((path.clone(), self.record(path)?.1))).collect()
    }
}

fn why(error: NoteError) -> String {
    match error {
        NoteError::Unavailable(why) => why,
        NoteError::NotFound => "It is not there any more.".to_owned(),
        NoteError::NotAllowed => "You may not change this.".to_owned(),
    }
}

fn path_in(folder: &str) -> PathBuf {
    folder.split('/').filter(|part| !part.is_empty()).fold(NotePlace::root(), |path, part| path.join(part))
}

/// The path of a folder as the notes name it.
fn inside(path: &Path) -> String {
    path.strip_prefix(ROOT).unwrap_or(path).to_string_lossy().replace('\\', "/")
}

impl Place for NotePlace {
    fn name(&self) -> String {
        "Notes".to_owned()
    }

    fn new_file(&self) -> &'static str {
        "New note.md"
    }

    fn list(&self, dir: &Path) -> Result<Vec<Entry>, String> {
        self.read().map_err(why)?;
        let shown = self.shown();
        let folder = inside(dir).to_lowercase();
        let (_, notes) = shown.folders.get(&folder).ok_or("This folder is not there any more.")?;
        let below = shown.folders.iter().filter_map(|(key, (name, _))| {
            let (above, _) = key.rsplit_once('/').unwrap_or(("", key));
            (!key.is_empty() && above == folder).then(|| name.rsplit('/').next().unwrap_or(name).to_owned())
        });
        let mut names: Vec<String> = below.collect();
        names.sort_by(|a, b| order::compare(a, b));
        if folder.is_empty() {
            // The sort keeps the others in their order.
            names.sort_by_key(|name| name.to_lowercase() != self.0.first.to_lowercase());
        }
        let folders = names.into_iter().map(|name| Entry { name, is_dir: true });
        let notes = notes.iter().map(|note| Entry { name: format!("{}.md", note.title), is_dir: false });
        Ok(folders.chain(notes).collect())
    }

    fn names(&self) -> Result<Vec<PathBuf>, String> {
        self.read().map_err(why)?;
        Ok(self.shown().paths.values().cloned().collect())
    }

    fn work(&self, work: Work) -> Done {
        self.done(work).unwrap_or_else(|why| Done { failed: vec![why], ..Done::default() })
    }

    fn takes_files(&self) -> bool {
        self.0.files.is_some()
    }

    fn take_back(&self, action: &str) -> Done {
        self.taken_back(action).unwrap_or_else(|why| Done { failed: vec![why], ..Done::default() })
    }

    fn revision(&self) -> u64 {
        // Without an answer the tree stays as it is; opening a folder says what is wrong.
        let _ = self.read();
        self.shown().revision
    }

    fn record(&self, path: &Path) -> Option<(String, String)> {
        let title = path.file_name()?.to_str()?.strip_suffix(".md")?.to_lowercase();
        let shown = self.shown();
        let (_, notes) = shown.folders.get(&inside(path.parent()?).to_lowercase())?;
        let note = notes.iter().find(|note| note.title.to_lowercase() == title)?;
        Some((KIND.to_owned(), note.id.0.clone()))
    }

    fn path_of(&self, kind: &str, id: &str) -> Option<PathBuf> {
        self.shown().paths.get(id).filter(|_| kind == KIND).cloned()
    }
}
