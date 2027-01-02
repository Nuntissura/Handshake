//! An entry for the flight recorder that is kept until the recorder has it. It keeps its id, so that it is there once.

use std::time::{Duration, Instant};

const AGAIN: Duration = Duration::from_secs(1);

pub trait Receipt: Clone {
    fn id(&self) -> &str;
    fn workspace(&self) -> &str;
}

/// The entry about something that was sent to Stage. Nothing else is sent while it is not recorded.
#[derive(Debug, Clone)]
pub struct Record<R> {
    waiting: Option<R>,
    /// `None` while the recorder is being asked.
    next: Option<Instant>,
}

impl<R> Default for Record<R> {
    fn default() -> Self {
        Self { waiting: None, next: None }
    }
}

impl<R: Receipt> Record<R> {
    pub fn keep(&mut self, receipt: R, now: Instant) {
        if self.waiting.is_none() {
            (self.waiting, self.next) = (Some(receipt), Some(now));
        }
    }

    pub fn waiting(&self) -> Option<&R> {
        self.waiting.as_ref()
    }

    /// The answer about the entry with this id.
    pub fn answered(&mut self, id: &str, recorded: bool, now: Instant) {
        if self.waiting.as_ref().is_none_or(|receipt| receipt.id() != id) {
            return;
        }
        match recorded {
            true => self.waiting = None,
            false => self.next = Some(now + AGAIN),
        }
    }

    /// The entry to send now, and when to look again.
    pub fn update(&mut self, now: Instant) -> (Option<R>, Option<Instant>) {
        match self.next {
            Some(at) if self.waiting.is_some() && at <= now => {
                self.next = None;
                (self.waiting.clone(), None)
            }
            at => (None, at.filter(|_| self.waiting.is_some())),
        }
    }
}
