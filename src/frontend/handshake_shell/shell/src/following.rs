//! The open folders and files follow who is signed in and which workspace is open. Before that the window shows nothing of
//! them. Folders that an earlier version opened on this computer without an account are offered after the first sign-in.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use handshake_app_pages::in_front;
use handshake_app_state_health::Watching;
use handshake_app_state_settings_host::{SettingsHost, Shared};
use handshake_code_arrivals::Arrivals;
use handshake_code_assist_view::CodeHelp;
use handshake_code_editor_explorer::View;
use handshake_code_editor_files::recovery_dir;
use handshake_code_language::Languages;
use handshake_compare_screen::{Comparison, Comparisons};
use handshake_explorer_screen::Signs;
use handshake_kept_saves::Saves;
use handshake_messages::{Messages, Weight};
use handshake_notes_in_tree::NotesInTree;
use handshake_settings_catalogue::{editor, terminal};
use handshake_shell::palmistry::Watch;
use handshake_shell_app::App;
use handshake_shell_backend::Backend;
use handshake_shell_part::{Layout, MotionPreference, PartWaker, WindowKeeper};
use handshake_terminal_part::Door;
use handshake_text_part::OpenFiles;

/// Whose the lists are that an earlier version kept without an account. No account has this id: theirs are longer.
pub(crate) const THIS_COMPUTER: &str = "this-computer";
const NOT_YOURS: &str = "Somebody else's text is not saved in this window. Sign in with that account first, and save it.";

/// The id of the part that shows files.
const TEXT: &str = "text";

/// The account and the workspace whose lists are open; `None` after a log out.
pub(crate) type Owner = Option<(String, String)>;
/// `None` before the first look. Parts compare it with who is signed in, so that no folder reaches another account.
pub(crate) type SharedOwner = Rc<RefCell<Option<Owner>>>;

/// Asks for a frame of the window, from any thread. Before the window is there nothing has to be drawn.
#[derive(Clone, Default)]
pub(crate) struct Waker(Arc<OnceLock<PartWaker>>);

impl Waker {
    pub(crate) fn wake(&self) -> Arc<dyn Fn() + Send + Sync> {
        let waker = Arc::clone(&self.0);
        Arc::new(move || {
            if let Some(waker) = waker.get() {
                waker.wake();
            }
        })
    }
}

/// What shows files beside the editor.
pub(crate) struct FileViews {
    pub(crate) signs: Signs,
    pub(crate) comparisons: Comparisons,
    pub(crate) saves: Saves,
}

impl FileViews {
    fn follow_settings(&self, host: &SettingsHost) -> Result<(), String> {
        let options = host.options();
        self.signs.set_view(View {
            hidden: options.hidden.clone(),
            nesting: options.nesting.clone(),
            compact: options.compact_folders,
            hide_ignored: options.hide_ignored,
            hidden_from_filter: options.hidden_from_search.clone(),
        });
        self.signs.set_choices(options.tree);
        self.saves.set_rules(options.history.clone());
        self.comparisons.set_other_encoding(options.other_encoding);
        self.comparisons.set_choices(handshake_compare_screen::Choices {
            inline: !options.compare.side_by_side,
            hides_unchanged: options.compare.hides_unchanged,
            blanks: !options.compare.ignores_blanks,
        });
        self.comparisons.set_look(editor::look(host.settings(), None)?);
        Ok(())
    }
}

/// Goes around the keeper of the layout, because that is asked after everything that happens in the window.
pub(crate) struct Following {
    pub(crate) keeper: Box<dyn WindowKeeper>,
    pub(crate) backend: Rc<Backend>,
    pub(crate) app: Rc<App>,
    pub(crate) files: OpenFiles,
    pub(crate) terminals: Door,
    pub(crate) owner: SharedOwner,
    /// The one whose work was open left it, and the parts were not told yet.
    pub(crate) left: bool,
    pub(crate) arrivals: Arrivals,
    /// Files from outside the window, which wait until somebody's work is open: path, line and column.
    pub(crate) arrived: Vec<(PathBuf, Option<u32>, Option<u32>)>,
    /// How the window is divided now.
    pub(crate) layout: Option<Layout>,
    /// Such a file was opened, and the person did not go elsewhere since.
    pub(crate) text_in_front: bool,
    /// The workspace and the folder that the terminals were told of.
    pub(crate) project: Option<(String, PathBuf)>,
    /// The open folders that the terminals were told of.
    pub(crate) folders: Vec<PathBuf>,
    pub(crate) waker: Waker,
    /// The crash watcher's connection with the backend.
    pub(crate) watch: Watch,
    /// How it does, for the health page.
    pub(crate) watching: Rc<Cell<Option<Watching>>>,
    pub(crate) settings: Shared,
    /// The state of the settings that the terminals were told of.
    pub(crate) revision: Option<u64>,
    pub(crate) messages: Rc<RefCell<Messages>>,
    pub(crate) languages: Languages,
    pub(crate) typing: CodeHelp,
    pub(crate) file_views: FileViews,
    pub(crate) notes_in_tree: NotesInTree,
}

impl Following {
    fn follow(&mut self) {
        self.follow_owner();
        self.notes_in_tree.follow(&self.backend, self.app.seen().workspace.as_deref());
        let workspace = self.owner.borrow().clone().flatten().map(|(_, workspace)| workspace);
        let folders = self.files.folders();
        let project = workspace.zip(folders.first().cloned());
        if folders != self.folders {
            self.folders.clone_from(&folders);
            self.terminals.set_open_folders(folders);
        }
        if project != self.project {
            self.project.clone_from(&project);
            self.terminals.set_project(project);
        }
        self.follow_settings();
        self.languages.update();
        for problem in self.typing.take_problems() {
            self.messages.borrow_mut().say(Weight::Warning, "Help with typing", problem, Vec::new(), Instant::now());
        }
        let workspace = self.app.seen().workspace.clone();
        for told in self.watch.follow(&self.backend, workspace.as_deref()) {
            // An error stays until the person closes it.
            self.messages.borrow_mut().say(Weight::Error, "Handshake", told, Vec::new(), Instant::now());
        }
        self.watching.set(Some(self.watch.watching()));
    }

    fn follow_settings(&mut self) {
        let mut host = self.settings.borrow_mut();
        let mut told = host.take_told();
        let settings = host.settings();
        if self.revision.replace(settings.revision()) != Some(settings.revision()) {
            match terminal::terminal(settings, handshake_terminal_part::Settings::default().appearance.theme) {
                Ok((terminal, missing)) => {
                    self.terminals.set_settings(terminal);
                    told.extend(missing);
                }
                Err(problem) => told.push(problem),
            }
            if let Err(problem) = handshake_code_choices::follow(&host, &self.files) {
                told.push(problem);
            }
            if let Err(problem) = self.file_views.follow_settings(&host) {
                told.push(problem);
            }
        }
        for told in told {
            self.messages.borrow_mut().say(Weight::Warning, "Settings", told, Vec::new(), Instant::now());
        }
    }

    fn now(&self) -> Owner {
        let account = self.backend.account()?;
        Some((account.account_id.clone(), self.app.seen().workspace.clone()?))
    }

    fn follow_owner(&mut self) {
        let before = self.owner.borrow().clone().flatten();
        let Some(now) = self.now() else {
            // A session that ended by itself is no log out: the open work waits behind the sign-in page.
            if before.is_some() && self.backend.was_logged_out() {
                *self.owner.borrow_mut() = Some(None);
                self.left = true;
                self.files.logged_out();
                self.file_views.comparisons.show(Comparison { title: String::new(), pairs: Vec::new() });
            }
            return;
        };
        if before.as_ref() == Some(&now) {
            return;
        }
        if let Some(before) = before {
            if before.0 != now.0 && self.files.files().iter().any(|file| file.unsaved) {
                if !self.backend.is_leaving() {
                    self.backend.refuse(NOT_YOURS);
                }
                return;
            }
            self.left |= before.0 != now.0;
            self.files.signed_out();
        }
        if let Some(dir) = recovery_dir(&now.0) {
            self.files.belongs_to(dir, &now.1);
        }
        if let Some(dir) = recovery_dir(THIS_COMPUTER) {
            self.files.offer_folders_of(&dir);
        }
        *self.owner.borrow_mut() = Some(Some(now));
    }
}

impl WindowKeeper for Following {
    fn started(&mut self, waker: PartWaker) {
        let _ = self.waker.0.set(waker.clone());
        self.keeper.started(waker);
        self.follow();
    }

    fn motion(&self) -> MotionPreference {
        self.keeper.motion()
    }

    fn is_list(&self, part: &str) -> bool {
        crate::mounted::LISTS.contains(&part)
    }

    fn restore(&mut self) -> Option<Layout> {
        self.follow();
        if !self.is_open() {
            return None;
        }
        let mut layout = self.keeper.restore();
        self.arrived.append(&mut self.arrivals.take());
        if !self.arrived.is_empty() {
            for (path, line, column) in std::mem::take(&mut self.arrived) {
                self.files.open(&path, line, column);
            }
            self.text_in_front = true;
            layout = layout.or_else(|| Some(self.layout.clone().unwrap_or(Layout { share: 0.5, ..Layout::default() })));
        }
        let layout = layout.map(|layout| if self.text_in_front { in_front(layout, TEXT) } else { layout });
        if layout.is_some() {
            self.layout.clone_from(&layout);
        }
        layout
    }

    fn is_open(&self) -> bool {
        let Some(account) = self.backend.account().filter(|_| !self.backend.is_leaving()) else { return false };
        let workspace = self.app.seen().workspace.clone();
        // While the backend is away no workspace counts as open, and the open work stays.
        let owner = self.owner.borrow();
        owner.as_ref().and_then(Option::as_ref).is_some_and(|(of, shown)| {
            *of == account.account_id && workspace.is_none_or(|workspace| workspace == *shown)
        })
    }

    fn person_left(&mut self) -> bool {
        std::mem::take(&mut self.left)
    }

    fn changed(&mut self, layout: &Layout) {
        self.layout = Some(layout.clone());
        self.text_in_front = false;
        self.keeper.changed(layout);
    }

    fn ending(&mut self) {
        self.files.finish();
        self.keeper.ending();
    }
}
