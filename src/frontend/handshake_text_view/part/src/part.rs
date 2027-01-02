use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use handshake_code_documents::viewer::Viewer;
use handshake_code_documents::{Actor, Asked, FileId, OpenFiles, Outside, State};
use handshake_page_view::PageView;
use handshake_shell_part::shortcuts::{Command, Context};
use handshake_shell_part::{
    Closing, OpenTarget, Part, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree, PartWaker,
};
use handshake_text_pane::{actor, TextPane};
use handshake_text_view_session::TextView;
use kumihimo_ui::design::MetricToken;
use kumihimo_ui::display::Prim;
use kumihimo_ui::geom::Rect;
use kumihimo_ui::tokens::ColorToken;
use serde_json::Value;

use crate::bar::{Bar, Choice, Shown};
use crate::MakeAssist;

/// Commands beside those of the text.
const OWN: [&str; 3] = ["save", "save_all", "new_file"];
/// Commands of the text that a pane carries out with the clipboard, or that belong to what helps with typing.
const OF_PANE: [&str; 11] = [
    "copy",
    "paste",
    "trigger_completion",
    "accept_completion",
    "dismiss_completion",
    "next_completion",
    "previous_completion",
    "next_snippet_place",
    "previous_snippet_place",
    "leave_snippet",
    "quick_fix",
];
/// The height of a line of words and of the buttons in the bar.
const WORDS: f32 = 20.0;
const BUTTONS: f32 = 32.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Text,
    Bar,
}

pub(crate) struct TextPart {
    files: OpenFiles,
    assist: MakeAssist,
    runs: Vec<&'static str>,
    panes: HashMap<FileId, TextPane>,
    /// Where to go in files that are still being read.
    wanted: Vec<Asked>,
    bar: PageView,
    shown: Rc<RefCell<Shown>>,
    bar_area: Rect,
    focus: Focus,
    /// What the pointer went down in gets it until it goes up.
    held: Option<Focus>,
    /// The window closes as soon as everything is saved.
    closes: bool,
    /// The person gives up what is not saved.
    gives_up: bool,
}

impl TextPart {
    pub fn new(files: OpenFiles, assist: MakeAssist) -> Self {
        let shown = Rc::new(RefCell::new(Shown::default()));
        let mut runs: Vec<_> = OWN.into_iter().chain(OF_PANE).chain(TextView::commands()).collect();
        runs.sort_unstable();
        runs.dedup();
        Self {
            files,
            assist,
            runs,
            panes: HashMap::new(),
            wanted: Vec::new(),
            bar: PageView::new("text.bar", "File", Box::new(Bar(Rc::clone(&shown)))).beside_another(),
            shown,
            bar_area: Rect::xywh(0.0, 0.0, 0.0, 0.0),
            focus: Focus::Text,
            held: None,
            closes: false,
            gives_up: false,
        }
    }

    /// Takes over which files are open, and goes to the places that were asked for.
    fn update(&mut self) {
        for asked in self.files.take_asked() {
            self.files.set_front(Some(asked.id));
            self.wanted.retain(|wanted| wanted.id != asked.id);
            self.wanted.push(asked);
        }
        let files = self.files.files();
        self.panes.retain(|id, _| files.iter().any(|file| file.id == *id));
        self.wanted.retain(|wanted| files.iter().any(|file| file.id == wanted.id));
        if self.files.front().is_none() {
            self.files.set_front(files.last().map(|file| file.id));
        }
        let front = self.files.front();
        if let Some(id) = front {
            if !self.panes.contains_key(&id) {
                if let Some(text) = self.files.text(id) {
                    let mut assist = (self.assist)();
                    assist.opened(&text);
                    let mut pane = TextPane::new("text.field", "Text", text);
                    pane.set_assist(assist);
                    self.panes.insert(id, pane);
                }
            }
        }
        let panes = &mut self.panes;
        self.wanted.retain(|wanted| {
            let Some(pane) = panes.get_mut(&wanted.id) else { return true };
            if let Some(line) = wanted.line {
                let from_0 = |number: u32| number.saturating_sub(1) as usize;
                pane.view().go_to(from_0(line), from_0(wanted.column.unwrap_or(1)));
            }
            false
        });
        let mut shown = self.shown.borrow_mut();
        shown.file = front.and_then(|id| files.iter().find(|file| file.id == id).cloned());
        if let Some(problem) = self.files.take_problem() {
            shown.refused = Some(problem);
        }
        if shown.closing.is_some() {
            shown.closing = Some(files.iter().filter(|file| file.unsaved).map(|file| file.name.clone()).collect());
        }
    }

    fn pane(&mut self) -> Option<&mut TextPane> {
        self.panes.get_mut(&self.files.front()?)
    }

    fn front(&self) -> Option<&TextPane> {
        self.panes.get(&self.files.front()?)
    }

    fn save(&mut self, by: Actor) {
        let Some(id) = self.files.front() else { return };
        let refused = self.files.save(id, by).err();
        let asks = self.files.file(id).is_some_and(|file| file.outside == Some(Outside::Changed));
        self.shown.borrow_mut().refused = refused;
        if asks {
            self.ask();
        }
    }

    /// The keyboard goes to the buttons of the bar.
    fn ask(&mut self) {
        self.focus = Focus::Bar;
        self.bar.enter(false);
    }

    /// Carries out the button that was pressed.
    fn decide(&mut self, context: &mut PartContext<'_>) {
        let Some((choice, by)) = self.shown.borrow_mut().pressed.take() else { return };
        let front = self.files.front();
        let done = match (choice, front) {
            (Choice::KeepMine, Some(id)) => self.files.keep_mine(id, by),
            (Choice::TakeTheirs, Some(id)) => self.files.take_theirs(id, by),
            (Choice::Later, Some(id)) => {
                self.files.decide_later(id);
                Ok(())
            }
            (Choice::SaveAndClose, _) => {
                self.files.save_all(by);
                self.closes = true;
                Ok(())
            }
            (Choice::CloseAnyway, _) if by == Actor::Model => {
                Err("Only the person at this computer gives up text that is not saved.".to_owned())
            }
            (Choice::CloseAnyway, _) => {
                self.gives_up = true;
                context.close_window();
                Ok(())
            }
            (Choice::Stay, _) => {
                self.shown.borrow_mut().closing = None;
                self.closes = false;
                Ok(())
            }
            (_, None) => Ok(()),
        };
        self.shown.borrow_mut().refused = done.err();
        self.focus = Focus::Text;
        self.close_when_saved(context);
    }

    fn close_when_saved(&mut self, context: &mut PartContext<'_>) {
        if !self.closes {
            return;
        }
        let files = self.files.files();
        if files.iter().any(|file| file.saving) {
            return;
        }
        self.closes = false;
        if files.iter().all(|file| !file.unsaved) {
            context.close_window();
            return;
        }
        let without = files.iter().find(|file| file.unsaved && file.path.is_none());
        let why = without.map(|file| format!("{} has no place on disk yet.", file.name));
        let why = why.or_else(|| files.iter().find_map(|file| file.problem.clone()));
        self.shown.borrow_mut().refused = why;
        self.ask();
    }

    /// A save that comes by itself leaves the lines alone in which the person types.
    fn tell_cursors(&mut self) {
        let Some(id) = self.files.front() else { return };
        if let Some(pane) = self.panes.get_mut(&id) {
            let heads = pane.view().selections().cursors.cursors().iter().map(|cursor| cursor.head).collect();
            self.files.set_cursors(id, heads);
        }
    }
}

impl Part for TextPart {
    fn id(&self) -> &'static str {
        "text"
    }

    fn title(&self) -> String {
        "Text".to_owned()
    }

    fn started(&mut self, waker: PartWaker) {
        self.bar.started(waker.clone());
        self.files.on_change(move || waker.wake());
    }

    fn woken(&mut self, context: &mut PartContext<'_>) {
        self.close_when_saved(context);
    }

    fn draw(&mut self, frame: &mut PartFrame<'_>) {
        self.update();
        let area = frame.area();
        let (words, buttons) = self.shown.borrow().lines();
        let gaps = (words + buttons - 1) as f32 * frame.design.metric(MetricToken::SpacingS5);
        let pads = 2.0 * frame.design.metric(MetricToken::SpacingS6);
        let high = (words as f32 * WORDS + buttons as f32 * BUTTONS + gaps + pads).min(area.h());
        self.bar_area = Rect::xywh(0.0, 0.0, area.w(), high);
        let below = Rect::new(0.0, high, area.x1, area.y1);
        let color = frame.design.color(ColorToken::SurfacePanel);
        frame.list.push(Prim::Rect { rect: below, color });
        let focused = frame.focused;
        frame.focused = focused && self.focus == Focus::Text;
        if let Some(pane) = self.pane() {
            pane.draw(below, frame);
        }
        frame.focused = focused;
        self.bar.draw(self.bar_area, focused && self.focus == Focus::Bar, frame);
    }

    fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        let under = |at| if self.bar_area.contains(at) { Focus::Bar } else { Focus::Text };
        let to = match input {
            PartInput::PointerDown { at, .. } => {
                let to = under(*at);
                self.focus = to;
                self.held = Some(to);
                to
            }
            PartInput::PointerUp { at, .. } => self.held.take().unwrap_or_else(|| under(*at)),
            PartInput::PointerMoved { at, .. } => self.held.unwrap_or_else(|| under(*at)),
            PartInput::Wheel { at, .. } => under(*at),
            PartInput::Files { paths, .. } => {
                for path in *paths {
                    self.files.open(path, None, None);
                }
                return;
            }
            PartInput::Focus(_) | PartInput::PointerLeft => {
                if let PartInput::Focus(false) = input {
                    self.held = None;
                }
                self.bar.input(input, context);
                Focus::Text
            }
            _ => self.focus,
        };
        if to == Focus::Bar {
            let used = self.bar.input(input, context);
            // Tab beyond the last button, and Escape, go back to the text.
            if !used && matches!(input, PartInput::Key { .. }) {
                self.focus = Focus::Text;
            }
            self.decide(context);
        } else if let Some(pane) = self.pane() {
            pane.input(input, context);
            self.tell_cursors();
        }
    }

    fn text_focus(&self) -> Option<PartText> {
        match self.focus {
            Focus::Text => self.front()?.text_focus(),
            Focus::Bar => self.bar.text_focus(),
        }
    }

    fn accessibility(&self, tree: &mut PartTree) {
        self.bar.accessibility(tree);
        if let Some(pane) = self.front() {
            pane.accessibility(tree);
        }
    }

    fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) {
        if self.bar.action(action, context) {
            self.decide(context);
        } else if let Some(pane) = self.pane() {
            if pane.action(action, context) {
                self.focus = Focus::Text;
                self.tell_cursors();
            }
        }
    }

    fn runs(&self) -> &[&'static str] {
        &self.runs
    }

    fn key_context(&self) -> Context {
        match (self.focus, self.front()) {
            (Focus::Text, Some(pane)) => pane.key_context(),
            _ => self.bar.key_context(),
        }
    }

    fn run(&mut self, command: &'static Command, _: Option<&Value>, context: &mut PartContext<'_>) -> bool {
        match command.name {
            "save" => self.save(actor(context.origin)),
            "save_all" => self.files.save_all(actor(context.origin)),
            "new_file" => {
                self.files.new_file();
            }
            name => {
                if self.focus == Focus::Bar {
                    return false;
                }
                let Some(pane) = self.pane() else { return false };
                let did = pane.run(name, context).is_some();
                self.tell_cursors();
                return did;
            }
        }
        true
    }

    fn open(&mut self, target: &OpenTarget, _: &mut PartContext<'_>) -> bool {
        let OpenTarget::File { path, line, column } = target else { return false };
        self.files.open(path, *line, *column);
        self.focus = Focus::Text;
        true
    }

    fn closing(&mut self) -> Closing {
        let files = self.files.files();
        let names: Vec<String> = files.iter().filter(|file| file.unsaved).map(|file| file.name.clone()).collect();
        if names.is_empty() || self.gives_up {
            self.files.finish();
            return Closing::Ready;
        }
        self.shown.borrow_mut().closing = Some(names);
        self.ask();
        Closing::Asks
    }
}
