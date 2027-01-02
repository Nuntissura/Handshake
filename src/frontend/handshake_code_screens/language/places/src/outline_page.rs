//! The symbols of the file in front, as a tree beside it.

use std::rc::Rc;
use std::sync::Arc;

use handshake_code_editor_quick_open::best;
use handshake_page_view::{
    Act, Actor, Block, Choice, Command, Field, List, Look, Page, Row, Wish, Words,
};
use handshake_text_view_session::TextDocument;
use serde_json::Value;

use crate::outline::{around, Entry};
use crate::state::Places;

pub(crate) const PART: &str = "outline";
const FILTER: &str = "outline.filter";
const SORT: &str = "outline.sort";
const FOLLOW: &str = "outline.follow";
const SYMBOLS: &str = "outline.symbols";
const SORTS: [&str; 3] = ["By Position", "By Name", "By Kind"];

pub(crate) struct OutlinePage {
    places: Places,
    filter: String,
    sort: usize,
    follow: bool,
    document: Option<Arc<TextDocument>>,
    entries: Rc<Vec<Entry>>,
    /// The entries that are shown, in their order.
    shown: Rc<Vec<usize>>,
    selected: usize,
    /// Where the cursor was when the list followed it last.
    cursor: Option<usize>,
    wishes: Vec<Wish>,
}

/// Each row with what is in it behind it, sorted among its siblings.
fn sorted(entries: &[Entry], sort: usize) -> Vec<usize> {
    fn put(entries: &[Entry], rows: std::ops::Range<usize>, sort: usize, order: &mut Vec<usize>) {
        let Some(level) = rows.clone().next().map(|first| entries[first].level) else { return };
        let mut heads: Vec<usize> = rows.clone().filter(|at| entries[*at].level == level).collect();
        let ends: Vec<usize> = heads.iter().skip(1).copied().chain([rows.end]).collect();
        let mut all: Vec<(usize, usize)> = heads.drain(..).zip(ends).collect();
        match sort {
            1 => all.sort_by_key(|(at, _)| entries[*at].name.to_lowercase()),
            2 => all.sort_by_key(|(at, _)| (entries[*at].kind, entries[*at].name.to_lowercase())),
            _ => {}
        }
        for (at, end) in all {
            order.push(at);
            put(entries, at + 1..end, sort, order);
        }
    }
    let mut order = Vec::with_capacity(entries.len());
    put(entries, 0..entries.len(), sort, &mut order);
    order
}

/// The rows whose name fits, and what they are in.
fn filtered(entries: &[Entry], filter: &str) -> Vec<bool> {
    let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
    let mut shown = vec![false; entries.len()];
    for found in best(&names, |name| 0..name.len(), filter, entries.len()) {
        let mut level = entries[found.index].level;
        shown[found.index] = true;
        for at in (0..found.index).rev() {
            if entries[at].level < level {
                (level, shown[at]) = (entries[at].level, true);
            }
        }
    }
    shown
}

impl OutlinePage {
    pub fn new(places: Places) -> Self {
        Self {
            places,
            filter: String::new(),
            sort: 0,
            follow: true,
            document: None,
            entries: Rc::default(),
            shown: Rc::default(),
            selected: 0,
            cursor: None,
            wishes: Vec::new(),
        }
    }

    fn arrange(&mut self) {
        let mut order = sorted(&self.entries, self.sort);
        if !self.filter.trim().is_empty() {
            let shown = filtered(&self.entries, &self.filter);
            order.retain(|at| shown[*at]);
        }
        self.shown = Rc::new(order);
        self.selected = self.selected.min(self.shown.len().saturating_sub(1));
        self.cursor = None;
    }
}

impl Page for OutlinePage {
    fn update(&mut self) {
        self.places.frame();
        let here = self.places.here();
        let (document, at) = match here {
            Some((document, at)) => (Some(document), at),
            None => (None, 0),
        };
        let entries = document.as_ref().map(|document| self.places.outline(document)).unwrap_or_default();
        self.document = document;
        if !Rc::ptr_eq(&entries, &self.entries) {
            let same = entries.len() == self.entries.len()
                && entries.iter().zip(self.entries.iter()).all(|(a, b)| (&a.name, a.level, a.kind) == (&b.name, b.level, b.kind));
            self.entries = entries;
            if !same {
                self.arrange();
            }
        }
        if self.follow && self.cursor != Some(at) {
            self.cursor = Some(at);
            let path = around(&self.entries, at);
            let row = path.iter().rev().find_map(|entry| self.shown.iter().position(|shown| shown == entry));
            self.selected = row.unwrap_or(self.selected);
        }
    }

    fn blocks(&self) -> Vec<Block> {
        let filter = Block::Field(Field {
            id: FILTER.to_owned(),
            name: "Filter the symbols".to_owned(),
            value: self.filter.clone(),
            hint: "Filter".to_owned(),
            error: None,
        });
        let sort = Block::Choice(Choice {
            id: SORT.to_owned(),
            name: "Sort".to_owned(),
            options: SORTS.iter().map(|sort| (*sort).to_owned()).collect(),
            chosen: self.sort,
        });
        let follow =
            Block::Switch { id: FOLLOW.to_owned(), name: "Follow the Cursor".to_owned(), on: self.follow };
        let mut blocks = vec![filter, sort, follow];
        let why = match &self.document {
            None => Some("No text is open.".to_owned()),
            Some(document) if self.entries.is_empty() => Some(
                self.places.languages().why_not(document).unwrap_or_else(|| "No symbols are known in this file.".to_owned()),
            ),
            Some(_) if self.shown.is_empty() => Some("No symbol has this in its name.".to_owned()),
            Some(_) => None,
        };
        if let Some(why) = why {
            blocks.push(Block::Text(Words::new(why, Look::Quiet)));
            return blocks;
        }
        let (entries, shown) = (Rc::clone(&self.entries), Rc::clone(&self.shown));
        blocks.push(Block::List(List {
            id: SYMBOLS.to_owned(),
            name: "Symbols of this file".to_owned(),
            rows: shown.len(),
            selected: Some(self.selected),
            shown: 0,
            field: Some(FILTER.to_owned()),
            row: Rc::new(move |row| {
                let Some(entry) = shown.get(row).and_then(|at| entries.get(*at)) else { return Row::default() };
                let mut words = vec![
                    Words::new(&entry.name, Look::Normal),
                    Words::new(format!("  {}", entry.kind), Look::Small),
                ];
                if !entry.detail.is_empty() {
                    words.push(Words::new(format!("  {}", entry.detail), Look::Quiet));
                }
                Row { words, level: entry.level, ..Row::default() }
            }),
        }));
        blocks
    }

    fn act(&mut self, act: Act, _: Actor) -> Result<(), String> {
        match act {
            Act::Type(_, text) => {
                self.filter = text;
                self.arrange();
            }
            Act::Choose(_, sort) => {
                self.sort = sort;
                self.arrange();
            }
            Act::Switch(_, on) => (self.follow, self.cursor) = (on, None),
            Act::Move(_, row) => self.selected = row,
            Act::Pick(_, row) => {
                self.selected = row;
                let entry = self.shown.get(row).and_then(|at| self.entries.get(*at));
                if let Some((document, entry)) = self.document.as_ref().zip(entry) {
                    self.places.open_symbol(document, entry.at.start);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn person_left(&mut self) {
        self.filter.clear();
        (self.document, self.cursor, self.selected) = (None, None, 0);
        (self.entries, self.shown) = Default::default();
        self.wishes.clear();
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }

    fn runs(&self) -> &[&'static str] {
        &["show_outline"]
    }

    fn run(&mut self, _: &'static Command, _: Option<&Value>, _: Actor) -> bool {
        self.wishes = vec![Wish::Show(PART), Wish::Focus(FILTER.to_owned())];
        true
    }
}
