//! The one motion of the card: its height goes to where it has to be, fast at first and calm at the end.

use std::time::{Duration, Instant};

const TIME: Duration = Duration::from_millis(200);

#[derive(Default)]
pub(crate) struct Reveal {
    from: f32,
    to: f32,
    since: Option<Instant>,
}

impl Reveal {
    pub fn height(&self) -> f32 {
        let Some(since) = self.since else { return self.to };
        let left = 1.0 - (since.elapsed().as_secs_f32() / TIME.as_secs_f32()).min(1.0);
        self.to + (self.from - self.to) * left * left * left
    }

    /// Where it goes.
    pub fn end(&self) -> f32 {
        self.to
    }

    /// `still`: the person wants less motion, so it is there at once.
    pub fn aim(&mut self, to: f32, still: bool) {
        if to != self.to {
            (self.from, self.to, self.since) = (self.height(), to, Some(Instant::now()));
        }
        if still || self.since.is_some_and(|since| since.elapsed() >= TIME) {
            self.since = None;
        }
    }

    pub fn is_moving(&self) -> bool {
        self.since.is_some()
    }

    /// How much of it is open, from 0 to 1, of the higher one of both ends.
    pub fn part(&self) -> f32 {
        let most = self.from.max(self.to);
        if self.is_moving() && most > 0.0 && self.from.min(self.to) <= 0.0 { self.height() / most } else { 1.0 }
    }
}
