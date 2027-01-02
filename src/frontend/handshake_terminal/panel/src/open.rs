use std::path::PathBuf;

use handshake_terminal_handover::Refusal;
use handshake_terminal_profiles::{folder_on_this_computer, Profile, Shell as Kind};
use handshake_terminal_screen::Options;
use handshake_terminal_session::{ModelTerminal, ModelTerminalInfo, Opening, OwnTerminal};
use handshake_terminal_tabs::Tabs;
use serde::{Deserialize, Serialize};

use crate::{Label, Location, Shell, Terminal, TerminalId, Terminals};

/// Size of a terminal until the host has laid it out.
const FIRST_SIZE: (u16, u16) = (24, 80);

/// Where a terminal starts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Start {
    pub workspace: String,
    pub folder: PathBuf,
    /// Name of a profile; `None` is the default one.
    pub profile: Option<String>,
}

/// The arrangement to open again the next time. Only where terminals started, nothing of what was typed or shown.
pub type Saved = Tabs<Start>;

impl Terminals {
    /// Opens a terminal in a new tab, which becomes the active one. The focus of the app stays where it is.
    pub fn open(&mut self, start: Start, location: Location) -> Result<TerminalId, String> {
        let terminal = self.start(start, FIRST_SIZE)?;
        let id = self.add(terminal);
        self.tabs.open(id, Label::default(), location);
        Ok(id)
    }

    /// Opens a terminal beside another one, with the same shell, in the folder that one is in.
    pub fn split(&mut self, beside: TerminalId) -> Result<TerminalId, String> {
        let terminal = self.open.get(&beside).ok_or("the terminal is closed")?;
        let Shell::Own(_, start) = &terminal.shell else {
            return Err("the terminal of a model cannot be split".to_owned());
        };
        let mut start = start.clone();
        if let Some(folder) = self.folder(beside) {
            start.folder = folder;
        }
        let terminal = self.start(start, FIRST_SIZE)?;
        let id = self.add(terminal);
        self.tabs.split(beside, id, Label::default());
        Ok(id)
    }

    /// Ends the shell and starts it anew in the folder it was opened in. Name and place in the tabs stay.
    pub fn restart(&mut self, id: TerminalId) -> Result<TerminalId, String> {
        let terminal = self.open.get(&id).ok_or("the terminal is closed")?;
        let Shell::Own(_, start) = &terminal.shell else {
            return Err("the terminal of a model cannot be restarted".to_owned());
        };
        let start = start.clone();
        let size = {
            let state = terminal.state();
            (state.screen.rows() as u16, state.screen.columns() as u16)
        };
        let fresh = self.start(start, size)?;
        let new = self.add(fresh);
        self.tabs.replace(id, new);
        if let Some(old) = self.open.remove(&id) {
            self.end(old);
        }
        Ok(new)
    }

    /// Shows the terminal of a model, only for watching. See [`handshake_terminal_session::model_terminals`].
    pub fn watch(
        &mut self,
        workspace: &str,
        info: &ModelTerminalInfo,
        location: Location,
    ) -> Result<TerminalId, String> {
        let backend = self.backend.clone().ok_or("nobody is signed in")?;
        let screen = self.options(FIRST_SIZE);
        let model = ModelTerminal::watch(&self.runtime, backend, workspace, info, screen, self.changed.clone())
            .map_err(|refusal: Refusal| refusal.to_string())?;
        let id = self.add(Terminal {
            shell: Shell::Model(model, info.model.clone()),
            name: info.title.clone(),
            kind: Kind::Other,
            icon: None,
            color: None,
            search: Default::default(),
            hits: Vec::new(),
            hit: None,
            selecting: false,
        });
        self.tabs.open(id, Label::default(), location);
        Ok(id)
    }

    /// The person's own terminals, to open again later.
    pub fn saved(&self) -> Saved {
        self.tabs.map(|id| match &self.open.get(id)?.shell {
            Shell::Own(_, start) => Some(start.clone()),
            Shell::Model(..) => None,
        })
    }

    /// Opens a saved arrangement with new shells. Returns what could not be opened.
    pub fn restore(&mut self, saved: &Saved) -> Vec<String> {
        let mut problems = Vec::new();
        let tabs = saved.map(|start| match self.start(start.clone(), FIRST_SIZE) {
            Ok(terminal) => Some(self.add(terminal)),
            Err(problem) => {
                problems.push(problem);
                None
            }
        });
        let before = std::mem::replace(&mut self.tabs, tabs);
        for tab in before.all() {
            let mut beside = None;
            for pane in &tab.panes {
                match beside {
                    None => self.tabs.open(pane.terminal, pane.label.clone(), tab.location),
                    Some(beside) => drop(self.tabs.split(beside, pane.terminal, pane.label.clone())),
                }
                beside = Some(pane.terminal);
            }
        }
        problems
    }

    /// The folder a terminal is in, as this computer names it, or the one it started in.
    pub fn folder(&self, id: TerminalId) -> Option<PathBuf> {
        let terminal = self.open.get(&id)?;
        let reported = terminal.state().screen.folder().map(str::to_owned);
        let reported = reported.and_then(|folder| folder_on_this_computer(terminal.kind, &folder));
        reported.filter(|folder| folder.is_absolute()).or_else(|| match &terminal.shell {
            Shell::Own(_, start) => Some(start.folder.clone()),
            Shell::Model(..) => None,
        })
    }

    fn options(&self, (rows, columns): (u16, u16)) -> Options {
        Options { rows, columns, scrollback: self.settings.scrollback, appearance: self.settings.appearance.clone() }
    }

    fn profile(&self, name: Option<&str>) -> Result<Option<Profile>, String> {
        let Some(name) = name else {
            return Ok(self.settings.profiles.default_profile(&self.places));
        };
        let found = self.settings.profiles.all(&self.places).into_iter().find(|profile| profile.name == name);
        found.map(Some).ok_or_else(|| format!("the shell {name} is not on this computer any more"))
    }

    fn start(&self, start: Start, size: (u16, u16)) -> Result<Terminal, String> {
        let backend = self.backend.clone().ok_or("nobody is signed in")?;
        let profile = self.profile(start.profile.as_deref())?;
        let opening = Opening {
            workspace: start.workspace.clone(),
            folder: start.folder.to_str().ok_or("the name of the folder cannot be written as text")?.to_owned(),
            launch: profile.as_ref().map(|profile| profile.launch(&self.places)).transpose()?,
            screen: self.options(size),
        };
        let own = OwnTerminal::open(&self.runtime, backend, opening, self.changed.clone());
        Ok(Terminal {
            shell: Shell::Own(own, start),
            name: profile.as_ref().map_or_else(|| "Terminal".to_owned(), |profile| profile.name.clone()),
            kind: profile.as_ref().map_or(Kind::Other, |profile| profile.shell),
            icon: profile.as_ref().and_then(|profile| profile.icon.clone()),
            color: profile.and_then(|profile| profile.color),
            search: Default::default(),
            hits: Vec::new(),
            hit: None,
            selecting: false,
        })
    }

    fn add(&mut self, terminal: Terminal) -> TerminalId {
        self.last_id += 1;
        let id = TerminalId(self.last_id);
        self.open.insert(id, terminal);
        id
    }
}
