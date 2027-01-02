use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use handshake_note_interface::{NoteId, Saved};
use handshake_note_place::Visited;
use handshake_note_pane::{Actor, NotePane, View};
use handshake_note_tools::{FileChoice, Tools, Wish};
use handshake_page_view::PageView;
use handshake_shell_part::shortcuts::{Command, Context};
use handshake_shell_part::{
    Closing, CursorShape, OpenTarget, Part, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree, PartWaker,
};
use kumihimo_ui::controls::Key;
use kumihimo_ui::display::{ImageId, Prim};
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::paint::ImageRef;
use kumihimo_ui::tokens::ColorToken;
use serde_json::Value;

use crate::arriving::Arriving;
use crate::footnotes::{notes, written, Footnotes};
use crate::head::Head;
use crate::opened::{Notebook, Opened};
use crate::shown::{Front, Press, Shared};
use crate::{FrontNote, Given};

/// The part in which the notes of the workspace are listed.
pub(crate) const LIST: &str = "explorer";
/// Commands beside those of the text.
const OWN: [&str; 8] = [
    "new_note",
    "split_reading_view",
    "show_footnotes",
    "next_tab",
    "previous_tab",
    "close_tab",
    "navigate_back",
    "navigate_forward",
];
/// The list of footnotes at the right.
const WIDE: f32 = 300.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Text,
    Beside,
    Head,
    Tools,
    Footnotes,
}

pub(crate) struct NotesPart {
    given: Given,
    waker: Option<PartWaker>,
    runs: Vec<&'static str>,
    book: Notebook,
    visited: Visited,
    /// The account and workspace of the visited notes.
    visited_by: Option<(String, String)>,
    shown: Shared,
    head: PageView,
    tools: Tools,
    /// The file that the person chooses, and for which note.
    file: FileChoice,
    file_for: Option<(NoteId, Actor)>,
    /// Files that are being copied into Notes Media.
    arriving: Arriving<NoteId>,
    footnotes: PageView,
    shows_footnotes: bool,
    focus: Focus,
    /// What the pointer went down in gets it until it goes up.
    held: Option<Focus>,
    /// The person was asked about what is not saved: the window closes when it is, or when they give it up.
    closing: bool,
    gives_up: bool,
}

impl NotesPart {
    pub fn new(given: Given) -> Self {
        let shown = Shared::default();
        let mut runs: Vec<_> = NotePane::runs().into_iter().chain(OWN).collect();
        runs.sort_unstable();
        runs.dedup();
        let head = Box::new(Head::new(Rc::clone(&shown)));
        let footnotes = Box::new(Footnotes::new(Rc::clone(&shown)));
        let tools = Tools::new("notes.tools", Rc::clone(&given.shortcuts), given.links.is_some());
        let media = given.links.as_ref().map(|links| links.media()).unwrap_or_default();
        Self {
            given,
            waker: None,
            runs,
            book: Notebook::new(media),
            visited: Visited::default(),
            visited_by: None,
            shown,
            head: PageView::new("notes.head", "Note", head).beside_another(),
            tools,
            file: FileChoice::default(),
            file_for: None,
            arriving: Arriving::default(),
            footnotes: PageView::new("notes.footnotes", "Footnotes", footnotes).beside_another(),
            shows_footnotes: false,
            focus: Focus::Text,
            held: None,
            closing: false,
            gives_up: false,
        }
    }

    fn follow(&mut self, context: &PartContext<'_>) {
        let Some(waker) = &self.waker else { return };
        let workspace = (self.given.workspace)();
        if let (Some(account), Some(workspace)) = (context.backend.account(), &workspace) {
            let by = Some((account.account_id.clone(), workspace.clone()));
            if self.visited_by != by {
                (self.visited, self.visited_by) = (Visited::default(), by);
            }
        }
        if let Some(links) = &self.given.links {
            // The folder may be another one in the settings by now; the open notes look there from here on.
            links.media();
        }
        self.book.follow(context.backend, workspace, waker);
    }

    /// Takes over what arrived, and says in the pages how the note in front is doing.
    fn update(&mut self) {
        let Some(waker) = self.waker.clone() else { return };
        let choices = (self.given.choices)();
        let problems = self.book.take(choices.view, self.given.links.as_deref(), &waker);
        let mut shown = self.shown.borrow_mut();
        shown.messages.extend(problems);
        shown.signed_in = self.book.is_ready();
        shown.opening = self.book.is_opening();
        shown.notes = match self.book.front() {
            Some(_) => self.book.notes.iter().map(|note| note.title.clone()).collect(),
            None => Vec::new(),
        };
        shown.at = self.book.at;
        if self.closing {
            let unsaved = self.book.notes.iter().filter(|note| !note.is_saved());
            let names: Vec<_> = unsaved.map(|note| note.title.clone()).collect();
            shown.closing = (!names.is_empty()).then_some(names);
        }
        (shown.front, shown.footnotes) = (None, Vec::new());
        let shows_footnotes = self.shows_footnotes;
        let Some(note) = self.book.front_mut() else { return };
        note.pane.set_callout_types(&choices.callouts);
        note.pane.set_options(choices.options);
        if let Some(beside) = &mut note.beside {
            beside.set_callout_types(&choices.callouts);
            beside.set_options(choices.options);
        }
        if shows_footnotes {
            let footnotes = note.pane.footnotes().to_vec();
            shown.footnotes = notes(note.pane.text(), &footnotes);
        }
        let told = note.told();
        let (saved, is_bad) = match (told.refused, told.saved) {
            (Some(why), _) => (why.to_owned(), true),
            (None, Saved::Yes) => ("Saved".to_owned(), false),
            (None, Saved::Waiting(_)) => ("Saving".to_owned(), false),
            (None, Saved::Failed(why)) => (format!("Not saved: {why}"), true),
        };
        let (title, view, beside) = (note.title.clone(), note.pane.view(), note.beside.is_some());
        shown.front = Some(Front { title, saved, is_bad, view, beside, footnotes: shows_footnotes });
    }

    /// Keeps up to date what other parts ask about the note in front.
    fn tell(&mut self) {
        let front = self.book.front().map(|note| (note.id.0.clone(), note.pane.caret()));
        if let Some((note, caret)) = front.filter(|_| !self.book.is_opening()) {
            self.visited.is_at(&note, caret);
        }
        let pane = self.front();
        *self.given.in_front.selected.borrow_mut() = pane.and_then(NotePane::selected_words).map(str::to_owned);
        *self.given.in_front.note.borrow_mut() = self.book.front().zip(pane).map(|(note, pane)| FrontNote {
            id: note.id.clone(),
            title: note.title.clone(),
            document: Arc::clone(pane.document()),
            caret: pane.caret(),
        });
    }

    /// Opens the link that was followed.
    fn follow_link(&mut self, context: &mut PartContext<'_>) {
        let Some(note) = self.book.front_mut() else { return };
        let beside = note.beside.as_mut().and_then(NotePane::take_followed);
        let Some(link) = note.pane.take_followed().or(beside) else { return };
        let target = self.given.links.as_mut().and_then(|links| links.follow(&note.id, link));
        if let Some(target) = target {
            context.open(target);
        }
    }

    /// Copies the files into Notes Media and names them where they were dropped.
    fn drop_files(&mut self, at: Point, paths: &[PathBuf], by: Actor) {
        let (Some(links), Some(waker)) = (&mut self.given.links, &self.waker) else { return };
        let Some(note) = self.book.front_mut() else { return };
        let Some(place) = note.pane.byte_at(at) else { return };
        let who = (note.id.clone(), &note.id);
        self.arriving.start(who, links.as_mut(), note.pane.text(), place, paths, by, waker);
    }

    /// Names the files that were copied, each in its note.
    fn take_arrived(&mut self) {
        while let Some(arrived) = self.arriving.take() {
            let mut shown = self.shown.borrow_mut();
            shown.messages.extend(arrived.faults.iter().cloned());
            if arrived.text.is_empty() {
                continue;
            }
            let Some(note) = self.book.notes.iter_mut().find(|note| note.id == arrived.note) else {
                shown.messages.push("The files are in Notes Media, but the note was closed before they were there.".to_owned());
                continue;
            };
            let place = arrived.place(note.pane.text());
            note.pane.replace(place..place, "", &arrived.text, arrived.by);
        }
    }

    /// The links to what is dragged from another part, at a place in the text. None: no link can be made there.
    fn carried_links(&mut self, at: Point, what: &[OpenTarget]) -> Option<(Focus, usize, String)> {
        let over = self.under(at);
        if !matches!(over, Focus::Text | Focus::Beside) {
            return None;
        }
        let note = self.book.front_mut()?;
        let id = note.id.clone();
        let pane = pane_of(note, over == Focus::Beside).filter(|pane| pane.view() != View::Reading)?;
        let place = pane.byte_at(at)?;
        let links = self.given.links.as_mut()?;
        let texts: Vec<_> = what.iter().filter_map(|target| links.to_target(&id, target)).collect();
        (!texts.is_empty()).then(|| (over, place, texts.join("\n")))
    }

    /// Something of another part is dragged here. On the text it becomes a link; on the names of the open notes, or where
    /// none is open, it is opened.
    fn carried(&mut self, at: Point, what: &[OpenTarget], is_dropped: bool, context: &mut PartContext<'_>) {
        let opens = self.book.front().is_none() || self.under(at) == Focus::Head;
        let links = if opens { None } else { self.carried_links(at, what) };
        let (place, over) = (links.as_ref().filter(|_| !is_dropped).map(|_| at), self.under(at));
        if let Some(note) = self.book.front_mut() {
            note.pane.drop_at(place.filter(|_| over == Focus::Text));
            if let Some(beside) = &mut note.beside {
                beside.drop_at(place.filter(|_| over == Focus::Beside));
            }
        }
        if !is_dropped {
            if opens || links.is_some() {
                context.cursor(CursorShape::Move);
            }
        } else if opens {
            if let Some(target) = what.first() {
                context.open(target.clone());
            }
        } else if let Some((over, place, text)) = links {
            self.focus = over;
            if let Some(pane) = self.pane() {
                pane.replace(place..place, "", &text, handshake_text_pane::actor(context.origin));
            }
        } else {
            self.shown.borrow_mut().messages.push("No link could be made here.".to_owned());
        }
    }

    /// Carries out what was pressed above the note. The keyboard goes back to the text, unless a menu opened.
    fn use_tool(&mut self, context: &mut PartContext<'_>) {
        self.focus = if self.tools.is_open() { Focus::Tools } else { Focus::Text };
        let Some(wish) = self.tools.take_wish() else { return };
        let Some(note) = self.book.front_mut() else { return };
        match wish {
            Wish::Run(command) => _ = note.pane.run(command, context),
            Wish::Tag => note.pane.begin_tag(context),
            Wish::AddFile => {
                if let Some(waker) = &self.waker {
                    self.file_for = Some((note.id.clone(), handshake_text_pane::actor(context.origin)));
                    self.file.ask(waker.clone());
                }
            }
        }
    }

    /// Copies the file that was chosen, for the place of the cursor in the note it was asked for.
    fn add_file(&mut self) {
        let Some(chosen) = self.file.take() else { return };
        let (Some((id, by)), Some(links), Some(waker)) = (self.file_for.take(), &mut self.given.links, &self.waker) else { return };
        let Some(note) = self.book.notes.iter_mut().find(|note| note.id == id) else { return };
        match chosen {
            Ok(path) => {
                let at = note.pane.caret();
                self.arriving.start((id.clone(), &id), links.as_mut(), note.pane.text(), at, &[path], by, waker);
            }
            Err(why) => self.shown.borrow_mut().messages.push(format!("The file was not added: {why}.")),
        }
    }

    /// The pane that the person works in.
    fn pane(&mut self) -> Option<&mut NotePane> {
        pane_of(self.book.front_mut()?, self.focus == Focus::Beside)
    }

    fn front(&self) -> Option<&NotePane> {
        let note = self.book.front()?;
        Some(note.beside.as_ref().filter(|_| self.focus == Focus::Beside).unwrap_or(&note.pane))
    }

    fn stop_asking(&mut self) {
        self.closing = false;
        self.shown.borrow_mut().closing = None;
    }

    /// Carries out what was pressed on the pages.
    fn decide(&mut self, context: &mut PartContext<'_>) {
        let pressed = std::mem::take(&mut self.shown.borrow_mut().pressed);
        for (press, by) in pressed {
            match press {
                Press::View(view) => self.show(view),
                Press::Beside => _ = self.do_own("split_reading_view"),
                Press::Footnotes => _ = self.do_own("show_footnotes"),
                Press::Close => _ = self.do_own("close_tab"),
                Press::Note(at) => self.go_to_note(at),
                Press::Stay => self.stop_asking(),
                Press::CopyUnsaved => {
                    let unsaved = self.book.notes.iter_mut().filter(|note| !note.is_saved());
                    let texts: Vec<_> = unsaved.map(|note| note.pane.text()).collect();
                    if context.copy(&texts.join("\n\n")).is_err() {
                        let message = "The text could not be copied. Another program may be using the clipboard.";
                        self.shown.borrow_mut().messages.push(message.to_owned());
                    }
                }
                Press::CloseWindow => {
                    self.gives_up = true;
                    context.close_window();
                }
                Press::GoTo(number) => {
                    let footnotes = &self.shown.borrow().footnotes;
                    let place = footnotes.iter().find(|note| note.number == number).map(|note| note.named);
                    if let (Some(place), Some(note)) = (place, self.book.front_mut()) {
                        note.pane.go_to(place);
                        self.focus = Focus::Text;
                    }
                }
                Press::Write(number, text) => self.write(number, &text, by),
            }
        }
    }

    fn write(&mut self, number: usize, edited: &str, by: Actor) {
        let shown = self.shown.borrow();
        let Some(footnote) = shown.footnotes.iter().find(|note| note.number == number) else { return };
        let Some((range, old, _)) = &footnote.text else { return };
        if let Some(note) = self.book.front_mut() {
            note.pane.replace(range.clone(), old, &written(footnote, edited), by);
        }
    }

    fn show(&mut self, view: View) {
        if let Some(note) = self.book.front_mut() {
            note.pane.set_view(view);
            self.focus = Focus::Text;
        }
    }

    fn go_to_note(&mut self, at: usize) {
        if at < self.book.notes.len() {
            self.book.at = at;
            self.focus = Focus::Text;
        }
    }

    /// To the note that was open before this one, or after it.
    fn go_back(&mut self, back: bool, context: &mut PartContext<'_>) -> bool {
        let visit = if self.book.is_ready() { self.visited.step(back) } else { None };
        let Some(visit) = visit else { return false };
        self.focus = Focus::Text;
        self.book.open(NoteId(visit.note), Some(visit.at..visit.at), context.backend);
        context.reveal("notes");
        true
    }

    fn do_own(&mut self, command: &str) -> bool {
        let (at, many) = (self.book.at, self.book.notes.len());
        let (Some(waker), Some(note)) = (self.waker.clone(), self.book.front_mut()) else { return false };
        match command {
            "split_reading_view" => {
                self.book.split(&waker, self.given.links.as_deref());
                self.focus = Focus::Text;
            }
            "show_footnotes" => {
                self.shows_footnotes = !self.shows_footnotes;
                self.focus = if self.shows_footnotes { Focus::Footnotes } else { Focus::Text };
            }
            "next_tab" => self.go_to_note((at + 1) % many),
            "previous_tab" => self.go_to_note((at + many - 1) % many),
            // What is not saved is not given up with a key.
            "close_tab" if !note.is_saved() => {
                let message = format!("{} is not saved yet, so it stays open.", note.title);
                self.shown.borrow_mut().messages.push(message);
            }
            "close_tab" => {
                self.book.close();
                self.focus = Focus::Text;
            }
            _ => return false,
        }
        true
    }

    fn under(&self, at: Point) -> Focus {
        let beside = self.book.front().and_then(|note| note.beside.as_ref());
        // Its menu lies over the rest.
        if self.tools.contains(at) {
            Focus::Tools
        } else if self.head.contains(at) {
            Focus::Head
        } else if self.shows_footnotes && self.footnotes.contains(at) {
            Focus::Footnotes
        } else if beside.is_some_and(|pane| pane.contains(at)) {
            Focus::Beside
        } else {
            Focus::Text
        }
    }

    fn page(&mut self, focus: Focus) -> Option<&mut PageView> {
        match focus {
            Focus::Head => Some(&mut self.head),
            Focus::Footnotes => Some(&mut self.footnotes),
            Focus::Text | Focus::Beside | Focus::Tools => None,
        }
    }
}

fn pane_of(note: &mut Opened, beside: bool) -> Option<&mut NotePane> {
    match &mut note.beside {
        Some(pane) if beside => Some(pane),
        _ => Some(&mut note.pane),
    }
}

impl Part for NotesPart {
    fn id(&self) -> &'static str {
        "notes"
    }

    fn title(&self) -> String {
        "Notes".to_owned()
    }

    fn started(&mut self, waker: PartWaker) {
        self.head.started(waker.clone());
        self.footnotes.started(waker.clone());
        self.waker = Some(waker);
    }

    fn backend_changed(&mut self, context: &mut PartContext<'_>) {
        self.follow(context);
        // Who signed out was asked already; the window stays, and the next time is a new question.
        if !self.book.is_ready() {
            self.stop_asking();
            self.gives_up = false;
        }
    }

    fn woken(&mut self, context: &mut PartContext<'_>) {
        // The workspace is opened after the sign-in.
        self.follow(context);
        self.add_file();
        self.take_arrived();
        // A note that arrived is taken over while drawing.
        if self.book.is_opening() {
            context.redraw();
        }
        for note in &self.book.notes {
            note.pane.document().take_incoming();
        }
        if self.closing && self.book.notes.iter().all(Opened::is_saved) {
            self.stop_asking();
            context.close_window();
        }
    }

    fn draw(&mut self, frame: &mut PartFrame<'_>) {
        self.update();
        self.tell();
        let area = frame.area();
        let color = frame.design.color(ColorToken::SurfacePanel);
        frame.list.push(Prim::Rect { rect: area, color });
        let focused = frame.focused;
        // Its height is known after it was drawn once.
        let before = frame.list.items.len();
        let mut top = self.head.height().min(area.h());
        for _ in 0..2 {
            frame.list.items.truncate(before);
            let high = if self.book.front().is_none() { area.h() } else { top.max(1.0) };
            self.head.draw(Rect::new(0.0, 0.0, area.x1, high), focused && self.focus == Focus::Head, frame);
            let drawn = self.head.height().min(area.h());
            if drawn == top {
                break;
            }
            top = drawn;
        }
        let (focus, shows_footnotes) = (self.focus, self.shows_footnotes);
        let Some(note) = self.book.front_mut() else { return self.tools.hide() };
        if note.pane.view() == View::Reading {
            self.tools.hide();
        } else {
            let rect = Rect::new(0.0, top, area.x1, top + handshake_note_tools::HEIGHT);
            self.tools.draw(rect, note.pane.tools_on(), focused && focus == Focus::Tools, frame);
            top = rect.y1;
        }
        let right = if shows_footnotes { (area.x1 - WIDE).max(area.x1 / 2.0) } else { area.x1 };
        let split = if note.beside.is_some() { (right / 2.0).round() } else { right };
        let edge = frame.design.color(ColorToken::EdgeControl);
        frame.focused = focused && focus == Focus::Text;
        note.pane.draw(Rect::new(0.0, top, split, area.y1), frame);
        if let Some(beside) = &mut note.beside {
            frame.focused = focused && focus == Focus::Beside;
            beside.draw(Rect::new(split + 1.0, top, right, area.y1), frame);
            frame.list.push(Prim::Rect { rect: Rect::new(split, top, split + 1.0, area.y1), color: edge });
        }
        frame.focused = focused;
        if shows_footnotes {
            frame.list.push(Prim::Rect { rect: Rect::new(right, top, right + 1.0, area.y1), color: edge });
            let rect = Rect::new(right + 1.0, top, area.x1, area.y1);
            self.footnotes.draw(rect, focused && focus == Focus::Footnotes, frame);
        }
        self.tools.draw_menu(Rect::new(0.0, 0.0, area.x1, area.y1), frame);
    }

    fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        if let PartInput::Files { at, paths } = input {
            return self.drop_files(*at, paths, handshake_text_pane::actor(context.origin));
        }
        match input {
            PartInput::Carried { at, what } => return self.carried(*at, what, false, context),
            PartInput::Dropped { at, what } => return self.carried(*at, what, true, context),
            PartInput::CarriedAway => {
                if let Some(note) = self.book.front_mut() {
                    note.pane.drop_at(None);
                    if let Some(beside) = &mut note.beside {
                        beside.drop_at(None);
                    }
                }
                return;
            }
            _ => {}
        }
        // A menu that is open gets everything first, and the name of a button goes when the pointer leaves it.
        let is_pointer = matches!(input, PartInput::PointerMoved { .. } | PartInput::PointerLeft);
        if self.held.is_none() && (self.tools.is_open() || is_pointer) && self.tools.input(input, context) {
            return if is_pointer { () } else { self.use_tool(context) };
        }
        let to = match input {
            PartInput::PointerDown { at, .. } => {
                let to = self.under(*at);
                if to != self.focus {
                    // A list that is open there closes.
                    if let Some(pane) = self.pane() {
                        pane.input(&PartInput::Focus(false), context);
                    }
                }
                self.focus = to;
                self.held = Some(to);
                self.shown.borrow_mut().messages.clear();
                to
            }
            PartInput::PointerUp { at, .. } => self.held.take().unwrap_or_else(|| self.under(*at)),
            PartInput::PointerMoved { at, .. } => self.held.unwrap_or_else(|| self.under(*at)),
            PartInput::Wheel { at, .. } => self.under(*at),
            PartInput::Focus(_) | PartInput::PointerLeft => {
                if let PartInput::Focus(false) = input {
                    self.held = None;
                }
                self.head.input(input, context);
                self.footnotes.input(input, context);
                if self.focus == Focus::Beside { Focus::Beside } else { Focus::Text }
            }
            _ => self.focus,
        };
        if to == Focus::Tools {
            let used = self.tools.input(input, context);
            // The arrows go along the buttons; everything else ends in the text.
            let goes_on = used && matches!(input, PartInput::Key { key: Some(Key::Left | Key::Right), .. });
            if !goes_on && !matches!(input, PartInput::PointerMoved { .. } | PartInput::Wheel { .. } | PartInput::Text(_)) {
                self.use_tool(context);
            }
        } else if let Some(page) = self.page(to) {
            let used = page.input(input, context);
            // Tab beyond the last button of the head goes to the tools; Escape, and Tab elsewhere, to the text.
            if let PartInput::Key { key, mods, .. } = input {
                let writes = self.book.front().is_some_and(|note| note.pane.view() != View::Reading);
                let to_tools = to == Focus::Head && writes && *key == Some(Key::Tab) && !mods.shift;
                match used {
                    true => {}
                    false if to_tools => self.focus = Focus::Tools,
                    false => self.focus = Focus::Text,
                }
            }
            self.decide(context);
        } else if let Some(pane) = self.book.front_mut().and_then(|note| pane_of(note, to == Focus::Beside)) {
            pane.input(input, context);
            self.follow_link(context);
        }
    }

    fn image(&self, image: ImageId) -> Option<ImageRef<'_>> {
        let note = self.book.front()?;
        note.pane.image(image).or_else(|| note.beside.as_ref()?.image(image))
    }

    fn text_focus(&self) -> Option<PartText> {
        match self.focus {
            Focus::Head => self.head.text_focus(),
            Focus::Footnotes => self.footnotes.text_focus(),
            Focus::Tools => None,
            Focus::Text | Focus::Beside => self.front()?.text_focus(),
        }
    }

    fn accessibility(&self, tree: &mut PartTree) {
        self.head.accessibility(tree);
        let Some(note) = self.book.front() else { return };
        if note.pane.view() != View::Reading {
            self.tools.accessibility(tree);
        }
        note.pane.accessibility(tree);
        if let Some(beside) = &note.beside {
            beside.accessibility(tree);
        }
        if self.shows_footnotes {
            self.footnotes.accessibility(tree);
        }
    }

    fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) {
        if self.head.action(action, context) || self.shows_footnotes && self.footnotes.action(action, context) {
            return self.decide(context);
        }
        if self.tools.action(action) {
            return self.use_tool(context);
        }
        let Some(note) = self.book.front_mut() else { return };
        if note.pane.action(action, context) {
            self.focus = Focus::Text;
        } else if note.beside.as_mut().is_some_and(|pane| pane.action(action, context)) {
            self.focus = Focus::Beside;
        }
        self.follow_link(context);
    }

    fn runs(&self) -> &[&'static str] {
        &self.runs
    }

    fn key_context(&self) -> Context {
        match self.focus {
            Focus::Head => self.head.key_context(),
            Focus::Footnotes => self.footnotes.key_context(),
            Focus::Tools => Context::default(),
            Focus::Text | Focus::Beside => self.front().map_or_else(Context::default, NotePane::key_context),
        }
    }

    fn run(&mut self, command: &'static Command, _: Option<&Value>, context: &mut PartContext<'_>) -> bool {
        if matches!(command.name, "navigate_back" | "navigate_forward") {
            return self.go_back(command.name == "navigate_back", context);
        }
        if command.name == "new_note" {
            self.follow(context);
            if !self.book.make(context.backend) {
                return false;
            }
            self.focus = Focus::Text;
            context.show("notes");
            return true;
        }
        if OWN.contains(&command.name) {
            return self.do_own(command.name);
        }
        // Delete in a field of a page never takes something out of the note: the key goes on to the field.
        let in_page = matches!(self.focus, Focus::Head | Focus::Footnotes);
        if in_page && command.is_for_cursor() && self.key_context().holds("textInputFocus") {
            return false;
        }
        // The view beside it is always for reading.
        if matches!(command.name, "toggle_reading_view" | "toggle_source_view") {
            self.focus = Focus::Text;
        }
        // While a page has the keyboard, buttons and menus still work on the text.
        let done = self.pane().is_some_and(|pane| pane.run(command.name, context));
        self.follow_link(context);
        done
    }

    fn open(&mut self, target: &OpenTarget, context: &mut PartContext<'_>) -> bool {
        let Some((id, place)) = handshake_note_place::read_target(target) else { return false };
        self.follow(context);
        self.focus = Focus::Text;
        if !self.book.open(NoteId(id.to_owned()), place, context.backend) {
            self.shown.borrow_mut().messages.push("Sign in and open a workspace to open this note.".to_owned());
        }
        true
    }

    fn closing(&mut self) -> Closing {
        if self.gives_up || self.book.notes.iter().all(Opened::is_saved) {
            return Closing::Ready;
        }
        self.closing = true;
        self.focus = Focus::Head;
        Closing::Asks
    }
}
