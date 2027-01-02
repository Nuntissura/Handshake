//! The part: the places and the page of the chosen one.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Instant;

use handshake_app_state_settings_host::{SettingsHost, Shared};
use handshake_page_view::{Page, PageView};
use handshake_settings_registry::{Level, Place};
use handshake_shell_part::kumihimo::controls::Key;
use handshake_shell_part::kumihimo::geom::Rect;
use handshake_shell_part::shortcuts::{Command, Context};
use handshake_shell_part::{
    OpenTarget, Part, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree, PartWaker,
};

use serde_json::Value;

use crate::places::{Places, PlacesPage};
use crate::values::{value_id, ValuesPage, VALUE};

/// The kind of [`OpenTarget::Record`] that this part opens.
pub const KIND: &str = "settings";

/// The id of the [`Entry`] with the settings as JSON.
const JSON: &str = "settings.json";

/// The command that shows the settings.
const OPEN: &str = "open_settings";

const PLACES_WIDTH: f32 = 240.0;

/// A page beside the places of the registry, such as the profiles.
pub struct Entry {
    /// Ids on the page begin with it and a dot, or are it.
    pub id: &'static str,
    pub title: &'static str,
    /// 1 for a page under the one before it.
    pub level: u8,
    pub page: Box<dyn Page>,
}

/// Brings what the settings depend on up to date: who is signed in, the open workspace and its folder.
pub type Bring = Box<dyn FnMut(&mut SettingsHost)>;

/// The settings. `own` are pages of their own, each at a place; the settings of that place stand above it. `more` come
/// after all places.
pub fn part(host: Shared, own: Vec<(Place, Box<dyn Page>)>, more: Vec<Entry>, bring: Bring) -> Box<dyn Part> {
    let used = host.borrow().settings().registry().places();
    let mut own: BTreeMap<Place, Box<dyn Page>> = own.into_iter().collect();
    let all: Vec<Place> = Place::ALL.into_iter().filter(|place| used.contains(place) || own.contains_key(place)).collect();
    let level = |place: &Place| u8::from(place.above().is_some());
    let names = all.iter().map(|place| (place.title(), level(place))).chain(more.iter().map(|entry| (entry.title, entry.level)));
    let places = Rc::new(RefCell::new(Places {
        names: Rc::new(names.collect()),
        ids: all.iter().map(|place| place.id()).chain(more.iter().map(|entry| entry.id)).collect(),
        places: all.clone(),
        chosen: 0,
        typed: String::new(),
        only_changed: false,
        level: Level::Person,
        language: None,
    }));
    let list = PageView::new("settings.list-view", "Places", Box::new(PlacesPage { host: host.clone(), places: places.clone() })).beside_another();
    // The id of the view stays apart from the ids on the page.
    let view = |id: &str, title: &str, page| PageView::new(&format!("{id}.view"), title, page).beside_another();
    let values = |place, under| Box::new(ValuesPage::new(host.clone(), places.clone(), place, under));
    let mut pages: Vec<_> =
        all.into_iter().map(|place| (place.id(), view(place.id(), place.title(), values(Some(place), own.remove(&place))))).collect();
    pages.extend(more.into_iter().map(|entry| (entry.id, view(entry.id, entry.title, entry.page))));
    let found = view("settings.found", "Found in the settings", values(None, None));
    let mut runs = vec![OPEN];
    runs.extend(pages.iter().flat_map(|(_, page)| page.runs()));
    Box::new(SettingsPart { host, bring, places, list, pages, found, runs, in_page: false, holds: None })
}

struct SettingsPart {
    host: Shared,
    bring: Bring,
    places: Rc<RefCell<Places>>,
    list: PageView,
    pages: Vec<(&'static str, PageView)>,
    /// What was searched for.
    found: PageView,
    /// The commands of the part and of its pages.
    runs: Vec<&'static str>,
    /// The page has the keyboard, not the list.
    in_page: bool,
    /// Where a button of the pointer went down: until it is up, that one gets the pointer. True: the page.
    holds: Option<bool>,
}

impl SettingsPart {
    fn view(&mut self, page: bool) -> &mut PageView {
        let (chosen, searches) = (self.places.borrow().chosen, self.places.borrow().searches());
        match self.pages.get_mut(chosen) {
            _ if !page => &mut self.list,
            _ if searches => &mut self.found,
            Some((_, view)) => view,
            None => &mut self.list,
        }
    }

    /// The page at the right.
    fn page(&self) -> Option<&PageView> {
        let places = self.places.borrow();
        if places.searches() { Some(&self.found) } else { self.pages.get(places.chosen).map(|(_, page)| page) }
    }

    /// The one with the keyboard.
    fn shown(&self) -> &PageView {
        self.page().filter(|_| self.in_page).unwrap_or(&self.list)
    }

    /// Takes in what came for the settings. The answer: when it has to be done again.
    fn update(&mut self) -> Option<Instant> {
        let mut host = self.host.borrow_mut();
        (self.bring)(&mut host);
        host.update(Instant::now()).wake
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
        self.found.started(waker);
    }

    fn woken(&mut self, _: &mut PartContext<'_>) {
        self.update();
    }

    fn person_left(&mut self) {
        {
            let mut places = self.places.borrow_mut();
            places.go(0);
            (places.level, places.language) = (Level::Person, None);
        }
        self.in_page = false;
        for view in [&mut self.list, &mut self.found].into_iter().chain(self.pages.iter_mut().map(|(_, page)| page)) {
            view.person_left();
        }
    }

    fn draw(&mut self, frame: &mut PartFrame<'_>) {
        if let Some(wake) = self.update() {
            let wait = wake.saturating_duration_since(Instant::now());
            frame.again = Some(frame.again.map_or(wait, |again| again.min(wait)));
        }
        let (width, height) = frame.size;
        // In a narrow area the page is what matters.
        let left = PLACES_WIDTH.min(width / 3.0);
        let (focused, in_page) = (frame.focused, self.in_page);
        self.list.draw(Rect::xywh(0.0, 0.0, left, height), focused && !in_page, frame);
        self.view(true).draw(Rect::xywh(left, 0.0, width - left, height), focused && in_page, frame);
    }

    fn runs(&self) -> &[&'static str] {
        &self.runs
    }

    fn run(&mut self, command: &'static Command, args: Option<&Value>, context: &mut PartContext<'_>) -> bool {
        if command.name == OPEN {
            context.show(self.id());
            let as_json = self.host.borrow().options().settings_screen.json;
            if let Some(at) = self.pages.iter().position(|(id, _)| as_json && *id == JSON) {
                self.places.borrow_mut().go(at);
            }
            for (_, page) in &mut self.pages {
                page.run(command, args, context);
            }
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
        if let Some(page) = self.page() {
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
        // A setting stands on the page of its place.
        let key = id.strip_prefix(VALUE);
        let place = key.and_then(|key| self.host.borrow().settings().registry().get(key).map(|setting| setting.place.id()));
        let row = key.filter(|_| place.is_some()).map_or_else(|| id.clone(), |key| format!("{}.card", value_id(key)));
        let id = place.unwrap_or(id);
        // The longest id that it begins with: "settings.notes" is also the start of the pages under it.
        let begins = |page: &str| id.strip_prefix(page).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'));
        let found = self.pages.iter().enumerate().filter(|(_, (page, _))| begins(page));
        let found = found.max_by_key(|(_, (page, _))| page.len()).map(|(at, _)| at);
        let Some(at) = found.filter(|_| kind == KIND) else { return false };
        self.places.borrow_mut().go(at);
        self.in_page = true;
        self.pages[at].1.show(&row);
        true
    }
}
