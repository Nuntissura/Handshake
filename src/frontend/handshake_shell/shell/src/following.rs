//! The open folders and files follow who is signed in and which workspace is open. Before that the window shows nothing of
//! them. Folders that an earlier version opened on this computer without an account are offered after the first sign-in.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use handshake_app_state_settings_host::Shared;
use handshake_code_assist_view::CodeHelp;
use handshake_code_editor_files::recovery_dir;
use handshake_code_language::Languages;
use handshake_messages::{Messages, Weight};
use handshake_settings_catalogue::terminal;
use handshake_shell_app::App;
use handshake_shell_backend::Backend;
use handshake_shell_part::{Layout, MotionPreference, PartWaker, WindowKeeper};
use handshake_terminal_part::Door;
use handshake_text_part::OpenFiles;

/// Whose the lists are that an earlier version kept without an account. No account has this id: theirs are longer.
pub(crate) const THIS_COMPUTER: &str = "this-computer";
const NOT_YOURS: &str = "Somebody else's text is not saved in this window. Sign in with that account first, and save it.";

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

/// Goes around the keeper of the layout, because that is asked after everything that happens in the window.
pub(crate) struct Following {
    pub(crate) keeper: Box<dyn WindowKeeper>,
    pub(crate) backend: Rc<Backend>,
    pub(crate) app: Rc<App>,
    pub(crate) files: OpenFiles,
    pub(crate) terminals: Door,
    pub(crate) owner: SharedOwner,
    /// The workspace and the folder that the terminals were told of.
    pub(crate) project: Option<(String, PathBuf)>,
    /// The open folders that the terminals were told of.
    pub(crate) folders: Vec<PathBuf>,
    pub(crate) waker: Waker,
    pub(crate) settings: Shared,
    /// The state of the settings that the terminals were told of.
    pub(crate) revision: Option<u64>,
    pub(crate) messages: Rc<RefCell<Messages>>,
    pub(crate) languages: Languages,
    pub(crate) typing: CodeHelp,
}

impl Following {
    fn follow(&mut self) {
        self.follow_owner();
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
        }
        for told in told {
            self.messages.borrow_mut().say(Weight::Warning, "Settings", told, Vec::new(), Instant::now());
        }
    }

    fn now(&self) -> Owner {
        let account = self.backend.account()?;
        Some((account.account_id.clone(), self.app.seen().workspace.clone()?))
    }

    fn follow_owner(&self) {
        let before = self.owner.borrow().clone().flatten();
        let Some(now) = self.now() else {
            // A session that ended by itself is no log out: the open work waits behind the sign-in page.
            if before.is_some() && self.backend.was_logged_out() {
                *self.owner.borrow_mut() = Some(None);
                self.files.logged_out();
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

    fn restore(&mut self) -> Option<Layout> {
        self.follow();
        if self.is_open() { self.keeper.restore() } else { None }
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

    fn changed(&mut self, layout: &Layout) {
        self.keeper.changed(layout);
    }

    fn ending(&mut self) {
        self.files.finish();
        self.keeper.ending();
    }
}
