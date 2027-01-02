//! The part of the window: three pages beside and below each other, the keys, and what comes from outside.

use std::cell::RefCell;
use std::rc::Rc;

use handshake_code_programs::debug::Step;
use handshake_code_programs::{Actor, OpenFiles};
use handshake_code_trust::AccountTrust;
use handshake_page_view::PageView;
use handshake_shell_part::kumihimo::controls::Key;
use handshake_shell_part::kumihimo::geom::{Point, Rect};
use handshake_shell_part::shortcuts::{Command, Context, Value};
use handshake_shell_part::{
    OpenTarget, Part, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree, PartWaker,
};
use handshake_shell_window::Origin;
use serde_json::Value as Json;
use tokio::runtime::Handle;

use crate::results::ResultsPage;
use crate::source::SourcePage;
use crate::state::{Home, Results, State};
use crate::steer::SteerPage;

/// The commands of the shortcuts that this part carries out.
const RUNS: &[&str] = &[
    "start_debugging",
    "run_without_debugging",
    "continue_debugging",
    "pause_debugging",
    "stop_debugging",
    "restart_debugging",
    "step_over",
    "step_into",
    "step_out",
    "run_to_cursor",
    "toggle_breakpoint",
    "run_build_task",
    "show_debug",
    "show_output",
];
/// Those of them that bring the part into view.
const SHOWS: &[&str] = &[
    "start_debugging",
    "run_without_debugging",
    "run_build_task",
    "show_debug",
    "show_output",
];
/// Narrower than this the pages stand below each other.
const NARROW: f32 = 760.0;
const PAGES: usize = 3;

/// The part for running and debugging. It follows the opened folders, the open files and the account of `files`.
pub fn part(files: OpenFiles, trust: AccountTrust, runtime: Handle) -> Box<dyn Part> {
    let state = Rc::new(RefCell::new(State::new(Home { files, trust, runtime })));
    let pages = [
        PageView::new("debug.steer", "Run and debug", Box::new(SteerPage::new(state.clone()))),
        PageView::new("debug.source", "Source", Box::new(SourcePage(state.clone()))),
        PageView::new("debug.results", "Console, problems and output", Box::new(ResultsPage::new(state.clone()))),
    ]
    .map(PageView::beside_another);
    Box::new(DebugPart { state, pages, focus: 0, focused: false, over: None, held: 0 })
}

struct DebugPart {
    state: Rc<RefCell<State>>,
    pages: [PageView; PAGES],
    /// The page with the keyboard.
    focus: usize,
    /// The part has the keyboard; otherwise a command for a line means the one in the editor.
    focused: bool,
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

    /// The state of the program in focus, by the names of the shortcuts.
    fn debug_state(&self) -> &'static str {
        match self.state.borrow().session() {
            Ok(session) if session.has_ended() => "inactive",
            Ok(session) if session.read(|state| state.is_stopped()) => "stopped",
            Ok(_) => "running",
            Err(_) => "inactive",
        }
    }

    /// Shows the line that a command is for: the one in the editor when the person is there.
    fn to_line(&self, state: &mut State) -> Result<(), String> {
        if self.focused {
            return Ok(());
        }
        let (file, line) = state.place_in_editor().ok_or("Put the cursor in the line first.")?;
        state.show_file(&file, line)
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

    fn person_left(&mut self) {
        self.state.borrow_mut().person_left();
        self.pages.iter_mut().for_each(PageView::person_left);
    }

    fn draw(&mut self, frame: &mut PartFrame<'_>) {
        let (focused, areas) = (frame.focused, areas(frame.area()));
        for (at, (page, area)) in self.pages.iter_mut().zip(areas).enumerate() {
            page.draw(area, focused && at == self.focus, frame);
        }
    }

    fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        let page = match input {
            PartInput::Files { paths, .. } => {
                if let Some(path) = paths.first() {
                    context.open(OpenTarget::File { path: path.clone(), line: None, column: None });
                }
                return;
            }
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
            PartInput::Focus(focused) => self.focused = *focused,
            PartInput::PointerUp { .. } => self.held = self.held.saturating_sub(1),
            _ => {}
        }
        let Some(page) = page else { return };
        let taken = self.pages[page].input(input, context);
        if let PartInput::Key { key: Some(Key::Tab), mods, .. } = input {
            if !taken {
                let step = if mods.shift { PAGES - 1 } else { 1 };
                self.focus = (self.focus + step) % PAGES;
                self.pages[self.focus].enter(mods.shift);
            }
        }
    }

    fn runs(&self) -> &[&'static str] {
        RUNS
    }

    fn key_context(&self) -> Context {
        let mut context = self.pages[self.focus].key_context();
        let state = self.debug_state();
        context.set("debugState", Value::Text(state.to_owned()));
        if state != "inactive" {
            context.set("inDebugMode", Value::Yes);
        }
        context
    }

    fn run(&mut self, command: &'static Command, _args: Option<&Json>, context: &mut PartContext<'_>) -> bool {
        // What a program posts itself has no origin and does not count as the person.
        let by = if context.origin == Origin::OperatorDevice { Actor::Person } else { Actor::Model };
        let mut state = self.state.borrow_mut();
        let done = match command.name {
            "start_debugging" => state.start(true, by),
            "run_without_debugging" => state.start(false, by),
            "continue_debugging" => state.session().map(|session| session.resume()),
            "pause_debugging" => state.session().map(|session| session.pause()),
            "stop_debugging" => state.session().map(|session| session.stop()),
            "restart_debugging" => state.session().map(|session| session.restart()),
            "step_over" => state.step(Step::Over),
            "step_into" => state.step(Step::Into),
            "step_out" => state.step(Step::Out),
            "run_to_cursor" => self.to_line(&mut state).and_then(|()| state.run_to_line()),
            "toggle_breakpoint" => self.to_line(&mut state).and_then(|()| {
                let line = state.line;
                state.toggle_breakpoint(line)
            }),
            "run_build_task" => state.build(by),
            "show_debug" => {
                self.focus = 0;
                Ok(())
            }
            "show_output" => {
                state.results = Results::Tasks;
                self.focus = 2;
                Ok(())
            }
            _ => return false,
        };
        if let Err(why) = done {
            state.tell(why);
        }
        // Somebody who sets breakpoints or steps goes on where he is.
        if SHOWS.contains(&command.name) {
            context.show(self.id());
        }
        true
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
        let opened = state.show_file(path, line);
        if opened.is_ok() {
            drop(state);
            self.focus = 1;
        }
        opened.is_ok()
    }
}
