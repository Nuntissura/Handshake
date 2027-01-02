use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc;

use handshake_app_state_health::Program;
use handshake_app_state_settings_host::Shared;
use handshake_health_host::{programs, required, Opened};
use handshake_health_page::MissingPrograms;
use handshake_shell_part::shortcuts::Context;
use handshake_shell_part::{OpenTarget, Part, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree, PartWaker, Place};
use handshake_shortcuts::Shortcuts;
use tokio::runtime::Handle;

use crate::AppPages;

const ID: &str = "missing-programs";

/// The message about missing programs, shown after each start when there are any, and again when more are missing
/// because a folder was opened that holds a program.
struct Notices {
    message: Box<dyn Part>,
    missing: Rc<RefCell<Vec<Program>>>,
    looked: Option<mpsc::Receiver<Vec<Program>>>,
    runtime: Handle,
    opened: Opened,
    /// The folders that were open at the last look.
    looked_with: Option<Vec<PathBuf>>,
    /// The programs that the person was told of.
    told: BTreeSet<String>,
    waker: Option<PartWaker>,
    settings: Shared,
    /// The state of the settings that the shortcuts were taken from.
    revision: Option<u64>,
    shortcuts: Rc<RefCell<Shortcuts>>,
    start_note: Rc<RefCell<Option<String>>>,
}

pub fn part(pages: &AppPages) -> Box<dyn Part> {
    let missing = Rc::new(RefCell::new(Vec::new()));
    let place = Place::Above { width: 560.0, height: 420.0 };
    let page = Box::new(MissingPrograms::new(missing.clone()));
    Box::new(Notices {
        message: handshake_page_view::part(ID, "Programs are missing", place, page),
        missing,
        looked: None,
        runtime: pages.runtime.clone(),
        opened: pages.opened.clone(),
        looked_with: None,
        told: BTreeSet::new(),
        waker: None,
        settings: pages.settings.clone(),
        revision: None,
        shortcuts: pages.shortcuts.clone(),
        start_note: pages.start_note.clone(),
    })
}

impl Notices {
    /// Looks for missing programs, away from the window, at the start and whenever the open folders changed.
    fn look(&mut self) {
        let Some(waker) = self.waker.clone() else { return };
        let opened = (self.opened)();
        if self.looked_with.as_ref() == Some(&opened) {
            return;
        }
        self.looked_with = Some(opened.clone());
        let (sender, looked) = mpsc::channel();
        // An answer to an earlier look finds nobody any more.
        self.looked = Some(looked);
        self.runtime.spawn_blocking(move || {
            let _ = sender.send(required(programs(opened)));
            waker.wake();
        });
    }

    /// The shortcuts of the person, after signing in and after a change in the JSON editor or on another device.
    fn follow_shortcuts(&mut self) {
        let host = self.settings.borrow();
        let settings = host.settings();
        if self.revision.replace(settings.revision()) == Some(settings.revision()) {
            return;
        }
        if let Ok(text) = handshake_settings_catalogue::app::shortcuts(settings) {
            let mut shortcuts = self.shortcuts.borrow_mut();
            if shortcuts.text() != text {
                shortcuts.read(&text);
            }
        }
    }
}

impl Part for Notices {
    fn id(&self) -> &'static str {
        self.message.id()
    }

    fn title(&self) -> String {
        self.message.title()
    }

    fn place(&self) -> Place {
        self.message.place()
    }

    fn started(&mut self, waker: PartWaker) {
        self.follow_shortcuts();
        self.waker = Some(waker.clone());
        self.look();
        self.message.started(waker);
    }

    fn woken(&mut self, context: &mut PartContext<'_>) {
        self.follow_shortcuts();
        if let Some(id) = self.start_note.borrow_mut().take() {
            context.open(OpenTarget::Record { kind: "note".to_owned(), id });
        }
        self.look();
        if let Some(found) = self.looked.as_ref().and_then(|looked| looked.try_recv().ok()) {
            self.looked = None;
            let before = self.told.len();
            self.told.extend(found.iter().map(|program| program.id.to_string()));
            if !found.is_empty() {
                *self.missing.borrow_mut() = found;
            }
            if self.told.len() > before {
                context.show(ID);
            }
        }
        self.message.woken(context);
    }

    fn draw(&mut self, frame: &mut PartFrame<'_>) {
        self.message.draw(frame);
    }

    fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        self.message.input(input, context);
    }

    fn text_focus(&self) -> Option<PartText> {
        self.message.text_focus()
    }

    fn accessibility(&self, tree: &mut PartTree) {
        self.message.accessibility(tree);
    }

    fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) {
        self.message.action(action, context);
    }

    fn key_context(&self) -> Context {
        self.message.key_context()
    }
}
