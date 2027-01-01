//! What did not go through, when it is tried again by itself, and what the person is told.

use std::time::{Duration, Instant};

/// Tries in a row that must fail before the person is told: a single time-out is not worth a line.
const FAILURES_BEFORE_NOTICE: u32 = 3;
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(1);
const LONGEST_RETRY_DELAY: Duration = Duration::from_secs(15);

/// The operation that failed last, so that a retry repeats exactly that one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    Load,
    Save,
    Preference,
}

#[derive(Clone, Debug, Default)]
pub struct Problem {
    pub(crate) message: Option<String>,
    pub(crate) operation: Option<Operation>,
    /// Tries in a row that did not reach the backend. Zero for a failure that another try cannot help.
    failures: u32,
    pub(crate) retry_at: Option<Instant>,
    dismissed: bool,
}

impl Problem {
    /// What a retry of the person repeats.
    pub fn operation(&self) -> Option<Operation> {
        self.operation
    }

    /// Whether this is tried again by itself.
    pub fn is_retried(&self) -> bool {
        self.failures > 0
    }

    /// The line for the person, if there is one. A failure that is not tried again says what is wrong at once; one that
    /// is tried again stays quiet at first and never shows addresses or library texts.
    pub fn line(&self) -> Option<String> {
        let message = self.message.as_deref().filter(|_| !self.dismissed)?;
        if self.failures == 0 {
            return Some(message.to_owned());
        }
        if self.failures < FAILURES_BEFORE_NOTICE {
            return None;
        }
        Some(match self.operation {
            Some(Operation::Load) => "Your saved settings could not be loaded. Handshake tries again.".to_owned(),
            _ => "A settings change could not be saved. Handshake tries again.".to_owned(),
        })
    }

    pub(crate) fn dismiss(&mut self) {
        self.dismissed = true;
    }

    /// A try did not go through: the next one waits twice as long, up to a limit.
    pub(crate) fn failed(&mut self, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        let wait = FIRST_RETRY_DELAY * (1_u32 << (self.failures - 1).min(4));
        self.retry_at = Some(now + wait.min(LONGEST_RETRY_DELAY));
    }

    /// Something went through, or what failed cannot be helped by another try.
    pub(crate) fn stop_retrying(&mut self) {
        self.failures = 0;
        self.retry_at = None;
        self.dismissed = false;
    }
}
