//! What all views of files share.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Weak};

use handshake_app_state_settings_host::Shared;
use handshake_backend_editor_store::Words;
use handshake_code_assist::{folder_snippets, Library, Offers, Snippet, Spelling, ToCheck, Unknown, Wake};
use handshake_code_documents::OpenFiles;
use handshake_code_editor_folder_search::Target;
use handshake_code_tools::Target as SnippetTarget;
use handshake_settings_catalogue::{language_name, snippets, spelling, suggestions};
use handshake_settings_values::Settings;
use handshake_text_view_session::{Actor, Mark, MarkKind, TextDocument};
use tokio::runtime::Handle;

use crate::own_words::Right;
use crate::view::ViewHelp;

/// Languages that are text and not code: all of it is checked.
const TEXTS: [&str; 2] = ["", "markdown"];

/// A document whose spelling is checked.
struct Checked {
    id: u64,
    document: Weak<TextDocument>,
    /// The revision that was asked about.
    asked: Option<u64>,
}

/// Work of another thread that comes back to the window's thread.
#[derive(Default)]
struct Arrived {
    library: Option<Library>,
    problems: Vec<String>,
    /// The own words changed, so every text is checked again.
    recheck: bool,
}

struct Own {
    files: OpenFiles,
    runtime: Handle,
    settings: Shared,
    /// The revision of the settings that was taken over.
    revision: Cell<Option<u64>>,
    clipboard: RefCell<Option<String>>,
    wake: Wake,
    right: Right,
    /// The snippets of the editor and the person, without those of the folders.
    own_library: RefCell<Library>,
    library: RefCell<Arc<Library>>,
    offers: Cell<Offers>,
    /// The folders whose snippets were read.
    folders: RefCell<Vec<PathBuf>>,
    spelling: RefCell<Option<Spelling>>,
    checked: RefCell<Vec<Checked>>,
    next: Cell<u64>,
    /// The unknown word that was asked about last, with the words that may be meant.
    meant: RefCell<Option<(String, Option<Vec<String>>)>>,
    arrived: Arc<std::sync::Mutex<Arrived>>,
    problems: RefCell<Vec<String>>,
    /// The language at the cursor of the view that had the keyboard last, and a snippet that was chosen for it.
    front: RefCell<Option<Weak<TextDocument>>>,
    chosen: RefCell<Option<(Snippet, Actor)>>,
}

/// The snippets and the spelling check of the window. A clone is the same one. It stays on the window's thread.
#[derive(Clone)]
pub struct CodeHelp(Rc<Own>);

impl CodeHelp {
    /// `wake` asks for a frame, from any thread.
    pub fn new(
        files: OpenFiles,
        runtime: Handle,
        settings: Shared,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let own = Library::with_built_in();
        Self(Rc::new(Own {
            files,
            runtime,
            settings,
            revision: Cell::default(),
            clipboard: RefCell::default(),
            wake: Arc::new(wake),
            right: Right::default(),
            library: RefCell::new(Arc::new(own.clone())),
            own_library: RefCell::new(own),
            offers: Cell::default(),
            folders: RefCell::default(),
            spelling: RefCell::default(),
            checked: RefCell::default(),
            next: Cell::new(1),
            meant: RefCell::default(),
            arrived: Arc::default(),
            problems: RefCell::default(),
            front: RefCell::default(),
            chosen: RefCell::default(),
        }))
    }

    /// Takes the languages of the spelling check, the words and the snippets from the settings. An error is a sentence for
    /// the person; what was there before stays.
    fn set_settings(&self, settings: &Settings) -> Result<(), String> {
        let (languages, words, library) =
            (spelling::languages(settings)?, spelling::words(settings)?, snippets::library(settings)?);
        self.0.offers.set(suggestions::offers(settings)?);
        let check = match languages.is_empty() {
            true => None,
            false => {
                let right = Arc::new(self.0.right.clone());
                Some(Spelling::new(languages, right, Arc::clone(&self.0.wake))?)
            }
        };
        self.0.right.set_settings(words);
        *self.0.spelling.borrow_mut() = check;
        *self.0.own_library.borrow_mut() = library;
        self.read_folders(true);
        self.recheck();
        Ok(())
    }

    /// Somebody signed in, with the words of this account, or signed out.
    pub fn set_account(&self, words: Option<Words>) {
        self.0.right.set_account(words.clone());
        self.recheck();
        if let Some(words) = words {
            self.with_words(async move { words.load().await });
        }
    }

    /// What went wrong since the last time, for the person. Ask after everything that happens in the window.
    pub fn take_problems(&self) -> Vec<String> {
        std::mem::take(&mut self.0.problems.borrow_mut())
    }

    pub(crate) fn tell(&self, problem: String) {
        self.0.problems.borrow_mut().push(problem);
    }

    /// For one view of a file.
    pub fn view(&self) -> ViewHelp {
        let wake = Arc::clone(&self.0.wake);
        ViewHelp::new(self.clone(), self.library(), wake)
    }

    /// For the list of snippets: it writes in the view that had the keyboard last.
    pub fn snippet_target(&self) -> Box<dyn SnippetTarget> {
        Box::new(self.clone())
    }

    fn with_words(&self, work: impl std::future::Future<Output = Result<(), String>> + Send + 'static) {
        let (arrived, wake) = (Arc::clone(&self.0.arrived), Arc::clone(&self.0.wake));
        self.0.runtime.spawn(async move {
            let done = work.await;
            {
                let mut arrived = arrived.lock().unwrap_or_else(|error| error.into_inner());
                arrived.recheck = true;
                arrived.problems.extend(done.err());
            }
            wake();
        });
    }

    fn recheck(&self) {
        self.0.checked.borrow_mut().iter_mut().for_each(|checked| checked.asked = None);
        (self.0.wake)();
    }

    pub(crate) fn library(&self) -> Arc<Library> {
        Arc::clone(&self.0.library.borrow())
    }

    pub(crate) fn offers(&self) -> Offers {
        self.0.offers.get()
    }

    pub(crate) fn clipboard(&self) -> Option<String> {
        self.0.clipboard.borrow().clone()
    }

    /// Before something is inserted that can have the text of the clipboard in it.
    pub(crate) fn set_clipboard(&self, text: Option<String>) {
        self.0.clipboard.replace(text);
    }

    /// The snippet that was chosen in the list has the text of the clipboard in it.
    pub(crate) fn chosen_uses_clipboard(&self) -> bool {
        self.0.chosen.borrow().as_ref().is_some_and(|(snippet, _)| snippet.body.contains("CLIPBOARD"))
    }

    fn follow_settings(&self) {
        let host = self.0.settings.borrow();
        let settings = host.settings();
        if self.0.revision.replace(Some(settings.revision())) != Some(settings.revision()) {
            let done = self.set_settings(settings);
            self.0.problems.borrow_mut().extend(done.err());
        }
    }

    /// The opened folder that a file is in. Of two around it the inner one counts.
    pub(crate) fn folder_of(&self, file: &Path) -> Option<PathBuf> {
        let folders = self.0.files.folders();
        folders.into_iter().filter(|folder| file.starts_with(folder)).max_by_key(|folder| folder.components().count())
    }

    /// Opens the place that a line of search results stands for. False: no folder is open.
    pub(crate) fn open(&self, target: Target) -> bool {
        let (files, folders) = (self.0.files.clone(), self.0.files.folders());
        let Some(first) = folders.first().cloned() else { return false };
        // With several folders, the one that has the file. That is looked up on disk.
        self.0.runtime.spawn_blocking(move || {
            let folder = folders.into_iter().find(|folder| folder.join(&target.name).is_file()).unwrap_or(first);
            let number = |number: usize| u32::try_from(number + 1).ok();
            files.open(&folder.join(&target.name), number(target.line), number(target.column));
        });
        true
    }

    /// Reads the snippets of the opened folders, when other folders are open than before.
    fn read_folders(&self, again: bool) {
        let folders = self.0.files.folders();
        if !again && *self.0.folders.borrow() == folders {
            return;
        }
        self.0.folders.replace(folders.clone());
        let mut library = self.0.own_library.borrow().clone();
        let (arrived, wake) = (Arc::clone(&self.0.arrived), Arc::clone(&self.0.wake));
        self.0.runtime.spawn_blocking(move || {
            let wrong: Vec<String> =
                folders.iter().flat_map(|folder| folder_snippets(folder, &mut library)).collect();
            {
                let mut arrived = arrived.lock().unwrap_or_else(|error| error.into_inner());
                arrived.library = Some(library);
                arrived.problems.extend(wrong);
            }
            wake();
        });
    }

    /// Before each frame of a view: takes what the threads made, and has this text checked when it is another one.
    pub(crate) fn frame(&self, document: &Arc<TextDocument>) {
        self.follow_settings();
        self.read_folders(false);
        let arrived = std::mem::take(&mut *self.0.arrived.lock().unwrap_or_else(|error| error.into_inner()));
        if let Some(library) = arrived.library {
            self.0.library.replace(Arc::new(library));
        }
        self.0.problems.borrow_mut().extend(arrived.problems);
        if arrived.recheck {
            self.recheck();
        }
        let spelling = self.0.spelling.borrow();
        let Some(spelling) = &*spelling else {
            // Switched off: the marks go.
            self.0.checked.borrow_mut().drain(..).filter_map(|checked| checked.document.upgrade()).for_each(clear);
            return;
        };
        for found in spelling.take() {
            self.take(found);
        }
        let mut checked = self.0.checked.borrow_mut();
        checked.retain(|checked| checked.document.strong_count() > 0);
        let index = checked.iter().position(|checked| checked.document.as_ptr() == Arc::as_ptr(document));
        let index = index.unwrap_or_else(|| {
            let id = self.0.next.replace(self.0.next.get() + 1);
            checked.push(Checked { id, document: Arc::downgrade(document), asked: None });
            checked.len() - 1
        });
        let revision = document.revision();
        if checked[index].asked != Some(revision) {
            checked[index].asked = Some(revision);
            let document = Arc::clone(document);
            spelling.check(checked[index].id, move || to_check(&document));
        }
    }

    fn take(&self, found: Unknown) {
        match found {
            Unknown::Words { document, revision, words } => {
                let checked = self.0.checked.borrow();
                let own = checked.iter().find(|checked| checked.id == document);
                let Some(own) = own.and_then(|checked| checked.document.upgrade()) else { return };
                let mark =
                    |range| Mark { range, kind: MarkKind::Spelling, message: "This word is in no word list.".to_owned() };
                // Refused when the text changed since: then it is being checked again.
                let _ = own.set_marks(MarkKind::Spelling, revision, words.into_iter().map(mark).collect());
            }
            Unknown::Meant { word, proposed } => {
                let mut meant = self.0.meant.borrow_mut();
                if let Some((_, found)) = meant.as_mut().filter(|(asked, _)| *asked == word) {
                    *found = Some(proposed);
                }
            }
            Unknown::Failed(problem) => self.0.problems.borrow_mut().push(problem),
        }
    }

    /// The words that may be meant, when they are known. Otherwise they are looked up, and a frame follows.
    pub(crate) fn meant(&self, word: &str) -> Option<Vec<String>> {
        let mut meant = self.0.meant.borrow_mut();
        if let Some((_, found)) = meant.as_ref().filter(|(asked, _)| asked == word) {
            return found.clone();
        }
        if let Some(spelling) = &*self.0.spelling.borrow() {
            spelling.suggest(word);
            *meant = Some((word.to_owned(), None));
        }
        None
    }

    /// Whether somebody is signed in, whose words these are.
    pub(crate) fn can_add(&self) -> bool {
        self.0.right.account().is_some()
    }

    pub(crate) fn add_word(&self, word: String) {
        if let Some(words) = self.0.right.account() {
            self.with_words(async move { words.add(&word).await });
        }
    }

    /// This view has the keyboard.
    pub(crate) fn in_front(&self, document: &Arc<TextDocument>) {
        self.0.front.replace(Some(Arc::downgrade(document)));
    }

    /// The snippet that was chosen for this view in the list.
    pub(crate) fn take_chosen(&self, document: &Arc<TextDocument>) -> Option<(Snippet, Actor)> {
        let front = self.0.front.borrow();
        let is_front = front.as_ref().is_some_and(|front| front.as_ptr() == Arc::as_ptr(document));
        if is_front { self.0.chosen.take() } else { None }
    }
}

fn clear(document: Arc<TextDocument>) {
    let _ = document.set_marks(MarkKind::Spelling, document.revision(), Vec::new());
}

/// On the thread of the check.
fn to_check(document: &TextDocument) -> Option<ToCheck> {
    let (text, revision) = document.text();
    let whole = 0..text.len_bytes();
    let parts = if TEXTS.contains(&document.language().id) {
        vec![whole]
    } else {
        document.quiet_parts(whole).into_iter().map(|part| part.range).collect()
    };
    // Changed in between: the next frame asks again.
    (document.revision() == revision).then(|| ToCheck { revision, text: text.to_string(), parts })
}

impl SnippetTarget for CodeHelp {
    fn snippets(&self) -> Vec<Snippet> {
        let front = self.0.front.borrow().as_ref().and_then(Weak::upgrade);
        let Some(document) = front else { return Vec::new() };
        self.library().for_language(language_name(document.language())).cloned().collect()
    }

    fn insert(&mut self, snippet: &Snippet, by: Actor) -> Result<(), String> {
        self.0.chosen.replace(Some((snippet.clone(), by)));
        (self.0.wake)();
        Ok(())
    }
}
