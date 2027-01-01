//! The steps of signing in and out. A host shows the fields and buttons, calls [`SignIn::update`] once per round,
//! has the [`Job`] it gets from [`SignIn::begin`] carried out in the background and wakes itself when that is done.

use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use zeroize::{Zeroize, Zeroizing};

use crate::context::AuthenticatedContext;
use crate::lifetime::{ChangeError, Confirmed, SignInLifetime, SignInSettings, SignInStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    CheckSetup,
    CreateFirstAccount,
    LogIn,
    LogOut,
    CheckSession,
    CreateWorkspace,
}

impl Action {
    /// A press before sign-in, which can wait for a backend that is still starting.
    fn can_wait(self) -> bool {
        matches!(self, Self::CheckSetup | Self::CreateFirstAccount | Self::LogIn)
    }
}

/// What the backend is asked. Whoever makes the call answers with [`Job::answer`].
pub enum Request {
    SetupRequired { channel: String },
    CreateFirstAccount { channel: String, account_name: String, password: Zeroizing<String> },
    LogIn { channel: String, account_name: String, password: Zeroizing<String> },
    LogOut { context: Arc<AuthenticatedContext> },
    CurrentSession { context: Arc<AuthenticatedContext> },
    CreateWorkspace { context: Arc<AuthenticatedContext>, name: String },
    ChangeLifetime { context: Arc<AuthenticatedContext>, choice: SignInLifetime },
}

pub enum Answer {
    SetupRequired(bool),
    AccountCreated,
    LoggedIn(AuthenticatedContext),
    LoggedOut,
    SessionHolds(bool),
    WorkspaceCreated,
    Lifetime(Arc<AuthenticatedContext>, Result<Confirmed, ChangeError>),
}

/// One request to the backend. A job that is dropped without an answer shows as interrupted.
pub struct Job {
    pub backend: String,
    request: Option<Request>,
    answer: Sender<Result<Answer, String>>,
}

impl Job {
    /// The request, once.
    pub fn take_request(&mut self) -> Option<Request> {
        self.request.take()
    }

    pub fn answer(self, answer: Result<Answer, String>) {
        let _ = self.answer.send(answer);
    }
}

#[derive(Default)]
pub struct SignIn {
    context: Option<Arc<AuthenticatedContext>>,
    pub account_name: String,
    pub password: String,
    pub workspace_name: String,
    /// The host says that it has shown nothing yet that a login could discard. Without that word the login asks.
    pub nothing_to_discard: bool,
    /// The host says that the backend does not answer yet.
    pub backend_unanswered: bool,
    /// The host must forget everything of the earlier account.
    reset_requested: bool,
    confirm_discard: bool,
    /// "Log out" was pressed. The session still holds, so what waits can be stored.
    sign_out_asked: bool,
    workspace_created: bool,
    first_workspace_requested: bool,
    setup_required: Option<bool>,
    /// Whether an account exists is asked once without a press: `Some(true)` while that question waits to be sent.
    setup_question: Option<bool>,
    account_created: bool,
    /// Pressed before the backend answered; sent once it does.
    held: Option<Action>,
    /// Someone was signed in since the window started.
    session_seen: bool,
    error: Option<String>,
    pending: Option<Receiver<Result<Answer, String>>>,
    changing_login: bool,
    /// The session that this sign-in made and so must end. One given from outside has its own owner.
    owned: Weak<AuthenticatedContext>,
    /// The session whose last change of the sign-in time failed.
    lifetime_failed: Weak<AuthenticatedContext>,
}

impl SignIn {
    pub fn context(&self) -> Option<&Arc<AuthenticatedContext>> {
        self.context.as_ref()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// What a held press will send must not change under it.
    pub fn is_held(&self) -> bool {
        self.held.is_some()
    }

    pub fn cancel_held(&mut self) {
        self.held = None;
    }

    pub fn asks_to_discard(&self) -> bool {
        self.confirm_discard
    }

    /// The backend said whether this installation still needs its first account.
    pub fn setup_required(&self) -> Option<bool> {
        self.setup_required
    }

    pub fn account_was_created(&self) -> bool {
        self.account_created
    }

    pub fn take_workspace_created(&mut self) -> bool {
        std::mem::take(&mut self.workspace_created)
    }

    pub fn take_sign_out_asked(&mut self) -> bool {
        std::mem::take(&mut self.sign_out_asked)
    }

    pub fn take_reset_requested(&mut self) -> bool {
        std::mem::take(&mut self.reset_requested)
    }

    /// Asks once, when the sign-in is open and the backend answers, whether an account exists.
    pub fn ask_setup_once(&mut self) {
        if self.context.is_none() && self.setup_question.is_none() {
            self.setup_question = Some(self.setup_required.is_none());
        }
    }

    pub fn can_create_first_workspace(&self) -> bool {
        self.pending.is_none() && !self.first_workspace_requested && !self.workspace_name.trim().is_empty()
    }

    pub fn request_first_workspace(&mut self) {
        self.first_workspace_requested = true;
    }

    /// The main button before sign-in. `None`: the person is asked first whether unsaved work may go.
    pub fn submit(&mut self) -> Option<Action> {
        if self.setup_required == Some(true) {
            Some(Action::CreateFirstAccount)
        } else if self.nothing_to_discard && !self.session_seen {
            Some(Action::LogIn)
        } else {
            self.confirm_discard = true;
            None
        }
    }

    pub fn ask_log_out(&mut self) {
        self.confirm_discard = true;
        self.sign_out_asked = true;
    }

    pub fn confirm_discard(&mut self) -> Action {
        self.confirm_discard = false;
        if self.context.is_some() { Action::LogOut } else { Action::LogIn }
    }

    pub fn cancel_discard(&mut self) {
        self.confirm_discard = false;
    }

    /// Takes in a finished request and ends a session that is over. Returns what the sign-in does without a press.
    pub fn update(&mut self, can_run: bool) -> Option<Action> {
        if let Some(receiver) = &self.pending {
            let result = match receiver.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err("Account operation interrupted. Retry.".into())),
            };
            if let Some(result) = result {
                self.pending = None;
                self.changing_login = false;
                self.finish(result);
            }
        }
        self.lock_ended_session();
        self.session_seen |= self.context.is_some();
        let first_workspace = std::mem::take(&mut self.first_workspace_requested);
        if self.pending.is_some() {
            return None;
        }
        match &self.context {
            Some(context) if context.take_rejected() => Some(Action::CheckSession),
            Some(_) => first_workspace.then_some(Action::CreateWorkspace),
            None if can_run && self.setup_question == Some(true) => {
                self.setup_question = Some(false);
                Some(Action::CheckSetup)
            }
            None => None,
        }
    }

    /// When the app must look again although nothing happened: at the moment the sign-in time is over.
    pub fn wake_after(&self) -> Option<Duration> {
        self.context.as_ref()?.clock.remaining()
    }

    fn finish(&mut self, result: Result<Answer, String>) {
        match result {
            Ok(Answer::SetupRequired(required)) => self.setup_required = Some(required),
            Ok(Answer::AccountCreated) => {
                self.setup_required = Some(false);
                self.account_created = true;
            }
            Ok(Answer::LoggedIn(context)) => {
                let context = Arc::new(context);
                if let Some(earlier) = self.context.take() {
                    earlier.invalidate();
                }
                self.owned = Arc::downgrade(&context);
                self.lifetime_failed = Weak::new();
                self.context = Some(context);
                self.reset_requested = true;
                self.confirm_discard = false;
                self.account_created = false;
            }
            Ok(Answer::LoggedOut) => self.context = None,
            Ok(Answer::SessionHolds(true)) => {}
            Ok(Answer::SessionHolds(false)) => {
                if let Some(context) = self.context.take() {
                    context.invalidate();
                }
                self.error = Some("Session rejected. Log in again.".into());
            }
            Ok(Answer::Lifetime(owner, result)) => self.finish_lifetime(&owner, result),
            Ok(Answer::WorkspaceCreated) => {
                self.workspace_created = true;
                self.workspace_name.clear();
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn lock_ended_session(&mut self) {
        if self.context.as_ref().is_some_and(|context| !context.is_active()) {
            self.context = None;
            self.workspace_created = false;
            self.first_workspace_requested = false;
            self.confirm_discard = false;
            self.reset_requested = false;
            self.forget_owned();
            self.error = Some("Your session has ended. Log in again.".into());
        }
    }

    fn forget_owned(&mut self) {
        self.owned = Weak::new();
        self.lifetime_failed = Weak::new();
        self.changing_login = false;
    }

    /// Chooses what is sent now. A press while the backend does not answer is held; what was typed stays in its
    /// fields until it is sent.
    pub fn settle(&mut self, action: Option<Action>, pressed: bool) -> Option<Action> {
        match action {
            Some(action) if pressed && self.backend_unanswered && action.can_wait() => {
                self.held = Some(action);
                None
            }
            None if !self.backend_unanswered && self.pending.is_none() => self.held.take(),
            action => action,
        }
    }

    pub fn refuse_without_runtime(&mut self) {
        self.error = Some("Backend runtime unavailable".into());
    }

    /// Starts an action. The password leaves its field here and nowhere else. `None`: nobody is signed in any more.
    pub fn begin(&mut self, action: Action, backend: &str, channel: String) -> Option<Job> {
        let request = match (action, self.context.clone()) {
            (Action::CheckSetup, _) => Request::SetupRequired { channel },
            (Action::CreateFirstAccount | Action::LogIn, _) => {
                let account_name = self.account_name.clone();
                let password = Zeroizing::new(std::mem::take(&mut self.password));
                if action == Action::LogIn {
                    Request::LogIn { channel, account_name, password }
                } else {
                    Request::CreateFirstAccount { channel, account_name, password }
                }
            }
            (Action::LogOut, Some(context)) => {
                self.context = None;
                context.invalidate();
                self.reset_requested = true;
                Request::LogOut { context }
            }
            (Action::CheckSession, Some(context)) => Request::CurrentSession { context },
            (Action::CreateWorkspace, Some(context)) => {
                Request::CreateWorkspace { context, name: self.workspace_name.clone() }
            }
            (Action::LogOut | Action::CheckSession | Action::CreateWorkspace, None) => {
                self.error = Some("No active account".into());
                return None;
            }
        };
        self.changing_login = matches!(action, Action::LogIn | Action::LogOut);
        Some(self.start(backend, request))
    }

    fn start(&mut self, backend: &str, request: Request) -> Job {
        let (answer, receiver) = channel();
        self.pending = Some(receiver);
        self.error = None;
        Job { backend: backend.to_owned(), request: Some(request), answer }
    }

    /// Asks the server for another sign-in time. `None`: not possible now.
    pub fn begin_lifetime(&mut self, choice: SignInLifetime, backend: &str) -> Option<Job> {
        let owner = self.context.clone()?;
        if self.pending.is_some() || !owner.is_active() || !owner.clock.allows(choice) {
            return None;
        }
        Some(self.start(backend, Request::ChangeLifetime { context: owner, choice }))
    }

    pub fn refuse_lifetime_without_runtime(&mut self) {
        if let Some(owner) = &self.context {
            self.lifetime_failed = Arc::downgrade(owner);
            self.refuse_without_runtime();
        }
    }

    fn finish_lifetime(&mut self, owner: &Arc<AuthenticatedContext>, result: Result<Confirmed, ChangeError>) {
        let Some(current) = self.context.clone() else { return };
        if !Arc::ptr_eq(&current, owner) || !current.is_active() {
            return;
        }
        let error = match result {
            Ok(confirmed) => {
                self.lifetime_failed = Weak::new();
                confirmed.apply(&current);
                if confirmed.ended {
                    current.invalidate();
                    self.lock_ended_session();
                    self.error = Some("Sign-in time saved. This session ended. Log in again.".into());
                }
                return;
            }
            Err(ChangeError::Refused) => "The account service refused the sign-in change.",
            Err(ChangeError::Unconfirmed(choice)) => {
                current.clock.shorten_to(choice);
                "Could not confirm the sign-in change."
            }
        };
        self.lifetime_failed = Arc::downgrade(&current);
        self.error = Some(error.into());
    }

    pub fn settings(&self) -> SignInSettings {
        let Some(context) = self.context.as_ref() else {
            return SignInSettings::default();
        };
        let settings = context.clock.settings();
        let status = if context.was_invalidated() || context.clock.expired() {
            SignInStatus::Expired
        } else if settings.lifetime.is_none() {
            SignInStatus::Unavailable
        } else if self.pending.is_some() {
            SignInStatus::Pending
        } else if self.lifetime_failed.ptr_eq(&Arc::downgrade(context)) {
            SignInStatus::Failed
        } else {
            SignInStatus::Ready
        };
        SignInSettings { status, ..settings }
    }

    /// The app closes. Returns the session to log out, also one whose login was still on its way. Waits for that
    /// login at most until `deadline`.
    pub fn close(&mut self, deadline: Instant) -> Option<Arc<AuthenticatedContext>> {
        let mut owned = self
            .owned
            .upgrade()
            .filter(|owner| self.context.as_ref().is_some_and(|current| Arc::ptr_eq(current, owner)));
        if owned.is_some() || self.changing_login {
            if let Some(pending) = self.pending.take() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if let Ok(Ok(Answer::LoggedIn(login))) = pending.recv_timeout(remaining) {
                    owned = Some(Arc::new(login));
                }
            }
        }
        self.forget_owned();
        self.password.zeroize();
        owned.inspect(|context| context.invalidate())
    }
}
