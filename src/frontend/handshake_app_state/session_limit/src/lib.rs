//! How many model sessions may run at the same time. A lower limit only holds once enough sessions have ended, so the
//! page shows what the backend says and not what was asked.

use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limit {
    pub requested: usize,
    /// What holds now.
    pub max_concurrent: usize,
    pub fully_applied: bool,
    pub live_sessions: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Set(usize),
    /// Bring the backend in line with the settings of the workspace, or read when they say nothing.
    Follow,
    /// Another workspace or another sign-in.
    Forget,
}

/// `set` is the new limit; without it the limit is only read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ask {
    pub turn: u64,
    pub set: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub turn: u64,
    pub result: Result<Limit, String>,
}

#[derive(Debug, Clone, Copy)]
pub struct Inputs {
    pub now: Instant,
    /// Whether the settings are open.
    pub shown: bool,
    pub signed_in: bool,
    /// Whether the settings of the workspace are still being read or stored.
    pub settings_busy: bool,
    /// The limit in the settings of the workspace.
    pub wished: Option<usize>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Update {
    pub ask: Option<Ask>,
    pub changed: bool,
    /// When to read again, while a lower limit does not hold yet.
    pub wake: Option<Duration>,
}

#[derive(Debug, Default)]
pub struct SessionLimit {
    limit: Option<Limit>,
    error: Option<String>,
    turn: u64,
    waiting: bool,
    follow: bool,
    read_at: Option<Instant>,
}

impl SessionLimit {
    pub fn update(&mut self, acts: Vec<Act>, answers: Vec<Answer>, inputs: Inputs) -> Update {
        let mut update = Update { changed: !(acts.is_empty() && answers.is_empty()), ..Update::default() };
        for answer in answers.into_iter().filter(|answer| answer.turn == self.turn) {
            self.waiting = false;
            match answer.result {
                Ok(limit) => {
                    self.read_at = (!limit.fully_applied).then(|| inputs.now + POLL);
                    (self.limit, self.error) = (Some(limit), None);
                }
                Err(error) => self.error = Some(error),
            }
        }
        for act in acts {
            match act {
                Act::Set(limit) => update.ask = self.ask(Some(limit.max(1)), inputs.signed_in),
                Act::Follow => self.follow = true,
                Act::Forget => {
                    *self = Self { turn: self.turn + 1, ..Self::default() };
                    update.ask = None;
                }
            }
        }
        if !inputs.shown || self.waiting {
            return update;
        }
        if self.follow && !inputs.settings_busy {
            update.ask = self.ask(inputs.wished.map(|limit| limit.max(1)), inputs.signed_in);
        } else if let Some(at) = self.read_at {
            match at.checked_duration_since(inputs.now).filter(|left| !left.is_zero()) {
                Some(left) => update.wake = Some(left),
                None => update.ask = self.ask(None, inputs.signed_in),
            }
        }
        update
    }

    fn ask(&mut self, set: Option<usize>, signed_in: bool) -> Option<Ask> {
        (self.follow, self.read_at) = (false, None);
        self.turn += 1;
        self.waiting = signed_in;
        if !signed_in {
            (self.limit, self.error) = (None, Some("Account login required".to_owned()));
            return None;
        }
        self.error = None;
        Some(Ask { turn: self.turn, set })
    }

    pub fn limit(&self) -> Option<&Limit> {
        self.limit.as_ref()
    }

    pub fn is_waiting(&self) -> bool {
        self.waiting
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
}
