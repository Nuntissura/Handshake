//! Opening a workspace. The backend opens it and confirms it in a second answer; until that answer the shell shows no
//! workspace at all.
//!
//! One request exists at a time. A workspace chosen while it is unsettled waits, because the backend may still carry the
//! first one out. The request stays after the workspace is open: when the backend went away and came back, the same
//! question tells whether the workspace is still open there.

use std::sync::Arc;
use std::time::Duration;

use handshake_app_state_session::AuthenticatedContext;
use uuid::Uuid;

/// The pause before the same question after an answer that did not open the workspace.
pub const ASK_AGAIN: Duration = Duration::from_secs(2);

pub const NOT_READY: &str = "Workspace activation is canonically applied; matching mounted readiness is unavailable.";
const UNRESOLVED: &str = "The original workspace activation is awaiting canonical outcome.";

/// What the rest of the app says at this moment.
#[derive(Clone, Copy)]
pub struct Conditions<'a> {
    pub backend_down: bool,
    pub account: Option<&'a Arc<AuthenticatedContext>>,
    /// The workspace whose layout is on the screen, open or not.
    pub shown: &'a str,
}

impl<'a> Conditions<'a> {
    fn active(&self) -> Option<&'a Arc<AuthenticatedContext>> {
        self.account.filter(|account| account.is_active())
    }

    fn holds(&self, account: &Arc<AuthenticatedContext>) -> bool {
        !self.backend_down && self.is_account(account)
    }

    fn is_account(&self, account: &Arc<AuthenticatedContext>) -> bool {
        self.active().is_some_and(|active| Arc::ptr_eq(active, account))
    }
}

/// A question for the backend.
#[derive(Clone)]
pub struct Ask {
    pub operation: Uuid,
    pub generation: u64,
    pub account: Arc<AuthenticatedContext>,
    pub workspace: String,
    /// First ask the backend to open the workspace. Otherwise only ask what became of that.
    pub open: bool,
    pub after: Duration,
}

/// What the backend says about the opening.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    /// Open, and the running backend is the one that opened it.
    Ready,
    /// It was opened once, but not in the backend that runs now.
    NotReady,
    Unresolved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unseen {
    pub why: String,
    /// The backend does not know this workspace or this opening.
    pub unknown: bool,
}

pub struct Answer {
    pub operation: Uuid,
    pub generation: u64,
    /// The backend answered the opening itself, with yes or no. Without that it may still take effect.
    pub opening_answered: bool,
    pub seen: Result<Seen, Unseen>,
}

/// An open workspace, as another part of the app may ask the backend about it.
#[derive(Clone)]
pub struct Binding {
    pub account: Arc<AuthenticatedContext>,
    pub workspace: String,
    pub operation: Uuid,
    pub generation: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Choice {
    /// Not possible now; [`Opening::error`] says why.
    Refused,
    /// An earlier opening is not settled yet. `closed`: the workspace that was open is closed for it.
    Waits { closed: bool },
    /// The host may store what belongs to the open workspace, and then call [`Opening::start`].
    Ready,
}

pub enum Effect {
    Ask(Ask),
    Opened {
        binding: Binding,
        /// The backend was gone meanwhile: what it refused then goes out again.
        send_again: bool,
    },
    /// Choose these, in this order.
    Choose(Vec<String>),
}

struct Request {
    operation: Uuid,
    account: Arc<AuthenticatedContext>,
    workspace: String,
    asking: bool,
    opening_answered: bool,
    backend_lost: bool,
}

#[derive(Default)]
pub struct Opening {
    generation: u64,
    request: Option<Request>,
    open: bool,
    was_open: bool,
    waiting: Option<String>,
    error: Option<String>,
}

impl Opening {
    /// For the next account. Nothing goes on but the numbering, so that no late answer fits.
    pub fn following(before: &Self) -> Self {
        Self { generation: before.generation.wrapping_add(1), ..Self::default() }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Whether the workspace on the screen may be used by this account.
    pub fn is_open(&self, now: Conditions<'_>) -> bool {
        self.open
            && self.request.as_ref().is_some_and(|request| {
                request.workspace == now.shown && now.is_account(&request.account)
            })
    }

    /// The unsettled or open workspace of this account.
    pub fn binding(&self, now: Conditions<'_>) -> Option<Binding> {
        let request = self.request.as_ref()?;
        (now.is_account(&request.account) && request.workspace == now.shown).then(|| Binding {
            account: request.account.clone(),
            workspace: request.workspace.clone(),
            operation: request.operation,
            generation: self.generation,
        })
    }

    /// Whether the backend went away under the workspace on the screen and is not back.
    pub fn is_disconnected(&self, now: Conditions<'_>) -> bool {
        now.backend_down
            && self.request.as_ref().is_some_and(|request| {
                request.backend_lost && request.workspace == now.shown && now.is_account(&request.account)
            })
    }

    /// The workspace that is being opened for this account, when it is the one the person chose last.
    pub fn being_opened(&self, now: Conditions<'_>) -> Option<Option<&str>> {
        let request = self.request.as_ref().filter(|request| now.is_account(&request.account))?;
        let waits_for_other = self.waiting.as_ref().is_some_and(|waiting| *waiting != request.workspace);
        Some((!waits_for_other).then_some(request.workspace.as_str()))
    }

    /// Whether an opening is on its way, or stands.
    pub fn has_request(&self) -> bool {
        self.request.is_some()
    }

    /// Nothing that was confirmed or asked before counts any more.
    pub fn close(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.open = false;
    }

    pub fn choose(&mut self, now: Conditions<'_>, workspace: &str) -> Choice {
        if workspace.is_empty() {
            return Choice::Refused;
        }
        if self.request.is_some() {
            if self.waiting.as_deref() != Some(workspace) {
                self.generation = self.generation.wrapping_add(1);
                self.waiting = Some(workspace.to_owned());
            }
            let closed = self.is_open(now);
            if closed {
                self.close();
            }
            return Choice::Waits { closed };
        }
        let refusal = if now.backend_down {
            "Backend unavailable. Workspace activation remains locked."
        } else if now.active().is_none() {
            "Log in before activating a workspace."
        } else {
            return Choice::Ready;
        };
        self.error = Some(refusal.to_owned());
        Choice::Refused
    }

    /// After [`Choice::Ready`]. `operation` is a new number for this opening.
    pub fn start(&mut self, operation: Uuid, account: Arc<AuthenticatedContext>, workspace: &str) -> Ask {
        self.close();
        self.waiting = Some(workspace.to_owned());
        self.error = None;
        let request = Request {
            operation,
            account,
            workspace: workspace.to_owned(),
            asking: true,
            opening_answered: false,
            backend_lost: false,
        };
        let ask = self.ask(&request, true, Duration::ZERO);
        self.request = Some(request);
        ask
    }

    pub fn backend_lost(&mut self) {
        self.close();
        if let Some(request) = &mut self.request {
            request.backend_lost = true;
        }
    }

    /// The backend runs again, without an open workspace, and knows nothing of the earlier request. The host chooses
    /// these in this order and then calls [`Self::mark_backend_lost`]: first the workspace on the screen, because its text
    /// that is not stored yet can only be stored there.
    pub fn backend_restarted(&mut self, shown: &str) -> Vec<String> {
        let chosen = self.waiting.take();
        let asked = self.request.take().map(|request| request.workspace);
        let open = self.was_open.then(|| shown.to_owned());
        open.into_iter().chain(asked).chain(chosen).collect()
    }

    pub fn mark_backend_lost(&mut self) {
        if let Some(request) = &mut self.request {
            request.backend_lost = true;
        }
    }

    /// Call it when an answer came in, and whenever [`Conditions`] may have changed. It never needs a wake by time.
    pub fn update(&mut self, now: Conditions<'_>, answers: Vec<Answer>) -> Vec<Effect> {
        let Some(mut request) = self.request.take() else { return Vec::new() };
        let mut usable = None;
        for answer in answers.into_iter().filter(|answer| answer.operation == request.operation) {
            request.asking = false;
            request.opening_answered |= answer.opening_answered;
            usable = Some(answer);
        }
        if self.open || request.asking {
            self.request = Some(request);
            return Vec::new();
        }
        let usable = usable.filter(|answer| answer.generation == self.generation && now.holds(&request.account));
        match usable.map(|answer| answer.seen) {
            None => {}
            Some(Ok(Seen::Ready)) => return self.ready(now, request),
            Some(Ok(Seen::NotReady)) if request.backend_lost => {
                let first = if self.was_open { now.shown.to_owned() } else { request.workspace };
                let chosen = self.waiting.take().filter(|chosen| *chosen != first);
                return vec![Effect::Choose(std::iter::once(first).chain(chosen).collect())];
            }
            Some(Ok(Seen::NotReady)) => self.error = Some(NOT_READY.to_owned()),
            Some(Ok(Seen::Unresolved)) => self.error = Some(UNRESOLVED.to_owned()),
            Some(Err(unseen)) => {
                self.error = Some(unseen.why);
                if unseen.unknown && request.opening_answered {
                    // Nothing is unclear any more: the request must not hold up every later choice.
                    let chosen = self.waiting.take().filter(|chosen| *chosen != request.workspace);
                    return chosen.map(|chosen| Effect::Choose(vec![chosen])).into_iter().collect();
                }
            }
        }
        self.ask_again(now, request)
    }

    fn ready(&mut self, now: Conditions<'_>, mut request: Request) -> Vec<Effect> {
        match self.waiting.take() {
            Some(chosen) if chosen != request.workspace => return vec![Effect::Choose(vec![chosen])],
            None if now.shown != request.workspace => return self.ask_again(now, request),
            _ => {}
        }
        self.open = true;
        self.was_open = true;
        self.error = None;
        let send_again = std::mem::take(&mut request.backend_lost);
        let binding = Binding {
            account: request.account.clone(),
            workspace: request.workspace.clone(),
            operation: request.operation,
            generation: self.generation,
        };
        self.request = Some(request);
        vec![Effect::Opened { binding, send_again }]
    }

    fn ask_again(&mut self, now: Conditions<'_>, mut request: Request) -> Vec<Effect> {
        let mut effects = Vec::new();
        if now.holds(&request.account) {
            request.asking = true;
            let after = if self.error.is_some() { ASK_AGAIN } else { Duration::ZERO };
            effects.push(Effect::Ask(self.ask(&request, false, after)));
        }
        self.request = Some(request);
        effects
    }

    fn ask(&self, request: &Request, open: bool, after: Duration) -> Ask {
        Ask {
            operation: request.operation,
            generation: self.generation,
            account: request.account.clone(),
            workspace: request.workspace.clone(),
            open,
            after,
        }
    }
}
