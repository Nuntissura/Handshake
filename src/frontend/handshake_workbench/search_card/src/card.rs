//! The bar and its card as a part of the window.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use handshake_note_pane::{NotePane, View};
use handshake_note_part::{Arriving, Choices, Keeping, QuickNotes, FOLDER};
use handshake_note_tools::{FileChoice, Tools, Wish};
use handshake_page_view::PageView;
use handshake_search_bar::{Note, SearchBar, BESIDE};
use handshake_search_source::Goal;
use handshake_shell_part::{
    Closing, CursorShape, MotionPreference, OpenTarget, Part, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree, PartWaker, Place,
};
use handshake_shortcuts::{Command, Context};
use handshake_text_pane::actor;
use handshake_text_view_session::Actor;
use kumihimo_ui::composition::CompositionEvent;
use kumihimo_ui::controls::Key;
use kumihimo_ui::design::MetricToken as M;
use kumihimo_ui::display::{ImageId, Prim};
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::paint::ImageRef;
use kumihimo_ui::tokens::{ColorToken, TextToken};
use serde_json::Value;

use crate::around::{Around, Foot, Pin, Press, Shown, FOOT, PINS};
use crate::dialog::{copy_to_file, folder, Dialog};
use crate::face::{Answer, Face, Saving, Shared, SAVE_NAME, TYPED};
use crate::pins::Pins;
use crate::reveal::Reveal;
use crate::{Given, SEARCH};

const WIDE: f32 = 720.0;
/// The heights of the card under the bar.
const RESULTS: f32 = 420.0;
/// Nothing is typed, and there is nothing to offer yet.
const HINT: f32 = 36.0;
const QUESTION: f32 = 96.0;
/// With room for the list of folders.
const SAVING: f32 = 300.0;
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
    Saving,
    Note(Note),
}

pub(crate) struct SearchCard {
    given: Given,
    shared: Rc<RefCell<Shared>>,
    /// Keeps the quick notes in the database.
    quick: QuickNotes,
    pins: Pins,
    copy: Dialog,
    /// The folder that the person chooses, for this note, and who asked for it.
    folder: Dialog,
    folder_for: Option<(Note, Actor)>,
    /// The file that the person chooses, for this note, and who asked for it.
    file: FileChoice,
    file_for: Option<(Note, Actor)>,
    /// Files being copied into Notes Media, keyed by the note and whether direct links precede them.
    arriving: Arriving<(Note, bool)>,
    /// The settings that the view of this note has.
    chosen: Option<(Note, Choices)>,
    /// What was done last with a note, for the line under it.
    done: Option<(Note, String)>,
    runs: Vec<&'static str>,
    waker: Option<PartWaker>,
    page: PageView,
    around: Around,
    tools: Tools,
    /// The quick notes that are open or pinned.
    notes: BTreeMap<Note, NotePane>,
    focus: Focus,
    /// The part has the keyboard.
    /// The person or a model works in the card. The window itself may be in the background.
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
    pub fn new(bar: SearchBar, given: Given) -> Self {
        let mut runs: Vec<_> = bar.commands().into_iter().chain([BESIDE]).chain(NotePane::runs()).collect();
        runs.sort_unstable();
        runs.dedup();
        let shared = Rc::new(RefCell::new(Shared::new(bar)));
        let (shortcuts, has_links) = (Rc::clone(&given.shortcuts), given.links.is_some());
        Self {
            given,
            quick: QuickNotes::default(),
            pins: Pins::default(),
            copy: Dialog::default(),
            folder: Dialog::default(),
            folder_for: None,
            chosen: None,
            file: FileChoice::default(),
            file_for: None,
            arriving: Arriving::default(),
            done: None,
            page: PageView::new("search-bar.view", "Search", Box::new(Face(Rc::clone(&shared)))).beside_another().with_wide_fields(),
            shared,
            runs,
            waker: None,
            around: Around::default(),
            tools: Tools::new("search-bar.tools", shortcuts, has_links),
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
            _ if shared.saving.is_some() => Showing::Saving,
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
        let by = self.shared.borrow().typed_by;
        let document = self.quick.begin(note.number(), &text, by);
        let mut pane = NotePane::new("search-bar.note", "Quick note", document, View::Layout, waker);
        pane.go_to(text.len());
        self.notes.insert(note, pane);
        self.shared.borrow_mut().problem = None;
        self.focus = Focus::Text;
    }

    /// Goes on with keeping the notes, and takes in what the backend and the dialog answered.
    fn follow(&mut self) {
        if let Some(links) = &self.given.links {
            self.quick.media = links.media();
        }
        let workspace = (self.given.workspace)();
        self.quick.follow(&self.given.backend, workspace.clone());
        self.follow_pins(workspace);
        for (note, pane) in &mut self.notes {
            if let Some(embeds) = self.quick.take_embeds(note.number()) {
                pane.set_embeds(embeds);
                if let (Some(links), Some(id)) = (&self.given.links, self.quick.id(note.number())) {
                    pane.set_assist(links.assist(id));
                }
            }
            pane.document().take_incoming();
        }
        let mut shared = self.shared.borrow_mut();
        if let Some(why) = self.quick.take_problems().pop() {
            shared.problem = Some(why);
        }
        let (folders, saved) = (self.quick.take_folders(), self.quick.take_saved());
        if let Some(saving) = &mut shared.saving {
            match folders {
                Some(Ok(folders)) => {
                    let chosen = saving.folders.get(saving.folder).cloned().unwrap_or_default();
                    saving.folders.extend(folders);
                    saving.folders.sort();
                    saving.folders.dedup();
                    saving.folder = saving.folders.iter().position(|folder| *folder == chosen).unwrap_or(0);
                }
                Some(Err(why)) => saving.problem = Some(format!("The folders could not be read: {why}")),
                None => {}
            }
            if let Some(Err(why)) = &saved {
                (saving.is_busy, saving.problem) = (false, Some(why.clone()));
            }
        }
        if let Some(Ok(())) = saved {
            if let Some(Saving { note, name, folders, folder, .. }) = shared.saving.take() {
                let place = folders.get(folder).filter(|folder| !folder.is_empty()).map_or_else(String::new, |folder| format!("/{folder}"));
                self.done = Some((note, format!("Saved as \u{201c}{}\u{201d} in Notes{place}.", name.trim())));
                self.focus = Focus::Text;
            }
        }
        match self.copy.take() {
            Some(Ok(path)) => {
                if let Some(note) = shared.bar.note() {
                    self.done = Some((note, format!("Copied to the file {}. The note stays in Notes.", path.display())));
                }
            }
            Some(Err(why)) => shared.problem = Some(format!("The file was not made: {why}")),
            None => {}
        }
    }

    /// Brings the pins of this workspace back, and keeps which ones there are for the next time.
    fn follow_pins(&mut self, workspace: Option<String>) {
        let account = self.given.backend.account().filter(|account| account.is_active());
        let now = account.zip(workspace).map(|(account, workspace)| (account.account_id.clone(), workspace));
        if let Some(mut earlier) = self.pins.follow(now) {
            let here: Vec<_> = self.notes.keys().filter_map(|note| self.quick.id(note.number())).collect();
            earlier.retain(|one| !here.contains(&&one.id));
            self.quick.bring_back(earlier);
        }
        let Some(waker) = self.waker.clone() else { return };
        let mut shared = self.shared.borrow_mut();
        // A note that is made now would take the place of what is being typed.
        while !self.composes && shared.turned.is_none() && shared.bar.note().is_none() && shared.bar.typed().is_empty() {
            let Some(back) = self.quick.take_back() else { break };
            match shared.bar.bring_back() {
                Ok(Some(note)) => {
                    if let Some(document) = self.quick.adopt(note.number(), back) {
                        let end = document.text().0.len_bytes();
                        let mut pane = NotePane::new("search-bar.note", "Quick note", document, View::Layout, waker.clone());
                        pane.go_to(end);
                        self.notes.insert(note, pane);
                    }
                }
                Ok(None) => break,
                Err(why) => shared.problem = Some(why),
            }
        }
        let Some(workspace) = self.pins.workspace() else { return };
        let open = shared.bar.note().filter(|note| !shared.bar.pins().contains(note));
        let pins = shared.bar.pins().iter().copied().chain(open);
        let pins = pins.filter_map(|note| self.quick.earlier(note.number(), workspace));
        let pins = pins.chain(self.quick.coming_back().cloned()).collect();
        if let Err(why) = self.pins.keep(pins) {
            shared.problem = Some(why);
        }
    }

    /// Takes the file or folder that was chosen for the note it was asked for, and names the files that are copied.
    fn add_chosen(&mut self) {
        let (file, folder) = (self.file.take(), self.folder.take());
        if let Some(chosen) = file {
            let asked = self.file_for.take();
            self.add_path(chosen, asked);
        }
        if let Some(chosen) = folder {
            let asked = self.folder_for.take();
            self.add_path(chosen, asked);
        }
        while let Some(mut arrived) = self.arriving.take() {
            let mut faults = arrived.faults.clone();
            let (note, after_link) = arrived.note;
            match self.notes.get_mut(&note) {
                _ if arrived.text.is_empty() => {}
                Some(pane) => {
                    let place = arrived.place(pane.text());
                    if after_link {
                        arrived.text.insert(0, '\n');
                    }
                    if !pane.replace(place..place, "", &arrived.text, arrived.by) {
                        faults.push("Attachment links could not be inserted. Any copied files are in Notes Media. Try adding the items again.".to_owned());
                    }
                }
                None => faults.push("The note was closed before the files were copied. They are in Notes Media.".to_owned()),
            }
            if !faults.is_empty() {
                self.attachment_problem(&faults.join(" "));
            }
        }
    }

    fn attachment_problem(&self, message: &str) {
        let mut shared = self.shared.borrow_mut();
        match &mut shared.problem {
            Some(problem) if !problem.contains(message) => {
                *problem = format!("{message} {problem}");
            }
            Some(_) => {}
            None => shared.problem = Some(message.to_owned()),
        }
    }

    fn add_path(&mut self, chosen: Result<PathBuf, String>, asked: Option<(Note, Actor)>) {
        let Some((note, by)) = asked else { return };
        let Some(at) = self.notes.get(&note).map(NotePane::caret) else { return };
        match chosen {
            Ok(path) => self.bring(note, at, &[path], by, false),
            Err(why) => self.shared.borrow_mut().problem = Some(format!("It was not added: {why}.")),
        }
    }

    /// Files are copied into Notes Media and then named at this place of the note; a folder becomes a link to its place.
    fn bring(&mut self, note: Note, place: usize, paths: &[PathBuf], by: Actor, after_link: bool) {
        let (Some(pane), Some(waker)) = (self.notes.get_mut(&note), &self.waker) else { return };
        let (Some(links), Some(id)) = (&mut self.given.links, self.quick.id(note.number())) else {
            self.attachment_problem("Files can be added once the note is kept.");
            return;
        };
        let text = pane.text();
        if !text.is_char_boundary(place) {
            self.attachment_problem("Files could not be added at this point in the note.");
            return;
        }
        self.arriving.start(((note, after_link), id), links.as_mut(), text, place, paths, by, waker);
    }

    /// The notes with a text that would be lost with the window.
    fn not_kept(&mut self) -> Vec<Note> {
        let quick = &self.quick;
        let notes = self.notes.iter_mut().filter_map(|(note, pane)| {
            (quick.keeping(note.number()) != Keeping::Yes && !pane.text().trim().is_empty()).then_some(*note)
        });
        notes.collect()
    }

    /// What the line under this note says, and whether something is wrong.
    fn says(&self, note: Note) -> (String, bool) {
        match self.quick.keeping(note.number()) {
            Keeping::Not(None) => ("Not kept yet: this note is only in this window.".to_owned(), false),
            Keeping::Not(Some(why)) => (format!("Not kept yet, and tried again by itself: {why}"), true),
            Keeping::Failed(why) => (format!("The last changes are not kept: {why}"), true),
            Keeping::Saving => ("Keeping the last changes.".to_owned(), false),
            Keeping::Yes => match &self.done {
                Some((of, done)) if *of == note => (done.clone(), false),
                _ => (format!("Kept in Notes/{FOLDER}. There is no file of it."), false),
            },
        }
    }

    /// Files were dropped on the note.
    fn add_files(&mut self, at: Point, paths: &[PathBuf], by: Actor) {
        let Showing::Note(note) = self.showing() else { return };
        let Some(pane) = self.notes.get_mut(&note) else { return };
        let Some(place) = pane.byte_at(at) else { return };
        self.bring(note, place, paths, by, false);
    }

    /// Links to carried items, importing files that are outside Notes Media when they are dropped.
    fn carried(&mut self, at: Point, what: &[OpenTarget], is_dropped: bool, context: &mut PartContext<'_>) {
        let Showing::Note(note) = self.showing() else { return };
        if is_dropped {
            self.shared.borrow_mut().problem = None;
        }
        let is_over = self.under(at) == Under::Text;
        let Some(pane) = self.notes.get_mut(&note) else { return };
        let place = pane.byte_at(at).filter(|_| is_over);
        let (links, id) = (self.given.links.as_mut(), self.quick.id(note.number()));
        let (mut direct, mut imports) = (Vec::new(), Vec::new());
        let mut unavailable = false;
        if let Some((links, id)) = links.zip(id).filter(|_| place.is_some()) {
            let media = is_dropped.then(|| links.media());
            for target in what {
                if let OpenTarget::File { path, .. } = target {
                    if media.as_ref().is_some_and(|media| !path.is_dir() && media.name_of(path).is_none()) {
                        imports.push(path.clone());
                        continue;
                    }
                }
                if let Some(text) = links.to_target(id, target).filter(|text| !text.is_empty()) {
                    direct.push(text);
                } else {
                    unavailable = true;
                }
            }
        }
        let accepts = !direct.is_empty() || !imports.is_empty();
        pane.drop_at((accepts && !is_dropped).then_some(at));
        match place.filter(|_| is_dropped && accepts) {
            Some(place) => {
                self.focus = Focus::Text;
                let by = actor(context.origin);
                let text = direct.join("\n");
                let after_link = !text.is_empty();
                if after_link && !pane.replace(place..place, "", &text, by) {
                    self.attachment_problem("The available links could not be inserted here. Try dropping the items again.");
                } else if !imports.is_empty() {
                    self.bring(note, place + text.len(), &imports, by, after_link);
                }
                if unavailable {
                    self.attachment_problem("Some dropped items could not be linked. Try dropping those items again.");
                }
            }
            None if is_dropped => self.attachment_problem("No link could be made here."),
            None if accepts => context.cursor(CursorShape::Move),
            _ => {}
        }
        context.redraw();
    }

    /// Opens the link that was followed in the note.
    fn follow_link(&mut self, context: &mut PartContext<'_>) {
        let Some(note) = self.shared.borrow().bar.note() else { return };
        let Some(link) = self.notes.get_mut(&note).and_then(NotePane::take_followed) else { return };
        let (Some(links), Some(id)) = (&mut self.given.links, self.quick.id(note.number())) else { return };
        if let Some(target) = links.follow(id, link) {
            context.open(target);
        }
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
        self.shared.borrow_mut().wants_field = Some(TYPED);
    }

    /// Closes the card. A note with text is pinned, an empty one goes. False: it has to stay, and the person is told why.
    fn close(&mut self) -> bool {
        self.close_as(true)
    }

    /// `pins`: a note with text becomes a pin. Without, it is only in Notes from now on.
    fn close_as(&mut self, pins: bool) -> bool {
        let mut shared = self.shared.borrow_mut();
        let note = shared.bar.note();
        let text = note.and_then(|note| self.notes.get_mut(&note)).map(|pane| pane.text().to_owned()).unwrap_or_default();
        let keeps = pins && !text.trim().is_empty();
        if let Err(why) = shared.bar.close(keeps) {
            shared.problem = Some(why);
            return false;
        }
        (shared.results, shared.saving) = (false, None);
        drop(shared);
        if let Some(note) = note {
            self.quick.closed(note.number(), &text);
            if !keeps {
                self.notes.remove(&note);
            }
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
        if shared.saving.take().is_some() {
            self.focus = Focus::Text;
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
            Press::Save => {
                let Some(note) = open else { return };
                let name = self.quick.name(note.number()).unwrap_or_default();
                self.quick.ask_folders(note.number());
                let mut shared = self.shared.borrow_mut();
                shared.saving = Some(Saving {
                    note,
                    name,
                    folders: vec![String::new(), FOLDER.to_owned()],
                    folder: 1,
                    is_busy: false,
                    problem: None,
                });
                shared.wants_field = Some(SAVE_NAME);
                drop(shared);
                self.focus = Focus::Bar;
            }
            Press::OpenInFull => {
                let id = open.and_then(|note| self.quick.id(note.number())).cloned();
                let Some(id) = id else { return };
                if self.close() {
                    context.hide();
                    context.open(handshake_note_place::target(&id.0, None));
                }
            }
            Press::CopyToFile => {
                let Some(pane) = open.and_then(|note| self.notes.get_mut(&note)) else { return };
                let text = pane.text().to_owned();
                if let Some(waker) = self.waker.clone() {
                    self.copy.ask(waker, move || copy_to_file(&handshake_note_part::name_of(&text), &text));
                }
            }
            Press::AddFolder => {
                if let (Some(note), Some(waker)) = (open, self.waker.clone()) {
                    self.folder_for = Some((note, actor(context.origin)));
                    self.folder.ask(waker, folder);
                }
            }
            Press::Unpin => {
                let Some(note) = open else { return };
                if self.quick.keeping(note.number()) != Keeping::Yes {
                    self.shared.borrow_mut().problem = Some("It can go without a pin once it is kept.".to_owned());
                } else if self.close_as(false) {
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
                    // The bar did this itself.
                    Goal::Type(_) => {}
                }
            }
        }
        for answer in answers {
            match answer {
                Answer::Stay => self.shared.borrow_mut().asks = None,
                Answer::Copy => {
                    let lost = self.not_kept();
                    let lost = self.notes.iter_mut().filter(|(note, _)| lost.contains(note));
                    let texts: Vec<_> = lost.map(|(_, pane)| pane.text().to_owned()).collect();
                    if context.copy(&texts.join("\n\n")).is_err() {
                        let why = "The text could not be copied. Another program may be using the clipboard.";
                        self.shared.borrow_mut().problem = Some(why.to_owned());
                    }
                }
                Answer::Save => {
                    let mut shared = self.shared.borrow_mut();
                    if let Some(saving) = shared.saving.as_mut().filter(|saving| !saving.is_busy) {
                        let folder = saving.folders.get(saving.folder).cloned().unwrap_or_default();
                        self.quick.save(saving.note.number(), &saving.name, &folder);
                        (saving.is_busy, saving.problem) = (true, None);
                    }
                }
                Answer::StopSaving => {
                    self.shared.borrow_mut().saving = None;
                    self.focus = Focus::Text;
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
            Wish::AddFile => {
                let note = self.shared.borrow().bar.note();
                if let (Some(note), Some(waker)) = (note, self.waker.clone()) {
                    self.file_for = Some((note, actor(context.origin)));
                    self.file.ask(waker);
                }
            }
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
                if shared.asks.is_none() && shared.saving.is_none() && !shared.results && shared.bar.note().is_none() {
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
        let problem = shared.problem.clone();
        drop(shared);
        let foot = foot.zip(open).map(|(rect, note)| {
            let (says, is_bad) = problem.map_or_else(|| self.says(note), |why| (why, true));
            Foot { rect, says, is_bad, is_there: self.quick.id(note.number()).is_some() }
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
        self.quick.started(waker.clone());
        self.waker = Some(waker);
    }

    fn woken(&mut self, context: &mut PartContext<'_>) {
        self.follow();
        self.add_chosen();
        let asked = self.shared.borrow().asks;
        if asked.is_some() {
            let lost = self.not_kept().len();
            self.shared.borrow_mut().asks = (lost > 0).then_some(lost);
            if lost == 0 {
                // Everything is kept by now, so there is nothing to ask any more.
                context.close_window();
            }
        }
        self.page.woken(context);
    }

    fn backend_changed(&mut self, context: &mut PartContext<'_>) {
        self.follow();
        context.redraw();
    }

    fn person_left(&mut self) {
        let mut shared = self.shared.borrow_mut();
        shared.problem = shared.bar.person_left().err();
        (shared.results, shared.turned, shared.asks, shared.saving) = (false, None, None, None);
        shared.done.clear();
        shared.answers.clear();
        drop(shared);
        self.page.person_left();
        self.quick.person_left();
        (self.done, self.file_for, self.folder_for, self.chosen) = (None, None, None, None);
        self.pins = Pins::default();
        self.notes.clear();
        self.last.clear();
        self.tools.hide();
        (self.focus, self.held, self.composes, self.gives_up) = (Focus::Bar, None, false, false);
    }

    fn draw(&mut self, frame: &mut PartFrame<'_>) {
        self.is_focused |= frame.focused;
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
        self.follow();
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
            Showing::Saving => SAVING,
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
        let on_page = matches!(showing, Showing::Results | Showing::Question | Showing::Saving);
        let page = Rect::new(0.0, pins_high, wide, if on_page { end } else { self.strip });
        let first = frame.list.items.len();
        self.page.draw(page, in_bar, frame);
        let mut foot = None;
        if let Showing::Note(note) = showing {
            let tools = Rect::new(0.0, self.strip, wide, self.strip + handshake_note_tools::HEIGHT);
            let line = Rect::new(pad, (end - FOOT).max(tools.y1), wide - pad, end.max(tools.y1));
            let choices = (self.given.choices)();
            if let Some(pane) = self.notes.get_mut(&note) {
                if self.chosen.as_ref().is_none_or(|(of, chosen)| (*of, chosen) != (note, &choices)) {
                    pane.set_callout_types(&choices.callouts);
                    pane.set_options(choices.options);
                    self.chosen = Some((note, choices));
                }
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
        if let Some(after) = self.quick.again() {
            frame.again = Some(frame.again.map_or(after, |again| again.min(after)));
        }
    }

    fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        if let PartInput::Files { at, paths } = input {
            return self.add_files(*at, paths, actor(context.origin));
        }
        match input {
            PartInput::Carried { at, what } => return self.carried(*at, what, false, context),
            PartInput::Dropped { at, what } => return self.carried(*at, what, true, context),
            PartInput::CarriedAway => {
                if let Some(pane) = self.pane() {
                    pane.drop_at(None);
                }
                return;
            }
            _ => {}
        }
        self.is_focused |= matches!(input, PartInput::PointerDown { .. } | PartInput::Key { .. } | PartInput::Text(_));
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
                if matches!(input, PartInput::PointerDown { .. } | PartInput::Key { .. } | PartInput::Text(_)) {
                    // It was read by now.
                    self.shared.borrow_mut().problem = None;
                }
                let used = self.pane().is_some_and(|pane| pane.input(input, context));
                if let PartInput::Key { key: Some(Key::Escape), .. } = input {
                    if !used {
                        self.step_back(context);
                    }
                }
            }
        }
        self.follow_link(context);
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
        self.is_focused = true;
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
        self.follow_link(context);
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
        if self.gives_up {
            return Closing::Ready;
        }
        let open = self.shared.borrow().bar.note();
        if let Some(text) = open.and_then(|note| self.notes.get_mut(&note)).map(|pane| pane.text().to_owned()) {
            if text.trim().is_empty() {
                // Nothing of an empty one stays.
                self.close();
            } else if let Some(note) = open {
                self.quick.closed(note.number(), &text);
            }
        }
        let many = self.not_kept().len();
        if many == 0 {
            return Closing::Ready;
        }
        self.shared.borrow_mut().asks = Some(many);
        self.field_gets_keys();
        Closing::Asks
    }
}
