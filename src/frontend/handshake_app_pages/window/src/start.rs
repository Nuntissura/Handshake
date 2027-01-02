use std::cell::RefCell;
use std::rc::Rc;

use handshake_app_state_settings_host::Shared;
use handshake_app_state_start_page::{opening, StartPage};
use handshake_shell_part::{Layout, MotionPreference, PartWaker, WindowKeeper};

/// The parts of the window that show a page to start with.
pub struct StartPages {
    /// For each page that the window has, the id of its part.
    pub pages: Vec<(StartPage, &'static str)>,
    /// The id of the part that opens notes.
    pub notes: Option<&'static str>,
    pub opened_with_file: bool,
    /// Tells the person why something else came than the chosen page.
    pub say: Box<dyn FnMut(String)>,
}

/// Brings the page that the person chose to the front, once, after the settings of the person were read.
pub struct AtStart {
    keeper: Box<dyn WindowKeeper>,
    settings: Shared,
    given: StartPages,
    /// The note to open, for the part that can ask for it.
    note: Rc<RefCell<Option<String>>>,
    waker: Option<PartWaker>,
    step: Step,
}

enum Step {
    /// The settings are not there yet. A saved layout that came already waits.
    Waiting(Option<Layout>),
    /// The saved layout still has to get this part in front, or has to be left out.
    Layout { front: Option<&'static str>, last_tabs: bool },
    Done,
}

impl AtStart {
    pub fn new(keeper: Box<dyn WindowKeeper>, settings: Shared, given: StartPages, note: Rc<RefCell<Option<String>>>) -> Self {
        Self { keeper, settings, given, note, waker: None, step: Step::Waiting(None) }
    }

    /// `None` until the settings can be read.
    fn choice(&self) -> Option<StartPage> {
        let host = self.settings.borrow();
        if host.is_loaded() {
            return handshake_settings_catalogue::app::start_page(host.settings()).ok();
        }
        // Without the settings the window still gets back what was open.
        host.problem().map(|_| StartPage::default())
    }

    fn part(&self, page: &StartPage) -> Option<&'static str> {
        match page {
            StartPage::Note(_) => self.given.notes,
            page => self.given.pages.iter().find(|(known, _)| known == page).map(|(_, part)| *part),
        }
    }

    fn choose(&mut self, choice: &StartPage) -> (Option<&'static str>, bool) {
        let opening = opening(choice, self.given.opened_with_file, |page| self.part(page).is_some());
        if let Some(page) = opening.missing {
            let text = format!("The page at the start, \"{}\", cannot be opened now. What was open last time is shown.", page.label());
            (self.given.say)(text);
        }
        if let Some(StartPage::Note(id)) = &opening.page {
            *self.note.borrow_mut() = Some(id.clone());
            if let Some(waker) = &self.waker {
                waker.wake();
            }
        }
        (opening.page.as_ref().and_then(|page| self.part(page)), opening.last_tabs)
    }
}

impl WindowKeeper for AtStart {
    fn started(&mut self, waker: PartWaker) {
        self.waker = Some(waker.clone());
        self.keeper.started(waker);
    }

    fn motion(&self) -> MotionPreference {
        self.keeper.motion()
    }

    fn restore(&mut self) -> Option<Layout> {
        let came = self.keeper.restore();
        let (front, last_tabs, saved, first) = match &mut self.step {
            Step::Done => return came,
            Step::Layout { front, last_tabs } => (*front, *last_tabs, Some(came?), false),
            Step::Waiting(saved) => {
                if came.is_some() {
                    *saved = came;
                }
                let saved = saved.clone();
                let choice = self.choice()?;
                let (front, last_tabs) = self.choose(&choice);
                (front, last_tabs, saved, true)
            }
        };
        self.step = if saved.is_some() { Step::Done } else { Step::Layout { front, last_tabs } };
        match (saved.filter(|_| last_tabs), front) {
            (Some(layout), Some(part)) => Some(in_front(layout, part)),
            (layout, None) => layout,
            (None, Some(part)) => first.then(|| Layout { beside: vec![part.to_owned()], share: 0.5, focus: part.to_owned() }),
        }
    }

    /// The person works already, so nothing comes in front any more.
    fn changed(&mut self, layout: &Layout) {
        self.step = Step::Done;
        self.keeper.changed(layout);
    }

    fn ending(&mut self) {
        self.keeper.ending();
    }
}

/// The part takes the place of the one that had the keyboard.
pub fn in_front(mut layout: Layout, part: &str) -> Layout {
    if !layout.beside.iter().any(|id| id == part) {
        match layout.beside.iter().position(|id| *id == layout.focus) {
            Some(at) if layout.beside.len() > 1 => layout.beside[at] = part.to_owned(),
            _ => layout.beside.push(part.to_owned()),
        }
    }
    layout.focus = part.to_owned();
    layout
}
