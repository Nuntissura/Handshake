//! Notes Media in the file tree, beside the notes: the one folder with the pictures and other files of all notes.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use handshake_code_editor_explorer::{Back, Done, Entry, Place, Work};
use handshake_code_editor_files::{recycle, rename, restore};
use handshake_note_interface::AllNotes;
use handshake_note_links::{links, LinkedNotes, SpotKind, Spots};
use handshake_note_media::Media;
use handshake_note_parse::Derived;

use crate::{order, why};

/// Begins the paths of the files. No file on Windows can have such a name.
const ROOT: &str = "notes-media:";
/// So many notes are named before the rest is only counted.
const NAMED: usize = 6;
/// More than a workspace has.
const ALL: usize = 1 << 30;

/// How something is taken back.
enum Step {
    Restore { in_the_bin: Option<PathBuf>, path: PathBuf },
    Rename { path: PathBuf, name: String },
}

pub struct MediaPlace {
    media: Media,
    notes: Arc<dyn AllNotes>,
    links: Arc<dyn LinkedNotes>,
    /// By the action that the tree knows.
    back: Mutex<HashMap<String, Vec<Step>>>,
}

fn name_of(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

fn last(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path).trim()
}

/// Whether this passage of a note names the file.
fn names_it(passage: &str, file: &str) -> bool {
    let file = file.to_lowercase();
    // The path of a link has no `.md`.
    let without = file.strip_suffix(".md").unwrap_or(&file);
    let same = |path: &str| [file.as_str(), without].contains(&last(path).to_lowercase().as_str());
    links(passage, &Derived::full(passage)).iter().any(|link| !link.path.is_empty() && same(&link.path))
}

/// `“A”, “B” and 3 more`.
fn listed(mut names: Vec<String>) -> String {
    let more = names.len().saturating_sub(NAMED);
    names.truncate(NAMED);
    let mut names: Vec<_> = names.into_iter().map(|name| format!("“{name}”")).collect();
    if more > 0 {
        names.push(format!("{more} more"));
    }
    let last = names.pop().unwrap_or_default();
    if names.is_empty() { last } else { format!("{} and {last}", names.join(", ")) }
}

impl MediaPlace {
    /// `notes` and `links` are those of the open workspace: they say which notes use a file.
    pub fn new(media: Media, notes: Arc<dyn AllNotes>, links: Arc<dyn LinkedNotes>) -> Self {
        Self { media, notes, links, back: Mutex::default() }
    }

    pub fn root() -> PathBuf {
        PathBuf::from(ROOT)
    }

    fn back(&self) -> MutexGuard<'_, HashMap<String, Vec<Step>>> {
        self.back.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn folder(&self) -> Result<PathBuf, String> {
        self.media.folder().ok_or_else(|| "This computer has no folder for Notes Media.".to_owned())
    }

    fn file(&self, path: &Path) -> Result<PathBuf, String> {
        self.on_disk(path).ok_or_else(|| format!("{} is not in Notes Media any more.", name_of(path)))
    }

    /// The titles of the notes that show this file or link to it. It asks the backend.
    fn users(&self, file: &str) -> Result<Vec<String>, String> {
        let wanted = Spots { kind: SpotKind::Block, note: None, words: file.to_lowercase(), limit: ALL };
        let mut using: Vec<_> = self.links.spots(&wanted).map_err(why)?;
        using.retain(|spot| names_it(&spot.text, file));
        if using.is_empty() {
            return Ok(Vec::new());
        }
        let mut titles: Vec<String> = self.notes.list().map_err(why)?.into_iter()
            .filter(|note| using.iter().any(|spot| spot.note == note.id))
            .map(|note| note.title)
            .collect();
        titles.sort_by(|one, other| order::compare(one, other));
        Ok(titles)
    }

    fn names_there(&self) -> Result<Vec<String>, String> {
        let entries = match std::fs::read_dir(self.folder()?) {
            Ok(entries) => entries,
            // It is made with the first file.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(format!("Notes Media cannot be read: {error}")),
        };
        let files = entries.flatten().filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()));
        let mut names: Vec<String> = files.filter_map(|entry| entry.file_name().into_string().ok()).collect();
        names.sort_by(|one, other| order::compare(one, other));
        Ok(names)
    }

    /// Keeps how it is taken back.
    fn can_undo(&self, steps: Vec<Step>, done: &mut Done) {
        if steps.is_empty() {
            return;
        }
        let mut back = self.back();
        let action = (0..).map(|number: usize| number.to_string()).find(|number| !back.contains_key(number));
        let action = action.unwrap_or_default();
        back.insert(action.clone(), steps);
        done.undo.push(Back::InPlace { root: Self::root(), action });
    }

    fn rename(&self, path: PathBuf, name: &str, done: &mut Done) -> Result<(), String> {
        let (file, old) = (self.file(&path)?, name_of(&path));
        let using = self.users(&old)?;
        if !using.is_empty() {
            return Err(format!("“{old}” keeps its name while notes use it: {}.", listed(using)));
        }
        let now = rename(&file, name)?;
        done.moved.push((path.clone(), Some(path.with_file_name(name))));
        self.can_undo(vec![Step::Rename { path: now, name: old }], done);
        Ok(())
    }

    fn done(&self, work: Work, done: &mut Done) -> Result<(), String> {
        match work {
            Work::NewFile { .. } | Work::NewFolder { .. } => {
                Err("Notes Media has only files that come from elsewhere. Drop them here or into a note.".to_owned())
            }
            Work::Rename { path, name } => self.rename(path, &name, done),
            Work::Copy { from, .. } => {
                for file in from.iter().filter(|path| !path.starts_with(ROOT)) {
                    match self.media.take_in(file) {
                        Ok(name) => done.made.push(Self::root().join(name)),
                        Err(why) => done.failed.push(why),
                    }
                }
                Ok(())
            }
            // All files are in the one folder.
            Work::Move { .. } => Ok(()),
            Work::Delete { paths } => {
                let mut steps = Vec::new();
                for path in paths {
                    match self.file(&path).and_then(|file| Ok((recycle(&file)?, file))) {
                        Ok((in_the_bin, file)) => {
                            steps.push(Step::Restore { in_the_bin, path: file });
                            done.moved.push((path, None));
                        }
                        Err(why) => done.failed.push(why),
                    }
                }
                self.can_undo(steps, done);
                Ok(())
            }
        }
    }
}

impl Place for MediaPlace {
    fn name(&self) -> String {
        "Notes Media".to_owned()
    }

    fn new_file(&self) -> &'static str {
        "New file"
    }

    fn list(&self, _dir: &Path) -> Result<Vec<Entry>, String> {
        Ok(self.names_there()?.into_iter().map(|name| Entry { name, is_dir: false }).collect())
    }

    fn names(&self) -> Result<Vec<PathBuf>, String> {
        Ok(self.names_there()?.into_iter().map(|name| Self::root().join(name)).collect())
    }

    /// Names the notes that use what is about to go.
    fn question(&self, work: &Work) -> Option<String> {
        let Work::Delete { paths } = work else { return None };
        let asks = "The notes keep the name of it, but show nothing there any more. Delete it all the same?";
        let mut used = Vec::new();
        for path in paths {
            let name = name_of(path);
            match self.users(&name) {
                Ok(using) if using.is_empty() => {}
                Ok(using) => used.push(format!("“{name}” is used in {}.", listed(using))),
                Err(why) => return Some(format!("Which notes use “{name}” is not known now: {why} Delete it all the same?")),
            }
        }
        (!used.is_empty()).then(|| format!("{} {asks}", used.join(" ")))
    }

    fn takes_files(&self) -> bool {
        true
    }

    fn on_disk(&self, path: &Path) -> Option<PathBuf> {
        let name = path.strip_prefix(ROOT).ok().filter(|name| !name.as_os_str().is_empty())?;
        Some(self.media.folder()?.join(name))
    }

    fn work(&self, work: Work) -> Done {
        let mut done = Done::default();
        if let Err(why) = self.done(work, &mut done) {
            done.failed.push(why);
        }
        done
    }

    fn take_back(&self, action: &str) -> Done {
        let (mut done, steps) = (Done::default(), self.back().remove(action).unwrap_or_default());
        for step in steps.into_iter().rev() {
            let taken = match step {
                Step::Restore { in_the_bin: Some(in_the_bin), path } => {
                    restore(&in_the_bin, &path).map(|()| done.made.push(Self::root().join(name_of(&path))))
                }
                Step::Restore { in_the_bin: None, path } => Err(format!(
                    "Windows did not tell where {} is in the Recycle Bin. Put it back from there.",
                    name_of(&path)
                )),
                Step::Rename { path, name } => rename(&path, &name).map(|now| {
                    done.moved.push((Self::root().join(name_of(&path)), Some(Self::root().join(name_of(&now)))));
                }),
            };
            done.failed.extend(taken.err());
        }
        done
    }

    fn revision(&self) -> u64 {
        let folder = self.media.folder();
        // The time of a folder changes when a file comes, goes or gets another name.
        let changed = folder.as_ref().and_then(|folder| std::fs::metadata(folder).ok()?.modified().ok());
        let mut hasher = DefaultHasher::new();
        (folder, changed).hash(&mut hasher);
        hasher.finish()
    }

    /// It is a file on the disk for the rest of the app: see [`Place::on_disk`].
    fn record(&self, _path: &Path) -> Option<(String, String)> {
        None
    }

    fn path_of(&self, _kind: &str, _id: &str) -> Option<PathBuf> {
        None
    }
}
