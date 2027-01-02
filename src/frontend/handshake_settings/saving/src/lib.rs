//! Keeps the settings with the signed-in account.
//!
//! The host calls [`Saving::update`] with the answers that came in, sends the requests it gets back and calls again at
//! [`Update::wake`]. Changes go through [`Saving::change`]. When another device saved in between, its state is loaded
//! and the changes of this one are made again on top of it.

use std::time::{Duration, Instant};

use handshake_settings_values::{Account, Change, Settings};
use serde_json::Value;

/// Typing in a field gives one save, not one for each letter.
const QUIET: Duration = Duration::from_millis(500);
const FIRST_RETRY: Duration = Duration::from_secs(2);
const LONGEST_RETRY: Duration = Duration::from_secs(60);

/// To send for the account that is signed in. `session` comes back in the answer.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    Load { session: u64 },
    Save { session: u64, document: Value, revision: u64 },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    Loaded { session: u64, result: Result<(Value, u64), Failure> },
    /// With the new revision.
    Saved { session: u64, result: Result<u64, Failure> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Another device saved in between.
    Changed,
    /// It may work later.
    Unavailable(String),
    /// It does not work by trying again.
    Refused(String),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Update {
    pub requests: Vec<Request>,
    pub wake: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    SignedOut,
    ToLoad,
    Loading,
    Ready,
    Sending,
    /// Nothing is sent until [`Saving::try_again`].
    Stopped,
}

#[derive(Clone, Debug)]
pub struct Saving {
    state: State,
    person: Option<String>,
    session: u64,
    /// As the backend has it. Until it is loaded nothing can be changed.
    kept: Option<(Account, u64)>,
    /// Made here and not yet kept by the backend.
    changes: Vec<Change>,
    /// How many of the changes went along in the last save, and the state that was sent.
    sent: Option<(usize, Account)>,
    due: Option<Instant>,
    retry: Duration,
    problem: Option<String>,
    lost: Vec<String>,
    /// A copy keeps the changes; so many of them went along.
    finishing: Option<usize>,
    /// Goes up with every copy.
    copies: u64,
}

impl Default for Saving {
    fn default() -> Self {
        Self {
            state: State::SignedOut,
            person: None,
            session: 0,
            kept: None,
            changes: Vec::new(),
            sent: None,
            due: None,
            retry: FIRST_RETRY,
            problem: None,
            lost: Vec::new(),
            finishing: None,
            copies: 0,
        }
    }
}

impl Saving {
    /// Call with the id of the account after every sign-in, and with `None` after signing out. Nothing of one person
    /// goes over to another: answers still on their way are dropped and the settings are empty until they are loaded.
    pub fn set_person(&mut self, person: Option<&str>, settings: &mut Settings) {
        if self.person.as_deref() == person {
            return;
        }
        let state = if person.is_some() { State::ToLoad } else { State::SignedOut };
        *self = Self { state, person: person.map(str::to_owned), session: self.session + 1, ..Self::default() };
        settings.set_account(Account::default());
    }

    /// The settings of the person are there and can be changed.
    pub fn is_loaded(&self) -> bool {
        self.kept.is_some()
    }

    pub fn has_unsaved(&self) -> bool {
        !self.changes.is_empty()
    }

    /// What the person has to know about loading or saving.
    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    /// Changes that could not be made again on the state of another device. Each is given once.
    pub fn take_lost(&mut self) -> Vec<String> {
        std::mem::take(&mut self.lost)
    }

    /// Checks the change, makes it and saves it a moment later.
    pub fn change(&mut self, change: Change, settings: &mut Settings, now: Instant) -> Result<(), String> {
        if self.kept.is_none() {
            let why = self.problem.as_deref().unwrap_or("Your settings are still being loaded.");
            return Err(why.to_owned());
        }
        settings.change(&change)?;
        self.changes.push(change);
        if self.state == State::Ready && self.problem.is_none() {
            self.due = Some(now + QUIET);
        }
        Ok(())
    }

    /// Without waiting, for when the app closes.
    pub fn save_now(&mut self, now: Instant) {
        if self.state == State::Ready && self.has_unsaved() {
            self.due = Some(now);
        }
    }

    /// After a problem, when the person asks for it.
    pub fn try_again(&mut self, now: Instant) {
        if self.problem.is_none() || matches!(self.state, State::SignedOut | State::Loading | State::Sending) {
            return;
        }
        self.state = if self.kept.is_some() { State::Ready } else { State::ToLoad };
        self.due = Some(now);
        self.retry = FIRST_RETRY;
    }

    /// A copy that keeps all changes on its own, for when the window does not call [`Saving::update`] any more. This one
    /// sends nothing until it gets the copy back by [`Saving::finished`]. `None` when everything is kept.
    pub fn finish(&mut self) -> Option<Self> {
        if !self.has_unsaved() {
            return None;
        }
        self.copies += 1;
        self.finishing = Some(self.changes.len());
        // The answer to a save on its way does not reach the copy, so it asks what the backend has.
        Some(Self { state: State::ToLoad, due: None, problem: None, lost: Vec::new(), finishing: None, ..self.clone() })
    }

    /// `account` is the state that the copy ended with.
    pub fn finished(&mut self, copy: Self, account: Account, settings: &mut Settings, now: Instant) {
        let Some(count) = self.finishing.filter(|_| copy.session == self.session && copy.copies == self.copies) else {
            return;
        };
        let later = self.changes.split_off(count);
        let lost = std::mem::replace(self, copy).lost;
        self.lost.splice(0..0, lost);
        if !later.is_empty() && self.problem.is_none() {
            self.due = Some(now + QUIET);
        }
        self.make_again(later, account, settings);
    }

    pub fn update(&mut self, now: Instant, answers: Vec<Answer>, settings: &mut Settings) -> Update {
        if self.finishing.is_some() {
            return Update::default();
        }
        for answer in answers {
            match (self.state, answer) {
                (State::Loading, Answer::Loaded { session, result }) if session == self.session => match result {
                    Ok((document, revision)) => self.loaded(&document, revision, settings, now),
                    Err(failure) => self.failed(failure, State::ToLoad, now),
                },
                (State::Sending, Answer::Saved { session, result }) if session == self.session => match result {
                    Ok(revision) => self.saved(revision, now),
                    Err(Failure::Changed) => (self.state, self.due) = (State::ToLoad, None),
                    Err(failure) => self.failed(failure, State::Ready, now),
                },
                _ => {}
            }
        }
        let mut update = Update::default();
        if let Some(due) = self.due.filter(|due| *due > now) {
            update.wake = Some(due);
            return update;
        }
        match (self.state, &self.kept) {
            (State::ToLoad, _) => {
                update.requests.push(Request::Load { session: self.session });
                self.state = State::Loading;
            }
            (State::Ready, Some((_, revision))) if self.has_unsaved() => {
                let account = settings.account().clone();
                update.requests.push(Request::Save { session: self.session, document: account.kept(), revision: *revision });
                self.sent = Some((self.changes.len(), account));
                self.state = State::Sending;
            }
            _ => {}
        }
        self.due = None;
        update
    }

    fn loaded(&mut self, document: &Value, revision: u64, settings: &mut Settings, now: Instant) {
        let kept = match Account::read(document) {
            Ok(kept) => kept,
            // Saving over it would destroy what another version of Handshake saved.
            Err(why) => {
                self.kept = None;
                return self.failed(Failure::Refused(why), State::Stopped, now);
            }
        };
        // The last save did arrive, only its answer did not.
        if let Some((count, _)) = self.sent.take().filter(|(_, account)| *account == kept) {
            self.changes.drain(..count);
        }
        let changes = std::mem::take(&mut self.changes);
        self.make_again(changes, kept.clone(), settings);
        self.kept = Some((kept, revision));
        self.is_well(now);
    }

    fn make_again(&mut self, changes: Vec<Change>, mut account: Account, settings: &mut Settings) {
        for change in changes {
            match account.apply(&change) {
                Ok(()) => self.changes.push(change),
                Err(why) => self.lost.push(why),
            }
        }
        settings.set_account(account);
    }

    fn saved(&mut self, revision: u64, now: Instant) {
        if let Some((count, account)) = self.sent.take() {
            self.changes.drain(..count);
            self.kept = Some((account, revision));
        }
        self.is_well(now);
    }

    fn is_well(&mut self, now: Instant) {
        self.state = State::Ready;
        self.problem = None;
        self.retry = FIRST_RETRY;
        self.due = self.has_unsaved().then_some(now + QUIET);
    }

    fn failed(&mut self, failure: Failure, again: State, now: Instant) {
        match failure {
            Failure::Refused(why) => {
                self.state = State::Stopped;
                self.due = None;
                self.problem = Some(why);
            }
            Failure::Unavailable(why) => {
                self.state = again;
                self.due = Some(now + self.retry);
                self.retry = (self.retry * 2).min(LONGEST_RETRY);
                self.problem = Some(why);
            }
            Failure::Changed => (self.state, self.due) = (again, Some(now + self.retry)),
        }
    }
}
