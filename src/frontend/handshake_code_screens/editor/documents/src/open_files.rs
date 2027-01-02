//! The opened folders and the open files of the window, for all its parts.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use document_state::Actor;
use handshake_code_editor_editor_config::Settings as OnSave;
use handshake_code_editor_files::{disk_hash, Decision, Hash};
use handshake_code_editor_text_encoding::{Encoding, SAMPLE};

use crate::form::{self, FileForm, ReadError, WriteError};
use crate::kept::Kept;
use crate::viewer::Viewer;
use crate::{is_same, Recent, Text};

/// How often is looked whether a file has to be saved by itself.
const TICK: Duration = Duration::from_millis(200);
/// How often is looked whether another program changed an open file.
const LOOK: Duration = Duration::from_secs(1);

/// One open file, as long as it is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileId(u64);

/// When unsaved text is saved by itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AutoSave {
    #[default]
    Off,
    /// So long after the last change.
    AfterDelay(Duration),
    /// When another file gets the keyboard, and when the window loses it.
    OnFocusChange,
    /// When the window loses the keyboard.
    OnWindowChange,
}

/// From the settings of the person.
#[derive(Clone)]
pub struct Options {
    pub auto_save: AutoSave,
    /// For text that is not Unicode.
    pub other: Encoding,
    /// What a save changes in this file, and the form of a new one. Called away from the window's thread.
    pub on_save: Arc<dyn Fn(&Path) -> Result<OnSave, String> + Send + Sync>,
}

/// What another program did to an open file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outside {
    /// It has other content than the tab, which has unsaved text. The person decides.
    Changed,
    /// It is gone. A save makes it again.
    Gone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Reading,
    /// It can be shown so.
    Ready(Viewer),
    NotRead(String),
}

/// An open file, as it is at this moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    pub id: FileId,
    /// `None` for text that was never saved.
    pub path: Option<PathBuf>,
    pub name: String,
    pub state: State,
    pub unsaved: bool,
    pub saving: bool,
    pub outside: Option<Outside>,
    /// Why the last save did not write.
    pub problem: Option<String>,
    /// `None` for a file that is not shown as text.
    pub form: Option<FileForm>,
    /// Goes up when the file was read again. A picture is then drawn anew.
    pub read: u64,
}

/// Show this file, at a line and column counted from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asked {
    pub id: FileId,
    pub line: Option<u32>,
    pub column: Option<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Why {
    Asked,
    ByItself,
}

struct File {
    id: FileId,
    path: Option<PathBuf>,
    name: String,
    state: State,
    text: Option<Arc<dyn Text>>,
    form: Option<FileForm>,
    /// What the file on disk holds, as far as this tab knows. `None`: there is no file.
    hash: Option<Hash>,
    /// The number of the text that the file has; `None` when it has none of this tab.
    saved: Option<u64>,
    saved_form: Option<FileForm>,
    stamp: Stamp,
    outside: Option<Outside>,
    /// Content of the file that the person saw and left undecided.
    later: Option<Option<Hash>>,
    problem: Option<String>,
    read: u64,
    saving: bool,
    /// Asked for while the file was being saved.
    save_again: bool,
    /// The text that was seen last and since when, for the delay.
    seen: (u64, Instant),
    was_unsaved: bool,
    /// The text that could not be saved. It is not tried again by itself until it changes.
    refused: Option<u64>,
}

type Stamp = Option<(Option<std::time::SystemTime>, u64)>;

impl File {
    fn is_unsaved(&self) -> bool {
        self.text.as_ref().is_some_and(|text| Some(text.version()) != self.saved || self.form != self.saved_form)
    }

    fn is_at(&self, path: &Path) -> bool {
        self.path.as_deref().is_some_and(|own| is_same(own, path))
    }

    fn info(&self) -> FileInfo {
        FileInfo {
            id: self.id,
            path: self.path.clone(),
            name: self.name.clone(),
            state: self.state.clone(),
            unsaved: self.is_unsaved(),
            saving: self.saving,
            outside: self.outside,
            problem: self.problem.clone(),
            form: self.form,
            read: self.read,
        }
    }
}

struct Inner {
    options: Options,
    /// Where the lists are kept, and for which workspace.
    place: Option<(PathBuf, String)>,
    kept: Kept,
    is_to_keep: bool,
    folders: Vec<PathBuf>,
    files: Vec<File>,
    front: Option<FileId>,
    recent: Recent,
    asked: Vec<Asked>,
    next: u64,
    revision: u64,
    problem: Option<String>,
}

type MakeText = dyn Fn(&Path, String) -> Arc<dyn Text> + Send + Sync;
type Wake = Arc<dyn Fn() + Send + Sync>;

struct Shared {
    inner: Mutex<Inner>,
    wakes: Mutex<Vec<Wake>>,
    make: Box<MakeText>,
}

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(|error| error.into_inner())
}

impl Shared {
    /// Something that is shown became different. Never while `inner` is locked.
    fn changed(&self) {
        lock(&self.inner).revision += 1;
        let wakes = lock(&self.wakes).clone();
        for wake in wakes {
            wake();
        }
    }
}

/// The opened folders and the open files of the window. A clone is the same one; every part of the window has one.
///
/// No function waits for a file to be read or written, but for [`belongs_to`](Self::belongs_to) and
/// [`finish`](Self::finish), with the small list for the next start.
#[derive(Clone)]
pub struct OpenFiles(Arc<Shared>);

const BY_A_MODEL: &str = "Only the person at this computer opens and closes folders.";
const GONE: &str = "This file is not open any more.";

fn stamp(path: &Path) -> std::io::Result<Stamp> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(Some((meta.modified().ok(), meta.len()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned()
}

fn key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The place of `path` after `from` became `to`; `None` when it is neither `from` nor in it.
fn place_after(path: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    let mut parts = path.components();
    for own in from.components() {
        if !is_same(parts.next()?.as_ref(), own.as_ref()) {
            return None;
        }
    }
    let rest = parts.as_path();
    Some(if rest.as_os_str().is_empty() { to.to_owned() } else { to.join(rest) })
}

enum Found {
    Text { text: form::ReadText, viewer: Viewer },
    Other(Viewer),
}

fn read_file(path: &Path, chosen: Option<Encoding>, other: Encoding) -> Result<Found, String> {
    use std::io::Read;
    let words = |error: std::io::Error| error.to_string();
    if !std::fs::metadata(path).map_err(words)?.is_file() {
        return Err("This is not a file.".to_owned());
    }
    let mut start = Vec::new();
    std::fs::File::open(path).and_then(|file| file.take(SAMPLE as u64).read_to_end(&mut start)).map_err(words)?;
    let viewer = match Viewer::of(path, &start, other) {
        Viewer::Bytes if chosen.is_some() => Viewer::Text,
        viewer => viewer,
    };
    if !matches!(viewer, Viewer::Text | Viewer::Table) {
        return Ok(Found::Other(viewer));
    }
    match form::read(path, chosen, other) {
        Ok(text) => Ok(Found::Text { text, viewer }),
        Err(ReadError::NotText(_)) if chosen.is_none() => Ok(Found::Other(Viewer::Bytes)),
        Err(ReadError::NotText(why) | ReadError::NotRead(why)) => Err(why),
    }
}

impl OpenFiles {
    /// `make` makes the text of a file that was read; it is called away from the window's thread. The path is empty for
    /// new text.
    ///
    /// # Errors
    ///
    /// Windows gives no thread.
    pub fn new(
        options: Options,
        make: impl Fn(&Path, String) -> Arc<dyn Text> + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let inner = Inner {
            options,
            place: None,
            kept: Kept::default(),
            is_to_keep: false,
            folders: Vec::new(),
            files: Vec::new(),
            front: None,
            recent: Recent::default(),
            asked: Vec::new(),
            next: 1,
            revision: 1,
            problem: None,
        };
        let shared = Arc::new(Shared { inner: Mutex::new(inner), wakes: Mutex::default(), make: Box::new(make) });
        let repeat = |name: &str, every: Duration, run: fn(&Self)| {
            let shared: Weak<Shared> = Arc::downgrade(&shared);
            std::thread::Builder::new().name(name.to_owned()).spawn(move || loop {
                std::thread::sleep(every);
                let Some(shared) = shared.upgrade() else { return };
                run(&Self(shared));
            })
        };
        repeat("code-files-save", TICK, Self::tick)?;
        repeat("code-files-look", LOOK, Self::look)?;
        Ok(Self(shared))
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        lock(&self.0.inner)
    }

    /// Called, from any thread, when something that these functions tell became different. It must not call them itself:
    /// it asks for a frame.
    pub fn on_change(&self, wake: impl Fn() + Send + Sync + 'static) {
        lock(&self.0.wakes).push(Arc::new(wake));
    }

    /// Another number than before: something became different.
    pub fn revision(&self) -> u64 {
        self.inner().revision
    }

    pub fn set_options(&self, options: Options) {
        self.inner().options = options;
    }

    /// What could not be read or kept for the next start, once.
    pub fn take_problem(&self) -> Option<String> {
        self.inner().problem.take()
    }

    // ---- Folders

    /// Somebody signed in, or went to another workspace: takes the folders that were open there and what was opened
    /// lately. `dir` is the folder of the account, `handshake_code_editor_files::recovery_dir`.
    pub fn belongs_to(&self, dir: PathBuf, workspace: &str) {
        self.keep();
        let kept = Kept::read(&dir);
        {
            let mut inner = self.inner();
            match kept {
                Ok(kept) => {
                    inner.folders = kept.folders.get(workspace).cloned().unwrap_or_default();
                    inner.recent = Recent::from_keys(kept.recent_files.clone());
                    inner.kept = kept;
                    inner.place = Some((dir, workspace.to_owned()));
                }
                // A list that cannot be read is not written over.
                Err(problem) => {
                    (inner.folders, inner.recent, inner.kept) = Default::default();
                    (inner.place, inner.problem) = (None, Some(problem));
                }
            }
        }
        self.0.changed();
    }

    /// The opened folders, in their order.
    pub fn folders(&self) -> Vec<PathBuf> {
        self.inner().folders.clone()
    }

    /// The folders opened lately, the newest first. Some are open now.
    pub fn recent_folders(&self) -> Vec<PathBuf> {
        self.inner().kept.recent_folders.clone()
    }

    fn change_folders(&self, by: Actor, change: impl FnOnce(&mut Inner)) -> Result<(), String> {
        if by == Actor::Model {
            return Err(BY_A_MODEL.to_owned());
        }
        {
            let mut inner = self.inner();
            change(&mut inner);
            inner.folders_changed();
        }
        self.0.changed();
        Ok(())
    }

    /// Opens this folder instead of the ones that are open.
    pub fn open_folder(&self, folder: PathBuf, by: Actor) -> Result<(), String> {
        self.change_folders(by, |inner| {
            inner.kept.folder_opened(&folder);
            inner.folders = vec![folder];
        })
    }

    /// Opens a folder beside the others.
    pub fn add_folder(&self, folder: PathBuf, by: Actor) -> Result<(), String> {
        self.change_folders(by, |inner| {
            inner.kept.folder_opened(&folder);
            if !inner.folders.iter().any(|open| is_same(open, &folder)) {
                inner.folders.push(folder);
            }
        })
    }

    /// Closes a folder. Its open files stay open.
    pub fn remove_folder(&self, folder: &Path, by: Actor) -> Result<(), String> {
        self.change_folders(by, |inner| inner.folders.retain(|open| !is_same(open, folder)))
    }

    /// Files or folders got another place, or were deleted (without a new place). Call it after it was done.
    pub fn moved(&self, moved: &[(PathBuf, Option<PathBuf>)]) {
        {
            let mut inner = self.inner();
            let inner = &mut *inner;
            for (from, to) in moved {
                let Some(to) = to else { continue };
                for file in &mut inner.files {
                    let Some(path) = &file.path else { continue };
                    let Some(new) = place_after(path, from, to) else { continue };
                    inner.recent.renamed(&key(path), &key(&new));
                    file.name = file_name(&new);
                    file.path = Some(new);
                }
                for folder in inner.folders.iter_mut().chain(&mut inner.kept.recent_folders) {
                    if let Some(new) = place_after(folder, from, to) {
                        *folder = new;
                    }
                }
            }
            let is_deleted =
                |path: &Path| moved.iter().any(|(from, to)| to.is_none() && place_after(path, from, from).is_some());
            // The text of an unsaved file is nowhere else, so its tab stays.
            inner.files.retain(|file| !file.path.as_deref().is_some_and(is_deleted) || file.is_unsaved());
            inner.folders.retain(|folder| !is_deleted(folder));
            inner.folders_changed();
        }
        self.0.changed();
    }

    // ---- Files

    /// The open files, in the order of their tabs.
    pub fn files(&self) -> Vec<FileInfo> {
        self.inner().files.iter().map(File::info).collect()
    }

    pub fn file(&self, id: FileId) -> Option<FileInfo> {
        self.inner().find(id).map(|file| file.info())
    }

    /// The files opened lately, the one used last first. Some are open now.
    pub fn recent_files(&self) -> Vec<PathBuf> {
        self.inner().recent.keys().iter().map(PathBuf::from).collect()
    }

    /// The text of a file, as the `make` of [`new`](Self::new) made it.
    pub fn text(&self, id: FileId) -> Option<Arc<dyn Text>> {
        self.inner().find(id)?.text.clone()
    }

    /// The file that the person works in.
    pub fn front(&self) -> Option<FileId> {
        self.inner().front
    }

    /// The person works in this file now.
    pub fn set_front(&self, id: Option<FileId>) {
        let left = {
            let mut inner = self.inner();
            if inner.front == id {
                return;
            }
            let left = std::mem::replace(&mut inner.front, id);
            if let Some(path) = id.and_then(|id| inner.find(id)?.path.clone()) {
                inner.recent.used(&key(&path));
                inner.is_to_keep = true;
            }
            left.filter(|_| inner.options.auto_save == AutoSave::OnFocusChange)
        };
        if let Some(left) = left {
            self.save_by_itself(left);
        }
        self.0.changed();
    }

    /// Ctrl+Tab, or Ctrl+Shift+Tab with `back`: the file to show while Ctrl is held.
    pub fn walk(&self, back: bool) -> Option<FileId> {
        let mut inner = self.inner();
        let Inner { files, recent, .. } = &mut *inner;
        let find = |key: &str| files.iter().find(|file| file.is_at(key.as_ref())).map(|file| file.id);
        let reached = recent.walk(back, |key| find(key).is_some())?;
        find(reached)
    }

    /// Ctrl was let go at this file.
    pub fn walked(&self, reached: FileId) {
        let mut inner = self.inner();
        if let Some(path) = inner.find(reached).and_then(|file| file.path.clone()) {
            inner.recent.walked(&key(&path));
            inner.is_to_keep = true;
        }
    }

    /// Opens a file, or finds the tab that it has, and asks the editor to show it at this line and column, from 1.
    pub fn open(&self, path: &Path, line: Option<u32>, column: Option<u32>) -> FileId {
        let (id, reads) = {
            let mut inner = self.inner();
            let open = inner.files.iter().find(|file| file.is_at(path));
            let (id, reads) = match open {
                // What could not be read is tried again.
                Some(file) => (file.id, matches!(file.state, State::NotRead(_))),
                None => (inner.add(Some(path.to_owned()), file_name(path)), true),
            };
            inner.asked.push(Asked { id, line, column });
            (id, reads)
        };
        if reads {
            self.read(id, None);
        }
        self.0.changed();
        id
    }

    /// For the editor: the files to show now, once.
    pub fn take_asked(&self) -> Vec<Asked> {
        std::mem::take(&mut self.inner().asked)
    }

    /// New text without a file.
    pub fn new_file(&self) -> FileId {
        let (id, name, folder, on_save) = {
            let mut inner = self.inner();
            let is_free = |name: &String| inner.files.iter().all(|file| file.path.is_some() || file.name != *name);
            let name = (1..).map(|number| format!("Untitled-{number}")).find(is_free).unwrap_or_default();
            let id = inner.add(None, name.clone());
            inner.asked.push(Asked { id, line: None, column: None });
            (id, name, inner.folders.first().cloned().unwrap_or_default(), Arc::clone(&inner.options.on_save))
        };
        let this = self.clone();
        // Its form can come from an .editorconfig, which is read from disk.
        self.run("code-file-new", id, move || {
            let (own, problem) = match on_save(&folder.join(name)) {
                Ok(own) => (own, None),
                Err(problem) => (OnSave::default(), Some(problem)),
            };
            let form = FileForm::of_new_file(own.charset.as_deref(), own.eol.unwrap_or(crate::NEW_EOL));
            let text = (this.0.make)(Path::new(""), String::new());
            this.with(id, |file| {
                (file.saved, file.form, file.saved_form) = (Some(text.version()), Some(form), Some(form));
                (file.text, file.state, file.problem) = (Some(text), State::Ready(Viewer::Text), problem);
            });
        });
        self.0.changed();
        id
    }

    /// Reads a file again in this encoding.
    ///
    /// # Errors
    ///
    /// It has unsaved text, which would be lost.
    pub fn reopen_as(&self, id: FileId, encoding: Encoding) -> Result<(), String> {
        let file = self.file(id).ok_or(GONE)?;
        if file.path.is_none() {
            return Err("This text has no file yet.".to_owned());
        }
        if file.unsaved {
            return Err("Save the file first: reading it again loses the unsaved text.".to_owned());
        }
        self.read(id, Some(encoding));
        Ok(())
    }

    /// The encoding and the line ends that the next save writes. Until then the file is unsaved.
    pub fn set_form(&self, id: FileId, form: FileForm) {
        self.with(id, |file| {
            if file.form.is_some() {
                file.form = Some(form);
            }
        });
    }

    /// Runs `change` on an open file and tells that it is different.
    fn with<R>(&self, id: FileId, change: impl FnOnce(&mut File) -> R) -> Option<R> {
        let result = self.inner().find(id).map(change);
        if result.is_some() {
            self.0.changed();
        }
        result
    }

    fn run(&self, name: &str, id: FileId, work: impl FnOnce() + Send + 'static) {
        if let Err(error) = std::thread::Builder::new().name(name.to_owned()).spawn(work) {
            self.with(id, |file| {
                file.saving = false;
                file.problem = Some(format!("Windows gives no thread: {error}"));
            });
        }
    }

    fn read(&self, id: FileId, chosen: Option<Encoding>) {
        let this = self.clone();
        self.run("code-file-read", id, move || this.read_now(id, chosen));
    }

    /// Takes the content of the file into the tab, unless the text changes meanwhile.
    fn read_now(&self, id: FileId, chosen: Option<Encoding>) {
        let (path, other, text) = {
            let mut inner = self.inner();
            let other = inner.options.other;
            let Some(file) = inner.find(id) else { return };
            let Some(path) = file.path.clone() else { return };
            (path, other, file.text.clone().map(|text| (text.version(), text)))
        };
        let stamp = stamp(&path).unwrap_or_default();
        // The text is made here and not under the lock, because a large one takes a while.
        let (state, text, form, hash) = match read_file(&path, chosen, other) {
            Ok(Found::Text { text: new, viewer }) => {
                let kept = match text {
                    Some((version, text)) => text.reload(version, &new.text).map(|version| (version, text)),
                    None => {
                        let text = (self.0.make)(&path, new.text);
                        Some((text.version(), text))
                    }
                };
                let Some(kept) = kept else {
                    // Somebody typed meanwhile: the next look finds the other content and asks.
                    self.with(id, |file| file.stamp = None);
                    return;
                };
                (State::Ready(viewer), Some(kept), Some(new.form), Some(new.hash))
            }
            Ok(Found::Other(viewer)) => (State::Ready(viewer), None, None, None),
            Err(why) => {
                self.with(id, |file| match file.text {
                    Some(_) => file.problem = Some(why),
                    None => (file.state, file.stamp) = (State::NotRead(why), stamp),
                });
                return;
            }
        };
        self.with(id, |file| {
            (file.state, file.form, file.saved_form, file.hash) = (state, form, form, hash);
            (file.stamp, file.outside, file.later, file.problem) = (stamp, None, None, None);
            file.read += 1;
            (file.saved, file.text) = text.unzip();
        });
    }

    // ---- Saving

    /// Saves a file. What is asked while it is being saved follows.
    ///
    /// # Errors
    ///
    /// The text has no file yet: use [`save_as`](Self::save_as).
    pub fn save(&self, id: FileId) -> Result<(), String> {
        if self.file(id).ok_or(GONE)?.path.is_none() {
            return Err("Choose where this text is saved.".to_owned());
        }
        self.start_save(id, Why::Asked);
        Ok(())
    }

    /// Saves every unsaved file that has a place.
    pub fn save_all(&self) {
        for file in self.files().into_iter().filter(|file| file.unsaved && file.path.is_some()) {
            self.start_save(file.id, Why::Asked);
        }
    }

    /// Saves under another name. The person agreed that a file which is there already is replaced.
    pub fn save_as(&self, id: FileId, path: PathBuf, by: Actor) -> Result<(), String> {
        if let Some(why) = Decision::PickSaveTarget.refused(by == Actor::Model) {
            return Err(why.to_owned());
        }
        {
            let mut inner = self.inner();
            let file = inner.find(id).ok_or(GONE)?;
            if file.text.is_none() {
                return Err("Only text is saved under another name.".to_owned());
            }
            if file.saving {
                return Err("The file is being saved. Try again.".to_owned());
            }
            if let Some(other) = inner.files.iter().find(|file| file.id != id && file.is_at(&path)) {
                if other.is_unsaved() {
                    return Err(format!("{} is open and has unsaved text.", other.name));
                }
                let other = other.id;
                inner.files.retain(|file| file.id != other);
            }
        }
        let this = self.clone();
        self.run("code-file-save", id, move || match disk_hash(&path) {
            Ok(there) => {
                let is_free = this.with(id, |file| {
                    if std::mem::replace(&mut file.saving, true) {
                        return false;
                    }
                    (file.name, file.path) = (file_name(&path), Some(path.clone()));
                    // Until it is written, the new file does not have this text.
                    (file.saved, file.hash, file.stamp, file.outside) = (None, there, None, None);
                    true
                });
                if is_free == Some(true) {
                    this.save_now(id, Why::Asked);
                    let mut inner = this.inner();
                    inner.recent.used(&key(&path));
                    inner.is_to_keep = true;
                }
            }
            Err(why) => this.failed(id, why),
        });
        Ok(())
    }

    fn failed(&self, id: FileId, why: String) {
        self.with(id, |file| file.problem = Some(why));
    }

    /// Another program changed the file, and the person wants the text of the tab: writes over the other change.
    pub fn keep_mine(&self, id: FileId, by: Actor) -> Result<(), String> {
        if let Some(why) = Decision::OverwriteOutsideChange.refused(by == Actor::Model) {
            return Err(why.to_owned());
        }
        let path = self.file(id).and_then(|file| file.path).ok_or(GONE)?;
        let this = self.clone();
        self.run("code-file-save", id, move || match disk_hash(&path) {
            Ok(there) => {
                this.with(id, |file| (file.hash, file.outside) = (there, None));
                this.start_save(id, Why::Asked);
            }
            Err(why) => this.failed(id, why),
        });
        Ok(())
    }

    /// Gives up the unsaved text and takes what the file holds.
    pub fn take_theirs(&self, id: FileId, by: Actor) -> Result<(), String> {
        if let Some(why) = Decision::DiscardUnsaved.refused(by == Actor::Model) {
            return Err(why.to_owned());
        }
        self.read(id, None);
        Ok(())
    }

    /// Decides about the other change later. A save asks again.
    pub fn decide_later(&self, id: FileId) {
        let Some(path) = self.file(id).and_then(|file| file.path) else { return };
        let this = self.clone();
        self.run("code-file-later", id, move || match disk_hash(&path) {
            Ok(there) => {
                this.with(id, |file| (file.outside, file.later) = (None, Some(there)));
            }
            Err(why) => this.failed(id, why),
        });
    }

    /// Closes a file.
    ///
    /// # Errors
    ///
    /// It has unsaved text: save it, or use [`discard`](Self::discard).
    pub fn close(&self, id: FileId) -> Result<(), String> {
        if let Some(file) = self.file(id).filter(|file| file.unsaved) {
            return Err(format!("{} has unsaved text.", file.name));
        }
        self.remove(id);
        Ok(())
    }

    /// Closes a file and gives up its unsaved text.
    pub fn discard(&self, id: FileId, by: Actor) -> Result<(), String> {
        if let Some(why) = Decision::DiscardUnsaved.refused(by == Actor::Model) {
            return Err(why.to_owned());
        }
        self.remove(id);
        Ok(())
    }

    fn remove(&self, id: FileId) {
        {
            let mut inner = self.inner();
            inner.files.retain(|file| file.id != id);
            inner.asked.retain(|asked| asked.id != id);
            inner.front = inner.front.filter(|front| *front != id);
        }
        self.0.changed();
    }

    /// Whether a file has unsaved text in a tab. For any thread.
    pub fn is_unsaved(&self, path: &Path) -> bool {
        self.inner().files.iter().any(|file| file.is_at(path) && file.is_unsaved())
    }

    /// Handshake itself wrote these files: their tabs read them at once. One with unsaved text is asked about.
    pub fn written(&self, paths: &[PathBuf]) {
        let read: Vec<FileId> = {
            let inner = self.inner();
            let is_written = |file: &&File| paths.iter().any(|path| file.is_at(path)) && !file.is_unsaved();
            inner.files.iter().filter(is_written).map(|file| file.id).collect()
        };
        for id in read {
            self.read(id, None);
        }
    }

    /// The window lost the keyboard.
    pub fn window_left(&self) {
        let auto_save = self.inner().options.auto_save;
        if matches!(auto_save, AutoSave::OnFocusChange | AutoSave::OnWindowChange) {
            for file in self.files() {
                self.save_by_itself(file.id);
            }
        }
    }

    fn save_by_itself(&self, id: FileId) {
        let may = self.inner().find(id).is_some_and(|file| {
            file.path.is_some()
                && file.outside.is_none()
                && file.later.is_none()
                && file.is_unsaved()
                && file.text.as_ref().map(|text| text.version()) != file.refused
        });
        if may {
            self.start_save(id, Why::ByItself);
        }
    }

    fn start_save(&self, id: FileId, why: Why) {
        let is_free = self.with(id, |file| {
            file.save_again |= file.saving && why == Why::Asked;
            !std::mem::replace(&mut file.saving, true)
        });
        if is_free == Some(true) {
            let this = self.clone();
            self.run("code-file-save", id, move || this.save_now(id, why));
        }
    }

    /// The file is marked as being saved.
    fn save_now(&self, id: FileId, mut why: Why) {
        loop {
            let written = self.write(id, why);
            let again = self.with(id, |file| {
                if let Err(problem) = written {
                    file.refused = file.text.as_ref().map(|text| text.version());
                    match problem {
                        WriteError::ChangedOutside => file.outside = Some(Outside::Changed),
                        WriteError::Other(problem) => file.problem = Some(problem),
                    }
                }
                file.saving = std::mem::take(&mut file.save_again);
                file.saving
            });
            if again != Some(true) {
                return;
            }
            why = Why::Asked;
        }
    }

    fn write(&self, id: FileId, why: Why) -> Result<(), WriteError> {
        let (path, text, form, seen, on_save) = {
            let mut inner = self.inner();
            let on_save = Arc::clone(&inner.options.on_save);
            let Some(file) = inner.find(id) else { return Ok(()) };
            let (Some(path), Some(text), Some(form)) = (file.path.clone(), file.text.clone(), file.form) else {
                return Ok(());
            };
            (path, text, form, file.hash, on_save)
        };
        let own = on_save(&path).map_err(WriteError::Other)?;
        let (mut content, mut version) = text.read();
        let typing_at = if why == Why::ByItself { text.cursors() } else { Vec::new() };
        let edits = own.edits_on_save(&content, &typing_at);
        // When somebody types meanwhile, the text is saved as it is.
        if !edits.is_empty() && text.change(version, "Save", edits).is_some() {
            (content, version) = text.read();
        }
        let hash = form::write(&path, &content, &form, seen)?;
        let stamp = stamp(&path).unwrap_or_default();
        self.with(id, |file| {
            (file.hash, file.stamp, file.saved, file.saved_form) = (Some(hash), stamp, Some(version), Some(form));
            (file.outside, file.later, file.problem, file.refused) = (None, None, None, None);
        });
        Ok(())
    }

    /// Saves what has waited long enough, tells when a file became unsaved, and keeps the lists.
    fn tick(&self) {
        let now = Instant::now();
        let (due, is_changed) = {
            let mut inner = self.inner();
            let delay = match inner.options.auto_save {
                AutoSave::AfterDelay(delay) => Some(delay),
                _ => None,
            };
            let (mut due, mut is_changed) = (Vec::new(), false);
            for file in &mut inner.files {
                let Some(version) = file.text.as_ref().map(|text| text.version()) else { continue };
                if file.seen.0 != version {
                    file.seen = (version, now);
                }
                let unsaved = file.is_unsaved();
                is_changed |= std::mem::replace(&mut file.was_unsaved, unsaved) != unsaved;
                if unsaved && !file.saving && delay.is_some_and(|delay| now.duration_since(file.seen.1) >= delay) {
                    due.push(file.id);
                }
            }
            (due, is_changed)
        };
        for id in due {
            self.save_by_itself(id);
        }
        if is_changed {
            self.0.changed();
        }
        self.keep();
    }

    /// Looks whether another program changed an open file.
    fn look(&self) {
        let open: Vec<(FileId, PathBuf, Stamp)> = self
            .inner()
            .files
            .iter()
            .filter(|file| !file.saving && !matches!(file.state, State::Reading))
            .filter_map(|file| Some((file.id, file.path.clone()?, file.stamp)))
            .collect();
        for (id, path, seen) in open {
            // Not readable at this moment: the next look tries again.
            let Ok(now) = stamp(&path) else { continue };
            if now == seen {
                continue;
            }
            let Ok(there) = disk_hash(&path) else { continue };
            let reads = self.with(id, |file| {
                // Saved, read or renamed meanwhile.
                if file.saving || file.stamp != seen || file.path.as_deref() != Some(path.as_path()) {
                    return false;
                }
                file.stamp = now;
                if there.is_none() {
                    // A save makes the file again.
                    (file.outside, file.hash) = (Some(Outside::Gone), None);
                    return false;
                }
                if file.text.is_some() && there == file.hash {
                    (file.outside, file.later) = (None, None);
                    return false;
                }
                let unsaved = file.is_unsaved();
                if unsaved && file.later != Some(there) {
                    file.outside = Some(Outside::Changed);
                }
                !unsaved
            });
            if reads == Some(true) {
                self.read_now(id, None);
            }
        }
    }

    /// Writes the lists when they changed.
    fn keep(&self) {
        let (dir, kept) = {
            let mut inner = self.inner();
            if inner.place.is_none() || !std::mem::take(&mut inner.is_to_keep) {
                return;
            }
            inner.kept.recent_files = inner.recent.keys().to_vec();
            let Some((dir, _)) = inner.place.clone() else { return };
            (dir, inner.kept.clone())
        };
        if let Err(problem) = kept.write(&dir) {
            self.inner().problem = Some(problem);
            self.0.changed();
        }
    }

    /// The window closes: writes the lists now.
    pub fn finish(&self) {
        self.keep();
    }
}

impl Inner {
    fn find(&mut self, id: FileId) -> Option<&mut File> {
        self.files.iter_mut().find(|file| file.id == id)
    }

    fn folders_changed(&mut self) {
        if let Some((_, workspace)) = &self.place {
            self.kept.folders.insert(workspace.clone(), self.folders.clone());
        }
        self.is_to_keep = true;
    }

    fn add(&mut self, path: Option<PathBuf>, name: String) -> FileId {
        let id = FileId(self.next);
        self.next += 1;
        self.files.push(File {
            id,
            path,
            name,
            state: State::Reading,
            text: None,
            form: None,
            hash: None,
            saved: None,
            saved_form: None,
            stamp: None,
            outside: None,
            later: None,
            problem: None,
            read: 0,
            saving: false,
            save_again: false,
            seen: (0, Instant::now()),
            was_unsaved: false,
            refused: None,
        });
        id
    }
}
