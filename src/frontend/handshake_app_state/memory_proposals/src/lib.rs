//! Proposing a selected text to memory, and deciding on the proposals that wait.
//!
//! Nothing is stored in memory without a decision. A proposal that waits is shown before a new one can be made, also
//! after a restart: the backend holds them.

pub mod proposal;
pub mod status;

use handshake_app_state_newest::Newest;

use proposal::{Accepted, Committed, Decision, DraftError, Proposal, Refusal, Reviewed, Stage, Waiting};
use status::Status;

/// A workspace, and how often one was opened. Coming back to the same workspace is a new scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub workspace: String,
    pub generation: u64,
}

/// A proposal a person is still looking at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    pub operation: String,
    pub proposal: Proposal,
}

/// Whether the draft still belongs to what is selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Origin {
    #[default]
    Same,
    Moved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    Draft { scope: Scope, operation: String, proposal: Result<Proposal, DraftError> },
    Cancel,
    Send,
    Decide(Decision),
    Retry,
    Dismiss,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
    List,
    Send(Box<Proposal>),
    Decide { proposal: String, decision: Decision },
    /// It was approved before.
    Store { proposal: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub number: u64,
    pub workspace: String,
    pub question: Question,
}

/// What came of a decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    Rejected(Reviewed),
    Stored(Committed),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// What is approved comes first.
    List(Result<Vec<Waiting>, Refusal>),
    Sent(Result<Accepted, Refusal>),
    Decided(Result<Resolved, Refusal>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub number: u64,
    pub found: Found,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inputs {
    /// `None` while no workspace is open.
    pub scope: Option<Scope>,
    pub origin: Origin,
}

#[derive(Debug, Default)]
pub struct Update {
    pub asks: Vec<Ask>,
    /// Every later step comes from an answer or an act, so there is no time to wake at.
    pub changed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Place {
    List,
    Send,
    Decide,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Sending {
    number: u64,
    operation: String,
    content: String,
}

#[derive(Debug, Default)]
pub struct MemoryProposals {
    pub draft: Option<Draft>,
    pub status: Option<Status>,
    /// The proposal that can be decided on now.
    pub target: Option<Waiting>,
    scope: Option<Scope>,
    /// The last draft that was opened. It names every status that follows from it.
    operation: Option<String>,
    waiting: Newest<Place>,
    sending: Option<Sending>,
    deciding: Option<Option<Decision>>,
    list_failed: bool,
    /// Proposals that were on their way when their workspace was left. They may have arrived.
    left: Vec<(u64, String)>,
}

impl MemoryProposals {
    pub fn is_deciding(&self) -> bool {
        self.deciding.is_some()
    }

    pub fn can_retry(&self) -> bool {
        self.list_failed
    }

    pub fn operation(&self) -> Option<&str> {
        self.operation.as_deref()
    }

    pub fn workspace(&self) -> Option<&str> {
        self.scope.as_ref().map(|scope| scope.workspace.as_str())
    }

    pub fn update(&mut self, inputs: Inputs, acts: Vec<Act>, answers: Vec<Answer>) -> Update {
        let mut update = Update::default();
        if inputs.scope != self.scope {
            let left = self.sending.take().zip(self.scope.take()).map(|(sending, scope)| (sending.number, scope.workspace));
            self.left.extend(left);
            let (waiting, left) = (std::mem::take(&mut self.waiting), std::mem::take(&mut self.left));
            *self = Self { scope: inputs.scope, waiting, left, ..Self::default() };
            self.waiting.clear();
            self.list(&mut update);
            update.changed = true;
        }
        for answer in answers {
            self.take(answer, &mut update);
        }
        if self.draft.is_some() && inputs.origin == Origin::Moved {
            self.draft = None;
            self.status = Some(status::expired(&self.operation.take().unwrap_or_default()));
            update.changed = true;
        }
        for act in acts {
            self.act(act, &mut update);
            update.changed = true;
        }
        update
    }

    fn ask(&mut self, place: Place, question: Question, update: &mut Update) -> Option<u64> {
        let workspace = self.scope.as_ref()?.workspace.clone();
        let number = self.waiting.ask(place, ());
        update.asks.push(Ask { number, workspace, question });
        Some(number)
    }

    /// A list that is on its way was read before what just happened, so its answer no longer counts.
    fn list(&mut self, update: &mut Update) {
        self.list_failed = false;
        self.ask(Place::List, Question::List, update);
    }

    fn act(&mut self, act: Act, update: &mut Update) {
        match act {
            Act::Draft { scope, operation, proposal } => self.open(scope, operation, proposal),
            Act::Cancel => {
                if self.draft.take().is_some() {
                    self.status = Some(status::cancelled(self.operation.as_deref().unwrap_or("none")));
                }
            }
            Act::Send => {
                let Some(draft) = self.draft.take() else { return };
                self.status = Some(status::sending(&draft.operation));
                let content = draft.proposal.content.clone();
                let number = self.ask(Place::Send, Question::Send(Box::new(draft.proposal)), update);
                self.sending = number.map(|number| Sending { number, operation: draft.operation, content });
            }
            Act::Decide(decision) => self.decide(decision, update),
            Act::Retry => {
                if self.list_failed {
                    self.status = None;
                    self.list(update);
                }
            }
            Act::Dismiss => self.status = None,
        }
    }

    fn open(&mut self, scope: Scope, operation: String, proposal: Result<Proposal, DraftError>) {
        let busy = self.sending.is_some()
            || self.deciding.is_some()
            || self.target.is_some()
            || self.list_failed
            || self.waiting.is_waiting(&Place::List);
        if busy {
            self.status = Some(status::queue_busy(self.operation.as_deref().unwrap_or("none")));
            return;
        }
        self.draft = None;
        self.operation = None;
        if self.scope.as_ref() != Some(&scope) {
            self.status = Some(status::workspace_changed(&scope, self.scope.as_ref()));
            return;
        }
        match proposal {
            Ok(proposal) => {
                self.operation = Some(operation.clone());
                self.draft = Some(Draft { operation, proposal });
                self.status = None;
            }
            Err(error) => self.status = Some(status::no_draft(&error, scope.generation)),
        }
    }

    fn decide(&mut self, decision: Decision, update: &mut Update) {
        let Some(target) = self.target.clone().filter(|_| self.deciding.is_none()) else { return };
        let proposal = target.proposal_id.clone();
        let (decision, question) = match (target.stage, decision) {
            // It can no longer be rejected.
            (Stage::Approved, Decision::Rejected) => return,
            (Stage::Approved, Decision::Approved) => (None, Question::Store { proposal }),
            _ => (Some(decision), Question::Decide { proposal, decision }),
        };
        let Some(number) = self.ask(Place::Decide, question, update) else { return };
        self.deciding = Some(decision);
        self.status = Some(status::deciding(&format!("review-{number}"), &target.proposal_id, decision));
    }

    fn take(&mut self, answer: Answer, update: &mut Update) {
        let number = answer.number;
        if self.waiting.answered(number).is_none() {
            let Some(at) = self.left.iter().position(|(left, _)| *left == number) else { return };
            let (_, workspace) = self.left.swap_remove(at);
            let arrived = !matches!(answer.found, Found::Sent(Err(Refusal::NoRoute(_))));
            if arrived && self.scope.as_ref().is_some_and(|scope| scope.workspace == workspace) {
                self.list(update);
            }
            return;
        }
        update.changed = true;
        match answer.found {
            Found::List(result) => self.listed(result),
            Found::Sent(result) => self.sent(result, update),
            Found::Decided(result) => self.decided(number, result, update),
        }
    }

    fn listed(&mut self, result: Result<Vec<Waiting>, Refusal>) {
        let generation = self.scope.as_ref().map_or(0, |scope| scope.generation);
        match result {
            Ok(waiting) if self.target.is_none() => {
                if let Some(first) = waiting.first() {
                    self.status = Some(status::recovered(first, generation, waiting.len()));
                    self.target = Some(first.clone());
                }
            }
            Ok(_) => {}
            Err(error) => {
                self.list_failed = true;
                if self.target.is_none() {
                    self.status = Some(status::not_listed(&error, generation));
                }
            }
        }
    }

    fn sent(&mut self, result: Result<Accepted, Refusal>, update: &mut Update) {
        let Some(Sending { operation, content, .. }) = self.sending.take() else { return };
        match result {
            Ok(accepted) => {
                self.status = Some(status::sent(&operation, &accepted));
                if accepted.status.can_be_decided() {
                    self.target = Some(Waiting {
                        proposal_id: accepted.proposal_id,
                        stage: accepted.status,
                        created_at: accepted.created_at,
                        content: Some(content),
                    });
                }
            }
            Err(error) => {
                self.status = Some(status::not_sent(&operation, &error));
                // It may have arrived without an answer.
                if !matches!(error, Refusal::NoRoute(_)) {
                    self.list(update);
                }
            }
        }
    }

    fn decided(&mut self, number: u64, result: Result<Resolved, Refusal>, update: &mut Update) {
        let Some(decision) = self.deciding.take() else { return };
        let operation = format!("review-{number}");
        let id = self.target.as_ref().map(|target| target.proposal_id.clone()).unwrap_or_default();
        let closed = match &result {
            Ok(resolved) => {
                self.status = Some(status::decided(&operation, resolved));
                true
            }
            Err(error) => {
                self.status = Some(status::not_decided(&operation, &id, decision, error));
                error.is_final()
            }
        };
        if closed {
            self.target = None;
            self.list(update);
        }
    }
}
