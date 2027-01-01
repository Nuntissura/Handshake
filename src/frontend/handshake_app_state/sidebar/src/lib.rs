//! The sidebar: pinned and favorite blocks, what links to the open block, and the blocks opened before it.
//!
//! A removed bookmark leaves the list at once and returns to its place when the backend refuses.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use handshake_app_state_newest::Newest;
use serde_json::Value;

/// Going through several blocks quickly asks only for the last one.
const SETTLE: Duration = Duration::from_millis(150);
const LONGEST_TRAIL: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Section {
    Pins,
    Favorites,
    Backlinks,
    /// Blocks that name the open block without a link to it.
    Mentions,
}

impl Section {
    pub const ALL: [Self; 4] = [Self::Pins, Self::Favorites, Self::Backlinks, Self::Mentions];
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bookmark {
    pub id: String,
    pub title: String,
    pub content_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backlink {
    pub id: String,
    pub title: String,
    pub edge_type: String,
    /// The text around the link.
    pub snippet: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mention {
    pub id: String,
    pub title: String,
    pub term: String,
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Crumb {
    pub id: String,
    pub title: String,
}

#[derive(Debug, Clone)]
pub struct Rows<T> {
    pub rows: Vec<T>,
    pub loading: bool,
    /// Shown above the rows that are already there.
    pub error: Option<String>,
}

impl<T> Default for Rows<T> {
    fn default() -> Self {
        Self { rows: Vec::new(), loading: false, error: None }
    }
}

impl<T> Rows<T> {
    fn wait(&mut self) {
        self.loading = true;
        self.error = None;
    }

    fn fill(&mut self, rows: Vec<T>) {
        *self = Self { rows, loading: false, error: None };
    }

    fn fail(&mut self, error: String) {
        self.loading = false;
        self.error = Some(error);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    /// This block is open now.
    Show(String),
    /// Opened from the sidebar, so it joins the trail.
    Visited(Crumb),
    RemovePin(String),
    RemoveFavorite(String),
    Reload(Section),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
    Pins,
    Favorites,
    Backlinks(String),
    Mentions(String),
    RemovePin(String),
    RemoveFavorite(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub number: u64,
    pub workspace: String,
    pub question: Question,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Found {
    Bookmarks(Vec<Bookmark>),
    Backlinks(Vec<Backlink>),
    Mentions(Vec<Mention>),
    /// With the proof of the backend.
    Removed(Value),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub message: String,
    /// What is known about a removal that failed.
    pub receipt: Value,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self { message, receipt: Value::Null }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    pub number: u64,
    pub result: Result<Found, Failure>,
}

#[derive(Debug, Clone, Copy)]
pub struct Inputs<'a> {
    pub workspace: &'a str,
    /// Some pane holds the sidebar, maybe behind another tab.
    pub open: bool,
}

/// What others have to know, in the order in which it happened.
#[derive(Debug, Clone, PartialEq)]
pub enum News {
    PinLeaves(String),
    Removed { section: Section, block: String, receipt: Value },
    Refused { section: Section, block: String, failure: Failure },
    /// The pins as the database has them now.
    Pins(Result<Vec<String>, String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeReason {
    OpenBlockSettled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wake {
    pub after: Duration,
    pub reason: WakeReason,
}

#[derive(Debug, Default)]
pub struct Update {
    pub asks: Vec<Ask>,
    pub news: Vec<News>,
    pub changed: bool,
    pub wake: Option<Wake>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Place {
    List(Section),
    Removal(Section, String),
}

/// A bookmark that left the list before the backend agreed.
#[derive(Debug)]
struct Taken {
    position: usize,
    bookmark: Bookmark,
}

#[derive(Debug, Default)]
pub struct Sidebar {
    pub pins: Rows<Bookmark>,
    pub favorites: Rows<Bookmark>,
    pub backlinks: Rows<Backlink>,
    mentions: Rows<Mention>,
    /// The newest is the last.
    pub trail: Vec<Crumb>,
    workspace: String,
    block: Option<String>,
    asked: Newest<Place, Option<Taken>>,
    has_bookmarks: bool,
    /// When the lists of the open block are to be asked for.
    links_due: Option<Instant>,
    /// Why a removal failed. It has to outlive the fresh list that follows it.
    refusals: HashMap<Section, String>,
}

impl Sidebar {
    pub fn workspace(&self) -> &str {
        &self.workspace
    }

    pub fn block(&self) -> Option<&str> {
        self.block.as_deref()
    }

    /// Without the open block itself and without blocks that do link to it.
    pub fn mentions(&self) -> Vec<&Mention> {
        let linked: HashSet<&str> = self.backlinks.rows.iter().map(|row| row.id.as_str()).chain(self.block()).collect();
        self.mentions.rows.iter().filter(|row| !linked.contains(row.id.as_str())).collect()
    }

    pub fn is_loading(&self, section: Section) -> bool {
        match section {
            Section::Pins => self.pins.loading,
            Section::Favorites => self.favorites.loading,
            Section::Backlinks => self.backlinks.loading,
            Section::Mentions => self.mentions.loading,
        }
    }

    pub fn error(&self, section: Section) -> Option<&str> {
        match section {
            Section::Pins => self.pins.error.as_deref(),
            Section::Favorites => self.favorites.error.as_deref(),
            Section::Backlinks => self.backlinks.error.as_deref(),
            Section::Mentions => self.mentions.error.as_deref(),
        }
    }

    pub fn update(&mut self, now: Instant, inputs: Inputs, acts: Vec<Act>, answers: Vec<Answer>) -> Update {
        let mut update = Update::default();
        if inputs.workspace != self.workspace {
            let mut asked = std::mem::take(&mut self.asked);
            asked.clear();
            *self = Self { workspace: inputs.workspace.to_owned(), asked, ..Self::default() };
            update.changed = true;
        }
        if inputs.open && !self.has_bookmarks {
            self.has_bookmarks = true;
            self.load(Section::Pins, &mut update);
            self.load(Section::Favorites, &mut update);
        }
        for answer in answers {
            self.take(answer, &mut update);
        }
        for act in acts {
            self.act(now, act, &mut update);
        }
        if let Some(due) = self.links_due.filter(|_| inputs.open) {
            let after = due.saturating_duration_since(now);
            if after.is_zero() {
                self.load(Section::Backlinks, &mut update);
                self.load(Section::Mentions, &mut update);
            } else {
                update.wake = Some(Wake { after, reason: WakeReason::OpenBlockSettled });
            }
        }
        update
    }

    fn ask(&mut self, place: Place, question: Question, taken: Option<Taken>, update: &mut Update) {
        let number = self.asked.ask(place, taken);
        update.asks.push(Ask { number, workspace: self.workspace.clone(), question });
    }

    /// Asks for the list without showing that it loads.
    fn refresh(&mut self, section: Section, update: &mut Update) {
        let question = match (section, &self.block) {
            (Section::Pins, _) => Question::Pins,
            (Section::Favorites, _) => Question::Favorites,
            (Section::Backlinks, Some(block)) => Question::Backlinks(block.clone()),
            (Section::Mentions, Some(block)) => Question::Mentions(block.clone()),
            (_, None) => return,
        };
        self.ask(Place::List(section), question, None, update);
    }

    fn load(&mut self, section: Section, update: &mut Update) {
        self.refusals.remove(&section);
        match section {
            Section::Pins => self.pins.wait(),
            Section::Favorites => self.favorites.wait(),
            Section::Backlinks => self.backlinks.wait(),
            Section::Mentions => self.mentions.wait(),
        }
        if matches!(section, Section::Backlinks | Section::Mentions) {
            self.links_due = None;
        }
        self.refresh(section, update);
    }

    fn act(&mut self, now: Instant, act: Act, update: &mut Update) {
        update.changed = true;
        match act {
            Act::Show(block) => self.show(now, block),
            Act::Visited(crumb) => self.visited(crumb),
            Act::RemovePin(block) => self.remove(Section::Pins, block, update),
            Act::RemoveFavorite(block) => self.remove(Section::Favorites, block, update),
            Act::Reload(section) => self.load(section, update),
        }
    }

    fn show(&mut self, now: Instant, block: String) {
        if block.is_empty() {
            return;
        }
        if self.block.as_ref() != Some(&block) {
            self.backlinks.rows.clear();
            self.mentions.rows.clear();
        }
        self.block = Some(block);
        self.backlinks.wait();
        self.mentions.wait();
        self.asked.cancel(&Place::List(Section::Backlinks));
        self.asked.cancel(&Place::List(Section::Mentions));
        self.links_due = Some(now + SETTLE);
    }

    fn visited(&mut self, crumb: Crumb) {
        if self.trail.last().is_some_and(|last| last.id == crumb.id) {
            return;
        }
        self.trail.push(crumb);
        let too_many = self.trail.len().saturating_sub(LONGEST_TRAIL);
        self.trail.drain(..too_many);
    }

    fn bookmarks(&mut self, section: Section) -> &mut Rows<Bookmark> {
        match section {
            Section::Pins => &mut self.pins,
            _ => &mut self.favorites,
        }
    }

    fn remove(&mut self, section: Section, block: String, update: &mut Update) {
        let place = Place::Removal(section, block.clone());
        if self.asked.is_waiting(&place) {
            return;
        }
        let rows = &mut self.bookmarks(section).rows;
        let Some(position) = rows.iter().position(|row| row.id == block) else { return };
        let taken = Taken { position, bookmark: rows.remove(position) };
        let question = match section {
            Section::Pins => {
                update.news.push(News::PinLeaves(block.clone()));
                Question::RemovePin(block)
            }
            _ => Question::RemoveFavorite(block),
        };
        self.ask(place, question, Some(taken), update);
    }

    fn take(&mut self, answer: Answer, update: &mut Update) {
        let Some((place, taken)) = self.asked.answered(answer.number) else { return };
        update.changed = true;
        let section = match place {
            Place::Removal(section, block) => return self.removed(section, block, taken, answer.result, update),
            Place::List(section) => section,
        };
        if section == Section::Pins {
            update.news.push(News::Pins(match &answer.result {
                Ok(Found::Bookmarks(pins)) => Ok(pins.iter().map(|pin| pin.id.clone()).collect()),
                Ok(_) => return,
                Err(failure) => Err(failure.message.clone()),
            }));
        }
        match (section, answer.result) {
            (Section::Pins | Section::Favorites, Ok(Found::Bookmarks(found))) => {
                let refusal = self.refusals.remove(&section);
                let rows = self.bookmarks(section);
                rows.fill(found);
                rows.error = refusal;
            }
            (Section::Backlinks, Ok(Found::Backlinks(found))) => self.backlinks.fill(found),
            (Section::Mentions, Ok(Found::Mentions(found))) => self.mentions.fill(found),
            (Section::Backlinks, Err(failure)) => self.backlinks.fail(failure.message),
            (Section::Mentions, Err(failure)) => self.mentions.fail(failure.message),
            (_, Err(failure)) => self.bookmarks(section).fail(failure.message),
            _ => {}
        }
    }

    /// In both cases the list is read again: the database has the last word.
    fn removed(
        &mut self,
        section: Section,
        block: String,
        taken: Option<Taken>,
        result: Result<Found, Failure>,
        update: &mut Update,
    ) {
        match result {
            Ok(Found::Removed(receipt)) => update.news.push(News::Removed { section, block, receipt }),
            Ok(_) => {}
            Err(failure) => {
                self.refusals.insert(section, failure.message.clone());
                let rows = self.bookmarks(section);
                if let Some(Taken { position, bookmark }) = taken {
                    rows.rows.insert(position.min(rows.rows.len()), bookmark);
                }
                rows.fail(failure.message.clone());
                update.news.push(News::Refused { section, block, failure });
            }
        }
        self.refresh(section, update);
    }
}
