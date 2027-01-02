//! The part of the window: three pages beside and below each other, the keys, and what comes from outside.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use handshake_code_programs::debug::Step;
use handshake_page_view::PageView;
use handshake_shell_part::kumihimo::controls::{Key, Mods};
use handshake_shell_part::kumihimo::geom::{Point, Rect};
use handshake_shell_part::{
    OpenTarget, Part, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree, PartWaker,
};

use crate::results::ResultsPage;
use crate::source::SourcePage;
use crate::state::{Home, State};
use crate::steer::SteerPage;

/// Narrower than this the pages stand below each other.
const NARROW: f32 = 760.0;
const PAGES: usize = 3;

/// The part for running and debugging.
pub fn part(home: Home) -> Box<dyn Part> {
    let state = Rc::new(RefCell::new(State::new(home)));
    let pages = [
        PageView::new("debug.steer", "Run and debug", Box::new(SteerPage::new(state.clone()))),
        PageView::new("debug.source", "Source", Box::new(SourcePage(state.clone()))),
        PageView::new("debug.results", "Console, problems and output", Box::new(ResultsPage::new(state.clone()))),
    ];
    Box::new(DebugPart { state, pages, focus: 0, over: None, held: 0 })
}

struct DebugPart {
    state: Rc<RefCell<State>>,
    pages: [PageView; PAGES],
    /// The page with the keyboard.
    focus: usize,
    /// The page under the pointer, which keeps it while a button is down.
    over: Option<usize>,
    held: u32,
}

/// The page with what is started, the source, and what programs write.
fn areas(whole: Rect) -> [Rect; PAGES] {
    let (width, height) = (whole.w(), whole.h());
    let part = |x: f32, y: f32, w: f32, h: f32| Rect::xywh(width * x, height * y, width * w, height * h);
    if width < NARROW {
        [part(0.0, 0.0, 1.0, 0.4), part(0.0, 0.4, 1.0, 0.32), part(0.0, 0.72, 1.0, 0.28)]
    } else {
        [part(0.0, 0.0, 0.4, 1.0), part(0.4, 0.0, 0.6, 0.62), part(0.4, 0.62, 0.6, 0.38)]
    }
}

impl DebugPart {
    fn page_at(&self, at: Point) -> Option<usize> {
        self.pages.iter().position(|page| page.contains(at))
    }

    fn own_key(&mut self, key: Key, mods: Mods) -> bool {
        let mut state = self.state.borrow_mut();
        let done = match (key, mods.command, mods.shift, mods.alt) {
            (Key::F(5), false, false, false) => state.start_or_go_on(),
            (Key::F(5), true, false, false) => state.start(false),
            (Key::F(5), false, true, false) => state.session().map(|session| session.stop()),
            (Key::F(5), true, true, false) => state.session().map(|session| session.restart()),
            (Key::F(9), false, false, false) => {
                let line = state.line;
                state.toggle_breakpoint(line)
            }
            (Key::F(10), false, false, false) => state.step(Step::Over),
            (Key::F(11), false, false, false) => state.step(Step::Into),
            (Key::F(11), false, true, false) => state.step(Step::Out),
            (Key::Char('b' | 'B'), true, true, false) => state.build(),
            (Key::PageDown, true, false, false) => {
                self.focus = (self.focus + 1) % PAGES;
                Ok(())
            }
            (Key::PageUp, true, false, false) => {
                self.focus = (self.focus + PAGES - 1) % PAGES;
                Ok(())
            }
            _ => return false,
        };
        if let Err(why) = done {
            state.tell(why);
        }
        true
    }

    fn files(&mut self, paths: &[std::path::PathBuf]) {
        let Some(path) = paths.first() else { return };
        let mut state = self.state.borrow_mut();
        let done = if path.is_dir() { state.open_folder(path) } else { state.show_file(path, 0) };
        if let Err(why) = done {
            state.tell(why);
        }
    }
}

impl Part for DebugPart {
    fn id(&self) -> &'static str {
        "debug"
    }

    fn title(&self) -> String {
        "Run and debug".to_owned()
    }

    fn started(&mut self, waker: PartWaker) {
        self.pages.iter_mut().for_each(|page| page.started(waker.clone()));
    }

    fn draw(&mut self, frame: &mut PartFrame<'_>) {
        let (focused, areas) = (frame.focused, areas(frame.area()));
        for (at, (page, area)) in self.pages.iter_mut().zip(areas).enumerate() {
            page.draw(area, focused && at == self.focus, frame);
        }
    }

    fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        let page = match input {
            PartInput::Key { key: Some(key), mods, .. } if self.own_key(*key, *mods) => return,
            PartInput::Files { paths, .. } => return self.files(paths),
            PartInput::PointerMoved { at, .. } | PartInput::PointerDown { at, .. } if self.held == 0 => {
                let over = self.page_at(*at);
                if let Some(before) = self.over.filter(|before| Some(*before) != over) {
                    self.pages[before].input(&PartInput::PointerLeft, context);
                }
                self.over = over;
                over
            }
            PartInput::PointerMoved { .. } | PartInput::PointerDown { .. } | PartInput::PointerUp { .. } => self.over,
            PartInput::PointerLeft => self.over.take(),
            PartInput::Wheel { at, .. } => self.page_at(*at),
            _ => Some(self.focus),
        };
        match input {
            PartInput::PointerDown { .. } => {
                self.held += 1;
                if let Some(page) = page.filter(|page| *page != self.focus) {
                    self.pages[self.focus].input(&PartInput::Focus(false), context);
                    self.focus = page;
                }
            }
            PartInput::PointerUp { .. } => self.held = self.held.saturating_sub(1),
            _ => {}
        }
        if let Some(page) = page {
            self.pages[page].input(input, context);
        }
    }

    fn text_focus(&self) -> Option<PartText> {
        self.pages[self.focus].text_focus()
    }

    fn accessibility(&self, tree: &mut PartTree) {
        self.pages.iter().for_each(|page| page.accessibility(tree));
    }

    fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) {
        for at in 0..PAGES {
            if self.pages[at].action(action, context) {
                self.focus = at;
                return;
            }
        }
    }

    fn open(&mut self, target: &OpenTarget, _context: &mut PartContext<'_>) -> bool {
        let OpenTarget::File { path, line, .. } = target else { return false };
        let line = line.map_or(0, |line| line.saturating_sub(1) as usize);
        let mut state = self.state.borrow_mut();
        let opened = if Path::new(path).is_dir() { state.open_folder(path) } else { state.show_file(path, line) };
        if opened.is_ok() {
            drop(state);
            self.focus = 1;
        }
        opened.is_ok()
    }
}
