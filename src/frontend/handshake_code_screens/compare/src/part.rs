use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use handshake_code_documents::OpenFiles;
use handshake_page_view::{Actor, PageView};
use handshake_shell_part::shortcuts::{Command, Context, Value as Holds};
use handshake_shell_part::{
    OpenTarget, Part, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree, PartWaker,
};
use handshake_shell_window::PointerButton;
use handshake_text_pane::{Bar, Options, TextPane};
use handshake_text_look::Wrap;
use handshake_text_view_session::TextView;
use kumihimo_ui::design::MetricToken as M;
use kumihimo_ui::display::Prim;
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::tokens::ColorToken;
use kumihimo_ui::tree::Axis;
use serde_json::Value;

use crate::choose::Choosing;
use crate::contents::{name_of, Comparison, Comparisons, Content};
use crate::heads::{Head, HeadAct, HeadWords};
use crate::older::{Older, Sources};
use crate::reading::Reading;
use crate::section::{Choices, Section};
use crate::timeline::{Listed, Timeline, Wanted};
use crate::top::{Shown, Top};
use crate::{commands, PART};

/// While texts are read or compared beside this thread, it is looked at again after this time.
const SOON: Duration = Duration::from_millis(30);
/// The bar for scrolling.
const LANE: f32 = 14.0;
/// The list of older versions, when there is room.
const LIST_WIDTH: f32 = 300.0;
/// Above a change that is gone to, as a part of the height.
const ABOVE: f32 = 0.3;

/// The part that shows what `comparisons` is given. Commands compare the file in front of `files`, or list its older
/// versions, which come from `sources`.
pub fn part(files: OpenFiles, comparisons: Comparisons, sources: Sources) -> Box<dyn Part> {
    let shown = Rc::new(RefCell::new(Shown::default()));
    let listed = Rc::new(RefCell::new(Listed::default()));
    let mut runs: Vec<_> = commands::OWN.into_iter().chain(TextView::commands()).collect();
    runs.sort_unstable();
    runs.dedup();
    Box::new(ComparePart {
        files,
        comparisons,
        runs,
        waker: None,
        title: String::new(),
        sections: Vec::new(),
        heads: Vec::new(),
        reading: Vec::new(),
        choosing: Choosing::default(),
        choices: Choices::default(),
        look: fitting(Options::default()),
        top: PageView::new("compare.bar", "Comparison", Box::new(Top(Rc::clone(&shown)))).beside_another(),
        shown,
        sources,
        older: None,
        list: PageView::new("compare.older", "Older versions", Box::new(Timeline(Rc::clone(&listed)))).beside_another(),
        listed,
        problem: None,
        view: Rect::default(),
        line: 1.0,
        head: 0.0,
        offset: 0.0,
        bar: Bar::new(Axis::Column),
        focus: Focus::Text,
        active: (0, true),
        held: None,
        goes_to_first: false,
    })
}

/// The heights of both sides have to stay the same: no line wraps, and nothing stands under the last one.
fn fitting(options: Options) -> Options {
    Options { wrap: Wrap::Off, beyond_last: false, ..options }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Focus {
    Bar,
    List,
    Text,
}

/// What the pointer went down in gets it until it goes up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Held {
    Bar,
    List,
    Scroll,
    Head(usize),
    Pane,
}

pub(crate) struct ComparePart {
    pub files: OpenFiles,
    pub comparisons: Comparisons,
    runs: Vec<&'static str>,
    pub waker: Option<PartWaker>,
    title: String,
    pub sections: Vec<Section>,
    heads: Vec<Head>,
    reading: Vec<Reading>,
    pub choosing: Choosing,
    pub choices: Choices,
    look: Options,
    top: PageView,
    shown: Rc<RefCell<Shown>>,
    sources: Sources,
    older: Option<Older>,
    pub list: PageView,
    listed: Rc<RefCell<Listed>>,
    /// Why something that was asked did not happen.
    pub problem: Option<String>,
    /// Where the texts are.
    view: Rect,
    line: f32,
    /// The height of the line above each of more pairs; 0 for a single one.
    head: f32,
    pub offset: f32,
    bar: Bar,
    pub focus: Focus,
    /// The pair, and whether its new side: where the person works.
    pub active: (usize, bool),
    held: Option<Held>,
    /// Goes to the first change as soon as it is known.
    goes_to_first: bool,
}

impl ComparePart {
    /// The older versions of this file, of which one is compared when it is chosen.
    pub fn list_older(&mut self, path: PathBuf) {
        self.start(Comparison { title: format!("Older versions of {}", name_of(&path)), pairs: Vec::new() });
        self.older = Some(Older::new(path, &self.sources));
        self.focus = Focus::List;
    }

    fn update_older(&mut self) {
        let Some(older) = &mut self.older else { return };
        let open = self.files.files().into_iter().find(|file| file.path.as_ref() == Some(&older.path));
        let clean = open.filter(|file| !file.unsaved && !file.saving).and_then(|file| self.files.text(file.id));
        let came = older.update(&self.sources, clean.map(|text| text.revision()), self.comparisons.other_encoding());
        let chosen = older.chosen_text();
        let mut listed = self.listed.borrow_mut();
        listed.file = name_of(&older.path);
        if *listed.entries != older.entries {
            listed.entries = Rc::new(older.entries.clone());
        }
        listed.chosen = older.chosen();
        listed.messages.clone_from(&older.problems);
        listed.is_reading = older.is_reading;
        listed.can_put_back = chosen.is_some();
        drop(listed);
        if let (true, Some((name, text))) = (came, chosen) {
            let path = older.path.clone();
            let old = Content::Text { name, path: Some(path.clone()), text };
            self.compare(Comparison::of(name_of(&path), old, Content::File(path)));
        }
    }

    /// What was done in the list of older versions.
    fn carry_out_list(&mut self) {
        let wanted = self.listed.borrow_mut().wanted.take();
        match (wanted, &mut self.older) {
            (Some(Wanted::Show(at)), Some(older)) => older.choose(at, &self.sources),
            (Some(Wanted::PutBack(by)), Some(_)) => self.problem = self.put_back(by).err(),
            (Some(Wanted::Close), _) => (self.older, self.focus) = (None, Focus::Text),
            _ => {}
        }
    }

    /// As one change of the open text, so that undo takes it back; what is unsaved there is not lost either.
    fn put_back(&mut self, by: Actor) -> Result<(), String> {
        let (_, text) = self.older.as_ref().and_then(Older::chosen_text).ok_or("Choose a version first.")?;
        let file = self.sections.first().and_then(|section| section.new.file).ok_or("The file is not open any more.")?;
        let document = self.files.text(file).ok_or("The file is still being read.")?;
        document.reload(by, document.revision(), &text).map_err(|why| format!("Nothing was put back: {why:?}."))?;
        self.files.save(file, by)
    }

    fn start(&mut self, comparison: Comparison) {
        self.older = None;
        self.focus = Focus::Text;
        self.compare(comparison);
    }

    fn compare(&mut self, comparison: Comparison) {
        let is_single = comparison.pairs.len() == 1;
        let pairs = comparison.pairs.into_iter().enumerate();
        self.sections = pairs.map(|(number, pair)| Section::new(number, pair, is_single, &self.files)).collect();
        self.heads = (0..self.sections.len()).map(Head::new).collect();
        (self.title, self.problem) = (comparison.title, None);
        (self.offset, self.active, self.held) = (0.0, (0, true), None);
        self.goes_to_first = is_single;
        self.reading.clear();
        let mut all = Vec::new();
        for (number, section) in self.sections.iter_mut().enumerate() {
            for new in [false, true] {
                all.extend(section.side(new).to_read().map(|path| ((number, new), path)));
            }
        }
        self.read(all);
    }

    fn read(&mut self, files: Vec<((usize, bool), PathBuf)>) {
        let Some(waker) = self.waker.clone().filter(|_| !files.is_empty()) else { return };
        match Reading::start(files, self.comparisons.other_encoding(), waker) {
            Ok(reading) => self.reading.push(reading),
            Err(why) => self.problem = Some(why),
        }
    }

    /// Takes in the texts as they are now. Whether something is still being compared.
    fn update(&mut self) -> bool {
        if let Some(choices) = self.comparisons.take_choices() {
            self.choices = choices;
        }
        if let Some(look) = self.comparisons.take_look() {
            self.look = fitting(look);
            for section in &mut self.sections {
                for new in [false, true] {
                    if let Some(pane) = &mut section.side(new).pane {
                        pane.set_options(&self.look);
                    }
                }
            }
        }
        // Asked first: what comes after the question is taken the next time.
        let done: Vec<bool> = self.reading.iter().map(Reading::is_done).collect();
        for read in self.reading.iter().flat_map(Reading::news).collect::<Vec<_>>() {
            let (number, new) = read.place;
            if let Some(section) = self.sections.get_mut(number) {
                section.side(new).was_read(read.text, &self.look);
            }
        }
        let mut done = done.into_iter();
        self.reading.retain(|_| !done.next().unwrap_or_default());
        let (mut running, mut waits, mut again) = (0, false, Vec::new());
        for (number, section) in self.sections.iter_mut().enumerate() {
            for new in [false, true] {
                let side = section.side(new);
                side.update(&self.files, &self.look);
                again.extend(side.saved_again(&self.files).map(|path| ((number, new), path)));
            }
            waits |= section.compare(self.choices.blanks, &mut running);
            section.match_hidden();
        }
        self.read(again);
        waits
    }

    fn rows_height(&self, number: usize) -> f32 {
        let section = &self.sections[number];
        if section.closed || section.error().is_some() {
            return 0.0;
        }
        section.rows(self.choices.inline) as f32 * self.line
    }

    /// Where the text of this pair begins, from the top of everything.
    fn top_of(&self, number: usize) -> f32 {
        (0..number).map(|before| self.head + self.rows_height(before)).sum::<f32>() + self.head
    }

    fn total(&self) -> f32 {
        (0..self.sections.len()).map(|number| self.head + self.rows_height(number)).sum()
    }

    pub fn scroll_to(&mut self, offset: f32) {
        self.offset = offset.clamp(0.0, (self.total() - self.view.h()).max(0.0));
    }

    /// To the change after the caret, or before it, also in another pair. False: there is none.
    pub fn step_change(&mut self, back: bool) -> bool {
        let count = self.sections.len();
        let first = self.active.0.min(count.saturating_sub(1));
        for step in 0..=count {
            let number = if back { (first + count * 2 - step) % count.max(1) } else { (first + step) % count.max(1) };
            let Some(change) = self.sections.get_mut(number).and_then(|section| section.change_from(back, step > 0)) else {
                continue;
            };
            self.go_to_change(number, &change);
            self.focus = Focus::Text;
            return true;
        }
        false
    }

    fn go_to_change(&mut self, number: usize, change: &crate::changes::Change) {
        let section = &mut self.sections[number];
        section.closed = false;
        if let Some(pane) = &mut section.new.pane {
            pane.view().go_to(change.new.start, 0);
        }
        let row = section.rows_before(change, self.choices.inline);
        self.active = (number, true);
        let at = self.top_of(number) + row as f32 * self.line;
        // Above it stays in sight what it stands in.
        self.scroll_to(at - self.view.h() * ABOVE);
    }

    fn tell(&self, waits: bool) {
        let mut shown = self.shown.borrow_mut();
        let single = (self.sections.len() == 1).then(|| &self.sections[0]);
        let counts = self.sections.iter().map(|section| section.changes.counts());
        (shown.added, shown.taken) = counts.fold((0, 0), |all, one| (all.0 + one.0, all.1 + one.1));
        let changes: usize = self.sections.iter().map(|section| section.changes.changes.len()).sum();
        let is_ready = !waits && self.sections.iter().all(|section| section.is_compared() || section.error().is_some());
        shown.title.clone_from(&self.title);
        shown.names = single.map(|section| (section.old.name.clone(), section.new.name.clone()));
        shown.has_changes = changes > 0;
        let is_empty = self.sections.is_empty();
        shown.state = match (is_ready, changes, single) {
            _ if is_empty => "Choose a version in the list".to_owned(),
            (false, ..) => "Comparing\u{2026}".to_owned(),
            (_, 0, _) => "Nothing is different".to_owned(),
            (_, 1, Some(_)) => "1 change".to_owned(),
            (_, _, Some(_)) => format!("{changes} changes"),
            _ => format!("{changes} changes in {} files", self.sections.len()),
        };
        shown.messages = self.problem.iter().cloned().collect();
        if let Some(section) = single {
            let errors = [&section.old, &section.new].into_iter().filter_map(|side| Some(format!("{}: {}", side.name, side.error.as_ref()?)));
            shown.messages.extend(errors);
        }
        shown.on = [self.choices.inline, self.choices.hides_unchanged, self.choices.blanks];
    }

    fn words_of(&self, number: usize) -> HeadWords {
        let section = &self.sections[number];
        let (added, taken) = section.changes.counts();
        let state = match section.error() {
            Some(why) => why.to_owned(),
            None if !section.is_compared() => "Comparing\u{2026}".to_owned(),
            None => String::new(),
        };
        let opens = section.new.file.is_some() || section.new.path().is_some();
        HeadWords { name: section.name.clone(), added, taken, state, closed: section.closed, opens }
    }

    fn draw_texts(&mut self, frame: &mut PartFrame<'_>) {
        self.head = if self.sections.len() > 1 { frame.design.metric(M::SizeFrameTabStripH) } else { 0.0 };
        self.line = self.look.line_height_of(self.look.size);
        for section in &mut self.sections {
            section.decorate(self.choices, frame.design);
        }
        if self.goes_to_first && self.sections.first().is_some_and(Section::is_compared) {
            self.goes_to_first = false;
            if let Some(change) = self.sections[0].changes.changes.first().cloned() {
                self.go_to_change(0, &change);
            }
        }
        let offset = self.offset;
        self.scroll_to(offset);
        let view = self.view;
        let texts = Rect { x1: (view.x1 - LANE).max(view.x0), ..view };
        frame.list.push(Prim::PushScissor(view));
        let (mut y, mut moved) = (view.y0 - self.offset, 0.0);
        for number in 0..self.sections.len() {
            let (foot, high) = (y + self.head, self.rows_height(number));
            if self.head > 0.0 && foot > view.y0 && y < view.y1 {
                let words = self.words_of(number);
                self.heads[number].draw(Rect::new(texts.x0, y, texts.x1, foot), words, frame);
            } else {
                self.heads[number].hide();
            }
            let active = (self.active.0 == number && self.focus == Focus::Text).then_some(self.active.1);
            let area = Rect::new(texts.x0, foot, texts.x1, foot + high);
            moved += self.sections[number].draw(area, view, self.choices.inline, active, &self.look, frame);
            y = foot + high;
        }
        frame.list.push(Prim::PopScissor);
        if moved != 0.0 {
            self.scroll_to(self.offset + moved);
            frame.again = Some(Duration::ZERO);
        }
        self.bar.place(Rect { x0: texts.x1, ..view }, self.total().into(), view.h(), self.line);
        self.bar.draw(frame.design, self.offset.into(), frame.list);
    }

    fn pane_at(&mut self, at: Point) -> Option<(usize, bool)> {
        let inside = self.view.contains(at);
        let places = self.sections.iter().enumerate().flat_map(|(number, section)| {
            [(number, false, section.old.place), (number, true, section.new.place)]
        });
        let found = places.filter(|_| inside).find(|(.., place)| place.is_some_and(|place| place.contains(at)));
        found.map(|(number, new, _)| (number, new))
    }

    pub fn active_pane(&mut self) -> Option<&mut TextPane> {
        let (number, new) = self.active;
        self.sections.get_mut(number)?.side(new).pane.as_mut()
    }

    fn head_did(&mut self, number: usize, act: HeadAct, context: &mut PartContext<'_>) {
        let section = &mut self.sections[number];
        match act {
            HeadAct::Toggle => section.closed = !section.closed,
            HeadAct::Open => {
                let open = section.new.file.and_then(|id| self.files.file(id));
                if let Some(path) = open.and_then(|file| file.path).or_else(|| section.new.path().map(Into::into)) {
                    context.open(OpenTarget::File { path, line: None, column: None });
                }
            }
        }
    }

    /// What a button of the bar asked.
    fn carry_out(&mut self) {
        let pressed = self.shown.borrow_mut().pressed.take();
        if let Some(command) = pressed {
            self.choose(command);
        }
    }

    fn pointer_down(&mut self, input: &PartInput<'_>, at: Point, button: PointerButton, context: &mut PartContext<'_>) {
        if self.top.contains(at) {
            (self.held, self.focus) = (Some(Held::Bar), Focus::Bar);
            self.top.input(input, context);
        } else if self.older.is_some() && self.list.contains(at) {
            (self.held, self.focus) = (Some(Held::List), Focus::List);
            self.list.input(input, context);
        } else if let Some(offset) = self.bar.press(context.design, at, self.offset.into()) {
            self.held = Some(Held::Scroll);
            self.scroll_to(offset as f32);
        } else if let Some(number) = self.heads.iter().position(|head| head.contains(at) && self.view.contains(at)) {
            if button == PointerButton::Primary {
                self.held = Some(Held::Head(number));
                self.heads[number].down(at);
            }
        } else if let Some(place) = self.pane_at(at) {
            (self.held, self.active, self.focus) = (Some(Held::Pane), place, Focus::Text);
            if let Some(pane) = self.active_pane() {
                pane.input(input, context);
            }
        }
    }

    /// Up and down everything moves together, sideways both sides of a pair.
    fn wheel(&mut self, input: &PartInput<'_>, at: Point, x: f32, y: f32, mods: kumihimo_ui::controls::Mods, context: &mut PartContext<'_>) {
        if self.older.is_some() && self.list.contains(at) {
            self.list.input(input, context);
            return;
        }
        let (x, y) = if mods.shift && x == 0.0 { (y, 0.0) } else { (x, y) };
        self.scroll_to(self.offset + y * self.look.wheel);
        let Some((number, _)) = self.pane_at(at).filter(|_| x != 0.0) else { return };
        for new in [false, true] {
            let side = self.sections[number].side(new);
            if let (Some(place), Some(pane)) = (side.place, &mut side.pane) {
                let at = Point::new((place.x0 + place.x1) / 2.0, (place.y0 + place.y1) / 2.0);
                pane.input(&PartInput::Wheel { at, x, y: 0.0, mods: kumihimo_ui::controls::Mods::default() }, context);
            }
        }
    }
}

impl Part for ComparePart {
    fn id(&self) -> &'static str {
        PART
    }

    fn title(&self) -> String {
        "Compare".to_owned()
    }

    fn started(&mut self, waker: PartWaker) {
        self.top.started(waker.clone());
        self.list.started(waker.clone());
        self.comparisons.started(waker.clone());
        self.waker = Some(waker.clone());
        self.files.on_change(move || waker.wake());
    }

    fn woken(&mut self, context: &mut PartContext<'_>) {
        self.chosen();
        if let Some(comparison) = self.comparisons.take() {
            self.start(comparison);
            context.show(PART);
        }
    }

    fn draw(&mut self, frame: &mut PartFrame<'_>) {
        self.update_older();
        let waits = self.update() || self.older.as_ref().is_some_and(|older| older.is_reading);
        self.tell(waits);
        let area = frame.area();
        frame.list.push(Prim::Rect { rect: area, color: frame.design.color(ColorToken::SurfacePanel) });
        let focused = frame.focused;
        // Its height is known after it was drawn once.
        let before = frame.list.items.len();
        for _ in 0..2 {
            let high = self.top.height().min(area.h());
            frame.list.items.truncate(before);
            let room = if high > 0.0 { high } else { area.h() };
            self.top.draw(Rect::new(0.0, 0.0, area.x1, room), focused && self.focus == Focus::Bar, frame);
            if self.top.height().min(area.h()) == high {
                break;
            }
        }
        self.view = Rect::new(0.0, self.top.height().min(area.h()), area.x1, area.y1);
        if self.older.is_some() {
            let middle = LIST_WIDTH.min(self.view.w() / 2.0).round();
            let list = Rect { x1: middle, ..self.view };
            self.view.x0 = (middle + 1.0).min(self.view.x1);
            self.list.draw(list, focused && self.focus == Focus::List, frame);
            let edge = Rect { x0: middle, x1: self.view.x0, ..list };
            frame.list.push(Prim::Rect { rect: edge, color: frame.design.color(ColorToken::EdgeSubtle) });
        }
        self.draw_texts(frame);
        if waits {
            frame.again = Some(frame.again.map_or(SOON, |again| again.min(SOON)));
        }
    }

    fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        match input {
            PartInput::PointerDown { at, button, .. } => self.pointer_down(input, *at, *button, context),
            PartInput::PointerMoved { at, .. } => {
                match self.held {
                    Some(Held::Scroll) => {
                        if let Some(offset) = self.bar.drag(context.design, *at, self.offset.into()) {
                            self.scroll_to(offset as f32);
                        }
                    }
                    Some(Held::Pane) => {
                        if let Some(pane) = self.active_pane() {
                            pane.input(input, context);
                        }
                    }
                    Some(Held::Head(_)) => {}
                    Some(Held::Bar) => _ = self.top.input(input, context),
                    Some(Held::List) => _ = self.list.input(input, context),
                    None => {
                        self.top.input(input, context);
                        if self.older.is_some() {
                            self.list.input(input, context);
                        }
                        for head in &mut self.heads {
                            head.hover(*at);
                        }
                        if let Some((number, new)) = self.pane_at(*at) {
                            if let Some(pane) = &mut self.sections[number].side(new).pane {
                                pane.input(input, context);
                            }
                        }
                    }
                }
                context.redraw();
            }
            PartInput::PointerUp { at, .. } => match self.held.take() {
                Some(Held::Bar) => _ = self.top.input(input, context),
                Some(Held::List) => _ = self.list.input(input, context),
                Some(Held::Scroll) => self.bar.release(),
                Some(Held::Head(number)) => {
                    if let Some(act) = self.heads.get_mut(number).and_then(|head| head.up(*at)) {
                        self.head_did(number, act, context);
                    }
                }
                Some(Held::Pane) => {
                    if let Some(pane) = self.active_pane() {
                        pane.input(input, context);
                    }
                }
                None => {}
            },
            PartInput::Wheel { at, x, y, mods } => self.wheel(input, *at, *x, *y, *mods, context),
            PartInput::PointerLeft | PartInput::Focus(_) => {
                self.top.input(input, context);
                self.list.input(input, context);
                if let PartInput::Focus(false) = input {
                    self.held = None;
                    self.bar.release();
                }
                for head in &mut self.heads {
                    head.hover(Point::new(-1.0, -1.0));
                }
                if let Some(pane) = self.active_pane() {
                    pane.input(input, context);
                }
            }
            PartInput::Files { paths, .. } => {
                if let [old, new] = paths {
                    self.comparisons.show(Comparison::of_files(old, new));
                }
            }
            _ if self.focus == Focus::List => {
                if !self.list.input(input, context) && matches!(input, PartInput::Key { .. }) {
                    self.focus = Focus::Text;
                }
            }
            _ if self.focus == Focus::Bar => {
                // Tab beyond the last button, and Escape, go to the text.
                if !self.top.input(input, context) && matches!(input, PartInput::Key { .. }) {
                    self.focus = Focus::Text;
                }
            }
            _ => {
                if let Some(pane) = self.active_pane() {
                    pane.input(input, context);
                }
            }
        }
        self.carry_out();
        self.carry_out_list();
    }

    fn text_focus(&self) -> Option<PartText> {
        match self.focus {
            Focus::Bar => return self.top.text_focus(),
            Focus::List => return self.list.text_focus(),
            Focus::Text => {}
        }
        let section = self.sections.get(self.active.0)?;
        if self.active.1 { &section.new } else { &section.old }.pane.as_ref()?.text_focus()
    }

    fn accessibility(&self, tree: &mut PartTree) {
        self.top.accessibility(tree);
        if self.older.is_some() {
            self.list.accessibility(tree);
        }
        for (head, section) in self.heads.iter().zip(&self.sections) {
            head.accessibility(tree);
            for side in [&section.old, &section.new] {
                if let (Some(_), Some(pane)) = (side.place, &side.pane) {
                    pane.accessibility(tree);
                }
            }
        }
    }

    fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) {
        if self.top.action(action, context) {
            self.carry_out();
            return;
        }
        if self.older.is_some() && self.list.action(action, context) {
            return self.carry_out_list();
        }
        let pressed = self.heads.iter().enumerate().find_map(|(number, head)| Some((number, head.action(action)?)));
        if let Some((number, act)) = pressed {
            return self.head_did(number, act, context);
        }
        for number in 0..self.sections.len() {
            for new in [false, true] {
                let side = self.sections[number].side(new);
                let Some(pane) = side.pane.as_mut().filter(|_| side.place.is_some()) else { continue };
                if pane.action(action, context) {
                    (self.active, self.focus) = ((number, new), Focus::Text);
                    return;
                }
            }
        }
    }

    fn runs(&self) -> &[&'static str] {
        &self.runs
    }

    fn key_context(&self) -> Context {
        let side = self.sections.get(self.active.0).map(|section| if self.active.1 { &section.new } else { &section.old });
        let pane = side.and_then(|side| side.pane.as_ref()).filter(|_| self.focus == Focus::Text);
        let page = if self.focus == Focus::List { &self.list } else { &self.top };
        let mut context = pane.map_or_else(|| page.key_context(), TextPane::key_context);
        if !self.sections.is_empty() {
            context.set("inCompare", Holds::Yes);
        }
        context
    }

    fn run(&mut self, command: &'static Command, args: Option<&Value>, context: &mut PartContext<'_>) -> bool {
        self.run_command(command, args, context)
    }

    fn open(&mut self, target: &OpenTarget, context: &mut PartContext<'_>) -> bool {
        let OpenTarget::Compare { old, new } = target else { return false };
        self.start(Comparison::of_files(old, new));
        context.show(PART);
        true
    }
}
