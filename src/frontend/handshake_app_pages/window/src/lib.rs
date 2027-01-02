//! Connects the pages of this folder to the settings of the person, for the list of parts of the product window.

mod kept;
mod notices;
mod start;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use handshake_app_state_debug_export::App;
use handshake_app_state_health::Watching;
use handshake_app_state_settings_host::{By, Shared};
use handshake_health_host::{Events, Given, HealthHost, Opened};
use handshake_health_page::HealthPage;
use handshake_page_view::Page;
use handshake_shell_part::{Part, WindowKeeper};
use handshake_shortcuts::Shortcuts;
use handshake_shortcuts_page::ShortcutsPage;
use handshake_work_profiles_page::WorkProfilesPage;
use tokio::runtime::Handle;

use kept::keep;
pub use start::{in_front, StartPages};

/// The pages, all with the one settings host and the one set of shortcuts of the window.
pub struct AppPages {
    pub settings: Shared,
    /// The same as the program gets: every key of the window goes through them.
    pub shortcuts: Rc<RefCell<Shortcuts>>,
    pub runtime: Handle,
    /// The address of the backend.
    pub backend: String,
    /// The folders that are open now.
    pub opened: Opened,
    /// Who is signed in, with the open workspace. The program keeps it up to date.
    pub events: Rc<RefCell<Option<Events>>>,
    pub app: App,
    /// How the crash watcher does. The program keeps it up to date.
    pub watching: Rc<Cell<Option<Watching>>>,
    /// The note that the person starts with, until it is opened. Empty at first.
    pub start_note: Rc<RefCell<Option<String>>>,
}

impl AppPages {
    /// For Settings > Shortcuts.
    pub fn shortcuts(&self) -> Box<dyn Page> {
        let settings = self.settings.clone();
        // The page lets only a person change something.
        let save = move |text: &str| keep(&settings, "handshake.shortcuts", text, By::Person);
        let settings = self.settings.clone();
        let shows = move || settings.borrow().options().settings_screen.start_keys;
        Box::new(ShortcutsPage::new(self.shortcuts.clone(), Box::new(save)).with_start_keys(Box::new(shows)))
    }

    /// For Settings > Work profiles.
    pub fn work_profiles(&self) -> Box<dyn Page> {
        let events = self.events.clone();
        Box::new(WorkProfilesPage::new(Box::new(move || events.borrow().clone()), self.runtime.clone()))
    }

    /// For Settings > Updates and safety.
    pub fn health(&self) -> Box<dyn Page> {
        let (events, settings, watching) = (self.events.clone(), self.settings.clone(), self.watching.clone());
        let given = Given {
            app: self.app,
            backend: self.backend.clone(),
            opened: self.opened.clone(),
            events: Box::new(move || events.borrow().clone()),
            settings: Box::new(move || kept::for_debug_file(settings.borrow().settings())),
            watching: Box::new(move || watching.get()),
        };
        Box::new(HealthPage::new(Box::new(HealthHost::new(given, self.runtime.clone()))))
    }

    /// Around the keeper of the window: brings the page that the person chose to the front at the start.
    pub fn at_start(&self, keeper: Box<dyn WindowKeeper>, pages: StartPages) -> Box<dyn WindowKeeper> {
        Box::new(start::AtStart::new(keeper, self.settings.clone(), pages, self.start_note.clone()))
    }

    /// Shows itself above the others when programs are missing, and gives the window the person's shortcuts. It stands
    /// after the settings in the list of parts.
    pub fn notices(&self) -> Box<dyn Part> {
        notices::part(self)
    }
}
