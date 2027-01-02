//! A saved view over blocks: which one is open, its rows, and one change at a time.
//!
//! A change is never applied here. It goes to the backend and then the view is read again, so what is shown is stored.

mod model;

use handshake_app_state_newest::Newest;

pub use model::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewView {
    pub block_id: String,
    pub title: String,
    pub kind: BlockViewKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    Show(String),
    /// Once more what failed: the creation of a view, or else reading this one.
    Retry,
    Sort(BlockViewSort),
    Kind(BlockViewKind),
    Move { block_id: String, add_tags: Vec<String>, remove_tags: Vec<String> },
    DateRange { date_from: Option<String>, date_to: Option<String> },
    Create(NewView),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
    Read,
    Change(BlockViewDefinition),
    Move { block_id: String, add_tags: Vec<String>, remove_tags: Vec<String> },
    Create(NewView),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub number: u64,
    pub workspace: String,
    pub view: String,
    pub question: Question,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    View(BlockViewDefinition, BlockViewResults),
    Changed,
    Created(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub number: u64,
    pub result: Result<Found, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum News {
    /// Another view, or the same one from the start.
    Opened,
    Loaded,
    Failed(String),
    /// How the change of a card ended, before the view is read again.
    Moved(Result<(), String>),
}

/// Nothing here waits for time. The next update is due when there is an act, an answer or another workspace.
#[derive(Debug, Default)]
pub struct Update {
    pub asks: Vec<Ask>,
    pub news: Vec<News>,
    pub changed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
    Read,
    Change,
    Move,
    Create,
}

#[derive(Debug, Default)]
pub struct Collection {
    pub workspace_id: String,
    /// Empty while no view is open.
    pub view_block_id: String,
    pub definition: Option<BlockViewDefinition>,
    pub results: Option<BlockViewResults>,
    pub loading: bool,
    /// A change is on its way. No other change is accepted until the view is read again.
    pub in_flight: bool,
    pub status: &'static str,
    pub error: Option<String>,
    /// The view whose creation has not succeeded yet.
    pub create_retry: Option<NewView>,
    /// Counts how often the view was read.
    pub load_generation: u64,
    asked: Newest<(), Reason>,
}

impl Collection {
    pub fn update(&mut self, workspace: &str, acts: Vec<Act>, answers: Vec<Answer>) -> Update {
        let mut update = Update::default();
        if workspace != self.workspace_id {
            self.open(workspace.to_owned(), String::new(), &mut update);
        }
        for answer in answers {
            if let Some(((), reason)) = self.asked.answered(answer.number) {
                update.changed = true;
                self.take(reason, answer.result, &mut update);
            }
        }
        for act in acts {
            update.changed = true;
            self.act(act, &mut update);
        }
        update
    }

    fn open(&mut self, workspace_id: String, view_block_id: String, update: &mut Update) {
        self.asked.clear();
        *self = Self {
            workspace_id,
            view_block_id,
            load_generation: self.load_generation,
            asked: std::mem::take(&mut self.asked),
            ..Self::default()
        };
        update.news.push(News::Opened);
        update.changed = true;
    }

    fn act(&mut self, act: Act, update: &mut Update) {
        if let Act::Show(view) = act {
            if !view.trim().is_empty() {
                self.open(self.workspace_id.clone(), view.trim().to_owned(), update);
                self.status = "Loading view...";
                self.read(update);
            }
            return;
        }
        if self.loading || self.in_flight {
            return;
        }
        let change = |change: &dyn Fn(&mut BlockViewDefinition)| {
            let mut definition = self.definition.clone().filter(|_| !self.view_block_id.is_empty())?;
            change(&mut definition);
            Some(Question::Change(definition))
        };
        let (reason, question) = match act {
            Act::Show(_) => return,
            Act::Retry => match self.create_retry.clone() {
                Some(new) => (Reason::Create, Some(Question::Create(new))),
                None => return self.act(Act::Show(self.view_block_id.clone()), update),
            },
            Act::Sort(sort) => (Reason::Change, change(&|definition| definition.sort = Some(sort))),
            Act::Kind(kind) => (Reason::Change, change(&|definition| definition.kind = kind)),
            Act::DateRange { date_from, date_to } => (
                Reason::Change,
                change(&|definition| {
                    definition.query.date_from = date_from.clone();
                    definition.query.date_to = date_to.clone();
                }),
            ),
            Act::Move { block_id, add_tags, remove_tags } => {
                let question = Question::Move { block_id, add_tags, remove_tags };
                (Reason::Move, Some(question).filter(|_| !self.view_block_id.is_empty()))
            }
            Act::Create(mut new) => {
                new.title = new.title.trim().to_owned();
                self.create_retry = Some(new.clone());
                (Reason::Create, Some(Question::Create(new)))
            }
        };
        let Some(question) = question else { return };
        self.in_flight = true;
        self.error = None;
        self.status = if reason == Reason::Create { "Creating view…" } else { "Applying…" };
        self.ask(reason, question, update);
    }

    fn read(&mut self, update: &mut Update) {
        self.loading = true;
        self.ask(Reason::Read, Question::Read, update);
    }

    fn ask(&mut self, reason: Reason, question: Question, update: &mut Update) {
        let number = self.asked.ask((), reason);
        update.asks.push(Ask {
            number,
            workspace: self.workspace_id.clone(),
            view: self.view_block_id.clone(),
            question,
        });
    }

    fn take(&mut self, reason: Reason, result: Result<Found, String>, update: &mut Update) {
        if reason == Reason::Move {
            update.news.push(News::Moved(result.as_ref().map(drop).map_err(Clone::clone)));
        }
        match result {
            Ok(Found::View(definition, results)) => {
                self.definition = Some(definition);
                self.results = Some(results);
                self.settle();
                self.load_generation += 1;
                update.news.push(News::Loaded);
            }
            Ok(found) => {
                if let Found::Created(view) = found {
                    self.view_block_id = view;
                    self.create_retry = None;
                }
                self.read(update);
            }
            Err(error) => {
                self.settle();
                self.error = Some(error.clone());
                update.news.push(News::Failed(error));
            }
        }
    }

    fn settle(&mut self) {
        self.loading = false;
        self.in_flight = false;
        self.status = "";
        self.error = None;
    }
}
