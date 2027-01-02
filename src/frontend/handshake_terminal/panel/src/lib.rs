//! The open terminals of a signed-in person, as the host uses them. Draws nothing and never takes the focus: a host
//! sends keys here while its own terminal view has it.
//!
//! What a terminal shows is private. A host may not put it in its accessibility tree, logs, screenshots for models or
//! crash reports, and passes only the person's own keys and mouse.

mod open;
mod pointer;
mod reading;
mod settings;
mod typing;

use std::collections::BTreeMap;

use handshake_terminal_handover::{Holder, Phase, Rights};
use handshake_terminal_profiles::Places;
use handshake_terminal_screen::{Notice, Screen};
use handshake_terminal_session::{Backend, Changed, Closing, ModelTerminal, OwnTerminal, State};
use handshake_terminal_tabs::Tabs;

pub use handshake_terminal_appearance as appearance;
pub use handshake_terminal_handover as handover;
pub use handshake_terminal_input as input;
pub use handshake_terminal_profiles as profiles;
pub use handshake_terminal_screen as screen;
pub use handshake_terminal_session as session;
pub use handshake_terminal_suggest as suggest;
pub use handshake_terminal_tabs::{Label, Location, Tab, TerminalId};

pub use open::{Saved, Start};
pub use pointer::Pointer;
pub use reading::{Goal, LinkHere, SuggestionJob};
pub use settings::Settings;
pub use typing::Pasted;

enum Shell {
    Own(OwnTerminal, Start),
    Model(ModelTerminal, String),
}

struct Terminal {
    shell: Shell,
    /// Names the shell until a program gives a title.
    name: String,
    kind: profiles::Shell,
    /// Of its profile, until the person gives the terminal its own.
    icon: Option<String>,
    color: Option<String>,
    search: screen::Search,
    hits: Vec<screen::Hit>,
    hit: Option<usize>,
    /// The left button is down for a selection.
    selecting: bool,
}

impl Terminal {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        match &self.shell {
            Shell::Own(own, _) => own.state(),
            Shell::Model(model, _) => model.state(),
        }
    }

    /// False when this person may not type here now.
    fn send(&self, text: String) -> bool {
        match &self.shell {
            Shell::Own(own, _) => {
                own.send(text);
                true
            }
            Shell::Model(model, _) => model.send(text),
        }
    }

    fn may_type(&self) -> bool {
        match &self.shell {
            Shell::Own(..) => true,
            Shell::Model(model, _) => model.phase() == Phase::Holding,
        }
    }

    fn close(self) -> Closing {
        match self.shell {
            Shell::Own(own, _) => own.close(),
            Shell::Model(model, _) => model.close(),
        }
    }
}

/// What to show about the terminal of a model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelStatus {
    pub model: String,
    pub phase: Phase,
    pub holder: Holder,
    pub rights: Rights,
}

/// What to show about a terminal besides its screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub name: String,
    pub shell: profiles::Shell,
    pub icon: Option<String>,
    pub color: Option<String>,
    pub started: bool,
    pub busy: bool,
    pub exit_code: Option<i64>,
    pub problem: Option<String>,
    /// Part of the output is not shown, because it came too fast.
    pub skipped: bool,
    pub folder: Option<String>,
    /// How the last command ended, when the shell tells it.
    pub last_exit: Option<i32>,
    pub model: Option<ModelStatus>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Close {
    Done,
    /// A command is running, and closing stops it. Ask the person, then close with `sure`.
    AskFirst,
}

pub struct Terminals {
    runtime: tokio::runtime::Handle,
    changed: Changed,
    backend: Option<Backend>,
    settings: Settings,
    places: Places,
    tabs: Tabs<TerminalId>,
    open: BTreeMap<TerminalId, Terminal>,
    last_id: u64,
    closing: Vec<Closing>,
}

impl Terminals {
    /// `changed` is called from other threads when something has to be drawn again. It may not bring a window forward.
    pub fn new(runtime: tokio::runtime::Handle, settings: Settings, changed: Changed) -> Self {
        Self {
            runtime,
            changed,
            backend: None,
            settings,
            places: Places::of_this_computer(Vec::new()),
            tabs: Tabs::default(),
            open: BTreeMap::new(),
            last_id: 0,
            closing: Vec::new(),
        }
    }

    /// For a person who signed in. Terminals of an earlier sign-in end.
    pub fn sign_in(&mut self, backend: Backend) {
        self.close_all();
        self.backend = Some(backend);
    }

    /// Ends every terminal. Call it before the sign-in itself ends, so that the backend still takes the closes.
    pub fn sign_out(&mut self) {
        self.close_all();
        self.backend = None;
    }

    /// The folders that are open as projects. No shell is taken from inside them.
    pub fn set_projects(&mut self, folders: Vec<std::path::PathBuf>) {
        self.places.projects = folders;
    }

    pub fn places(&self) -> &Places {
        &self.places
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Applies to open terminals too, except the shell they run.
    pub fn set_settings(&mut self, settings: Settings) {
        for terminal in self.open.values() {
            terminal.state().screen.set_options(settings.scrollback, &settings.appearance);
        }
        self.settings = settings;
    }

    pub fn tabs(&self) -> &Tabs<TerminalId> {
        &self.tabs
    }

    /// To arrange tabs and panes. Opening and closing go through [`Self::open`] and [`Self::close`].
    pub fn arrange(&mut self, change: impl FnOnce(&mut Tabs<TerminalId>)) {
        change(&mut self.tabs);
        // A terminal cannot leave its tabs without being closed.
        let lost: Vec<_> = self.open.keys().copied().filter(|id| self.tabs.find(*id).is_none()).collect();
        for id in lost {
            self.tabs.open(id, Label::default(), Location::Panel);
        }
    }

    /// Reads the screen for drawing. New output waits meanwhile.
    pub fn with_screen<T>(&self, id: TerminalId, read: impl FnOnce(&mut Screen) -> T) -> Option<T> {
        self.open.get(&id).map(|terminal| read(&mut terminal.state().screen))
    }

    pub fn status(&self, id: TerminalId) -> Option<Status> {
        let terminal = self.open.get(&id)?;
        let label = self.tabs.label(id).cloned().unwrap_or_default();
        let model = match &terminal.shell {
            Shell::Own(..) => None,
            Shell::Model(model, name) => Some(ModelStatus {
                model: name.clone(),
                phase: model.phase(),
                holder: model.holder(),
                rights: model.rights(),
            }),
        };
        let state = terminal.state();
        let last_exit = state.screen.commands().rev().find_map(|command| command.exit);
        let title = || state.screen.title().unwrap_or(&terminal.name).to_owned();
        Some(Status {
            name: label.name.unwrap_or_else(title),
            shell: terminal.kind,
            icon: label.icon.or_else(|| terminal.icon.clone()),
            color: label.color.or_else(|| terminal.color.clone()),
            started: state.started,
            busy: state.busy,
            exit_code: state.exit_code,
            problem: state.problem.clone(),
            skipped: state.skipped,
            folder: state.screen.folder().map(str::to_owned),
            last_exit,
            model,
        })
    }

    /// Bells, and text that programs put on the clipboard if the settings allow it.
    pub fn take_notices(&mut self, id: TerminalId) -> Vec<Notice> {
        let mut notices = self.with_screen(id, Screen::take_notices).unwrap_or_default();
        if !self.settings.programs_may_copy {
            notices.retain(|notice| !matches!(notice, Notice::Copy(_)));
        }
        notices
    }

    /// Closing would stop a command of the person, here or in any terminal. For asking before the app ends.
    pub fn busy(&self) -> bool {
        self.open.values().any(|terminal| matches!(terminal.shell, Shell::Own(..)) && terminal.state().busy)
    }

    /// Ends a shell with everything it started, or stops watching a model and gives its terminal back.
    pub fn close(&mut self, id: TerminalId, sure: bool) -> Close {
        let asks = |terminal: &Terminal| matches!(terminal.shell, Shell::Own(..)) && terminal.state().busy;
        if !sure && self.open.get(&id).is_some_and(asks) {
            return Close::AskFirst;
        }
        self.tabs.remove(id);
        if let Some(terminal) = self.open.remove(&id) {
            self.end(terminal);
        }
        Close::Done
    }

    pub fn close_all(&mut self) {
        self.tabs = Tabs::default();
        for (_, terminal) in std::mem::take(&mut self.open) {
            self.end(terminal);
        }
    }

    fn end(&mut self, terminal: Terminal) {
        self.closing.retain(|task| !task.is_finished());
        self.closing.push(terminal.close());
    }

    /// The closes still under way. The app waits for them, for a short time, before it ends.
    pub fn take_closing(&mut self) -> Vec<Closing> {
        std::mem::take(&mut self.closing)
    }

    /// Asks for the terminal of a model; [`Status::model`] tells when it is the person's.
    pub fn take_over(&self, id: TerminalId) -> Result<(), String> {
        match self.open.get(&id).map(|terminal| &terminal.shell) {
            Some(Shell::Model(model, _)) => model.take_over().map_err(|refusal| refusal.to_string()),
            _ => Err("this is not the terminal of a model".to_owned()),
        }
    }

    pub fn give_back(&self, id: TerminalId) {
        if let Some(Shell::Model(model, _)) = self.open.get(&id).map(|terminal| &terminal.shell) {
            model.give_back();
        }
    }
}
