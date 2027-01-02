//! Which canvas is shown, when it is loaded again, and the changes a person makes on it.
//!
//! Where each card lies, and what a person does with the pointer, belongs to the view that draws it. Every answer to a
//! change loads the canvas again, also a refusal: what the backend holds is what counts.

pub mod card;

use std::collections::{BTreeSet, HashMap, HashSet};

use handshake_app_state_atelier_item::AtelierRef;
use handshake_app_state_newest::Newest;

use card::{BlockError, CanvasPlacementCard, LiveBlock, VisualEdge};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Board {
    pub workspace: String,
    /// The block that is this canvas.
    pub canvas: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// The section a card goes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Section {
    In(String),
    Out,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Resize { placement: String, w: f32, h: f32 },
    Move { placement: String, x: f32, y: f32, section: Section },
    Assign { placement: String, section: Section },
    Place { block: String, frame: Frame },
    /// Something from Atelier. It first gets a block when it has none.
    PlaceAtelier { item: AtelierRef, frame: Frame },
    AddCard { title: String, frame: Frame },
    Remove { placement: String },
    /// A link between two blocks, which also exists outside this canvas.
    Link { source: String, target: String },
    Unlink(String),
    /// A line between two cards, on this canvas only.
    Connect { from: String, to: String },
    Disconnect(String),
    /// `last_event`: the newest event of the canvas that is loaded. The backend refuses when there is a newer one.
    Viewport { pan_x: f32, pan_y: f32, zoom: f32, last_event: String },
}

impl Change {
    /// Of these only the newest one of a canvas says whether something is wrong.
    fn family(&self) -> Option<Family> {
        match self {
            Self::Place { .. } | Self::PlaceAtelier { .. } | Self::AddCard { .. } => Some(Family::Create),
            Self::Viewport { .. } => Some(Family::Viewport),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Family {
    Create,
    Viewport,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    Retry,
    /// The canvas was changed elsewhere in the app.
    Reload(Board),
    Change(Change),
    /// A placement was undone or done again. That runs outside this state.
    Undone { board: Board, result: Result<(), String> },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Question {
    Board,
    Block(String),
    Change(Change),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Ask {
    pub number: u64,
    pub board: Board,
    pub question: Question,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Loaded {
    pub placements: Vec<CanvasPlacementCard>,
    pub visual_edges: Vec<VisualEdge>,
    pub pan_x: f32,
    pub pan_y: f32,
    pub zoom: f32,
    pub updated_at: String,
    pub event_ledger_event_id: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Created {
    pub placement: String,
    pub block: String,
    pub frame: Frame,
    /// False when the card was there already, or when that cannot be told. Such a card is never taken away again.
    pub by_request: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ViewportReceipt {
    pub workspace_id: String,
    pub block_id: String,
    pub pan_x: f32,
    pub pan_y: f32,
    pub zoom: f32,
    pub updated_at: String,
    pub event_ledger_event_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovalReceipt {
    pub workspace_id: String,
    pub canvas_block_id: String,
    pub placement_id: String,
    pub placed_block_id: String,
    pub event_id: String,
    pub event_sequence: i64,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Done {
    Changed,
    Created(Created),
    Viewport(ViewportReceipt),
    Removed(RemovalReceipt),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Found {
    Board(Result<Loaded, String>),
    Block(Result<LiveBlock, BlockError>),
    Change(Result<Done, String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    pub number: u64,
    pub found: Found,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inputs {
    /// A tab with a canvas exists.
    pub open: bool,
    /// `None` while no canvas is chosen.
    pub board: Option<Board>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum News {
    Loading(Board),
    Loaded(Loaded),
    LoadFailed(String),
    Block { id: String, result: Result<LiveBlock, BlockError> },
    Settled(Settled),
}

/// A change was carried out or refused.
#[derive(Debug, Clone, PartialEq)]
pub struct Settled {
    pub number: u64,
    pub board: Board,
    pub change: Change,
    pub result: Result<Done, String>,
    /// Its canvas is the one on the screen.
    pub shown: bool,
    /// No later change of its kind was asked for on this canvas.
    pub newest: bool,
}

#[derive(Debug, Default)]
pub struct Update {
    pub asks: Vec<Ask>,
    pub news: Vec<News>,
    /// Every later step comes from an answer or an act, so there is no time to wake at.
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Place {
    Board,
    Block(String),
    Change(u64),
}

#[derive(Debug, Default)]
pub struct Canvas {
    pub board: Option<Board>,
    /// How often another canvas was shown, and how often one was loaded.
    pub bindings: u64,
    pub loads: u64,
    waiting: Newest<Place>,
    changes: HashMap<u64, (Board, Change)>,
    change_count: u64,
    newest: HashMap<(Board, Family), u64>,
    load_error: Option<String>,
    change_errors: HashMap<Board, String>,
    undo_errors: HashMap<Board, String>,
    /// The backend does not say for every card that it is a text card.
    text_cards: HashSet<String>,
    /// Blocks whose card was taken away. The next load asks whether they still exist.
    removed: Vec<String>,
}

impl Canvas {
    /// What is wrong with the shown canvas.
    pub fn error(&self) -> Option<&str> {
        let board = self.board.as_ref()?;
        let kept = self.change_errors.get(board).or_else(|| self.undo_errors.get(board));
        self.load_error.as_ref().or(kept).map(String::as_str)
    }

    /// The view found something wrong in the answer to a change.
    pub fn refuse(&mut self, board: Board, error: String) {
        self.change_errors.insert(board, error);
    }

    pub fn update(&mut self, inputs: Inputs, acts: Vec<Act>, answers: Vec<Answer>) -> Update {
        let mut update = Update::default();
        let mut reload = false;
        for answer in answers {
            reload |= self.take(answer, &mut update);
        }
        for act in acts {
            reload |= self.act(act, &mut update);
        }
        if inputs.open && inputs.board != self.board {
            self.waiting.cancel(&Place::Board);
            self.forget_blocks();
            self.removed.clear();
            self.load_error = None;
            self.board = inputs.board;
            self.bindings += 1;
            reload = self.board.is_some();
            update.changed = true;
        }
        if reload {
            self.load(&mut update);
        }
        update
    }

    fn load(&mut self, update: &mut Update) {
        let Some(board) = self.board.clone() else { return };
        self.loads += 1;
        self.load_error = None;
        self.forget_blocks();
        let number = self.waiting.ask(Place::Board, ());
        update.news.push(News::Loading(board.clone()));
        update.asks.push(Ask { number, board, question: Question::Board });
        update.changed = true;
    }

    fn forget_blocks(&mut self) {
        self.waiting.cancel_all(|place| matches!(place, Place::Block(_)));
    }

    /// True when the canvas has to be loaded again.
    fn act(&mut self, act: Act, update: &mut Update) -> bool {
        match act {
            Act::Retry => true,
            Act::Reload(board) => self.board.as_ref() == Some(&board),
            Act::Undone { board, result } => {
                let shown = self.board.as_ref() == Some(&board);
                match result {
                    Ok(()) => drop(self.undo_errors.remove(&board)),
                    Err(error) => drop(self.undo_errors.insert(board, error)),
                }
                shown
            }
            Act::Change(change) => {
                let Some(board) = self.board.clone() else { return false };
                self.change_count += 1;
                let number = self.waiting.ask(Place::Change(self.change_count), ());
                if let Some(family) = change.family() {
                    self.newest.insert((board.clone(), family), number);
                }
                self.changes.insert(number, (board.clone(), change.clone()));
                update.asks.push(Ask { number, board, question: Question::Change(change) });
                update.changed = true;
                false
            }
        }
    }

    fn take(&mut self, answer: Answer, update: &mut Update) -> bool {
        let Some((place, ())) = self.waiting.answered(answer.number) else { return false };
        update.changed = true;
        match (place, answer.found) {
            (Place::Board, Found::Board(result)) => {
                match result {
                    Ok(loaded) => self.show(loaded, update),
                    Err(error) => {
                        self.load_error = Some(error.clone());
                        update.news.push(News::LoadFailed(error));
                    }
                }
                false
            }
            (Place::Block(id), Found::Block(result)) => {
                update.news.push(News::Block { id, result });
                false
            }
            (Place::Change(_), Found::Change(result)) => self.settle(answer.number, result, update),
            _ => false,
        }
    }

    fn show(&mut self, mut loaded: Loaded, update: &mut Update) {
        let Some(board) = self.board.clone() else { return };
        for card in &mut loaded.placements {
            if self.text_cards.contains(&card.placed_block_id) {
                card.mark_text_card();
            }
        }
        let shown = loaded.placements.iter().map(|card| card.placed_block_id.trim().to_owned());
        let blocks: BTreeSet<String> = shown.chain(self.removed.drain(..)).filter(|id| !id.is_empty()).collect();
        update.news.push(News::Loaded(loaded));
        for id in blocks {
            let number = self.waiting.ask(Place::Block(id.clone()), ());
            update.asks.push(Ask { number, board: board.clone(), question: Question::Block(id) });
        }
    }

    fn settle(&mut self, number: u64, result: Result<Done, String>, update: &mut Update) -> bool {
        let Some((board, change)) = self.changes.remove(&number) else { return false };
        let shown = self.board.as_ref() == Some(&board);
        let newest = match change.family() {
            Some(family) => self.newest.get(&(board.clone(), family)) == Some(&number),
            None => true,
        };
        match &result {
            Ok(done) => {
                if change.family().is_some() && newest {
                    self.change_errors.remove(&board);
                }
                match done {
                    Done::Created(created) if matches!(change, Change::AddCard { .. }) => {
                        self.text_cards.insert(created.block.clone());
                    }
                    Done::Removed(receipt) if shown => self.removed.push(receipt.placed_block_id.trim().to_owned()),
                    _ => {}
                }
            }
            Err(error) if newest => drop(self.change_errors.insert(board.clone(), error.clone())),
            Err(_) => {}
        }
        update.news.push(News::Settled(Settled { number, board, change, result, shown, newest }));
        shown
    }
}
