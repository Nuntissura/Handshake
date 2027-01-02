//! The help in one view of a file.

use std::ops::Range;
use std::sync::Arc;

use handshake_code_assist::{Assist, Key, Library, Offered, Wake};
use handshake_code_editor_folder_search::target;
use handshake_text_view_session as session;
use session::{Actor, Change, List, ListEntry, MarkKind, TextView};

use crate::help::CodeHelp;
use crate::place::Place;

/// How the text of search results begins, and the extension of a file with it.
const QUERY: &str = "# Query:";
const RESULTS: &str = "code-search";

/// An entry of the menu on an unknown word.
enum Choice {
    Write { range: Range<usize>, text: String },
    Look { range: Range<usize>, word: String },
    Add(String),
}

pub struct ViewHelp {
    help: CodeHelp,
    assist: Assist,
    library: Arc<Library>,
    own: Vec<u64>,
    menu: Vec<Choice>,
    /// The person asked what this unknown word may have to be.
    asked: Option<(Range<usize>, String)>,
    problem: Option<String>,
}

/// The unknown word at a byte.
fn unknown_at(view: &TextView, at: usize) -> Option<(Range<usize>, String)> {
    let mark = view.document().marks(at..at).into_iter().find(|mark| mark.kind == MarkKind::Spelling)?;
    let (text, _) = view.document().text();
    let inside = mark.range.end <= text.len_bytes();
    inside.then(|| (mark.range.clone(), text.byte_slice_to_string(mark.range)))
}

impl ViewHelp {
    pub(crate) fn new(help: CodeHelp, library: Arc<Library>, wake: Wake) -> Self {
        let assist = Assist::new(Arc::clone(&library), wake);
        Self { help, assist, library, own: Vec::new(), menu: Vec::new(), asked: None, problem: None }
    }

    /// Why the last snippet or word did not come into the text.
    pub fn take_problem(&mut self) -> Option<String> {
        self.problem.take()
    }

    /// Runs the text of a snippet that a language server suggested, in the place of `replace`, and goes to its first stop.
    pub fn insert_snippet(&mut self, body: &str, replace: Range<usize>, view: &mut TextView, actor: Actor) {
        let done = self.with(view, |assist, place| assist.suggested(body, replace, place, actor));
        self.told(done);
    }

    /// Does something with the snippets at the place of this view.
    fn with<T>(&mut self, view: &mut TextView, work: impl FnOnce(&mut Assist, &mut Place<'_>) -> T) -> T {
        work(&mut self.assist, &mut Place { view, help: &self.help, own: &mut self.own })
    }

    fn told<T: Default>(&mut self, done: Result<T, String>) -> T {
        done.unwrap_or_else(|problem| {
            self.problem = Some(problem);
            T::default()
        })
    }

    fn propose(&mut self) {
        let Some((range, word)) = &self.asked else { return };
        if let Some(proposed) = self.help.meant(word) {
            self.assist.propose(range.clone(), &proposed);
            self.asked = None;
        }
    }
}

impl session::Assist for ViewHelp {
    fn frame(&mut self, view: &mut TextView) {
        self.help.frame(view.document());
        let library = self.help.library();
        if !Arc::ptr_eq(&library, &self.library) {
            self.assist.set_library(Arc::clone(&library));
            self.library = library;
        }
        if let Some((snippet, by)) = self.help.take_chosen(view.document()) {
            let done = self.with(view, |assist, place| assist.insert(&snippet, place, by));
            self.told(done);
        }
        self.with(view, |assist, place| assist.update(place));
        self.propose();
    }

    fn clipboard(&mut self, read: &dyn Fn() -> Option<String>) {
        if self.assist.offered().is_some_and(Offered::uses_clipboard) || self.help.chosen_uses_clipboard() {
            self.help.set_clipboard(read());
        }
    }

    fn context(&self) -> Vec<&'static str> {
        let list = self.assist.offered().map(|_| "suggestWidgetVisible");
        list.into_iter().chain(self.assist.is_filling().then_some("inSnippetMode")).collect()
    }

    fn run(&mut self, command: &str, view: &mut TextView, actor: Actor) -> bool {
        let is_open = self.assist.offered().is_some();
        let key = match command {
            "trigger_completion" => {
                self.with(view, |assist, place| assist.ask(place));
                return true;
            }
            "quick_fix" => {
                self.asked = unknown_at(view, view.caret());
                self.propose();
                return self.asked.is_some() || self.assist.offered().is_some();
            }
            "previous_completion" if is_open => Key::Up,
            "next_completion" if is_open => Key::Down,
            "move_cursor_page_up" if is_open => Key::PageUp,
            "move_cursor_page_down" if is_open => Key::PageDown,
            "accept_completion" if is_open => Key::Enter,
            "dismiss_completion" if is_open => Key::Escape,
            "next_snippet_place" if !is_open => Key::Tab,
            "previous_snippet_place" => Key::ShiftTab,
            "leave_snippet" if !is_open => Key::Escape,
            _ => return false,
        };
        let taken = self.with(view, |assist, place| assist.key(key, place, actor));
        self.told(taken)
    }

    /// A double click in the text of search results goes to the place in the file.
    fn press(&mut self, at: usize, clicks: u32, view: &mut TextView, _actor: Actor) -> bool {
        if clicks != 2 || view.document().path().is_some_and(|path| path.extension().is_none_or(|own| own != RESULTS)) {
            return false;
        }
        let (text, _) = view.document().text();
        if text.byte_slice_to_string(0..QUERY.len().min(text.len_bytes())) != QUERY {
            return false;
        }
        let line = text.byte_to_line(at).unwrap_or_default();
        let column = at - text.line_to_byte(line).unwrap_or_default();
        target(&text.to_string(), line, column).is_some_and(|target| self.help.open(target))
    }

    fn changed(&mut self, change: &Change, _view: &mut TextView) {
        self.asked = None;
        if let Some(index) = self.own.iter().position(|own| *own == change.revision) {
            self.own.drain(..=index);
            return;
        }
        for edit in change.edits.iter() {
            self.assist.edited(edit.start..edit.old_end, edit.new_end - edit.start);
        }
        self.assist.close();
    }

    fn typed(&mut self, _text: &str, view: &mut TextView, actor: Actor) {
        // A model gets no list: it writes what it means.
        if actor == Actor::Person {
            self.with(view, |assist, place| assist.typed(place));
        }
    }

    fn moved(&mut self, view: &mut TextView, focused: bool) {
        self.asked = None;
        if focused {
            self.help.in_front(view.document());
            self.with(view, |assist, place| assist.moved(place));
        } else {
            self.assist.close();
        }
    }

    fn list(&self) -> Option<List> {
        let offered = self.assist.offered()?;
        let entry = |item: &handshake_code_assist::Item| ListEntry {
            text: item.label.clone(),
            detail: item.detail.clone(),
            ..ListEntry::default()
        };
        let entries = offered.items.iter().map(entry).collect();
        Some(List { at: offered.at(), entries, chosen: offered.selected, ..List::default() })
    }

    fn pick(&mut self, entry: usize, view: &mut TextView, actor: Actor) {
        let done = self.with(view, |assist, place| assist.choose(entry, place, actor));
        self.told(done);
    }

    fn menu(&mut self, at: usize, view: &mut TextView) -> Vec<ListEntry> {
        self.menu.clear();
        let Some((range, word)) = unknown_at(view, at) else { return Vec::new() };
        if !view.is_read_only() {
            match self.help.meant(&word) {
                Some(proposed) => {
                    let write = |text| Choice::Write { range: range.clone(), text };
                    self.menu.extend(proposed.into_iter().map(write));
                }
                None => self.menu.push(Choice::Look { range, word: word.clone() }),
            }
        }
        if self.help.can_add() {
            self.menu.push(Choice::Add(word));
        }
        let entry = |choice: &Choice| {
            let text = match choice {
                Choice::Write { text, .. } => text.clone(),
                Choice::Look { word, .. } => format!("Words that \"{word}\" may have to be"),
                Choice::Add(word) => format!("Add \"{word}\" to your own words"),
            };
            ListEntry { text, detail: "spelling".to_owned(), ..ListEntry::default() }
        };
        self.menu.iter().map(entry).collect()
    }

    fn menu_pick(&mut self, entry: usize, view: &mut TextView, actor: Actor) {
        if entry >= self.menu.len() {
            return;
        }
        match self.menu.swap_remove(entry) {
            Choice::Write { range, text } => {
                view.replace(range, &text, actor);
            }
            Choice::Look { range, word } => {
                self.asked = Some((range, word));
                self.propose();
            }
            // A model may not say which words are right for the person.
            Choice::Add(word) if actor == Actor::Person => self.help.add_word(word),
            Choice::Add(_) => self.problem = Some("Only the person adds own words.".to_owned()),
        }
        self.menu.clear();
    }
}
