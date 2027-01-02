//! Which graph is shown, when it is loaded again, and the links a person adds or removes in it.
//!
//! The picture itself, with the place of every node, belongs to the view that draws it. Every answer to a changed link
//! loads the graph again, also a refusal: what the backend holds is what counts.

use std::time::{Duration, Instant};

use handshake_app_state_newest::Newest;

/// A visible graph is loaded again after a save, but not more often than this.
pub const PAUSE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum GraphMode {
    /// What is linked to one block, up to the chosen depth.
    Local { block_id: String, title: String },
    #[default]
    Global,
}

impl GraphMode {
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local { .. })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GraphNode {
    pub block_id: String,
    pub title: String,
    pub content_type: String,
    /// Titles of the tag pages that hold this block, as far as they are loaded.
    pub tags: Vec<String>,
    /// The deepest loaded folder that holds this block.
    pub folder_path: Option<String>,
    pub x: f32,
    pub y: f32,
}

impl GraphNode {
    pub fn new(block_id: impl Into<String>, title: impl Into<String>, content_type: impl Into<String>) -> Self {
        Self {
            block_id: block_id.into(),
            title: title.into(),
            content_type: content_type.into(),
            tags: Vec::new(),
            folder_path: None,
            x: 0.0,
            y: 0.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphEdge {
    pub edge_id: String,
    pub source: String,
    pub target: String,
    pub edge_type: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Picture {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    /// The backend left nodes out because there are too many. It does not say how many.
    pub truncated: bool,
    /// Blocks with so many links that the backend leaves them out.
    pub suppressed_hubs: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    /// The depth in the inputs changed.
    Depth,
    Mode { to_global: bool },
    Retry,
    AddEdge { source: String, target: String },
    RemoveEdge(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
    Global,
    Local { block: String, depth: u32 },
    Link { source: String, target: String },
    Unlink(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub number: u64,
    pub workspace: String,
    pub question: Question,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Found {
    Picture(Picture),
    /// The id of the new link.
    Linked(String),
    Unlinked,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    pub number: u64,
    pub result: Result<Found, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inputs {
    /// A tab with the graph exists.
    pub open: bool,
    pub shown: bool,
    /// Changes with every save that may have changed links.
    pub links_revision: u64,
    pub depth: u32,
    /// Id and title of the selected node.
    pub selected: Option<(String, String)>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum News {
    /// `refresh`: the person did not ask for it, so known nodes stay where they are.
    Picture { picture: Picture, refresh: bool },
    /// A link was added (with its id), removed, or refused. `number` is that of its question.
    Changed { number: u64, result: Result<Option<String>, String> },
}

#[derive(Debug, Default)]
pub struct Update {
    pub asks: Vec<Ask>,
    pub news: Vec<News>,
    pub changed: bool,
    /// The graph is out of date, but was loaded just before. Update again after this time.
    pub wake: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Place {
    Picture,
    Change(u64),
}

#[derive(Debug, Default)]
pub struct Graph {
    pub workspace: String,
    pub mode: GraphMode,
    pub loading: bool,
    pub error: Option<String>,
    /// Looking for changes after a save failed; the picture from before stays.
    pub refresh_failed: bool,
    has_nodes: bool,
    asked_once: bool,
    /// Of the links in the picture. `None` while no graph is visible.
    revision: Option<u64>,
    refreshed: Option<Instant>,
    generation: u64,
    changes: u64,
    asked: Newest<Place, bool>,
}

impl Graph {
    /// Goes up with every question for a picture and with every change of workspace.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Everything of the workspace before is gone, and so is what is still on its way.
    pub fn bind(&mut self, workspace: &str) {
        self.asked.clear();
        *self = Self {
            workspace: workspace.to_owned(),
            generation: self.generation + 1,
            changes: self.changes,
            asked: std::mem::take(&mut self.asked),
            ..Self::default()
        };
    }

    pub fn update(&mut self, now: Instant, inputs: Inputs, acts: Vec<Act>, answers: Vec<Answer>) -> Update {
        let mut update = Update::default();
        let mut reload = self.take_answers(answers, &mut update);
        for act in acts {
            match act {
                Act::Depth => reload |= self.mode.is_local(),
                Act::Retry => reload = true,
                Act::Mode { to_global: true } => {
                    self.mode = GraphMode::Global;
                    reload = true;
                }
                Act::Mode { to_global: false } => {
                    if let Some((block_id, title)) = inputs.selected.clone() {
                        self.mode = GraphMode::Local { block_id, title };
                        reload = true;
                    }
                }
                Act::AddEdge { source, target } => self.change(Question::Link { source, target }, &mut update),
                Act::RemoveEdge(edge) => self.change(Question::Unlink(edge), &mut update),
            }
        }
        if reload || (inputs.open && !self.asked_once) {
            self.revision = inputs.shown.then_some(inputs.links_revision);
            self.load(inputs.depth, false, &mut update);
        } else if !inputs.shown {
            self.revision = None;
        } else if self.revision != Some(inputs.links_revision) && !self.asked.is_waiting(&Place::Picture) {
            // A page that comes into view does not wait.
            let last = self.refreshed.filter(|_| self.revision.is_some());
            let left = last.and_then(|last| (last + PAUSE).checked_duration_since(now)).filter(|left| !left.is_zero());
            if left.is_some() {
                update.wake = left;
            } else {
                self.revision = Some(inputs.links_revision);
                self.refreshed = Some(now);
                self.load(inputs.depth, true, &mut update);
            }
        }
        update.changed |= !update.asks.is_empty();
        update
    }

    fn load(&mut self, depth: u32, refresh: bool, update: &mut Update) {
        self.asked_once = true;
        self.generation += 1;
        self.loading = !refresh || !self.has_nodes;
        if !refresh {
            self.error = None;
        }
        let question = match &self.mode {
            GraphMode::Global => Question::Global,
            GraphMode::Local { block_id, .. } => Question::Local { block: block_id.clone(), depth },
        };
        let number = self.asked.ask(Place::Picture, refresh);
        update.asks.push(Ask { number, workspace: self.workspace.clone(), question });
    }

    fn change(&mut self, question: Question, update: &mut Update) {
        self.changes += 1;
        let number = self.asked.ask(Place::Change(self.changes), false);
        update.asks.push(Ask { number, workspace: self.workspace.clone(), question });
    }

    /// Returns whether the graph has to be loaded again.
    fn take_answers(&mut self, answers: Vec<Answer>, update: &mut Update) -> bool {
        let mut reload = false;
        for Answer { number, result } in answers {
            let Some((place, refresh)) = self.asked.answered(number) else { continue };
            update.changed = true;
            if let Place::Change(_) = place {
                let result = result.map(|found| match found {
                    Found::Linked(edge) => Some(edge),
                    Found::Unlinked | Found::Picture(_) => None,
                });
                update.news.push(News::Changed { number, result });
                reload = true;
                continue;
            }
            self.loading = false;
            match result {
                Ok(Found::Picture(picture)) => {
                    self.error = None;
                    self.refresh_failed = false;
                    self.has_nodes = !picture.nodes.is_empty();
                    update.news.push(News::Picture { picture, refresh });
                }
                Ok(_) => self.error = Some("the backend answered another question".to_owned()),
                Err(_) if refresh && self.has_nodes => self.refresh_failed = true,
                Err(error) => self.error = Some(error),
            }
        }
        reload
    }
}
