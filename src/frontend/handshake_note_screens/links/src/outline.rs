//! The headings of the note in front: to go to one, to give it another text in the note and in every link to it, and to
//! move it with everything under it.

use std::ops::Range;
use std::rc::Rc;
use std::sync::mpsc;

use handshake_note_interface::{Acted, AllNotes, NoteId};
use handshake_note_links::{headings, section, Heading, LinkedNotes, RenameHeading};
use handshake_note_parse::Derived;
use handshake_note_place::{read_target, target};
use handshake_page_view::{Act, Actor, Ask, Block, Button, Command, Look, Page, Row, Wish, Words};
use handshake_search_rows::{button, list, many};
use handshake_shell_part::OpenTarget;
use serde_json::Value;

use crate::desk::{why, Desk};
use crate::page::told;
use crate::OUTLINE;

const LIST: &str = "note-outline.list";
const RENAME: &str = "note-outline.rename.";
const UP: &str = "note-outline.up";
const DOWN: &str = "note-outline.down";
const BACK: &str = "note-outline.take-back";

enum Came {
    Headings(NoteId, u64, Vec<Heading>),
    /// What was done, and whether it can be taken back.
    Done(Result<Acted, String>, bool),
}

pub(crate) struct OutlinePage {
    desk: Desk,
    /// The note, and the revision of its text that the headings are of.
    made: Option<(NoteId, u64)>,
    headings: Rc<Vec<Heading>>,
    rows: Rc<Vec<Row>>,
    selected: Option<usize>,
    came: (mpsc::Sender<Came>, mpsc::Receiver<Came>),
    is_asking: bool,
    said: Option<Words>,
    /// The last renaming, to take it back.
    action: Option<String>,
    wishes: Vec<Wish>,
}

/// The edits that move a heading with everything under it before another one, or behind the section of that one when it
/// goes down. None: it would go into itself, or stays where it is.
fn moved(text: &str, all: &[Heading], from: usize, to: usize) -> Option<Vec<(Range<usize>, String)>> {
    let (own, other) = (section(text, all, from), section(text, all, to));
    let place = if to < from { other.start } else { other.end };
    if (own.start..=own.end).contains(&place) {
        return None;
    }
    let line = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut moves = text[own.clone()].to_owned();
    if !text[..place].is_empty() && !text[..place].ends_with('\n') {
        moves.insert_str(0, line);
    }
    if place < text.len() && !moves.ends_with('\n') {
        moves.push_str(line);
    }
    let (goes, comes) = ((own.clone(), String::new()), (place..place, moves));
    Some(if place < own.start { vec![comes, goes] } else { vec![goes, comes] })
}

impl OutlinePage {
    pub fn new(desk: Desk) -> Self {
        Self {
            desk,
            made: None,
            headings: Rc::default(),
            rows: Rc::default(),
            selected: None,
            came: mpsc::channel(),
            is_asking: false,
            said: None,
            action: None,
            wishes: Vec::new(),
        }
    }

    fn set(&mut self, made: Option<(NoteId, u64)>, headings: Vec<Heading>) {
        self.headings = Rc::new(headings);
        self.desk.set_headings(made.as_ref().map(|(note, _)| (note.clone(), Rc::clone(&self.headings))));
        self.made = made;
        let row = |(number, heading): (usize, &Heading)| {
            let question = "The new text of the heading. Links to it change too.".to_owned();
            let rename = Button {
                name: format!("Rename {}", heading.text),
                ask: Some(Ask::Text { question, hint: heading.text.clone() }),
                ..button(&format!("{RENAME}{number}"), "Rename", None)
            };
            let text = if heading.text.is_empty() { "(no text)" } else { &heading.text };
            let words = vec![Words::new(text, if heading.level == 1 { Look::Strong } else { Look::Normal })];
            Row { words, level: heading.level.saturating_sub(1), button: Some(rename), ..Row::default() }
        };
        self.rows = Rc::new(self.headings.iter().enumerate().map(row).collect());
    }

    fn take(&mut self, came: Came) {
        match came {
            Came::Headings(note, revision, headings) => {
                self.is_asking = false;
                self.set(Some((note, revision)), headings);
            }
            Came::Done(Ok(acted), is_renaming) => {
                let what = many(acted.places, "place", "places");
                let what = if is_renaming { format!("Renamed in {what}.") } else { format!("Taken back in {what}.") };
                self.said = Some(told(what, &acted));
                self.action = Some(acted.action).filter(|_| is_renaming);
            }
            Came::Done(Err(why), _) => self.said = Some(Words::new(why, Look::Bad)),
        }
    }

    /// The heading that is dragged, when it is one of these.
    fn dragged(&self, what: &[OpenTarget]) -> Option<usize> {
        let [one] = what else { return None };
        let (note, place) = read_target(one)?;
        self.made.as_ref().filter(|(own, _)| own.0 == note)?;
        let place = place?;
        self.headings.iter().position(|heading| heading.range == place)
    }

    fn move_to(&mut self, from: usize, to: usize, by: Actor) -> Result<(), String> {
        let changed = || "The note has changed. Try it again.".to_owned();
        let (note, revision) = self.made.clone().ok_or_else(changed)?;
        let front = self.desk.given().in_front.note().filter(|front| front.id == note).ok_or_else(changed)?;
        let (text, now) = front.document.text();
        if now != revision || from >= self.headings.len() || to >= self.headings.len() {
            return Err(changed());
        }
        let Some(edits) = moved(&text.to_string(), &self.headings, from, to) else { return Ok(()) };
        front.document.change(by, "Move heading", revision, &edits).map(drop).map_err(|_| changed())
    }

    /// The heading beside the selected one that is not under it: before it or after it.
    fn beside(&self, up: bool) -> Option<(usize, usize)> {
        let from = self.selected?;
        let level = self.headings.get(from)?.level;
        let to = if up {
            self.headings[..from].iter().rposition(|one| one.level <= level)
        } else {
            self.headings[from + 1..].iter().position(|one| one.level <= level).map(|at| from + 1 + at)
        };
        Some((from, to?))
    }
}

impl Page for OutlinePage {
    fn update(&mut self) {
        while let Ok(came) = self.came.1.try_recv() {
            self.take(came);
        }
        if self.desk.notes().is_none() {
            if self.made.is_some() {
                self.person_left();
            }
            return;
        }
        // While another part is in front the headings of the note that was there stay.
        let Some(front) = self.desk.given().in_front.note() else { return };
        if self.made.as_ref().is_some_and(|(note, _)| *note != front.id) {
            (self.said, self.action) = (None, None);
            self.set(None, Vec::new());
        }
        self.selected = self.headings.iter().rposition(|heading| heading.range.start <= front.caret);
        let now = (front.id.clone(), front.document.revision());
        if self.made.as_ref() != Some(&now) && !self.is_asking {
            let asked = self.desk.work(&self.came.0, move || {
                let (text, revision) = front.document.text();
                let text = text.to_string();
                Came::Headings(front.id, revision, headings(&text, &Derived::full(&text)))
            });
            match asked {
                Ok(()) => self.is_asking = true,
                Err(why) => self.said = Some(Words::new(why, Look::Bad)),
            }
        }
    }

    fn blocks(&self) -> Vec<Block> {
        if self.made.is_none() {
            return vec![Block::Text(Words::new("Open a note to see its headings.", Look::Quiet))];
        }
        if self.headings.is_empty() {
            return vec![Block::Text(Words::new("This note has no headings.", Look::Quiet))];
        }
        let without = |up| self.beside(up).is_none().then_some("There is no heading to change places with.");
        let mut buttons = vec![button(UP, "Move up", without(true)), button(DOWN, "Move down", without(false))];
        if self.action.is_some() {
            buttons.push(button(BACK, "Take back", None));
        }
        let said = self.said.clone().unwrap_or_else(|| Words::new("", Look::Quiet));
        vec![
            Block::Buttons(buttons),
            Block::Message { id: "note-outline.state".to_owned(), words: said },
            list(LIST, "Headings", Rc::clone(&self.rows), self.selected, 0),
        ]
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        match act {
            Act::Pick(id, row) if id == LIST => {
                let (Some((note, _)), Some(heading)) = (&self.made, self.headings.get(row)) else { return Ok(()) };
                let at = heading.text_at.start;
                self.wishes.push(Wish::Open(target(&note.0, Some(&(at..at)))));
            }
            Act::Press(id) if id == UP || id == DOWN => {
                if let Some((from, to)) = self.beside(id == UP) {
                    self.move_to(from, to, by)?;
                }
            }
            Act::Press(id) if id == BACK => {
                let notes = self.desk.notes().ok_or("Sign in and open a workspace first.")?;
                if let Some(action) = self.action.take() {
                    let back = move || Came::Done(notes.client.take_back(&action).map_err(why), false);
                    self.desk.work(&self.came.0, back)?;
                }
            }
            Act::Type(id, text) => {
                let number = id.strip_prefix(RENAME).and_then(|number| number.parse::<usize>().ok());
                let (Some((note, _)), Some(heading)) = (self.made.clone(), number.and_then(|at| self.headings.get(at))) else {
                    return Ok(());
                };
                if text.trim().is_empty() {
                    return Err("A heading cannot be empty.".to_owned());
                }
                let rename = RenameHeading { at: heading.text_at.start, from: heading.text.clone(), to: text };
                let notes = self.desk.notes().ok_or("Sign in and open a workspace first.")?;
                let work = move || Came::Done(notes.client.rename_heading(&note, &rename).map_err(why), true);
                self.desk.work(&self.came.0, work)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }

    fn carries(&self, _list: &str, row: usize) -> Option<OpenTarget> {
        Some(target(&self.made.as_ref()?.0 .0, Some(&self.headings.get(row)?.range)))
    }

    fn takes(&self, _list: &str, row: usize, what: &[OpenTarget]) -> bool {
        self.dragged(what).is_some_and(|from| from != row)
    }

    fn dropped(&mut self, _list: &str, row: usize, what: &[OpenTarget], by: Actor) -> Result<(), String> {
        self.dragged(what).map_or(Ok(()), |from| self.move_to(from, row, by))
    }

    fn runs(&self) -> &[&'static str] {
        &["show_note_outline"]
    }

    fn run(&mut self, command: &'static Command, _args: Option<&Value>, _by: Actor) -> bool {
        let is_it = command.name == "show_note_outline";
        if is_it {
            self.wishes.push(Wish::Show(OUTLINE));
        }
        is_it
    }

    fn person_left(&mut self) {
        self.desk.set_headings(None);
        *self = Self::new(self.desk.clone());
    }
}
