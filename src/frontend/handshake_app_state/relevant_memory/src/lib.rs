//! What is remembered about the place in the note or the code where the person is.
//!
//! It is read while the page is open: once for each place, and again when the person asks.

const MOST_ITEMS: usize = 24;
pub const TOKENS: u32 = 500;
/// Characters of the selection that go along.
const SELECTION: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Episodic,
    Semantic,
    Procedural,
}

impl Kind {
    /// In the order of the page.
    pub const ALL: [Self; 3] = [Self::Episodic, Self::Semantic, Self::Procedural];

    pub fn name(self) -> &'static str {
        match self {
            Self::Episodic => "episodic",
            Self::Semantic => "semantic",
            Self::Procedural => "procedural",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Episodic => "Episodic",
            Self::Semantic => "Semantic",
            Self::Procedural => "Procedural",
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            Self::Episodic => "EP",
            Self::Semantic => "SEM",
            Self::Procedural => "PROC",
        }
    }

    pub fn read(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }
}

/// Where a memory is from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Address(String),
    Document { id: String, range: Option<(usize, usize)> },
    Event(String),
}

impl Source {
    pub fn describe(&self) -> String {
        match self {
            Self::Address(address) => address.clone(),
            Self::Document { id, range: Some((start, end)) } => format!("{id} [{start}..{end}]"),
            Self::Document { id, range: None } => id.clone(),
            Self::Event(id) => format!("event:{id}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub id: String,
    pub kind: Kind,
    pub summary: String,
    pub source: Option<Source>,
    pub score: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Pack {
    pub items: Vec<Item>,
    pub tokens: Option<u32>,
    pub is_cut: bool,
}

impl Pack {
    pub fn new(mut items: Vec<Item>, tokens: Option<u32>, is_cut: bool) -> Self {
        let is_cut = is_cut || items.len() > MOST_ITEMS;
        items.truncate(MOST_ITEMS);
        Self { items, tokens, is_cut }
    }

    pub fn is_over_budget(&self) -> bool {
        self.tokens.is_some_and(|tokens| tokens > TOKENS)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Place {
    pub workspace: String,
    pub document: Option<String>,
    pub selection: Option<String>,
    pub cursor: Option<usize>,
}

impl Place {
    pub fn workspace(workspace: &str) -> Self {
        Self { workspace: workspace.to_owned(), ..Self::default() }
    }

    pub fn new(workspace: &str, document: Option<String>, selection: Option<String>, cursor: Option<usize>) -> Self {
        let selection = selection.map(|text| text.chars().take(SELECTION).collect());
        Self { workspace: workspace.to_owned(), document, selection, cursor }
    }

    pub fn key(&self) -> String {
        format!(
            "ws={}|doc={}|cur={}|sel_len={}",
            self.workspace,
            self.document.as_deref().unwrap_or("-"),
            self.cursor.map_or_else(|| "-".to_owned(), |cursor| cursor.to_string()),
            self.selection.as_ref().map_or(0, String::len),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// This backend has no such route.
    NoRoute,
    Other(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoRoute => f.write_str("the backend has no route for this"),
            Self::Other(reason) => f.write_str(reason),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Refresh,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub turn: u64,
    pub place: Place,
}

#[derive(Debug)]
pub struct Answer {
    pub turn: u64,
    pub result: Result<Pack, Failure>,
}

#[derive(Debug, Clone, Default)]
pub enum Reading {
    #[default]
    Never,
    Running,
    Done(Pack),
    Failed(Failure),
}

#[derive(Debug, Default)]
pub struct State {
    place: Option<Place>,
    reading: Reading,
    turn: u64,
    completed: u64,
}

pub struct Update {
    pub ask: Option<Ask>,
    pub changed: bool,
}

impl State {
    pub fn place(&self) -> Option<&Place> {
        self.place.as_ref()
    }

    pub fn reading(&self) -> &Reading {
        &self.reading
    }

    /// The number of the last reading. Answers to earlier ones are ignored.
    pub fn turn(&self) -> u64 {
        self.turn
    }

    pub fn completed(&self) -> u64 {
        self.completed
    }

    /// `place` is `None` while the page is not open.
    pub fn update(&mut self, acts: Vec<Act>, answers: Vec<Answer>, place: Option<&Place>) -> Update {
        let mut changed = false;
        for answer in answers.into_iter().filter(|answer| answer.turn == self.turn) {
            self.reading = answer.result.map_or_else(Reading::Failed, Reading::Done);
            self.completed += 1;
            changed = true;
        }
        let place = place.filter(|place| !acts.is_empty() || self.place.as_ref() != Some(*place)).cloned();
        let ask = place.map(|place| {
            self.turn += 1;
            self.reading = Reading::Running;
            self.place = Some(place.clone());
            Ask { turn: self.turn, place }
        });
        changed |= ask.is_some();
        Update { ask, changed }
    }
}
