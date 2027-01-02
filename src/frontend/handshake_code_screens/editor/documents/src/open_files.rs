//! The opened folders and the open files of the window, for all its parts.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use document_state::Actor;
use handshake_code_editor_editor_config::Settings as OnSave;
use handshake_code_editor_files::{disk_hash, Decision};
use handshake_code_editor_highlight::Language;
use handshake_code_editor_text_encoding::Encoding;
use handshake_code_editor_typing::TypingSettings;
use handshake_text_view_session::{Indent, TextDocument};

use crate::file::{file_name, read_file, stamp, File, FileId, FileInfo, Found, Outside, Stamp, State};
use crate::form::{self, FileForm, WriteError};
use crate::kept::{Kept, KeptSide, KeptSides, KeptTab};
use crate::sides::{Direction, SideId, Sides, Tab};
use crate::viewer::Viewer;
use crate::{is_same, Recent, TabChoices};

/// How often is looked whether a file has to be saved by itself.
const TICK: Duration = Duration::from_millis(200);
/// How often is looked whether another program changed an open file.
const LOOK: Duration = Duration::from_secs(1);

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
    /// The indent of this file, what a save changes in it, and the form of a new one. Called away from the window's thread.
    pub on_save: Arc<dyn Fn(&Path) -> Result<OnSave, String> + Send + Sync>,
    /// The indent where neither an .editorconfig nor the text says it, and the language of files by their name.
    pub typing: Arc<TypingSettings>,
    pub tabs: TabChoices,
}

/// Who wants to know when a text is written, such as the history of files. A save is told on the thread that writes.
pub trait SaveWatch: Send + Sync {
    /// The file still has its old content.
    fn before_save(&self, path: &Path);
    /// The file has these bytes now.
    fn saved(&self, path: &Path, bytes: &[u8]);
    /// Handshake moved or deleted these files and folders. Called on the thread of who did it.
    fn moved(&self, moved: &[(PathBuf, Option<PathBuf>)]);
}

/// Show this file, at a line and column counted from 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asked {
    pub id: FileId,
    /// Where the person worked when it was asked.
    pub side: SideId,
    pub line: Option<u32>,
    pub column: Option<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Why {
    AskedBy(Actor),
    ByItself,
}

enum OpenAt {
    Background,
    Current(Option<u32>, Option<u32>),
    Beside,
}

struct Inner {
    options: Options,
    watch: Option<Arc<dyn SaveWatch>>,
    /// Where the lists are kept, and for which workspace.
    place: Option<(PathBuf, String)>,
    kept: Kept,
    is_to_keep: bool,
    folders: Vec<PathBuf>,
    files: Vec<File>,
    sides: Sides,
    recent: Recent,
    asked: Vec<Asked>,
    next: u64,
    revision: u64,
    /// Every new name since the start, for who asks with `moves_since`.
    moves: Vec<(PathBuf, PathBuf)>,
    problem: Option<String>,
}

type Wake = Arc<dyn Fn() + Send + Sync>;

struct Shared {
    inner: Mutex<Inner>,
    wakes: Mutex<Vec<Wake>>,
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

fn associated(typing: &TypingSettings, path: &Path) -> Option<&'static Language> {
    typing.language_for(&path.to_string_lossy())
}

/// What an .editorconfig says about indenting counts over what the text looks like, and that over the settings.
fn set_indent(text: &TextDocument, path: Option<&Path>, own: &OnSave, typing: &TypingSettings) {
    let path = path.map(Path::to_string_lossy);
    let chosen = typing.chosen(text.language(), path.as_deref());
    let indent = chosen.indent_for(own.indent, &text.text().0.to_string());
    let width = own.tab_width.filter(|_| own.indent.is_none()).unwrap_or(indent.width);
    text.set_indent(Indent { width, spaces: indent.spaces });
}

/// The opened folders and the open files of the window. A clone is the same one; every part of the window has one.
///
/// No function waits for a file to be read or written, but for [`belongs_to`](Self::belongs_to) and
/// [`finish`](Self::finish), with the small list for the next start.
#[derive(Clone)]
pub struct OpenFiles(Arc<Shared>);

const BY_A_MODEL: &str = "Only the person at this computer opens and closes folders.";
const GONE: &str = "This file is not open any more.";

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

impl OpenFiles {
    /// # Errors
    ///
    /// Windows gives no thread.
    pub fn new(options: Options) -> std::io::Result<Self> {
        let inner = Inner {
            options,
            watch: None,
            place: None,
            kept: Kept::default(),
            is_to_keep: false,
            folders: Vec::new(),
            files: Vec::new(),
            sides: Sides::default(),
            recent: Recent::default(),
            asked: Vec::new(),
            next: 1,
            revision: 1,
            moves: Vec::new(),
            problem: None,
        };
        let shared = Arc::new(Shared { inner: Mutex::new(inner), wakes: Mutex::default() });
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

    /// `None`: nobody wants to know any more.
    pub fn set_watch(&self, watch: Option<Arc<dyn SaveWatch>>) {
        self.inner().watch = watch;
    }

    pub fn set_options(&self, options: Options) {
        let (before, open) = {
            let mut inner = self.inner();
            let before = std::mem::replace(&mut inner.options, options.clone());
            inner.sides.new_tab = options.tabs.new_tab;
            let open = inner.files.iter().filter_map(|file| Some((file.id, file.path.clone()?, file.text.clone()?)));
            (before, open.collect::<Vec<_>>())
        };
        if before.typing == options.typing {
            return;
        }
        for (id, path, text) in open {
            let language = associated(&options.typing, &path);
            // What the person chose for this one file stays, unless the rule for its name is another one now.
            if language.map(|language| language.id) != associated(&before.typing, &path).map(|language| language.id) {
                match language {
                    Some(language) => text.set_language(language),
                    None => text.set_path(&path),
                }
            }
            let options = options.clone();
            self.run("code-file-indent", id, move || {
                if let Ok(own) = (options.on_save)(&path) {
                    set_indent(&text, Some(&path), &own, &options.typing);
                }
            });
        }
    }

    /// What could not be read or kept for the next start, once.
    pub fn take_problem(&self) -> Option<String> {
        self.inner().problem.take()
    }

    // ---- Folders

    /// Somebody signed in, or went to another workspace: takes the folders and the tabs that were open there and what was
    /// opened lately. `dir` is the folder of the account, `handshake_code_editor_files::recovery_dir`.
    pub fn belongs_to(&self, dir: PathBuf, workspace: &str) {
        self.keep(true);
        let kept = Kept::read(&dir);
        let mut to_read = Vec::new();
        {
            let mut inner = self.inner();
            match kept {
                Ok(mut kept) => {
                    to_read = inner.restore(kept.tabs.remove(workspace).unwrap_or_default());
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
        if let Some(first) = to_read.first().copied() {
            let this = self.clone();
            // One after the other, those in front first.
            self.run("code-files-read", first, move || {
                for id in to_read {
                    this.read_now(id, None, Actor::Person);
                }
            });
        }
        self.0.changed();
    }

    /// Nobody is signed in any more: no folder is open. Only files with unsaved text stay.
    pub fn signed_out(&self) {
        self.keep(true);
        {
            let mut inner = self.inner();
            (inner.folders, inner.recent, inner.kept) = Default::default();
            inner.place = None;
            inner.files.retain(File::is_unsaved);
            let Inner { files, asked, .. } = &mut *inner;
            let is_open = |id: FileId| files.iter().any(|file| file.id == id);
            asked.retain(|asked| is_open(asked.id));
        }
        self.0.changed();
    }

    /// The person logged out, and was asked about unsaved text before: nothing stays open.
    pub fn logged_out(&self) {
        self.keep(true);
        {
            let mut inner = self.inner();
            // From here on the empty window is not what is kept.
            inner.place = None;
            inner.files.clear();
        }
        self.signed_out();
    }

    /// Adds the folders of another list to those opened lately, once: then that list is put aside. Nothing is opened.
    pub fn offer_folders_of(&self, dir: &Path) {
        if self.inner().place.is_none() {
            return;
        }
        let offered = match Kept::take(dir) {
            Ok(Some(kept)) => kept.folders.into_values().flatten().chain(kept.recent_folders).collect::<Vec<_>>(),
            Ok(None) => return,
            Err(problem) => return self.inner().problem = Some(problem),
        };
        {
            let mut inner = self.inner();
            for folder in offered {
                inner.kept.folder_offered(folder);
            }
            inner.is_to_keep = true;
        }
        self.keep(false);
        self.0.changed();
    }

    /// The folder with the lists of the account that is signed in; `None` while nobody is.
    pub fn account_dir(&self) -> Option<PathBuf> {
        self.inner().place.as_ref().map(|(dir, _)| dir.clone())
    }

    /// The opened folders together with whose they are: the folder and the workspace given to
    /// [`belongs_to`](Self::belongs_to), read at one moment. `None` while nobody is signed in.
    pub fn opened_for(&self) -> Option<(PathBuf, String, Vec<PathBuf>)> {
        let inner = self.inner();
        let (dir, workspace) = inner.place.clone()?;
        Some((dir, workspace, inner.folders.clone()))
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
        self.set_folders(change);
        Ok(())
    }

    fn set_folders(&self, change: impl FnOnce(&mut Inner)) {
        {
            let mut inner = self.inner();
            change(&mut inner);
            inner.folders_changed();
        }
        self.0.changed();
    }

    /// Opens what the start of the program or Windows asked for: paths with a line and a column from 1. Folders come in the
    /// place of the open ones; whether their files are trusted is asked as always. True: there was a file among them.
    pub fn open_arrived(&self, arrived: Vec<(PathBuf, Option<u32>, Option<u32>)>) -> bool {
        let (folders, files): (Vec<_>, Vec<_>) = arrived.into_iter().partition(|(path, ..)| path.is_dir());
        if !folders.is_empty() {
            self.set_folders(|inner| {
                inner.folders.clear();
                for (folder, ..) in folders {
                    inner.kept.folder_opened(&folder);
                    if !inner.folders.iter().any(|open| is_same(open, &folder)) {
                        inner.folders.push(folder);
                    }
                }
            });
        }
        for (path, line, column) in &files {
            self.open(path, *line, *column);
        }
        !files.is_empty()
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

    /// The files and folders that got another place since `seen`, which begins at 0: from and to, in their order.
    pub fn moves_since(&self, seen: &mut usize) -> Vec<(PathBuf, PathBuf)> {
        let inner = self.inner();
        let new = inner.moves.get(*seen..).unwrap_or_default().to_vec();
        *seen = inner.moves.len();
        new
    }

    /// Files or folders got another place, or were deleted (without a new place). Call it after it was done.
    pub fn moved(&self, moved: &[(PathBuf, Option<PathBuf>)]) {
        {
            let mut inner = self.inner();
            let inner = &mut *inner;
            for (from, to) in moved {
                let Some(to) = to else { continue };
                inner.moves.push((from.clone(), to.clone()));
                for file in &mut inner.files {
                    let Some(path) = &file.path else { continue };
                    let Some(new) = place_after(path, from, to) else { continue };
                    inner.recent.renamed(&key(path), &key(&new));
                    file.name = file_name(&new);
                    if let Some(text) = &file.text {
                        text.set_path(&new);
                    }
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
        let watch = self.inner().watch.clone();
        if let Some(watch) = watch {
            watch.moved(moved);
        }
        self.0.changed();
    }

    // ---- Files

    /// The open files, in the order of their tabs, side after side; each once.
    pub fn files(&self) -> Vec<FileInfo> {
        let mut inner = self.inner();
        let tabs: Vec<FileId> = inner.sides().all().iter().flat_map(|side| &side.tabs).map(|tab| tab.file).collect();
        let first = tabs.iter().enumerate().filter(|(at, id)| !tabs[..*at].contains(id));
        first.filter_map(|(_, id)| inner.find(*id).map(|file| file.info())).collect()
    }

    pub fn file(&self, id: FileId) -> Option<FileInfo> {
        self.inner().find(id).map(|file| file.info())
    }

    /// The files opened lately, the one used last first. Some are open now.
    pub fn recent_files(&self) -> Vec<PathBuf> {
        self.inner().recent.keys().iter().map(PathBuf::from).collect()
    }

    /// The text of a file, for its views; `None` while it is read, and for a file that is not shown as text.
    pub fn text(&self, id: FileId) -> Option<Arc<TextDocument>> {
        self.inner().find(id)?.text.clone()
    }

    /// Where the cursors of the person are in this file, in bytes, the main one first. The editor tells it after each
    /// input.
    pub fn set_cursors(&self, id: FileId, cursors: Vec<usize>) {
        if let Some(file) = self.inner().find(id) {
            file.cursors = cursors;
        }
    }

    /// Where the cursors of the person are in this file, in bytes, the main one first; empty before the first input.
    pub fn cursors(&self, id: FileId) -> Vec<usize> {
        self.inner().find(id).map(|file| file.cursors.clone()).unwrap_or_default()
    }

    /// The file that the person works in.
    pub fn front(&self) -> Option<FileId> {
        self.inner().sides().now().front
    }

    /// The file to show after the one in front of this side was closed.
    pub(crate) fn next_front(&self, side: SideId) -> Option<FileId> {
        let mut inner = self.inner();
        let goes_to_recent = inner.options.tabs.goes_to_recent;
        let tabs = inner.sides().get(side)?.tabs.clone();
        let last = tabs.last().map(|tab| tab.file);
        if !goes_to_recent {
            return last;
        }
        let Inner { files, recent, .. } = &*inner;
        let has = |file: &&File| tabs.iter().any(|tab| tab.file == file.id);
        let used = |key: &String| files.iter().filter(has).find(|file| file.is_at(key.as_ref())).map(|file| file.id);
        recent.keys().iter().find_map(used).or(last)
    }

    /// The person works in this file now.
    pub fn set_front(&self, id: Option<FileId>) {
        let side = self.side();
        self.bring(side, id, true);
    }

    pub(crate) fn bring(&self, side: SideId, id: Option<FileId>, counts: bool) {
        let left = {
            let mut inner = self.inner();
            let Some(side) = inner.sides().get(side) else { return };
            if side.front == id {
                return;
            }
            let left = side.front;
            match id {
                Some(id) => side.show(id),
                None => side.front = None,
            }
            inner.left(left, id.filter(|_| counts))
        };
        self.left(left);
    }

    fn left(&self, left: Option<FileId>) {
        if let Some(left) = left {
            self.save_by_itself(left);
        }
        self.0.changed();
    }

    /// Brings a file to the front on the way of [`walk`](Self::walk): it does not count as used yet.
    pub fn show(&self, id: FileId) {
        let side = self.side();
        self.bring(side, Some(id), false);
    }

    /// Asks the editor to show an open file, at this line and column from 1, in the side where it has a tab. Also one that
    /// was never saved.
    pub fn go_to(&self, id: FileId, line: Option<u32>, column: Option<u32>) {
        {
            let mut inner = self.inner();
            inner.sides().go_to_file(id);
            inner.ask(id, line, column);
        }
        self.0.changed();
    }

    // ---- Sides

    /// The sides, column after column from the left, each from the top, and whether it stands below the one before. There is
    /// always one.
    pub fn sides(&self) -> Vec<(SideId, bool)> {
        self.inner().sides().all().iter().map(|side| (side.id, side.below)).collect()
    }

    /// The side where the person works.
    pub fn side(&self) -> SideId {
        self.inner().sides().now().id
    }

    /// The person works in this side now.
    pub fn go_to_side(&self, side: SideId) {
        self.change_sides(|sides| sides.go_to(side));
    }

    /// Goes to the side next to the one where the person works. False: there is none.
    pub fn go_from_side(&self, to: Direction) -> bool {
        self.change_sides(|sides| sides.go(to))
    }

    /// Takes the tab in front to the next side, or to the one before, and goes with it. False: there is nowhere to go.
    pub fn take_along(&self, right: bool) -> bool {
        self.change_sides(|sides| sides.take_along(right))
    }

    /// Shows the file in front also in the next column, or in a new side `below` this one. False: no file is open.
    pub fn split(&self, below: bool) -> bool {
        self.change_sides(|sides| {
            let front = sides.now().front;
            match front {
                Some(front) if below => sides.show_below(front),
                Some(front) => sides.show_beside(front),
                None => {}
            }
            front.is_some()
        })
    }

    /// Opens a file in the side to the right of the one where the person works, which is made when there is none.
    pub fn open_beside(&self, path: &Path) -> FileId {
        self.open_or_find(path, false, OpenAt::Beside)
    }

    /// `change` gives whether something is different.
    pub(crate) fn change_sides(&self, change: impl FnOnce(&mut Sides) -> bool) -> bool {
        let left = {
            let mut inner = self.inner();
            let before = inner.sides().now().front;
            if !change(inner.sides()) {
                return false;
            }
            let now = inner.sides().now().front;
            if now == before { None } else { inner.left(before, now) }
        };
        self.left(left);
        true
    }

    /// The files with a tab in this side, in their order, with the tab.
    pub(crate) fn files_of(&self, side: SideId) -> Vec<(FileInfo, Tab)> {
        let mut inner = self.inner();
        let tabs = inner.sides().get(side).map(|side| side.tabs.clone()).unwrap_or_default();
        tabs.into_iter().filter_map(|tab| Some((inner.find(tab.file)?.info(), tab))).collect()
    }

    pub(crate) fn with_sides<R>(&self, work: impl FnOnce(&mut Sides) -> R) -> R {
        work(self.inner().sides())
    }

    pub(crate) fn sides_changed(&self) {
        self.0.changed();
    }

    /// Ctrl+Tab, or Ctrl+Shift+Tab with `back`: the file of this side to show while Ctrl is held.
    pub fn walk(&self, back: bool) -> Option<FileId> {
        let mut inner = self.inner();
        inner.sides();
        let Inner { files, recent, sides, .. } = &mut *inner;
        let side = sides.now();
        let find = |key: &str| files.iter().find(|file| side.has(file.id) && file.is_at(key.as_ref())).map(|file| file.id);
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
        let id = self.open_or_find(path, false, OpenAt::Current(line, column));
        self.inner().sides().now().keep(id);
        id
    }

    /// Opens a file to look at it: its tab gives way to the next one that is opened so, until something is typed in it or it
    /// is [opened](Self::open).
    pub fn open_preview(&self, path: &Path) -> FileId {
        if !self.inner().options.tabs.previews {
            return self.open(path, None, None);
        }
        let has_tab = {
            let mut inner = self.inner();
            let found = inner.files.iter().find(|file| file.held.is_none() && file.is_at(path)).map(|file| file.id);
            let shows_where_open = inner.options.tabs.shows_where_open;
            found.is_some_and(|id| {
                let sides = inner.sides();
                sides.now().has(id) || (shows_where_open && sides.all().iter().any(|side| side.has(id)))
            })
        };
        let id = self.open_or_find(path, false, OpenAt::Current(None, None));
        if !has_tab {
            let mut inner = self.inner();
            let left = inner.sides().now().preview(id);
            // Files with unsaved text are no previews any more.
            if let Some(left) = left.filter(|left| !inner.sides.all().iter().any(|side| side.has(*left))) {
                inner.files.retain(|file| file.id != left);
            }
        }
        id
    }

    /// The same without showing it, for a view beside the editor that works in the same text, such as a comparison. It has
    /// a tab, but the file in front stays there.
    pub fn read_in(&self, path: &Path) -> FileId {
        self.open_or_find(path, false, OpenAt::Background)
    }

    /// Reads a file without a tab, for a small view of it, until [`release`](Self::release). When something is typed in it
    /// or it is opened, it gets a tab.
    pub fn hold(&self, path: &Path) -> FileId {
        self.open_or_find(path, true, OpenAt::Background)
    }

    /// The view that held the file is closed.
    pub fn release(&self, id: FileId) {
        let is_over = self.with(id, |file| {
            let Some(held) = &mut file.held else { return false };
            *held = held.saturating_sub(1);
            *held == 0 && !file.is_unsaved()
        });
        if is_over == Some(true) {
            self.remove(id);
        }
    }

    fn open_or_find(&self, path: &Path, holds: bool, at: OpenAt) -> FileId {
        let (id, reads, left) = {
            let mut inner = self.inner();
            // Settle existing tabs before adding the file, so an open beside puts its first tab in the destination.
            let before = match at {
                OpenAt::Beside => inner.sides().now().front,
                _ => None,
            };
            let open = inner.files.iter_mut().find(|file| file.is_at(path));
            let (id, reads) = match open {
                Some(file) => {
                    file.held = file.held.filter(|_| holds).map(|held| held + 1);
                    // What could not be read is tried again.
                    (file.id, matches!(file.state, State::NotRead(_)))
                }
                None => {
                    let id = inner.add(Some(path.to_owned()), file_name(path));
                    if let Some(file) = inner.find(id).filter(|_| holds) {
                        file.held = Some(1);
                    }
                    (id, true)
                }
            };
            let left = match at {
                OpenAt::Background => None,
                OpenAt::Current(line, column) => {
                    if inner.options.tabs.shows_where_open {
                        inner.sides().go_to_file(id);
                    }
                    inner.ask(id, line, column);
                    None
                }
                OpenAt::Beside => {
                    let below = inner.options.tabs.beside_is_below;
                    inner.sides.open_beside(id, below);
                    if before == Some(id) { None } else { inner.left(before, Some(id)) }
                }
            };
            (id, reads, left)
        };
        if reads {
            self.read(id, None, Actor::Person);
        }
        self.left(left);
        id
    }

    /// For the editor: the files to show in this side now, once.
    pub(crate) fn take_asked(&self, side: SideId) -> Vec<Asked> {
        let mut inner = self.inner();
        let there: Vec<SideId> = inner.sides().all().iter().map(|side| side.id).collect();
        let now = inner.sides().now().id;
        let all = std::mem::take(&mut inner.asked);
        // A side can be gone in the meantime.
        let is_here = |asked: &Asked| asked.side == side || (side == now && !there.contains(&asked.side));
        let (here, other) = all.into_iter().partition(is_here);
        inner.asked = other;
        here
    }

    /// New text without a file.
    pub fn new_file(&self) -> FileId {
        let (id, name, folder, on_save, typing) = {
            let mut inner = self.inner();
            let is_free = |name: &String| inner.files.iter().all(|file| file.path.is_some() || file.name != *name);
            let name = (1..).map(|number| format!("Untitled-{number}")).find(is_free).unwrap_or_default();
            let id = inner.add(None, name.clone());
            inner.ask(id, None, None);
            let (on_save, typing) = (Arc::clone(&inner.options.on_save), Arc::clone(&inner.options.typing));
            (id, name, inner.folders.first().cloned().unwrap_or_default(), on_save, typing)
        };
        let this = self.clone();
        // Its form can come from an .editorconfig, which is read from disk.
        self.run("code-file-new", id, move || {
            let (own, problem) = match on_save(&folder.join(name)) {
                Ok(own) => (own, None),
                Err(problem) => (OnSave::default(), Some(problem)),
            };
            let form = FileForm::of_new_file(own.charset.as_deref(), own.eol.or(own.eol_of_new).unwrap_or(crate::NEW_EOL));
            let text = TextDocument::new("", None);
            text.set_eol(form.eol);
            set_indent(&text, None, &own, &typing);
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
    pub fn reopen_as(&self, id: FileId, encoding: Encoding, by: Actor) -> Result<(), String> {
        let file = self.file(id).ok_or(GONE)?;
        if file.path.is_none() {
            return Err("This text has no file yet.".to_owned());
        }
        if file.unsaved {
            return Err("Save the file first: reading it again loses the unsaved text.".to_owned());
        }
        self.read(id, Some(encoding), by);
        Ok(())
    }

    /// The encoding and the line ends that the next save writes. Until then the file is unsaved.
    pub fn set_form(&self, id: FileId, form: FileForm) {
        self.with(id, |file| {
            if let Some(text) = &file.text {
                text.set_eol(form.eol);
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

    fn read(&self, id: FileId, chosen: Option<Encoding>, by: Actor) {
        let this = self.clone();
        self.run("code-file-read", id, move || this.read_now(id, chosen, by));
    }

    /// Takes the content of the file into the tab, unless the text changes meanwhile.
    fn read_now(&self, id: FileId, chosen: Option<Encoding>, by: Actor) {
        let (path, other, on_save, typing, text) = {
            let mut inner = self.inner();
            let (other, on_save) = (inner.options.other, Arc::clone(&inner.options.on_save));
            let typing = Arc::clone(&inner.options.typing);
            let Some(file) = inner.find(id) else { return };
            let Some(path) = file.path.clone() else { return };
            (path, other, on_save, typing, file.text.clone().map(|text| (text.revision(), text)))
        };
        let stamp = stamp(&path).unwrap_or_default();
        // The text is made here and not under the lock, because a large one takes a while.
        let mut problem = None;
        let (state, text, form, hash) = match read_file(&path, chosen, other) {
            Ok(Found::Text { text: new, viewer }) => {
                let kept = match text {
                    Some((revision, text)) => text.reload(by, revision, &new.text).ok().map(|_| text),
                    None => {
                        let text = TextDocument::new(&new.text, Some(&path));
                        if let Some(language) = associated(&typing, &path) {
                            text.set_language(language);
                        }
                        match on_save(&path) {
                            Ok(own) => set_indent(&text, Some(&path), &own, &typing),
                            Err(why) => problem = Some(why),
                        }
                        Some(text)
                    }
                };
                let Some(kept) = kept else {
                    // Somebody typed meanwhile: the next look finds the other content and asks.
                    self.with(id, |file| file.stamp = None);
                    return;
                };
                kept.set_eol(new.form.eol);
                // The number of exactly what was read; when somebody typed in between, the tab is unsaved.
                let (now, _, version) = kept.to_save();
                let saved = (now.to_string() == new.text).then_some(version);
                (State::Ready(viewer), Some((saved, kept)), Some(new.form), Some(new.hash))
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
            (file.stamp, file.outside, file.later, file.problem) = (stamp, None, None, problem);
            file.read += 1;
            (file.saved, file.text) = text.map_or((None, None), |(saved, text)| (saved, Some(text)));
        });
    }

    // ---- Saving

    /// Saves a file. What is asked while it is being saved follows.
    ///
    /// # Errors
    ///
    /// The text has no file yet: use [`save_as`](Self::save_as).
    pub fn save(&self, id: FileId, by: Actor) -> Result<(), String> {
        if self.file(id).ok_or(GONE)?.path.is_none() {
            return Err("Choose where this text is saved.".to_owned());
        }
        self.start_save(id, Why::AskedBy(by));
        Ok(())
    }

    /// Saves every unsaved file that has a place.
    pub fn save_all(&self, by: Actor) {
        for file in self.files().into_iter().filter(|file| file.unsaved && file.path.is_some()) {
            self.start_save(file.id, Why::AskedBy(by));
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
        let (this, typing) = (self.clone(), Arc::clone(&self.inner().options.typing));
        self.run("code-file-save", id, move || match disk_hash(&path) {
            Ok(there) => {
                let is_free = this.with(id, |file| {
                    if std::mem::replace(&mut file.saving, true) {
                        return false;
                    }
                    (file.name, file.path) = (file_name(&path), Some(path.clone()));
                    if let Some(text) = &file.text {
                        text.set_path(&path);
                        if let Some(language) = associated(&typing, &path) {
                            text.set_language(language);
                        }
                    }
                    // Until it is written, the new file does not have this text.
                    (file.saved, file.hash, file.stamp, file.outside) = (None, there, None, None);
                    true
                });
                if is_free == Some(true) {
                    this.save_now(id, Why::AskedBy(by));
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
                this.start_save(id, Why::AskedBy(by));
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
        self.read(id, None, Actor::Person);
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
            self.read(id, None, Actor::Person);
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
            if let (true, Why::AskedBy(by)) = (file.saving, why) {
                file.save_again = Some(by);
            }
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
                let again = file.save_again.take();
                file.saving = again.is_some();
                again
            });
            let Some(Some(by)) = again else { return };
            why = Why::AskedBy(by);
        }
    }

    fn write(&self, id: FileId, why: Why) -> Result<(), WriteError> {
        let (path, text, mut form, seen, cursors, on_save, watch) = {
            let mut inner = self.inner();
            let watch = inner.watch.clone();
            let on_save = Arc::clone(&inner.options.on_save);
            let Some(file) = inner.find(id) else { return Ok(()) };
            let (Some(path), Some(text), Some(form)) = (file.path.clone(), file.text.clone(), file.form) else {
                return Ok(());
            };
            (path, text, form, file.hash, file.cursors.clone(), on_save, watch)
        };
        let own = on_save(&path).map_err(WriteError::Other)?;
        let (mut content, revision, mut version) = text.to_save();
        // The person chose that files are saved by themselves.
        let (by, typing_at) = match why {
            Why::AskedBy(by) => (by, Vec::new()),
            Why::ByItself => (Actor::Person, cursors),
        };
        let edits = own.edits_on_save(&content.to_string(), &typing_at);
        // When somebody types meanwhile, the text is saved as it is.
        if !edits.is_empty() && text.change(by, "Save", revision, &edits).is_ok() {
            (content, _, version) = text.to_save();
        }
        if let Some(watch) = &watch {
            watch.before_save(&path);
        }
        let chosen = form;
        // Only an .editorconfig changes the line ends of a file.
        if let Some(eol) = own.eol {
            (form.eol, form.is_mixed) = (eol, false);
        }
        let (hash, written) = form::write(&path, &content.to_string(), &form, seen)?;
        if let Some((watch, bytes)) = watch.zip(written) {
            watch.saved(&path, &bytes);
        }
        text.mark_saved(version);
        let stamp = stamp(&path).unwrap_or_default();
        self.with(id, |file| {
            (file.hash, file.stamp, file.saved, file.saved_form) = (Some(hash), stamp, Some(version), Some(form));
            (file.outside, file.later, file.problem, file.refused) = (None, None, None, None);
            // Unless the person chose another form while it was being written.
            if file.form == Some(chosen) {
                file.form = Some(form);
                text.set_eol(form.eol);
            }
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
                if unsaved {
                    file.held = None;
                }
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
        self.keep(false);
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
            let closes_deleted = self.inner().options.tabs.closes_deleted;
            let mut is_over = false;
            let reads = self.with(id, |file| {
                // Saved, read or renamed meanwhile.
                if file.saving || file.stamp != seen || file.path.as_deref() != Some(path.as_path()) {
                    return false;
                }
                file.stamp = now;
                if there.is_none() {
                    // A save makes the file again.
                    (file.outside, file.hash) = (Some(Outside::Gone), None);
                    is_over = closes_deleted && !file.is_unsaved();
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
            if is_over {
                self.remove(id);
            } else if reads == Some(true) {
                self.read_now(id, None, Actor::Person);
            }
        }
    }

    /// Writes the lists when they changed. `is_end`: also where the cursors are.
    fn keep(&self, is_end: bool) {
        let (dir, kept) = {
            let mut inner = self.inner();
            if let Some((_, workspace)) = inner.place.clone() {
                let tabs = inner.tabs_to_keep();
                let is_other = inner.kept.tabs.get(&workspace).map_or(!tabs.sides.is_empty(), |before| *before != tabs);
                if is_other || (is_end && !tabs.sides.is_empty()) {
                    inner.kept.tabs.insert(workspace, tabs);
                    inner.is_to_keep = true;
                }
            }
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
        self.keep(true);
    }
}

impl Inner {
    /// The sides with the files that are open now.
    fn sides(&mut self) -> &mut Sides {
        let open = self.files.iter().filter(|file| file.held.is_none()).map(|file| (file.id, file.is_unsaved()));
        let open: Vec<(FileId, bool)> = open.collect();
        self.sides.settle(&open);
        &mut self.sides
    }

    /// The tabs of files that are on disk.
    fn tabs_to_keep(&mut self) -> KeptSides {
        let mut kept = KeptSides::default();
        self.sides();
        for (number, side) in self.sides.all().iter().enumerate() {
            let mut all = KeptSide { below: side.below, ..KeptSide::default() };
            for tab in &side.tabs {
                let Some(file) = self.files.iter().find(|file| file.id == tab.file) else { continue };
                let Some(path) = file.path.clone() else { continue };
                if side.front == Some(tab.file) {
                    all.front = Some(all.tabs.len());
                }
                let cursor = file.cursors.first().copied().unwrap_or(0);
                all.tabs.push(KeptTab { path, pinned: tab.pinned, preview: tab.preview, cursor });
            }
            if number == self.sides.at() {
                kept.at = kept.sides.len();
            }
            if !all.tabs.is_empty() {
                kept.sides.push(all);
            }
        }
        kept
    }

    /// Opens these tabs again. Gives the files that have to be read, those in front first.
    fn restore(&mut self, kept: KeptSides) -> Vec<FileId> {
        if kept.sides.is_empty() {
            return Vec::new();
        }
        let (mut first, mut later) = (Vec::new(), Vec::new());
        let mut sides = Vec::new();
        for side in kept.sides {
            let (mut tabs, mut front): (Vec<Tab>, _) = (Vec::new(), None);
            for (number, tab) in side.tabs.into_iter().enumerate() {
                let open = self.files.iter().find(|file| file.is_at(&tab.path)).map(|file| file.id);
                let is_front = side.front == Some(number);
                let id = open.unwrap_or_else(|| {
                    let name = file_name(&tab.path);
                    let id = self.add(Some(tab.path), name);
                    if is_front { first.push(id) } else { later.push(id) }
                    id
                });
                if let Some(file) = self.find(id) {
                    file.held = None;
                    if open.is_none() {
                        file.cursors = vec![tab.cursor];
                    }
                }
                if is_front {
                    front = Some(id);
                }
                if !tabs.iter().any(|tab| tab.file == id) {
                    tabs.push(Tab { file: id, pinned: tab.pinned, preview: tab.preview });
                }
            }
            sides.push((side.below, tabs, front));
        }
        self.sides.restore(sides, kept.at);
        first.append(&mut later);
        first
    }

    fn ask(&mut self, id: FileId, line: Option<u32>, column: Option<u32>) {
        let side = self.sides().now().id;
        self.asked.push(Asked { id, side, line, column });
    }

    /// `used` is in front now, and `left` was before. Gives what is saved because it was left.
    fn left(&mut self, left: Option<FileId>, used: Option<FileId>) -> Option<FileId> {
        if let Some(path) = used.and_then(|id| self.find(id)?.path.clone()) {
            self.recent.used(&key(&path));
            self.is_to_keep = true;
        }
        left.filter(|_| self.options.auto_save == AutoSave::OnFocusChange)
    }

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
        self.files.push(File::new(id, path, name));
        id
    }
}
