use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use handshake_code_documents::form::FileForm;
use handshake_code_documents::viewer::Viewer;
use handshake_code_documents::{Actor, Asked, FileId, FileInfo, OfSide, SideId, State, Zone};
use handshake_code_editor_text_encoding::{Encoding, Form};
use handshake_page_view::PageView;
use handshake_shell_part::shortcuts::{Command, Context};
use handshake_shell_part::{
    Closing, OpenTarget, Part, PartAction, PartContext, PartFrame, PartInput, PartText, PartTree, PartWaker,
};
use handshake_text_pane::{actor, Inset, TextPane};
use handshake_text_view_session::{Eol, Indent, Language, PathAbove, Step, Steps, TextView};
use kumihimo_ui::controls::Key;
use kumihimo_ui::design::MetricToken;
use kumihimo_ui::display::{ImageId, Prim};
use kumihimo_ui::geom::{Point, Rect};
use kumihimo_ui::paint::ImageRef;
use kumihimo_ui::tokens::ColorToken;
use serde_json::Value;

use crate::bar::{Bar, Choice, Shown};
use crate::choose::{Chooser, Purpose};
use crate::format::{Choices, Format};
use crate::path_line::PathLine;
use crate::picker::Picker;
use crate::status::{About, Status};
use crate::tabs::{TabAct, Tabs};
use crate::views::FileView;
use crate::{Given, LineAuthor, LineAuthors, MakeAssist, MakeInset, Terminal};

mod saving;

/// Commands beside those of the text.
const OWN: [&str; 34] = [
    "keep_tab",
    "reveal_in_explorer",
    "open_recent",
    "pin_tab",
    "save",
    "save_without_formatting",
    "save_all",
    "save_as",
    "new_file",
    "open_file",
    "close_tab",
    "close_group_tabs",
    "close_all_tabs",
    "close_saved_tabs",
    "reopen_closed_tab",
    "next_tab",
    "previous_tab",
    "next_recent_tab",
    "previous_recent_tab",
    "open_tab_1",
    "open_tab_2",
    "open_tab_3",
    "open_tab_4",
    "open_tab_5",
    "open_tab_6",
    "open_tab_7",
    "open_tab_8",
    "open_last_tab",
    "move_tab_left",
    "move_tab_right",
    "change_language",
    "run_selection_in_terminal",
    "run_file_in_terminal",
    "copy_path",
];
/// Commands of the text that a pane carries out with the clipboard, or that belong to what helps with typing.
const OF_PANE: [&str; 16] = [
    "add_remark",
    "next_remark",
    "previous_remark",
    "toggle_remarks",
    "hide_remark",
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
/// How many closed files can be opened again, the last one first.
const CLOSED: usize = 50;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Text,
    Bar,
    Tabs,
    Path,
    Status,
    Picker,
}

/// What closes as soon as its text is saved.
#[derive(Clone, PartialEq, Eq)]
enum Closes {
    Window,
    Tabs(Vec<FileId>),
}

/// What is chosen in the list above the text.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Picks {
    /// A folder or a file opened lately.
    Recent,
    Indent,
    Language,
    /// A step beside one of the path above the text.
    Step,
    Eol,
    /// Whether the encoding is for reading again or for saving.
    EncodingFor,
    ReadAs,
    SaveAs,
}

/// What all sides have together.
#[derive(Clone)]
pub(crate) struct Shared {
    assist: Rc<MakeAssist>,
    terminal: Option<Rc<Terminal>>,
    inset: Option<Rc<RefCell<MakeInset>>>,
    path_above: Option<Rc<dyn PathAbove>>,
    choices: Option<Rc<dyn Choices>>,
    format: Option<Rc<dyn Format>>,
    authors: Option<Rc<LineAuthors>>,
    closed: Rc<RefCell<Vec<(PathBuf, u32, u32)>>>,
}

impl Shared {
    pub fn new(assist: MakeAssist, given: Given) -> Self {
        Self {
            assist: Rc::new(assist),
            terminal: given.terminal.map(Rc::new),
            inset: given.inset.map(|inset| Rc::new(RefCell::new(inset))),
            path_above: given.path_above.map(Rc::from),
            choices: given.choices.map(Rc::from),
            format: given.format.map(Rc::from),
            authors: given.authors.map(Rc::new),
            closed: Rc::default(),
        }
    }
}

/// One side: its tabs and the file in front of them.
pub(crate) struct TextPart {
    files: OfSide,
    assist: Rc<MakeAssist>,
    panes: HashMap<FileId, TextPane>,
    /// For files that are no text, and tables.
    views: HashMap<FileId, FileView>,
    /// Tables that the person wants to see as text.
    as_text: HashSet<FileId>,
    waker: Option<PartWaker>,
    /// Where to go in files that are still being read.
    wanted: Vec<Asked>,
    tabs: Tabs,
    path_above: Option<Rc<dyn PathAbove>>,
    path: PathLine,
    /// What the list offers instead of a step of the path.
    beside: Vec<Step>,
    /// What the list of things opened lately offers, and whether it is a folder.
    lately: Vec<(PathBuf, bool)>,
    status: Status,
    picker: Option<(Picks, Picker)>,
    chooser: Chooser,
    bar: PageView,
    shown: Rc<RefCell<Shown>>,
    bar_area: Rect,
    focus: Focus,
    /// What the pointer went down in gets it until it goes up.
    held: Option<Focus>,
    /// What was asked to close and has unsaved text.
    closing: Option<Closes>,
    /// It closes as soon as everything in it is saved, which this asked for.
    closes: Option<Actor>,
    /// The person gives up what is not saved.
    gives_up: bool,
    /// The file that Ctrl+Tab reached. It counts as the last used one when something else is done.
    walked: Option<FileId>,
    closed: Rc<RefCell<Vec<(PathBuf, u32, u32)>>>,
    terminal: Option<Rc<Terminal>>,
    inset: Option<Rc<RefCell<MakeInset>>>,
    /// What each text showed between its lines last.
    inset_seen: HashMap<FileId, u64>,
    /// The text with an inset that did not start yet.
    new_inset: Option<FileId>,
    choices: Option<Rc<dyn Choices>>,
    /// For which choices and which language each text was dressed.
    dressed: HashMap<FileId, (u64, &'static str)>,
    format: Option<Rc<dyn Format>>,
    authors: Option<Rc<LineAuthors>>,
    /// When to ask again who changed the line.
    author_after: Option<Duration>,
    /// How many saves wait for their formatting.
    formatting: Rc<Cell<usize>>,
}

impl TextPart {
    /// Those that a side carries out.
    pub fn commands() -> Vec<&'static str> {
        let mut runs: Vec<_> = OWN.into_iter().chain(OF_PANE).chain(TextView::commands()).collect();
        runs.sort_unstable();
        runs.dedup();
        runs
    }

    pub fn new(files: OfSide, shared: Shared) -> Self {
        let shown = Rc::new(RefCell::new(Shown::default()));
        Self {
            files,
            assist: shared.assist,
            panes: HashMap::new(),
            views: HashMap::new(),
            as_text: HashSet::new(),
            waker: None,
            wanted: Vec::new(),
            tabs: Tabs::default(),
            path_above: shared.path_above,
            path: PathLine::default(),
            beside: Vec::new(),
            lately: Vec::new(),
            status: Status::default(),
            picker: None,
            chooser: Chooser::default(),
            bar: PageView::new("text.bar", "File", Box::new(Bar(Rc::clone(&shown)))).beside_another(),
            shown,
            bar_area: Rect::xywh(0.0, 0.0, 0.0, 0.0),
            focus: Focus::Text,
            held: None,
            closing: None,
            closes: None,
            gives_up: false,
            walked: None,
            closed: shared.closed,
            terminal: shared.terminal,
            inset: shared.inset,
            inset_seen: HashMap::new(),
            new_inset: None,
            choices: shared.choices,
            dressed: HashMap::new(),
            format: shared.format,
            authors: shared.authors,
            author_after: None,
            formatting: Rc::default(),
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
        self.views.retain(|id, _| files.iter().any(|file| file.id == *id));
        self.inset_seen.retain(|id, _| self.panes.contains_key(id));
        self.dressed.retain(|id, _| self.panes.contains_key(id));
        self.as_text.retain(|id| files.iter().any(|file| file.id == *id));
        self.wanted.retain(|wanted| files.iter().any(|file| file.id == wanted.id));
        if self.files.front().is_none() {
            self.files.set_front(self.files.next_front());
        }
        let front = self.files.front();
        if let Some(id) = front {
            if !self.panes.contains_key(&id) {
                if let Some(text) = self.files.text(id) {
                    let mut assist = (self.assist)();
                    assist.opened(&text);
                    let mut pane = TextPane::new("text.field", "Text", text);
                    pane.set_assist(assist);
                    // Where the cursor was in another side, or before the last restart.
                    let text = Arc::clone(pane.view().document()).text().0;
                    let cursor = self.files.cursors(id).first().copied().filter(|cursor| *cursor > 0);
                    if let Some(line) = cursor.and_then(|cursor| text.byte_to_line(cursor.min(text.len_bytes()))) {
                        pane.view().go_to(line, 0);
                    }
                    self.panes.insert(id, pane);
                }
            }
        }
        self.dress(front);
        self.take_inset(front);
        self.take_view(front.and_then(|id| files.iter().find(|file| file.id == id)));
        self.tabs.take(&files, &self.files.pinned(), self.files.preview(), front);
        let panes = &mut self.panes;
        self.wanted.retain(|wanted| {
            let Some(pane) = panes.get_mut(&wanted.id) else { return true };
            if let Some(line) = wanted.line {
                let from_0 = |number: u32| number.saturating_sub(1) as usize;
                pane.view().go_to(from_0(line), from_0(wanted.column.unwrap_or(1)));
            }
            false
        });
        // Also after it went to a place that another part asked for.
        self.tell_cursors();
        let mut shown = self.shown.borrow_mut();
        let file = front.and_then(|id| files.iter().find(|file| file.id == id).cloned());
        if shown.file.as_ref().map(|file| file.id) != front {
            shown.refused = None;
        }
        shown.file = file;
        if let Some(problem) = self.files.take_problem() {
            shown.refused = Some(problem);
        }
        if let Some(closing) = &self.closing {
            let names = names_of(&self.unsaved(closing));
            shown.closing = (!names.is_empty()).then_some(names);
        }
        drop(shown);
        if self.closes.is_none() && self.shown.borrow().closing.is_none() {
            self.closing = None;
        }
        self.tell_status();
        let steps = match (&self.path_above, front.and_then(|id| self.panes.get_mut(&id))) {
            (Some(above), Some(pane)) => above.steps(&Arc::clone(pane.view().document()), pane.view().caret()),
            _ => Vec::new(),
        };
        self.path.take(steps);
    }

    /// Puts what belongs between the lines of the text in front there.
    fn take_inset(&mut self, front: Option<FileId>) {
        let (Some(make), Some(id), Some(waker)) = (&self.inset, front, &self.waker) else { return };
        let Some(pane) = self.panes.get_mut(&id) else { return };
        let document = Arc::clone(pane.view().document());
        let made = (make.borrow_mut())(&document, self.inset_seen.entry(id).or_default());
        match made {
            Some(Some((line, mut part))) => {
                part.started(waker.clone());
                pane.set_inset(Some(Inset { line, part }));
                // The rest of its start needs the window.
                self.new_inset = Some(id);
                waker.wake();
            }
            Some(None) => pane.set_inset(None),
            None => {}
        }
    }

    /// The text in front follows the settings.
    fn dress(&mut self, front: Option<FileId>) {
        let Some((choices, id)) = self.choices.as_ref().zip(front) else { return };
        let Some(pane) = self.panes.get_mut(&id) else { return };
        let now = (choices.revision(), pane.view().document().language().id);
        if self.dressed.insert(id, now) != Some(now) {
            if let Err(why) = choices.dress(pane) {
                self.shown.borrow_mut().refused = Some(why);
            }
        }
    }

    /// What the line under the text says.
    fn tell_status(&mut self) {
        self.author_after = None;
        let file = self.shown.borrow().file.clone();
        let Some(file) = file else { return self.status.take(String::new(), String::new(), Vec::new()) };
        let state = match (&file.state, file.saving, file.unsaved) {
            (State::Reading, ..) => "Opening",
            (State::NotRead(_), ..) => "Not opened",
            (State::Ready(_), true, _) => "Saving",
            (State::Ready(_), false, true) => "Not saved",
            (State::Ready(_), false, false) => "Saved",
        };
        let left = match &file.path {
            Some(path) => format!("{state}: {}", path.display()),
            None => state.to_owned(),
        };
        let (mut author, mut right) = (String::new(), Vec::new());
        if file.state == State::Ready(Viewer::Table) {
            right.push((About::View, if self.views.contains_key(&file.id) { "Table" } else { "Text" }.to_owned()));
        }
        if let (Some(pane), Some(form)) = (self.panes.get_mut(&file.id), file.form) {
            let text = Arc::clone(pane.view().document());
            let (start, before) = pane.view().line_before_caret();
            let line = text.text().0.byte_to_line(start).map_or(1, |line| line + 1);
            if !self.views.contains_key(&file.id) {
                if let (Some(authors), Some(path)) = (&self.authors, &file.path) {
                    match authors(path, &text, line - 1) {
                        LineAuthor::Nobody => {}
                        LineAuthor::Later(after) => self.author_after = Some(after),
                        LineAuthor::Says(says) => author = says,
                    }
                }
                right.push((About::Place, format!("Line {line}, column {}", before.chars().count() + 1)));
                right.push((About::Indent, indent_words(text.indent())));
            }
            right.push((About::Encoding, form.encoding_label()));
            right.push((About::Eol, if form.is_mixed { "LF and CRLF" } else { eol_words(form.eol) }.to_owned()));
            right.push((About::Language, text.language().label.to_owned()));
        }
        self.status.take(left, author, right);
    }

    /// Makes the view of a file that is not shown as text, and lets go of one that does not fit any more.
    fn take_view(&mut self, front: Option<&FileInfo>) {
        let Some((file, waker)) = front.zip(self.waker.as_ref()) else { return };
        let viewer = match file.state {
            State::Ready(Viewer::Table) if self.as_text.contains(&file.id) => Viewer::Text,
            State::Ready(viewer) => viewer,
            _ => return,
        };
        if self.views.get(&file.id).is_some_and(|view| view.is_of(viewer, file.read)) {
            return;
        }
        match FileView::open(&self.files, file.id, viewer, waker) {
            Some(view) => self.views.insert(file.id, view),
            None => self.views.remove(&file.id),
        };
    }

    fn view(&self) -> Option<&FileView> {
        self.views.get(&self.files.front()?)
    }

    fn view_mut(&mut self) -> Option<&mut FileView> {
        self.views.get_mut(&self.files.front()?)
    }

    /// The text in front; `None` while its table is shown.
    fn pane(&mut self) -> Option<&mut TextPane> {
        if self.view().is_some() {
            return None;
        }
        self.panes.get_mut(&self.files.front()?)
    }

    fn front(&self) -> Option<&TextPane> {
        if self.view().is_some() {
            return None;
        }
        self.panes.get(&self.files.front()?)
    }

    /// Takes the answer of a dialog.
    fn chosen(&mut self) {
        let Some((purpose, chosen)) = self.chooser.take() else { return };
        let done = match (purpose, chosen) {
            (_, Err(why)) => Err(why),
            (Purpose::Open, Ok(Some(path))) => {
                self.files.open(&path, None, None);
                Ok(())
            }
            (Purpose::Save(id, by), Ok(Some(path))) => self.files.save_as(id, path, by),
            (Purpose::Open, Ok(None)) => Ok(()),
            (Purpose::Save(..), Ok(None)) => {
                // Who does not say where it goes does not close it either.
                (self.closes, self.closing) = (None, None);
                self.shown.borrow_mut().closing = None;
                Ok(())
            }
        };
        if done.is_err() {
            self.closes = None;
        }
        self.shown.borrow_mut().refused = done.err();
    }

    /// Closes these files. Of those with unsaved text the person is asked first.
    fn close_tabs(&mut self, ids: Vec<FileId>) {
        let (mut left, mut asked) = (Vec::new(), None);
        for id in ids {
            self.remember(id);
            if self.files.close(id).is_err() {
                asked = asked.or(Some(id));
                left.push(id);
            }
        }
        if let Some(asked) = asked {
            // The person sees what the question is about.
            self.files.set_front(Some(asked));
            let closing = Closes::Tabs(left);
            self.shown.borrow_mut().closing = Some(names_of(&self.unsaved(&closing)));
            self.closing = Some(closing);
            self.ask();
        } else {
            self.focus = Focus::Text;
        }
    }

    /// For opening it again where the person was.
    fn remember(&mut self, id: FileId) {
        let Some(path) = self.files.file(id).and_then(|file| file.path) else { return };
        let (line, column) = self.panes.get_mut(&id).map_or((1, 1), |pane| {
            let (start, before) = pane.view().line_before_caret();
            let line = pane.view().document().text().0.byte_to_line(start).unwrap_or(0);
            (line as u32 + 1, before.chars().count() as u32 + 1)
        });
        let mut all = self.closed.borrow_mut();
        all.retain(|(closed, ..)| *closed != path);
        all.push((path, line, column));
        if all.len() > CLOSED {
            all.remove(0);
        }
    }

    fn reopen_closed(&mut self) -> bool {
        loop {
            let Some((path, line, column)) = self.closed.borrow_mut().pop() else { return false };
            if !self.files.files().iter().any(|file| file.path.as_ref() == Some(&path)) {
                self.files.open(&path, Some(line), Some(column));
                return true;
            }
        }
    }

    /// The tab that the pointer takes along.
    pub fn dragged(&self) -> Option<FileId> {
        self.tabs.dragged()
    }

    /// Takes a tab of this side to another place.
    pub fn drop_tab(&mut self, to: Option<(SideId, Zone)>) {
        if let Some((file, (side, zone))) = self.tabs.dragged().zip(to) {
            self.files.drop_tab(file, side, zone);
        }
        self.tabs.let_go();
        self.held = None;
    }

    /// Between which tabs something dropped here comes, and where that is; `None` beside the tabs.
    pub fn gap_at(&self, at: Point) -> Option<(usize, Rect)> {
        let (gap, x) = Some(self.tabs.gap_at(at.x)).filter(|_| self.tabs.contains(at))?;
        Some((gap, Rect::new(x - 1.0, 0.0, x + 2.0, self.tabs.height())))
    }

    /// Whether it asks about unsaved text.
    pub fn is_asking(&self) -> bool {
        self.closing.is_some()
    }

    /// The unsaved files among those that are to close.
    fn unsaved(&self, closing: &Closes) -> Vec<FileInfo> {
        let files = match closing {
            Closes::Window => self.files.all().files(),
            Closes::Tabs(ids) => self.files.files().into_iter().filter(|file| ids.contains(&file.id)).collect(),
        };
        files.into_iter().filter(|file| file.unsaved || file.saving).collect()
    }

    /// Shows the tab that is this many to the right of the one in front.
    fn step_tab(&mut self, by: isize) {
        let files = self.files.files();
        let Some(at) = files.iter().position(|file| Some(file.id) == self.files.front()) else { return };
        let to = (at as isize + by).rem_euclid(files.len() as isize) as usize;
        self.files.set_front(Some(files[to].id));
    }

    fn show_tab(&mut self, file: Option<&FileInfo>) -> bool {
        if let Some(file) = file {
            self.files.set_front(Some(file.id));
            self.focus = Focus::Text;
        }
        file.is_some()
    }

    fn take_tab(&mut self, act: Option<TabAct>) {
        match act {
            Some(TabAct::Show(id)) => {
                self.files.set_front(Some(id));
                self.focus = Focus::Text;
            }
            Some(TabAct::Close(id)) => self.close_tabs(vec![id]),
            Some(TabAct::Pin(id)) => self.files.pin(id),
            Some(TabAct::Keep(id)) => self.files.keep(id),
            None => {}
        }
    }

    /// Opens the list for what was pressed in the line under the text.
    fn change(&mut self, about: About, context: &mut PartContext<'_>) {
        let front = self.files.front();
        if let (About::View, Some(id)) = (about, front) {
            if !self.as_text.remove(&id) {
                self.as_text.insert(id);
            }
            return;
        }
        let (Some(text), Some(form)) = (
            front.and_then(|id| self.files.text(id)),
            front.and_then(|id| self.files.file(id)).and_then(|file| file.form),
        ) else {
            return;
        };
        let (picks, title, options, now) = match about {
            About::View => return,
            // The search bar asks for it.
            About::Place => return context.run("go_to_line"),
            About::Indent => {
                let now = text.indent();
                let now = INDENTS.iter().position(|(width, spaces)| (*width, *spaces) == (now.width, now.spaces));
                let options = INDENTS.iter().map(|(width, spaces)| indent_words(Indent { width: *width, spaces: *spaces }));
                (Picks::Indent, "Indent of this file", options.collect(), now)
            }
            About::Eol => {
                let options = vec!["LF, for Linux, macOS and the web".to_owned(), "CRLF, for Windows".to_owned()];
                (Picks::Eol, "Line ends of this file", options, Some(usize::from(form.eol == Eol::Crlf)))
            }
            About::Encoding => {
                let options = vec!["Read the file again in another encoding".to_owned(), "Save in another encoding".to_owned()];
                (Picks::EncodingFor, "Encoding of this file", options, None)
            }
            About::Language => {
                let options = Language::all().iter().map(|language| language.label.to_owned()).collect();
                let now = Language::all().iter().position(|language| language.id == text.language().id);
                (Picks::Language, "Language of this file", options, now)
            }
        };
        self.pick(picks, title, options, now);
    }

    fn pick(&mut self, picks: Picks, title: &str, options: Vec<String>, now: Option<usize>) {
        self.picker = Some((picks, Picker::new(title, options, now)));
        self.focus = Focus::Picker;
    }

    /// Carries out what was taken from the list.
    fn picked(&mut self) {
        let Some((picks, picker)) = &self.picker else { return };
        let Some((option, by)) = picker.take() else { return };
        let picks = *picks;
        self.leave_picker();
        if picks == Picks::Recent {
            let done = match std::mem::take(&mut self.lately).into_iter().nth(option) {
                Some((folder, true)) => self.files.open_folder(folder, by),
                Some((file, false)) => {
                    self.files.open(&file, None, None);
                    Ok(())
                }
                None => Ok(()),
            };
            self.shown.borrow_mut().refused = done.err();
            return;
        }
        let Some(id) = self.files.front() else { return };
        let Some(text) = self.files.text(id) else { return };
        let Some(form) = self.files.file(id).and_then(|file| file.form) else { return };
        let done = match picks {
            Picks::Recent => return,
            Picks::Indent => {
                if let Some((width, spaces)) = INDENTS.get(option) {
                    text.set_indent(Indent { width: *width, spaces: *spaces });
                }
                Ok(())
            }
            Picks::Eol => {
                let eol = if option == 0 { Eol::Lf } else { Eol::Crlf };
                self.files.set_form(id, FileForm { eol, is_mixed: false, ..form });
                Ok(())
            }
            Picks::EncodingFor => {
                let (picks, title) = match option {
                    0 => (Picks::ReadAs, "Read the file again in"),
                    _ => (Picks::SaveAs, "Save in"),
                };
                let names = forms().map(|form| FileForm { text: form, eol: Eol::Lf, is_mixed: false }.encoding_label());
                let now = forms().position(|one| one == form.text);
                return self.pick(picks, title, names.collect(), now);
            }
            Picks::ReadAs => forms().nth(option).map_or(Ok(()), |form| self.files.reopen_as(id, form.encoding, by)),
            Picks::SaveAs => {
                if let Some(chosen) = forms().nth(option) {
                    self.files.set_form(id, FileForm { text: chosen, ..form });
                    self.save(true, by);
                }
                return;
            }
            Picks::Step => {
                let next = self.path_above.as_ref().zip(self.beside.get(option)).and_then(|(above, step)| above.pick(&text, step));
                if let Some(steps) = next {
                    self.offer(steps);
                }
                return;
            }
            Picks::Language => {
                if let Some(language) = Language::all().get(option) {
                    text.set_language(language);
                }
                Ok(())
            }
        };
        self.shown.borrow_mut().refused = done.err();
    }

    /// Shows the folders and the files that were opened lately, without the folders that are open and the file in front.
    fn open_recent(&mut self) {
        let (open, front) = (self.files.folders(), self.files.front().and_then(|id| self.files.file(id)?.path));
        let folders = self.files.recent_folders().into_iter().filter(|folder| !open.contains(folder));
        let files = self.files.recent_files().into_iter().filter(|file| Some(file) != front.as_ref());
        self.lately = folders.map(|folder| (folder, true)).chain(files.map(|file| (file, false))).collect();
        if self.lately.is_empty() {
            self.shown.borrow_mut().refused = Some("Nothing else was opened lately.".to_owned());
            return;
        }
        let words = |(path, is_folder): &(PathBuf, bool)| {
            format!("{}{}", if *is_folder { "Folder: " } else { "" }, path.display())
        };
        let options = self.lately.iter().map(words).collect();
        self.pick(Picks::Recent, "Open recent", options, None);
    }

    /// The tabs that a command for many of them closes.
    fn close_unpinned(&mut self, files: &[FileInfo]) {
        let pinned = self.files.pinned();
        self.close_tabs(files.iter().map(|file| file.id).filter(|id| !pinned.contains(id)).collect());
    }

    /// Shows what stands beside a step of the path.
    fn open_step(&mut self, at: usize) {
        let Some(document) = self.files.front().and_then(|id| self.files.text(id)) else { return };
        if let Some((above, step)) = self.path_above.as_ref().zip(self.path.step(at)) {
            let steps = above.beside(&document, step);
            self.offer(steps);
        }
    }

    fn offer(&mut self, steps: Steps) {
        let words = |step: &Step| format!("{}{}", "    ".repeat(step.level.into()), step.text);
        let options = steps.all.iter().map(words).collect();
        self.beside = steps.all;
        self.pick(Picks::Step, "Go to", options, Some(steps.chosen));
    }

    fn leave_picker(&mut self) {
        self.picker = None;
        self.focus = Focus::Text;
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
                let left = self.closing.iter().flat_map(|closing| self.unsaved(closing));
                for file in left.collect::<Vec<_>>() {
                    if file.path.is_some() {
                        self.store(file.id, true, by);
                    }
                }
                self.closes = Some(by);
                Ok(())
            }
            (Choice::CloseAnyway, _) if by == Actor::Model => {
                Err("Only the person at this computer gives up text that is not saved.".to_owned())
            }
            (Choice::CloseAnyway, _) => {
                self.shown.borrow_mut().closing = None;
                match self.closing.take() {
                    Some(Closes::Tabs(ids)) => ids.into_iter().try_for_each(|id| match self.files.file(id) {
                        Some(_) => self.files.discard(id, by),
                        None => Ok(()),
                    }),
                    _ => {
                        self.gives_up = true;
                        context.close_window();
                        Ok(())
                    }
                }
            }
            (Choice::Stay, _) => {
                self.shown.borrow_mut().closing = None;
                (self.closing, self.closes) = (None, None);
                Ok(())
            }
            (_, None) => Ok(()),
        };
        self.shown.borrow_mut().refused = done.err();
        self.focus = Focus::Text;
        self.close_when_saved(context);
    }

    fn close_when_saved(&mut self, context: &mut PartContext<'_>) {
        let (Some(by), Some(closing)) = (self.closes, self.closing.clone()) else { return };
        let left = self.unsaved(&closing);
        if self.chooser.is_open() || self.formatting.get() > 0 || left.iter().any(|file| file.saving) {
            return;
        }
        if left.is_empty() {
            (self.closing, self.closes) = (None, None);
            self.shown.borrow_mut().closing = None;
            match closing {
                Closes::Window => context.close_window(),
                Closes::Tabs(ids) => self.close_tabs(ids.into_iter().filter(|id| self.files.file(*id).is_some()).collect()),
            }
            return;
        }
        // Text without a file needs a place first, one after the other.
        let without = left.iter().find(|file| file.path.is_none()).map(|file| file.id);
        if let Some(id) = without.filter(|_| left.iter().all(|file| file.problem.is_none())) {
            self.save_as(id, by);
            return;
        }
        self.closes = None;
        let why = left.iter().find_map(|file| file.problem.clone());
        self.shown.borrow_mut().refused = why.or_else(|| Some("Not everything could be saved.".to_owned()));
        self.ask();
    }

    /// Something else is done after Ctrl+Tab, so the file that it reached is the one used last.
    fn end_walk(&mut self) {
        // The window stayed open after all, so what is typed from now on is asked about again.
        self.gives_up = false;
        if let Some(id) = self.walked.take() {
            self.files.walked(id);
        }
    }

    /// The selected text, or the lines of the cursors, or the whole file.
    fn run_in_terminal(&mut self, whole: bool, context: &mut PartContext<'_>) -> bool {
        let path = self.files.front().and_then(|id| self.files.file(id)?.path);
        let text = if whole { None } else { self.pane().and_then(|pane| pane.view().copy_text()) };
        let Some(terminal) = &self.terminal else { return false };
        match (whole, path, text) {
            (true, Some(path), _) => (terminal.run_file)(path),
            (false, _, Some(text)) => (terminal.run)(text),
            _ => return false,
        }
        context.show("terminal");
        true
    }

    /// A save that comes by itself leaves the lines alone in which the person types.
    fn tell_cursors(&mut self) {
        let Some(id) = self.files.front() else { return };
        if let Some(pane) = self.panes.get_mut(&id) {
            let main = pane.view().caret();
            let all = pane.view().selections().cursors.cursors().iter().map(|cursor| cursor.head);
            let heads = std::iter::once(main).chain(all.filter(|head| *head != main)).collect();
            self.files.set_cursors(id, heads);
        }
    }
}

/// The widths of an indent that are offered, and whether it is made of spaces.
const INDENTS: [(usize, bool); 8] =
    [(2, true), (3, true), (4, true), (6, true), (8, true), (2, false), (4, false), (8, false)];

fn indent_words(indent: Indent) -> String {
    format!("{}: {}", if indent.spaces { "Spaces" } else { "Tab width" }, indent.width)
}

fn eol_words(eol: Eol) -> &'static str {
    match eol {
        Eol::Lf => "LF",
        Eol::Crlf => "CRLF",
    }
}

/// Every encoding that a file can be written in, and UTF-8 also with its mark.
fn forms() -> impl Iterator<Item = Form> {
    Encoding::all().flat_map(|encoding| {
        let is_utf_8 = encoding == Encoding::UTF_8;
        let is_utf_16 = encoding.name().starts_with("UTF-16");
        let marked = is_utf_8.then_some(Form { encoding, mark: true });
        std::iter::once(Form { encoding, mark: is_utf_16 }).chain(marked)
    })
}

fn names_of(files: &[FileInfo]) -> Vec<String> {
    files.iter().map(|file| file.name.clone()).collect()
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
        self.chooser.started(waker.clone());
        self.waker = Some(waker);
    }

    fn backend_changed(&mut self, context: &mut PartContext<'_>) {
        for inset in self.panes.values_mut().filter_map(TextPane::inset) {
            inset.part.backend_changed(context);
        }
    }

    fn person_left(&mut self) {
        self.closed.borrow_mut().clear();
        self.wanted.clear();
        self.lately.clear();
        (self.picker, self.closing, self.closes) = (None, None, None);
        self.gives_up = false;
        self.bar.person_left();
    }

    fn woken(&mut self, context: &mut PartContext<'_>) {
        if let Some(pane) = self.new_inset.take().and_then(|id| self.panes.get_mut(&id)) {
            if let Some(inset) = pane.inset() {
                inset.part.backend_changed(context);
            }
            pane.focus_inset(true, context);
            self.focus = Focus::Text;
        }
        for inset in self.panes.values_mut().filter_map(TextPane::inset) {
            inset.part.woken(context);
        }
        self.chosen();
        self.close_when_saved(context);
    }

    fn draw(&mut self, frame: &mut PartFrame<'_>) {
        self.update();
        if let Some(after) = self.author_after {
            frame.again = Some(frame.again.map_or(after, |again| again.min(after)));
        }
        let area = frame.area();
        let metric = |token| frame.design.metric(token);
        let (tabs, status) = (metric(MetricToken::SizeFrameTabStripH), metric(MetricToken::SizeFrameStatusBarH));
        let color = frame.design.color(ColorToken::SurfacePanel);
        frame.list.push(Prim::Rect { rect: area, color });
        let has_file = self.files.front().is_some();
        let top = if has_file { tabs.min(area.h()) } else { 0.0 };
        self.tabs.draw(Rect::new(0.0, 0.0, area.x1, top), frame);
        let line = if self.path.is_empty() { 0.0 } else { status.min(area.h() - top) };
        self.path.draw(Rect::new(0.0, top, area.x1, top + line), frame);
        let top = top + line;
        let foot = if has_file { (area.y1 - status).max(top) } else { area.y1 };
        let focused = frame.focused;
        // Its height is known after it was drawn once.
        let before = frame.list.items.len();
        for _ in 0..2 {
            let high = self.bar.height().min(foot - top);
            self.bar_area = Rect::new(0.0, top, area.x1, top + high);
            if high <= 0.0 {
                break;
            }
            frame.list.items.truncate(before);
            self.bar.draw(self.bar_area, focused && self.focus == Focus::Bar, frame);
            if self.bar.height().min(foot - top) == high {
                break;
            }
        }
        let below = Rect::new(0.0, self.bar_area.y1, area.x1, foot);
        frame.focused = focused && self.focus == Focus::Text;
        if let Some(view) = self.view_mut() {
            view.draw(below, frame);
        } else if let Some(pane) = self.pane() {
            pane.draw(below, frame);
        }
        frame.focused = focused;
        self.status.draw(Rect::new(0.0, foot, area.x1, area.y1), frame);
        if let Some((_, picker)) = &mut self.picker {
            picker.draw(Rect::new(0.0, top, area.x1, foot), focused && self.focus == Focus::Picker, frame);
        }
        self.tabs.draw_tip(frame);
    }

    fn input(&mut self, input: &PartInput<'_>, context: &mut PartContext<'_>) {
        let under = |at| match &self.picker {
            Some((_, picker)) if picker.contains(at) => Focus::Picker,
            _ if self.tabs.contains(at) => Focus::Tabs,
            _ if self.path.contains(at) => Focus::Path,
            _ if self.status.contains(at) => Focus::Status,
            _ if self.bar_area.contains(at) => Focus::Bar,
            _ => Focus::Text,
        };
        let to = match input {
            PartInput::PointerDown { at, .. } => {
                let to = under(*at);
                if to != Focus::Picker {
                    self.picker = None;
                }
                // The tabs and the line under the text leave the keyboard where it is.
                match to {
                    Focus::Tabs | Focus::Path | Focus::Status if self.focus != Focus::Picker => {}
                    Focus::Tabs | Focus::Path | Focus::Status => self.focus = Focus::Text,
                    to => self.focus = to,
                }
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
                self.tabs.leave();
                self.path.leave();
                self.status.leave();
                self.bar.input(input, context);
                Focus::Text
            }
            _ => self.focus,
        };
        if !matches!(input, PartInput::PointerMoved { .. } | PartInput::PointerLeft) {
            self.end_walk();
        }
        if let PartInput::PointerMoved { .. } = input {
            // What the pointer left looks as before.
            if to != Focus::Tabs {
                self.tabs.leave();
            }
            if to != Focus::Path {
                self.path.leave();
            }
            if to != Focus::Status {
                self.status.leave();
            }
            context.redraw();
        }
        if to == Focus::Tabs {
            let act = self.tabs.input(input);
            self.take_tab(act);
        } else if to == Focus::Path {
            if let Some(step) = self.path.input(input) {
                self.open_step(step);
            }
        } else if to == Focus::Status {
            if let Some(about) = self.status.input(input) {
                self.change(about, context);
            }
        } else if let (Focus::Picker, Some((_, picker))) = (to, &mut self.picker) {
            let used = picker.view.input(input, context);
            // A letter is a key first, and then a text for the field.
            if !used && matches!(input, PartInput::Key { key: Some(Key::Escape | Key::Tab), .. }) {
                self.leave_picker();
            }
            self.picked();
        } else if to == Focus::Bar {
            let used = self.bar.input(input, context);
            // Tab beyond the last button, and Escape, go back to the text.
            if !used && matches!(input, PartInput::Key { .. }) {
                self.focus = Focus::Text;
            }
            self.decide(context);
        } else if let Some(view) = self.view_mut() {
            view.input(input, context);
        } else {
            self.edit(context, |pane, context| pane.input(input, context));
        }
    }

    fn text_focus(&self) -> Option<PartText> {
        match self.focus {
            Focus::Bar => self.bar.text_focus(),
            Focus::Picker => self.picker.as_ref()?.1.view.text_focus(),
            Focus::Text | Focus::Tabs | Focus::Path | Focus::Status => match self.view() {
                Some(view) => view.text_focus(),
                None => self.front()?.text_focus(),
            },
        }
    }

    fn accessibility(&self, tree: &mut PartTree) {
        self.tabs.accessibility(tree);
        if !self.path.is_empty() {
            self.path.accessibility(tree);
        }
        if self.bar_area.h() > 0.0 {
            self.bar.accessibility(tree);
        }
        if let Some(view) = self.view() {
            view.accessibility(tree);
        } else if let Some(pane) = self.front() {
            pane.accessibility(tree);
        }
        if self.files.front().is_some() {
            self.status.accessibility(tree);
        }
        if let Some((_, picker)) = &self.picker {
            picker.view.accessibility(tree);
        }
    }

    fn action(&mut self, action: &PartAction<'_>, context: &mut PartContext<'_>) {
        if let Some(act) = self.tabs.action(action) {
            self.take_tab(act);
        } else if let Some(step) = self.path.action(action) {
            self.open_step(step);
        } else if let Some(about) = self.status.action(action) {
            self.change(about, context);
        } else if self.picker.as_mut().is_some_and(|(_, picker)| picker.view.action(action, context)) {
            self.picked();
        } else if self.bar.action(action, context) {
            self.decide(context);
        } else if let Some(view) = self.view_mut() {
            if view.action(action, context) {
                self.focus = Focus::Text;
            }
        } else if let Some(pane) = self.pane() {
            if pane.action(action, context) {
                self.focus = Focus::Text;
                self.tell_cursors();
            }
        }
    }

    fn key_context(&self) -> Context {
        if let (Focus::Text, Some(view)) = (self.focus, self.view()) {
            return view.key_context();
        }
        match (self.focus, self.front(), &self.picker) {
            (Focus::Picker, _, Some((_, picker))) => picker.view.key_context(),
            (Focus::Text, Some(pane), _) => pane.key_context(),
            _ => self.bar.key_context(),
        }
    }

    fn run(&mut self, command: &'static Command, args: Option<&Value>, context: &mut PartContext<'_>) -> bool {
        let by = actor(context.origin);
        if !matches!(command.name, "next_recent_tab" | "previous_recent_tab") {
            self.end_walk();
        }
        let (files, front) = (self.files.files(), self.files.front());
        match command.name {
            "save" => self.save(true, by),
            "save_without_formatting" => self.save(false, by),
            "save_all" => {
                for file in self.files.all().files().iter().filter(|file| file.unsaved && file.path.is_some()) {
                    self.store(file.id, true, by);
                }
            }
            "save_as" => match front {
                Some(id) => self.save_as(id, by),
                None => return false,
            },
            "new_file" => {
                let id = self.files.new_file();
                self.files.set_front(Some(id));
                self.focus = Focus::Text;
            }
            "open_file" if by == Actor::Model => return false,
            "open_file" => {
                let asked = self.chooser.ask(Purpose::Open, "");
                self.shown.borrow_mut().refused = asked.err();
            }
            "open_recent" => {
                self.open_recent();
                context.show("text");
            }
            "keep_tab" => match front {
                Some(id) => self.files.keep(id),
                None => return false,
            },
            // Windows comes to the front for it, which only the person may ask.
            "reveal_in_explorer" => {
                let path = front.filter(|_| by == Actor::Person).and_then(|id| self.files.file(id)?.path);
                let Some(path) = path else { return false };
                self.shown.borrow_mut().refused = handshake_file_dialog::reveal(&path).err();
            }
            "pin_tab" => match front {
                Some(id) => self.files.pin(id),
                None => return false,
            },
            // A pinned tab stays, and the first that is not pinned comes to the front, as in VS Code.
            "close_tab" if front.is_some_and(|id| self.files.pinned().contains(&id)) => {
                let pinned = self.files.pinned();
                self.show_tab(files.iter().find(|file| !pinned.contains(&file.id)));
            }
            "close_tab" => match front {
                Some(id) => self.close_tabs(vec![id]),
                None => return false,
            },
            "close_group_tabs" | "close_all_tabs" => self.close_unpinned(&files),
            "close_saved_tabs" => {
                let saved: Vec<_> = files.into_iter().filter(|file| !file.unsaved).collect();
                self.close_unpinned(&saved);
            }
            "reopen_closed_tab" => return self.reopen_closed(),
            "next_tab" => self.step_tab(1),
            "previous_tab" => self.step_tab(-1),
            "next_recent_tab" | "previous_recent_tab" => {
                let Some(id) = self.files.walk(command.name == "previous_recent_tab") else { return false };
                self.walked = Some(id);
                self.files.show(id);
                self.focus = Focus::Text;
            }
            "open_last_tab" => return self.show_tab(files.last()),
            "move_tab_left" | "move_tab_right" => match front {
                Some(id) => self.files.move_tab(id, command.name == "move_tab_right"),
                None => return false,
            },
            "change_language" => self.change(About::Language, context),
            "copy_path" => {
                let Some(path) = front.and_then(|id| self.files.file(id)?.path) else { return false };
                let copied = context.copy(&path.display().to_string());
                self.shown.borrow_mut().refused = copied.err().map(|code| format!("The path was not copied ({code})."));
            }
            "run_selection_in_terminal" | "run_file_in_terminal" => {
                return by == Actor::Person && self.run_in_terminal(command.name == "run_file_in_terminal", context);
            }
            name => {
                if let Some(number) = name.strip_prefix("open_tab_").and_then(|number| number.parse::<usize>().ok()) {
                    return self.show_tab(files.get(number.saturating_sub(1)));
                }
                match (self.focus, &mut self.picker) {
                    (Focus::Bar, _) => return self.bar.run(command, args, context),
                    (Focus::Picker, Some((_, picker))) => return picker.view.run(command, args, context),
                    _ => {}
                }
                return self.edit(context, |pane, context| pane.run(name, context).is_some()) == Some(true);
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

    fn image(&self, image: ImageId) -> Option<ImageRef<'_>> {
        // Also a view that is not in front: its last drawing may still be on the way.
        let of_views = self.views.values().find_map(|view| view.image(image));
        of_views.or_else(|| self.panes.values().find_map(|pane| pane.image(image)))
    }

    fn closing(&mut self) -> Closing {
        let names = names_of(&self.unsaved(&Closes::Window));
        if names.is_empty() || self.gives_up {
            self.files.finish();
            return Closing::Ready;
        }
        self.shown.borrow_mut().closing = Some(names);
        self.closing = Some(Closes::Window);
        self.ask();
        Closing::Asks
    }
}
