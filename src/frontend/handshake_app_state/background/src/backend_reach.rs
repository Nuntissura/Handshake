//! Whether the person's backend answers. One question is on its way at a time; the next one goes out a while after the
//! answer. The host carries the question out and hands the answer to [`BackendReach::update`].

use std::time::{Duration, Instant};

/// The time between an answer and the next question.
pub const ASK_AGAIN: Duration = Duration::from_secs(2);

/// What a backend that answers says about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthInfo {
    pub status: String,
    pub database: String,
    pub migration: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Health {
    /// No answer yet since the start.
    Unknown,
    Answers(HealthInfo),
    Failed(String),
}

/// The moment the backend goes away or comes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    Lost,
    Back,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeReason {
    AskAgain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wake {
    pub after: Duration,
    pub reason: WakeReason,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Update {
    /// Ask the backend now.
    pub ask: bool,
    /// The backend answered just now that it runs.
    pub answered: bool,
    pub edge: Option<Edge>,
    /// Nothing else has to call again: an answer wakes the host by itself.
    pub wake: Option<Wake>,
}

#[derive(Debug)]
pub struct BackendReach {
    health: Health,
    down: bool,
    asking: bool,
    /// `None`: at once.
    ask_at: Option<Instant>,
}

impl Default for BackendReach {
    fn default() -> Self {
        Self { health: Health::Unknown, down: false, asking: false, ask_at: None }
    }
}

impl BackendReach {
    /// `can_ask` is false while the host has no way to send a question; then nothing is asked and nothing wakes.
    pub fn update(&mut self, now: Instant, can_ask: bool, answer: Option<Result<HealthInfo, String>>) -> Update {
        let mut update = Update::default();
        if let Some(answer) = answer.filter(|_| self.asking) {
            self.asking = false;
            self.ask_at = Some(now + ASK_AGAIN);
            update.answered = answer.is_ok();
            update.edge = match (self.down, answer.is_ok()) {
                (true, true) => Some(Edge::Back),
                (false, false) => Some(Edge::Lost),
                _ => None,
            };
            self.down = answer.is_err();
            self.health = answer.map_or_else(Health::Failed, Health::Answers);
        }
        if self.asking || !can_ask {
            return update;
        }
        match self.ask_at.map(|at| at.saturating_duration_since(now)).filter(|left| !left.is_zero()) {
            Some(after) => update.wake = Some(Wake { after, reason: WakeReason::AskAgain }),
            None => {
                self.asking = true;
                update.ask = true;
            }
        }
        update
    }

    /// The person asks for an answer now. A question that is on its way already is enough.
    pub fn ask_now(&mut self) {
        self.health = Health::Unknown;
        self.ask_at = None;
    }

    pub fn is_down(&self) -> bool {
        self.down
    }

    pub fn health(&self) -> &Health {
        &self.health
    }

    pub fn answers(&self) -> bool {
        matches!(self.health, Health::Answers(_))
    }

    /// The text of the status line.
    pub fn line(&self) -> String {
        if self.down {
            return "Backend: Disconnected (degraded — UI responsive)".to_owned();
        }
        match &self.health {
            Health::Unknown => "Backend: Loading...".to_owned(),
            Health::Answers(info) => {
                let migration = info.migration.map(|version| format!(", migration {version}")).unwrap_or_default();
                format!("Backend: OK (db {}{migration})", info.database)
            }
            Health::Failed(error) => format!("Backend: error: {error}"),
        }
    }
}
