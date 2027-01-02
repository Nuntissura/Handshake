//! The bar and its card as a part of the window.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use handshake_note_pane::{NotePane, TextDocument, View};
use handshake_note_tools::{Tools, Wish};
use handshake_page_view::PageView;
use handshake_search_bar::{Note, SearchBar, BESIDE};
use handshake_search_source::Goal;
use handshake_shell_part::{
    Closing, MotionPreference, OpenTarget, Part, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree, PartWaker, Place,
};
use handshake_shortcuts::{Command, Context, Shortcuts};
use handshake_text_pane::actor;
use handshake_text_view_session::Language;
use kumihimo_ui::composition::CompositionEvent;
use kumihimo_ui::controls::Key;
use kumihimo_ui::design::MetricToken as M;
use kumihimo_ui::display::{ImageId, Prim};
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::paint::ImageRef;
use kumihimo_ui::tokens::{ColorToken, TextToken};
use serde_json::Value;

use crate::around::{Around, Pin, Press, Shown, FOOT, PINS};
use crate::face::{Answer, Face, Shared};
use crate::reveal::Reveal;
use crate::SEARCH;

const WIDE: f32 = 720.0;
/// The heights of the card under the bar.
const RESULTS: f32 = 420.0;
/// Nothing is typed, and there is nothing to offer yet.
const HINT: f32 = 36.0;
const QUESTION: f32 = 96.0;
const NOTE: f32 = 420.0;
/// How much of the card is covered when it begins to open.
const FADE: f32 = 0.35;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Bar,
    Tools,
    Text,
}

/// What the pointer is on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Under {
    Around,
    Bar,
    Tools,
    Text,
}

/// What the card shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Showing {
    Nothing,
    Results,
    Question,
    Note(Note),
}

pub(crate) struct SearchCard {
    shared: Rc<RefCell<Shared>>,
    runs: Vec<&'static str>,
    waker: Option<PartWaker>,
    page: PageView,
    around: Around,
    tools: Tools,
    /// The quick notes that are open or pinned.
    notes: BTreeMap<Note, NotePane>,
    focus: Focus,
    /// The part has the keyboard.
    is_focused: bool,
    /// What the pointer went down in gets it until it goes up.
    held: Option<Under>,
    /// An input method composes in the field: the text stays there until it ends.
    composes: bool,
    reveal: Reveal,
    still: bool,
    /// The height of the bar with its pins.
    strip: f32,
    /// What the card looked like, for when it closes.
    last: Vec<Prim>,
    /// The person gave up what is not kept.
    gives_up: bool,
}

/// The first line with something in it, without the signs of a heading.
fn name_of(text: &str) -> String {
    let line = text.lines().map(|line| line.trim_start_matches('#').trim()).find(|line| !line.is_empty());
    line.unwrap_or("Quick note").to_owned()
}

impl SearchCard {
    pub fn new(bar: SearchBar, shortcuts: Rc<RefCell<Shortcuts>>) -> Self {
        let mut runs: Vec<_> = bar.commands().into_iter().chain([BESIDE]).chain(NotePane::runs()).collect();
        runs.sort_unstable();
        runs.dedup();
        let shared = Rc::new(RefCell::new(Shared::new(bar)));
        Self {
            page: PageView::new("search-bar.view", "Search", Box::new(Face(Rc::clone(&shared)))).beside_another().with_wide_fields(),
            shared,
            runs,
            waker: None,
            around: Around::default(),
            tools: Tools::new("search-bar.tools", shortcuts, false),
            notes: BTreeMap::new(),
            focus: Focus::Bar,
            is_focused: false,
            held: None,
            composes: false,
            reveal: Reveal::default(),
            still: false,
            strip: 44.0,
            last: Vec::new(),
            gives_up: false,
        }
    }

    fn showing(&self) -> Showing {
        let shared = self.shared.borrow();
        match shared.bar.note().filter(|note| self.notes.contains_key(note)) {
            _ if shared.asks.is_some() => Showing::Question,
            _ if shared.results => Showing::Results,
            Some(note) => Showing::Note(note),
            None => Showing::Nothing,
        }
    }

    /// The note that the card shows.
    fn pane(&mut self) -> Option<&mut NotePane> {
        match self.showing() {
            Showing::Note(note) => self.notes.get_mut(&note),
            _ => None,
        }
    }

    fn front(&self) -> Option<&NotePane> {
        match self.showing() {
            Showing::Note(note) => self.notes.get(&note),
            _ => None,
        }
    }

    /// Makes the editor for what the bar became.
    fn take_turned(&mut self) {
        let Some((note, text)) = self.shared.borrow_mut().turned.take() else { return };
        let Some(waker) = self.waker.clone() else { return };
        let document = TextDocument::new(&text, None);
        let markdown = Language::all().iter().find(|language| language.id == "markdown");
        document.set_language(markdown.unwrap_or_else(|| Language::plain()));
        let mut pane = NotePane::new("search-bar.note", "Quick note", Arc::clone(&document), View::Layout, waker);
        pane.go_to(text.len());
        self.notes.insert(note, pane);
        self.shared.borrow_mut().problem = None;
        self.focus = Focus::Text;
    }

    /// Takes in what the sources found, and what follows from it.
    fn update(&mut self) {
        if !self.composes {
            let mut shared = self.shared.borrow_mut();
            let turn = shared.bar.update(Instant::now());
            shared.take(turn);
        }
        self.take_turned();
    }

    fn field_gets_keys(&mut self) {
        self.focus = Focus::Bar;
        self.shared.borrow_mut().wants_field = true;
    }

    /// Closes the card. A note with text is pinned, an empty one goes. False: it has to stay, and the person is told why.
    fn close(&mut self) -> bool {
        let mut shared = self.shared.borrow_mut();
        let note = shared.bar.note();
        let keeps = note.and_then(|note| self.notes.get_mut(&note)).is_some_and(|pane| !pane.text().trim().is_empty());
        if let Err(why) = shared.bar.close(keeps) {
            shared.problem = Some(why);
            return false;
        }
        shared.results = false;
        drop(shared);
        if let Some(note) = note.filter(|_| !keeps) {
            self.notes.remove(&note);
        }
        self.tools.hide();
        self.field_gets_keys();
        true
    }

    /// Escape: first what is typed over a note goes, then the card.
    fn step_back(&mut self, context: &mut PartContext<'_>) {
        let mut shared = self.shared.borrow_mut();
        if shared.asks.take().is_some() {
            return;
        }
        if shared.bar.note().is_some() && shared.results {
            let turn = shared.bar.set_typed(String::new(), Instant::now());
            shared.take(turn);
            shared.results = false;
            self.focus = Focus::Text;
            return;
        }
        drop(shared);
        if self.close() {
            context.hide();
        }
    }

    fn press(&mut self, press: Press, context: &mut PartContext<'_>) {
        let open = self.shared.borrow().bar.note();
        match press {
            Press::Close => {
                if self.close() {
                    context.hide();
                }
            }
            Press::Pin(note) if open == Some(note) => {
                if self.close() {
                    context.hide();
                }
            }
            Press::Pin(note) => {
                if !self.close() {
                    return;
                }
                let done = self.shared.borrow_mut().bar.open_pin(note);
                match done {
                    Ok(()) => {
                        self.shared.borrow_mut().problem = None;
                        self.focus = Focus::Text;
                        context.show(SEARCH);
                    }
                    Err(why) => self.shared.borrow_mut().problem = Some(why),
                }
            }
        }
    }

    /// Carries out what was done on the page.
    fn carry_out(&mut self, context: &mut PartContext<'_>) {
        self.take_turned();
        let (done, answers) = {
            let mut shared = self.shared.borrow_mut();
            (std::mem::take(&mut shared.done), std::mem::take(&mut shared.answers))
        };
        for done in done {
            if done.closes && self.close() {
                context.hide();
            }
            for goal in done.goals {
                match goal {
                    Goal::File { path, line, column } => context.open(OpenTarget::File { path, line, column }),
                    Goal::Record { kind, id } => context.open(OpenTarget::Record { kind, id }),
                    Goal::Part(part) => context.show(part),
                    Goal::Command(command) => context.run(command),
                }
            }
        }
        for answer in answers {
            match answer {
                Answer::Stay => self.shared.borrow_mut().asks = None,
                Answer::Copy => {
                    let texts: Vec<_> = self.notes.values_mut().map(|pane| pane.text().to_owned()).collect();
                    if context.copy(&texts.join("\n\n")).is_err() {
                        let why = "The text could not be copied. Another program may be using the clipboard.";
                        self.shared.borrow_mut().problem = Some(why.to_owned());
                    }
                }
                Answer::CloseWindow => {
                    self.gives_up = true;
                    context.close_window();
                }
            }
        }
    }

    /// Carries out what was pressed above the note. The keyboard goes back to the text, unless a menu opened.
    fn use_tool(&mut self, context: &mut PartContext<'_>) {
        self.focus = if self.tools.is_open() { Focus::Tools } else { Focus::Text };
        let Some(wish) = self.tools.take_wish() else { return };
        let Some(pane) = self.pane() else { return };
        match wish {
            Wish::Run(command) => _ = pane.run(command, context),
            Wish::Tag => pane.begin_tag(context),
            // There is no button for it.
            Wish::AddFile => {}
        }
    }

    fn under(&self, at: Point) -> Under {
        let is_note = matches!(self.showing(), Showing::Note(_));
        if is_note && self.tools.contains(at) {
            Under::Tools
        } else if self.around.contains(at) {
            Under::Around
        } else if is_note && at.y >= self.strip {
            Under::Text
        } else {
            Under::Bar
        }
    }

    fn with_keys(&self) -> Under {
        match self.focus {
            Focus::Bar => Under::Bar,
            Focus::Tools => Under::Tools,
            Focus::Text => Under::Text,
        }
    }

    fn pointer_down(&mut self, to: Under, context: &mut PartContext<'_>) {
        self.held = Some(to);
        match to {
            Under::Bar => {
                if let Some(pane) = self.pane() {
                    // A list that is open there closes.
                    pane.input(&PartInput::Focus(false), context);
                }
                self.field_gets_keys();
                let mut shared = self.shared.borrow_mut();
                if shared.asks.is_none() && !shared.results && shared.bar.note().is_none() {
                    shared.problem = shared.bar.opened().err();
                    shared.results = true;
                }
            }
            Under::Text => self.focus = Focus::Text,
            Under::Around | Under::Tools => {}
        }
    }

    fn shown(&mut self, area: Rect, pins_high: f32, field: Rect, foot: Option<Rect>) -> Shown {
        let shared = self.shared.borrow();
        let (open, notes) = (shared.bar.note(), &mut self.notes);
        let pins = shared.bar.pins().iter().map(|note| Pin {
            note: *note,
            name: notes.get_mut(note).map_or_else(String::new, |pane| name_of(pane.text())),
            is_open: open == Some(*note),
        });
        let pins: Vec<_> = pins.collect();
        let is_open = shared.results || open.is_some();
        let close = (is_open || !shared.bar.typed().is_empty()).then(|| {
            let high = field.h();
            let name = if open.is_some() { "Close and pin the quick note" } else { "Close the search" };
            (Rect::xywh(field.x1 - high, pins_high + field.y0, high, high), name)
        });
        let foot = foot.map(|rect| match &shared.problem {
            Some(why) => (rect, why.clone(), true),
            None => (rect, "Not kept yet: this note is only in this window.".to_owned(), false),
        });
        Shown { area, pins, close, foot }
    }
}

impl Part for SearchCard {
    fn id(&self) -> &'static str {
        SEARCH
    }

    fn title(&self) -> String {
        "Search".to_owned()
    }

    fn place(&self) -> Place {
        Place::Top { width: WIDE }
    }

    fn height(&self) -> f32 {
        self.strip + self.reveal.height()
    }

    fn strip(&self) -> f32 {
        self.strip
    }

    fn started(&mut self, waker: PartWaker) {
        let wake = waker.clone();
        self.shared.borrow_mut().bar.started(&(Arc::new(move || wake.wake()) as _));
        self.page.started(waker.clone());
        self.waker = Some(waker);
    }

    fn woken(&mut self, context: &mut PartContext<'_>) {
        for pane in self.notes.values() {
            pane.document().take_incoming();
        }
        self.page.woken(context);
    }

    fn person_left(&mut self) {
        let mut shared = self.shared.borrow_mut();
        shared.problem = shared.bar.person_left().err();
        (shared.results, shared.turned, shared.asks) = (false, None, None);
        shared.done.clear();
        shared.answers.clear();
        drop(shared);
        self.page.person_left();
        self.notes.clear();
        self.last.clear();
        self.tools.hide();
        (self.focus, self.held, self.composes, self.gives_up) = (Focus::Bar, None, false, false);
    }

    fn draw(&mut self, frame: &mut PartFrame<'_>) {
        self.is_focused = frame.focused;
        self.still = frame.motion != MotionPreference::Normal;
        let metric = |token| frame.design.metric(token);
        let (pad, high, lane) = (metric(M::SpacingS6), metric(M::SizeFieldH), metric(M::SizeDockScrollLaneW));
        let wide = frame.size.0;
        let field = Rect::xywh(pad, pad, (wide - lane - 2.0 * pad).max(1.0), high);
        // What is wider than the field goes on in a note.
        if !self.composes {
            let typed = self.shared.borrow().bar.typed().to_owned();
            let room = field.w() - high - 2.0 * metric(M::SpacingS4);
            if !typed.is_empty() && frame.text.measure(&typed, TextToken::Body, 0) > room {
                let mut shared = self.shared.borrow_mut();
                let turn = shared.bar.overflows();
                shared.take(turn);
            }
        }
        self.update();
        let showing = self.showing();
        let pins_high = if self.shared.borrow().bar.pins().is_empty() { 0.0 } else { PINS };
        // The window gives less when it is too low for the whole card.
        let asked = self.height();
        self.strip = pins_high + high + 2.0 * pad;
        let body = match showing {
            Showing::Nothing => 0.0,
            Showing::Results if self.shared.borrow().bar.is_empty() => HINT,
            Showing::Results => RESULTS,
            Showing::Question => QUESTION,
            Showing::Note(_) => NOTE,
        };
        self.reveal.aim(body, self.still);
        let is_cut = frame.size.1 + 0.5 < asked;
        let end = self.strip + self.reveal.end();
        let end = if is_cut { end.min(frame.size.1) } else { end };
        let area = Rect::new(0.0, 0.0, wide, end);
        let panel = frame.design.color(ColorToken::SurfacePanel);
        frame.list.push(Prim::Rect { rect: Rect::new(0.0, 0.0, wide, frame.size.1), color: panel });
        let focused = frame.focused;
        let keys = |focus| focused && self.focus == focus;
        let (in_bar, in_tools, in_text) = (keys(Focus::Bar), keys(Focus::Tools), keys(Focus::Text));
        let on_page = matches!(showing, Showing::Results | Showing::Question);
        let page = Rect::new(0.0, pins_high, wide, if on_page { end } else { self.strip });
        let first = frame.list.items.len();
        self.page.draw(page, in_bar, frame);
        let mut foot = None;
        if let Showing::Note(note) = showing {
            let tools = Rect::new(0.0, self.strip, wide, self.strip + handshake_note_tools::HEIGHT);
            let line = Rect::new(pad, (end - FOOT).max(tools.y1), wide - pad, end.max(tools.y1));
            if let Some(pane) = self.notes.get_mut(&note) {
                self.tools.draw(tools, pane.tools_on(), in_tools, frame);
                frame.focused = in_text;
                pane.draw(Rect::new(0.0, tools.y1, wide, line.y0), frame);
                frame.focused = focused;
            }
            foot = Some(line);
        } else {
            self.tools.hide();
        }
        let shown = self.shown(area, pins_high, field, foot);
        self.around.draw(shown, frame);
        if let Showing::Note(_) = showing {
            self.tools.draw_menu(area, frame);
        }
        if showing != Showing::Nothing {
            self.last = frame.list.items[first..].to_vec();
        } else if self.reveal.is_moving() {
            // It goes as it was.
            frame.list.push(Prim::PushScissor(Rect::new(0.0, self.strip, wide, self.strip + self.reveal.height())));
            frame.list.items.append(&mut self.last.clone());
            frame.list.push(Prim::PopScissor);
        } else {
            self.last.clear();
        }
        if self.reveal.is_moving() {
            let mut cover = panel;
            cover.a = (255.0 * FADE * (1.0 - self.reveal.part())) as u8;
            frame.list.push(Prim::Rect { rect: Rect::new(0.0, self.strip, wide, frame.size.1.max(self.strip)), color: cover });
            frame.again = Some(Duration::ZERO);
        }
    }

    fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        if let PartInput::Files { .. } = input {
            return;
        }
        if let PartInput::Compose { change, .. } = input {
            self.composes = match change {
                CompositionEvent::Preedit { text, .. } => !text.is_empty(),
                CompositionEvent::Enabled => self.composes,
                CompositionEvent::Commit(_) | CompositionEvent::Cancel | CompositionEvent::Disabled => false,
            };
        }
        let is_pointer = matches!(input, PartInput::PointerMoved { .. } | PartInput::PointerLeft);
        if self.held.is_none() && (self.tools.is_open() || is_pointer) && self.tools.input(input, context) {
            return if is_pointer { () } else { self.use_tool(context) };
        }
        let to = match input {
            PartInput::PointerDown { at, .. } => {
                let to = self.under(*at);
                self.pointer_down(to, context);
                to
            }
            PartInput::PointerUp { at, .. } => self.held.take().unwrap_or_else(|| self.under(*at)),
            PartInput::PointerMoved { at, .. } => {
                // The buttons look at every move, so that what the pointer left looks as before.
                self.around.input(input);
                context.redraw();
                self.held.unwrap_or_else(|| self.under(*at))
            }
            PartInput::Wheel { at, .. } => self.under(*at),
            PartInput::PointerLeft => {
                self.around.input(input);
                self.page.input(input, context);
                context.redraw();
                Under::Text
            }
            PartInput::Focus(has) => {
                self.is_focused = *has;
                if *has {
                    if self.focus == Focus::Bar || self.pane().is_none() {
                        self.field_gets_keys();
                    }
                } else {
                    (self.held, self.composes) = (None, false);
                    // Results go when the person works elsewhere; a note stays until it is closed.
                    self.shared.borrow_mut().results = false;
                }
                self.page.input(input, context);
                Under::Text
            }
            _ => self.with_keys(),
        };
        match to {
            Under::Around => {
                if let Some(press) = self.around.input(input) {
                    self.press(press, context);
                }
            }
            Under::Bar => {
                let used = self.page.input(input, context);
                if let PartInput::Key { key, mods, .. } = input {
                    match key {
                        Some(Key::Escape) if !used => self.step_back(context),
                        // Behind the field come the tools of the note.
                        Some(Key::Tab) if !used && self.pane().is_some() => {
                            self.focus = if mods.shift { Focus::Text } else { Focus::Tools };
                        }
                        Some(Key::Tab) if !used => self.page.enter(mods.shift),
                        Some(Key::Down) => {
                            let mut shared = self.shared.borrow_mut();
                            shared.results |= shared.bar.note().is_none();
                        }
                        _ => {}
                    }
                }
            }
            Under::Tools => {
                let used = self.tools.input(input, context);
                let goes_on = used && matches!(input, PartInput::Key { key: Some(Key::Left | Key::Right), .. });
                if !goes_on && !matches!(input, PartInput::PointerMoved { .. } | PartInput::Wheel { .. } | PartInput::Text(_)) {
                    self.use_tool(context);
                }
            }
            Under::Text => {
                let used = self.pane().is_some_and(|pane| pane.input(input, context));
                if let PartInput::Key { key: Some(Key::Escape), .. } = input {
                    if !used {
                        self.step_back(context);
                    }
                }
            }
        }
        self.carry_out(context);
    }

    fn image(&self, image: ImageId) -> Option<ImageRef<'_>> {
        self.front()?.image(image)
    }

    fn text_focus(&self) -> Option<PartText> {
        match self.focus {
            Focus::Bar => self.page.text_focus(),
            Focus::Tools => None,
            Focus::Text => self.front()?.text_focus(),
        }
    }

    fn accessibility(&self, tree: &mut PartTree) {
        self.page.accessibility(tree);
        self.around.accessibility(tree);
        if let Some(pane) = self.front() {
            self.tools.accessibility(tree);
            pane.accessibility(tree);
        }
    }

    fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) {
        if let Some(press) = self.around.action(action) {
            if let Some(press) = press {
                self.press(press, context);
            }
        } else if self.page.action(action, context) {
            self.focus = Focus::Bar;
        } else if self.pane().is_some() && self.tools.action(action) {
            self.use_tool(context);
        } else if self.pane().is_some_and(|pane| pane.action(action, context)) {
            self.focus = Focus::Text;
        }
        self.carry_out(context);
    }

    fn runs(&self) -> &[&'static str] {
        &self.runs
    }

    fn key_context(&self) -> Context {
        match self.focus {
            Focus::Bar => self.page.key_context(),
            Focus::Tools => Context::default(),
            Focus::Text => self.front().map_or_else(Context::default, NotePane::key_context),
        }
    }

    fn run(&mut self, command: &'static Command, _: Option<&Value>, context: &mut PartContext<'_>) -> bool {
        let opened = self.shared.borrow_mut().bar.run(command.name);
        if let Some(opened) = opened {
            {
                let mut shared = self.shared.borrow_mut();
                (shared.results, shared.problem) = (true, opened.err());
            }
            self.field_gets_keys();
            self.page.woken(context);
            context.show(SEARCH);
            return true;
        }
        if !self.is_focused {
            return false;
        }
        if command.name == BESIDE {
            let mut shared = self.shared.borrow_mut();
            let chosen = shared.bar.chosen().filter(|_| shared.results && self.focus == Focus::Bar);
            let Some(row) = chosen.filter(|_| shared.bar.goes_beside()) else { return false };
            shared.pick(row, true, actor(context.origin));
            drop(shared);
            self.carry_out(context);
            return true;
        }
        self.focus != Focus::Bar && self.pane().is_some_and(|pane| pane.run(command.name, context))
    }

    fn closing(&mut self) -> Closing {
        let many = self.notes.values_mut().filter_map(|pane| (!pane.text().trim().is_empty()).then_some(())).count();
        if self.gives_up || many == 0 {
            return Closing::Ready;
        }
        self.shared.borrow_mut().asks = Some(many);
        self.field_gets_keys();
        Closing::Asks
    }
}
