use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc;

use handshake_app_state_health::Program;
use handshake_app_state_settings_host::Shared;
use handshake_health_host::{programs, required};
use handshake_health_page::MissingPrograms;
use handshake_shell_part::shortcuts::Context;
use handshake_shell_part::{OpenTarget, Part, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree, PartWaker, Place};
use handshake_shortcuts::Shortcuts;
use tokio::runtime::Handle;

use crate::AppPages;

const ID: &str = "missing-programs";

/// The message about missing programs, shown once after each start when there are any.
struct Notices {
    message: Box<dyn Part>,
    missing: Rc<RefCell<Vec<Program>>>,
    looked: Option<mpsc::Receiver<Vec<Program>>>,
    look: Option<(Handle, Vec<std::path::PathBuf>)>,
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
        look: Some((pages.runtime.clone(), pages.opened.clone())),
        settings: pages.settings.clone(),
        revision: None,
        shortcuts: pages.shortcuts.clone(),
        start_note: pages.start_note.clone(),
    })
}

impl Notices {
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
        if let Some((runtime, opened)) = self.look.take() {
            let (sender, looked) = mpsc::channel();
            self.looked = Some(looked);
            let waker = waker.clone();
            runtime.spawn_blocking(move || {
                let _ = sender.send(required(programs(opened)));
                waker.wake();
            });
        }
        self.message.started(waker);
    }

    fn woken(&mut self, context: &mut PartContext<'_>) {
        self.follow_shortcuts();
        if let Some(id) = self.start_note.borrow_mut().take() {
            context.open(OpenTarget::Record { kind: "note".to_owned(), id });
        }
        if let Some(found) = self.looked.as_ref().and_then(|looked| looked.try_recv().ok()) {
            self.looked = None;
            if !found.is_empty() {
                *self.missing.borrow_mut() = found;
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
