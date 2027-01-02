use std::collections::BTreeSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

use handshake_shell_part::backend::{AuthenticatedContext, Backend};
use handshake_shell_part::{Closing, PartContext};
use handshake_terminal_panel::session;
use handshake_terminal_panel::suggest::Programs;
use handshake_terminal_panel::{LinkHere, Location, Settings, Start, TerminalId, Terminals};
use handshake_terminal_view::{Glyphs, Grid};
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::tree::{Interaction, Panel};

use crate::deed::Deed;
use crate::door::{Door, Order, Project};
use crate::pane::Hold;
use crate::sheet::Sheet;
use crate::suggest::Suggestions;

/// The shells get this long to end when the app ends.
const LAST_WAIT: Duration = Duration::from_secs(1);

/// A terminal as it was drawn last.
pub(crate) struct Shown {
    pub terminal: TerminalId,
    pub grid: Grid,
    pub cursor: Rect,
}

pub(crate) struct TerminalPart {
    pub runtime: tokio::runtime::Handle,
    pub door: Door,
    pub terminals: Terminals,
    pub project: Option<Project>,
    /// All that are open.
    pub folders: Vec<PathBuf>,
    /// Whose terminals these are.
    account: Option<Arc<AuthenticatedContext>>,
    /// The first terminal opens by itself, once for each sign-in.
    first_opened: bool,
    /// Exists as long as the part; then a log out waits for its terminals.
    alive: Option<Rc<()>>,
    pub shown: Vec<Shown>,
    pub glyphs: Glyphs,
    pub panel: Panel,
    pub interaction: Interaction,
    pub revision: u64,
    pub size: (f32, f32),
    pub sheet: Option<Sheet>,
    /// The keys go to the sheet and not to the terminal. The find bar can stay open without them.
    pub sheet_has_keys: bool,
    pub suggestions: Option<Suggestions>,
    pub programs: Arc<OnceLock<Programs>>,
    /// What an input method is writing.
    pub composing: String,
    pub hold: Hold,
    pub pointer: Option<Point>,
    pub turned: f32,
    pub scrolled_at: Option<Instant>,
    /// The link that is underlined, or that the menu was opened on.
    pub link: Option<(TerminalId, LinkHere)>,
    pub typed_at: Instant,
    pub bells: BTreeSet<TerminalId>,
    /// Text of a program for the clipboard, which the window takes only while the person does something.
    pub to_copy: Option<String>,
    pub focused: bool,
    /// The terminal that was told that it has the keyboard.
    told: Option<TerminalId>,
    /// Why something did not work, until the next key.
    pub said: Option<String>,
    pub may_close: bool,
}

impl TerminalPart {
    pub fn new(runtime: tokio::runtime::Handle, settings: Settings, door: Door) -> Self {
        let changed = door.clone();
        let terminals = Terminals::new(runtime.clone(), settings, Arc::new(move || changed.wake()));
        Self {
            runtime,
            door,
            terminals,
            project: None,
            folders: Vec::new(),
            account: None,
            first_opened: false,
            alive: None,
            shown: Vec::new(),
            glyphs: Glyphs::default(),
            panel: Panel::default(),
            interaction: Interaction::default(),
            revision: 0,
            size: (1.0, 1.0),
            sheet: None,
            sheet_has_keys: false,
            suggestions: None,
            programs: Arc::default(),
            composing: String::new(),
            hold: Hold::default(),
            pointer: None,
            turned: 0.0,
            scrolled_at: None,
            link: None,
            typed_at: Instant::now(),
            bells: BTreeSet::new(),
            to_copy: None,
            focused: false,
            told: None,
            said: None,
            may_close: false,
        }
    }

    pub fn signed_in(&self) -> bool {
        self.account.is_some()
    }

    /// Terminals of an earlier sign-in end.
    pub fn follow_sign_in(&mut self, backend: &Backend) {
        if self.alive.is_none() {
            let alive = Rc::new(());
            let (part, door) = (Rc::downgrade(&alive), self.door.clone());
            // Before a log out, because the backend takes the closes only from somebody who is signed in.
            backend.store_first(move || match part.upgrade() {
                Some(_) => door.close_all(),
                None => mpsc::channel().1,
            });
            self.alive = Some(alive);
        }
        let account = backend.account();
        if account.as_ref().map(Arc::as_ptr) == self.account.as_ref().map(Arc::as_ptr) {
            return;
        }
        self.close_sheet();
        (self.first_opened, self.to_copy, self.said) = (false, None, None);
        // The yes to closing counted for the programs of this login only.
        self.may_close = false;
        if let Some(account) = &account {
            self.terminals.sign_in(session::Backend::new(backend.address(), Arc::clone(account)));
        } else {
            self.terminals.sign_out();
            self.project = None;
        }
        self.account = account;
    }

    pub fn take_orders(&mut self) {
        for order in self.door.take() {
            match order {
                Order::Project(project) => {
                    self.project = project;
                    self.keep_out();
                }
                Order::Folders(folders) => {
                    self.folders = folders;
                    self.keep_out();
                }
                Order::Settings(settings) => self.terminals.set_settings(*settings),
                Order::Run(text) => self.run_here(|terminals, terminal| terminals.run(terminal, &text)),
                Order::RunFile(file) => self.run_here(|terminals, terminal| terminals.run_file(terminal, &file)),
                Order::OpenAt(folder) => self.open(None, Some(folder)),
                Order::CloseAll(done) => {
                    self.close_sheet();
                    self.terminals.close_all();
                    let closing = self.terminals.take_closing();
                    self.runtime.spawn(async move {
                        for task in closing {
                            let _ = task.await;
                        }
                        let _ = done.send(());
                    });
                }
            }
        }
        if self.signed_in() && !self.first_opened && self.project.is_some() {
            self.first_opened = true;
            if self.terminals.tabs().is_empty() {
                self.open(None, None);
            }
        }
    }

    /// No shell comes from the open folders.
    fn keep_out(&mut self) {
        let first = self.project.iter().map(|project| &project.folder);
        self.terminals.set_projects(first.chain(&self.folders).cloned().collect());
    }

    pub fn open(&mut self, profile: Option<String>, folder: Option<PathBuf>) {
        let Some(project) = &self.project else {
            self.said = Some("Open a project first: a terminal starts in its folder.".to_owned());
            return;
        };
        let folder = folder.unwrap_or_else(|| project.folder.clone());
        let start = Start { workspace: project.workspace.clone(), folder, profile };
        self.first_opened = true;
        if let Err(problem) = self.terminals.open(start, Location::Panel) {
            self.said = Some(format!("The terminal did not open: {problem}"));
        }
    }

    /// In the terminal in front, or in a new one while that one is busy, has ended or is a model's.
    pub fn run_here(&mut self, run: impl Fn(&Terminals, TerminalId) -> bool) {
        self.said = None;
        let free = self.terminals.tabs().active().filter(|front| {
            let status = self.terminals.status(*front);
            status.is_some_and(|status| !status.busy && status.model.is_none() && status.exit_code.is_none())
        });
        if free.is_none() {
            self.open(None, None);
            if self.said.is_some() {
                return;
            }
        }
        if let Some(terminal) = self.terminals.tabs().active() {
            if !run(&self.terminals, terminal) {
                self.said = Some("It cannot be run in this terminal.".to_owned());
            }
        }
    }

    /// Programs can ask to hear whether their terminal has the keyboard.
    pub fn tell_focus(&mut self) {
        let now = self.terminals.tabs().active().filter(|_| self.focused && !self.sheet_has_keys);
        if now != self.told {
            if let Some(before) = self.told {
                self.terminals.focus_changed(before, false);
            }
            if let Some(now) = now {
                self.terminals.focus_changed(now, true);
                self.typed_at = Instant::now();
            }
            self.told = now;
            self.composing.clear();
        }
    }

    pub fn open_sheet(&mut self, sheet: Sheet) {
        self.close_sheet();
        (self.sheet, self.sheet_has_keys, self.suggestions) = (Some(sheet), true, None);
    }

    pub fn close_sheet(&mut self) {
        if self.sheet.take().is_some_and(|sheet| sheet.is_find()) {
            if let Some(front) = self.terminals.tabs().active() {
                self.terminals.end_find(front);
            }
        }
        self.sheet_has_keys = false;
    }

    /// Carries out what was chosen in the sheet.
    pub fn take_from_sheet(&mut self, context: &mut PartContext<'_>) {
        let deeds = self.sheet.as_ref().map(Sheet::take).unwrap_or_default();
        for deed in deeds {
            if !matches!(deed, Deed::Find(_) | Deed::FindNext { .. }) {
                self.close_sheet();
            }
            self.done(deed, context);
        }
    }

    pub fn close_asked(&mut self) -> Closing {
        if self.may_close || !self.terminals.busy() {
            return Closing::Ready;
        }
        let question = "A command still runs in a terminal. Closing Handshake stops it.".to_owned();
        let answers = vec![("Keep it open", Deed::Nothing), ("Close", Deed::CloseWindow)];
        self.open_sheet(Sheet::question(question, answers));
        Closing::Asks
    }
}

impl Drop for TerminalPart {
    /// No shell stays behind: each close is given to the backend, which gets a moment for it.
    fn drop(&mut self) {
        self.terminals.close_all();
        let closing = self.terminals.take_closing();
        let end = Instant::now() + LAST_WAIT;
        while closing.iter().any(|task| !task.is_finished()) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
