//! The part: the places and the page of the chosen one.

use std::cell::RefCell;
use std::rc::Rc;

use handshake_page_view::{Page, PageView};
use handshake_settings_registry::Place;
use handshake_shell_part::kumihimo::controls::Key;
use handshake_shell_part::kumihimo::geom::Rect;
use handshake_shell_part::shortcuts::{Command, Context};
use handshake_shell_part::{
    OpenTarget, Part, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree, PartWaker,
};

use serde_json::Value;

use crate::places::{Places, PlacesPage};

/// The kind of [`OpenTarget::Record`] that this part opens.
pub const KIND: &str = "settings";

/// The command that shows the settings.
const OPEN: &str = "open_settings";

const PLACES_WIDTH: f32 = 240.0;

/// A place in the settings with what stands there.
pub struct Entry {
    /// Ids on the page begin with it and a dot, or are it.
    pub id: &'static str,
    pub title: &'static str,
    /// 1 for a page under the one before it.
    pub level: u8,
    pub page: Box<dyn Page>,
}

impl Entry {
    pub fn of(place: Place, page: Box<dyn Page>) -> Self {
        Self { id: place.id(), title: place.title(), level: place.above().is_some().into(), page }
    }
}

/// The settings, with these places in this order.
pub fn part(entries: Vec<Entry>) -> Box<dyn Part> {
    let names = entries.iter().map(|entry| (entry.title, entry.level)).collect();
    let places = Rc::new(RefCell::new(Places { names: Rc::new(names), chosen: 0 }));
    let list = PageView::new("settings.list-view", "Places", Box::new(PlacesPage(places.clone()))).beside_another();
    let pages = entries.into_iter().map(|entry| {
        // The id of the view stays apart from the ids on the page.
        let view = format!("{}.view", entry.id);
        (entry.id, PageView::new(&view, entry.title, entry.page).beside_another())
    });
    let pages: Vec<_> = pages.collect();
    let mut runs = vec![OPEN];
    runs.extend(pages.iter().flat_map(|(_, page)| page.runs()));
    Box::new(SettingsPart { places, list, pages, runs, in_page: false, holds: None })
}

struct SettingsPart {
    places: Rc<RefCell<Places>>,
    list: PageView,
    pages: Vec<(&'static str, PageView)>,
    /// The commands of the part and of its pages.
    runs: Vec<&'static str>,
    /// The page has the keyboard, not the list.
    in_page: bool,
    /// Where a button of the pointer went down: until it is up, that one gets the pointer. True: the page.
    holds: Option<bool>,
}

impl SettingsPart {
    fn view(&mut self, page: bool) -> &mut PageView {
        let chosen = self.places.borrow().chosen;
        match self.pages.get_mut(chosen) {
            Some((_, view)) if page => view,
            _ => &mut self.list,
        }
    }
}

impl SettingsPart {
    /// The one with the keyboard.
    fn shown(&self) -> &PageView {
        let page = self.pages.get(self.places.borrow().chosen).filter(|_| self.in_page);
        page.map_or(&self.list, |(_, page)| page)
    }
}

impl Part for SettingsPart {
    fn id(&self) -> &'static str {
        "settings"
    }

    fn title(&self) -> String {
        "Settings".to_owned()
    }

    fn started(&mut self, waker: PartWaker) {
        self.list.started(waker.clone());
        for (_, page) in &mut self.pages {
            page.started(waker.clone());
        }
    }

    fn draw(&mut self, frame: &mut PartFrame<'_>) {
        let (width, height) = frame.size;
        // In a narrow area the page is what matters.
        let left = PLACES_WIDTH.min(width / 3.0);
        let (focused, in_page) = (frame.focused, self.in_page);
        self.list.draw(Rect::xywh(0.0, 0.0, left, height), focused && !in_page, frame);
        let chosen = self.places.borrow().chosen;
        if let Some((_, page)) = self.pages.get_mut(chosen) {
            page.draw(Rect::xywh(left, 0.0, width - left, height), focused && in_page, frame);
        }
    }

    fn runs(&self) -> &[&'static str] {
        &self.runs
    }

    fn run(&mut self, command: &'static Command, args: Option<&Value>, context: &mut PartContext<'_>) -> bool {
        if command.name == OPEN {
            context.show(self.id());
            return true;
        }
        let in_page = self.in_page;
        self.view(in_page).run(command, args, context)
    }

    fn key_context(&self) -> Context {
        self.shown().key_context()
    }

    fn records(&self) -> bool {
        self.shown().records()
    }

    fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        let to_page = match input {
            PartInput::PointerDown { at, .. } => {
                self.in_page = !self.list.contains(*at);
                self.holds = Some(self.in_page);
                self.in_page
            }
            PartInput::PointerUp { at, .. } => self.holds.take().unwrap_or(!self.list.contains(*at)),
            PartInput::PointerMoved { at, .. } | PartInput::Wheel { at, .. } => {
                let to_page = self.holds.unwrap_or(!self.list.contains(*at));
                // The other one no longer has the pointer over it.
                self.view(!to_page).input(&PartInput::PointerLeft, context);
                to_page
            }
            PartInput::PointerLeft | PartInput::Focus(_) => {
                self.list.input(input, context);
                true
            }
            _ => self.in_page,
        };
        let taken = self.view(to_page).input(input, context);
        if let (PartInput::Key { key: Some(Key::Tab), mods, .. }, false) = (input, taken) {
            self.in_page = !self.in_page;
            let to_page = self.in_page;
            self.view(to_page).enter(mods.shift);
        }
    }

    fn text_focus(&self) -> Option<PartText> {
        self.shown().text_focus()
    }

    fn accessibility(&self, tree: &mut PartTree) {
        self.list.accessibility(tree);
        if let Some((_, page)) = self.pages.get(self.places.borrow().chosen) {
            page.accessibility(tree);
        }
    }

    fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) {
        self.in_page = !self.list.action(action, context);
        if self.in_page {
            self.view(true).action(action, context);
        }
    }

    fn open(&mut self, target: &OpenTarget, _: &mut PartContext<'_>) -> bool {
        let OpenTarget::Record { kind, id } = target else { return false };
        // The longest id that it begins with: "settings.notes" is also the start of the pages under it.
        let begins = |page: &str| id.strip_prefix(page).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'));
        let found = self.pages.iter().enumerate().filter(|(_, (page, _))| begins(page));
        let found = found.max_by_key(|(_, (page, _))| page.len()).map(|(at, _)| at);
        let Some(at) = found.filter(|_| kind == KIND) else { return false };
        self.places.borrow_mut().chosen = at;
        self.in_page = true;
        self.pages[at].1.show(id);
        true
    }
}
