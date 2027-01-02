//! Signs beside the lines, the first words behind them, and the commands.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use document_state::Actor;
use handshake_remarks::{Located, On};
use handshake_text_view_session::{Assist, Behind, Extra, Extras, LineSign, SignLook, TextView, Tone};

use crate::held::{Held, Open};

const LONGEST: usize = 80;

pub(crate) struct RemarksAssist {
    held: Rc<RefCell<Held>>,
    note: Option<On>,
    /// What the text is now: the note, or the file with its path of now.
    on: Option<On>,
    /// The first line of every thread, in the text of the last frame.
    lines: Vec<(String, usize)>,
    /// The threads of the last extras, in their order.
    given: RefCell<Vec<String>>,
}

impl RemarksAssist {
    pub fn new(held: Rc<RefCell<Held>>, note: Option<On>) -> Self {
        Self { held, note, on: None, lines: Vec::new(), given: RefCell::default() }
    }

    fn open(&self, open: Option<Open>) {
        let mut held = self.held.borrow_mut();
        if let Some(text) = self.on.as_ref().and_then(|on| held.text_mut(on)) {
            text.set_open(open);
        }
    }

    /// Opens the thread after the cursor or before it, and goes there.
    fn walk(&self, view: &mut TextView, forward: bool) -> bool {
        let caret = view.caret();
        let held = self.held.borrow();
        let Some(text) = self.on.as_ref().and_then(|on| held.text(on)) else { return false };
        let all = text.remarks.threads();
        let at = match &text.open {
            Some(Open::Thread(id)) => all.iter().position(|one| one.thread.id == *id),
            _ => None,
        };
        let count = all.len();
        let next = match (at, forward) {
            _ if count == 0 => return false,
            (Some(at), true) => (at + 1) % count,
            (Some(at), false) => (at + count - 1) % count,
            (None, true) => all.iter().position(|one| one.range.start > caret).unwrap_or(0),
            (None, false) => all.iter().rposition(|one| one.range.start < caret).unwrap_or(count - 1),
        };
        let (id, line) = (all[next].thread.id.clone(), self.line(&all[next]));
        drop(held);
        view.go_to(line, 0);
        self.open(Some(Open::Thread(id)));
        true
    }

    fn line(&self, located: &Located) -> usize {
        self.lines.iter().find(|(id, _)| *id == located.thread.id).map_or(located.thread.place.first, |(_, line)| *line)
    }
}

fn words(located: &Located) -> String {
    let remarks = &located.thread.remarks;
    let Some(first) = remarks.first() else { return String::new() };
    let line = first.text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut words: String = line.chars().take(LONGEST).collect();
    if words.len() < line.len() {
        words.push('\u{2026}');
    }
    let more = match remarks.len() {
        1 => String::new(),
        2 => " (1 answer)".to_owned(),
        many => format!(" ({} answers)", many - 1),
    };
    let resolved = if located.thread.resolved.is_some() { "resolved, " } else { "" };
    format!("{resolved}{}: {words}{more}", first.author)
}

impl Assist for RemarksAssist {
    fn frame(&mut self, view: &mut TextView) {
        let document = view.document();
        self.on = self.note.clone().or_else(|| Some(On::file(document.path()?.to_str()?)));
        let Some(on) = &self.on else { return };
        let mut held = self.held.borrow_mut();
        held.follow(on, document);
        let text = document.text().0;
        let line = |one: &Located| (one.thread.id.clone(), text.byte_to_line(one.range.start.min(text.len_bytes())).unwrap_or(0));
        self.lines = held.text(on).map(|held| held.remarks.threads().iter().map(line).collect()).unwrap_or_default();
    }

    fn run(&mut self, command: &str, view: &mut TextView, _actor: Actor) -> bool {
        match command {
            "add_remark" => {
                let can = self.on.as_ref().is_some_and(|on| self.held.borrow().text(on).is_some());
                if can {
                    let range = view.selections().cursors.primary().range();
                    self.open(Some(Open::New(range)));
                }
                can
            }
            "next_remark" => self.walk(view, true),
            "previous_remark" => self.walk(view, false),
            "toggle_remarks" => {
                let mut held = self.held.borrow_mut();
                held.shown = Some(!held.is_visible());
                true
            }
            _ => false,
        }
    }

    fn extras(&self, lines: Range<usize>) -> Extras {
        let mut extras = Extras::default();
        let mut given = self.given.borrow_mut();
        given.clear();
        let held = self.held.borrow();
        let Some(text) = self.on.as_ref().filter(|_| held.is_visible()).and_then(|on| held.text(on)) else { return extras };
        for located in text.remarks.threads() {
            let line = self.line(located);
            if !lines.contains(&line) {
                continue;
            }
            let tone = if located.thread.resolved.is_some() { Tone::Quiet } else { Tone::Information };
            extras.signs.push(LineSign { line, look: SignLook::Dot, tone });
            extras.behind.push(Behind { line, text: words(located), tone: Tone::Quiet });
            given.push(located.thread.id.clone());
        }
        extras
    }

    fn press_extra(&mut self, which: Extra, _view: &mut TextView, _actor: Actor) {
        let (Extra::Sign(at) | Extra::Behind(at)) = which else { return };
        let Some(id) = self.given.borrow().get(at).cloned() else { return };
        let pressed = Open::Thread(id);
        let held = self.held.borrow();
        let text = self.on.as_ref().and_then(|on| held.text(on));
        let is_open = text.is_some_and(|text| text.open.as_ref() == Some(&pressed));
        // A second press closes it, but not what was typed in it.
        let keeps = text.is_some_and(|text| text.has_draft()) && held.choices().ask_before_closing;
        drop(held);
        if !is_open {
            self.open(Some(pressed));
        } else if !keeps {
            self.open(None);
        }
    }
}
