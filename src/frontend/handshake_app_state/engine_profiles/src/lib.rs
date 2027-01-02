//! The engine profiles of a workspace, as the settings show them. One list is read each time the
//! settings open; one request at a time is on its way.

use std::time::{Duration, Instant};

pub mod draft;
pub mod model_folder;
pub mod wire;

pub use draft::Draft;
pub use model_folder::{ModelEngine, ModelFolder};
use wire::{ChangeRequest, ProfileRegistry};

/// The sign-in and the workspace that the profiles belong to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub account: String,
    pub principal: String,
    pub session: String,
    pub access_space: String,
    pub workspace: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    Refresh,
    /// `ends_draft`: the draft closes when the backend accepted the change.
    Change { request: ChangeRequest, ends_draft: bool },
    Folder(model_folder::Act),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Question {
    List,
    Change(ChangeRequest),
    Folder(model_folder::Question),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Ask {
    pub turn: u64,
    pub workspace: String,
    pub question: Question,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Found {
    Profiles(Result<ProfileRegistry, String>),
    Folder(Result<model_folder::Found, String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    pub turn: u64,
    pub found: Found,
}

#[derive(Debug, Clone)]
pub struct Inputs {
    pub now: Instant,
    /// Counts how often the settings opened. None while they are closed.
    pub open: Option<u64>,
    /// Whether the page with the profiles shows.
    pub page: bool,
    pub scope: Option<Scope>,
}

/// What happened, for the diagnostics of the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    ListAsked,
    ChangeAsked,
    Done,
    Failed,
    /// An answer came after the settings closed, or for another sign-in, workspace or draft.
    Stale,
}

#[derive(Debug, Default)]
pub struct Update {
    pub asks: Vec<Ask>,
    pub events: Vec<Event>,
    /// A change is stored: who shows profiles elsewhere reads them again.
    pub stored: bool,
    pub changed: bool,
    pub wake: Option<Duration>,
}

#[derive(Debug, Clone)]
struct Pending {
    turn: u64,
    ends_draft: bool,
    stores: bool,
}

#[derive(Debug, Clone, Default)]
pub struct EngineProfiles {
    pub folder: ModelFolder,
    /// The draft that the person looks at or edits. `edit` changes which one.
    pub draft: Option<Draft>,
    /// Waits for the person to confirm that this profile may go.
    pub to_delete: Option<Draft>,
    registry: Option<ProfileRegistry>,
    error: Option<String>,
    scope: Option<Scope>,
    open: Option<u64>,
    turn: u64,
    /// Turns up to this one belong to an earlier opening, sign-in or workspace.
    before: u64,
    listed: bool,
    pending: Option<Pending>,
}

impl EngineProfiles {
    pub fn registry(&self) -> Option<&ProfileRegistry> {
        self.registry.as_ref()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn is_bound(&self) -> bool {
        self.scope.is_some()
    }

    pub fn is_busy(&self) -> bool {
        self.pending.is_some()
    }

    /// Another draft, or none. The answer to a change of the earlier one does not close it.
    pub fn edit(&mut self, draft: Option<Draft>) {
        self.pending = None;
        self.folder.saving_ended(false);
        self.draft = draft;
        self.to_delete = None;
        self.error = None;
    }

    /// Call it in every frame: it does nothing until an input, an act, an answer or a wake is there.
    pub fn update(&mut self, acts: Vec<Act>, answers: Vec<Answer>, inputs: Inputs) -> Update {
        let mut update = Update { changed: !answers.is_empty(), ..Update::default() };
        if self.scope != inputs.scope || self.open != inputs.open {
            *self = Self { scope: inputs.scope, open: inputs.open, turn: self.turn, before: self.turn, ..Self::default() };
            update.changed = true;
        }
        let mut folder_answers = Vec::new();
        for answer in answers {
            match answer.found {
                Found::Folder(found) if answer.turn > self.before => folder_answers.push(found),
                Found::Profiles(result) => self.take_profiles(answer.turn, result, &mut update),
                Found::Folder(_) => {}
            }
        }
        let Some(scope) = self.scope.clone().filter(|_| self.open.is_some()) else { return update };

        let mut folder_acts = Vec::new();
        for act in acts {
            match act {
                Act::Refresh => self.begin(Question::List, false, &scope, &mut update),
                Act::Change { request, ends_draft } => {
                    self.begin(Question::Change(request), ends_draft, &scope, &mut update);
                }
                Act::Folder(act) => folder_acts.push(act),
            }
        }
        if !self.listed {
            self.begin(Question::List, false, &scope, &mut update);
        }
        let folder = self.folder.update(inputs.now, folder_acts, folder_answers, inputs.page);
        update.wake = folder.wake;
        if let Some(question) = folder.ask {
            self.ask(Question::Folder(question), &scope, &mut update);
        }
        if self.pending.is_none() {
            if let Some(registry) = self.registry.clone() {
                if let Some(snapshot) = self.folder.take_to_save() {
                    let request = registry.create(snapshot, "operator_model_folder_profile_save");
                    self.begin(Question::Change(request), false, &scope, &mut update);
                }
            }
        }
        update
    }

    fn take_profiles(&mut self, turn: u64, result: Result<ProfileRegistry, String>, update: &mut Update) {
        let Some(pending) = self.pending.take_if(|pending| pending.turn == turn) else {
            update.events.push(Event::Stale);
            return;
        };
        self.folder.saving_ended(result.is_ok());
        match result {
            Ok(registry) => {
                self.registry = Some(registry);
                if pending.ends_draft {
                    self.draft = None;
                }
                self.to_delete = None;
                self.error = None;
                update.stored = pending.stores;
                update.events.push(Event::Done);
            }
            Err(_) => {
                self.error = Some(
                    "Engine profile request failed. Refresh and choose a current profile; failed edits remain available."
                        .to_owned(),
                );
                update.events.push(Event::Failed);
            }
        }
    }

    /// Nothing happens while another request is on its way: the buttons are off then.
    fn begin(&mut self, question: Question, ends_draft: bool, scope: &Scope, update: &mut Update) {
        if self.pending.is_some() {
            return;
        }
        let stores = matches!(question, Question::Change(_));
        self.listed = true;
        self.error = None;
        update.events.push(if stores { Event::ChangeAsked } else { Event::ListAsked });
        self.ask(question, scope, update);
        self.pending = Some(Pending { turn: self.turn, ends_draft, stores });
    }

    fn ask(&mut self, question: Question, scope: &Scope, update: &mut Update) {
        self.turn += 1;
        update.changed = true;
        update.asks.push(Ask { turn: self.turn, workspace: scope.workspace.clone(), question });
    }
}
