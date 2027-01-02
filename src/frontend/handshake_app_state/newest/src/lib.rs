//! An answer counts only while its question is the newest one of its place.
//!
//! A place is whatever one answer fills: a list, a page, a search. [`Newest::clear`] makes every answer that is still on
//! its way worthless, which is what a change of workspace needs.

use std::collections::HashMap;
use std::hash::Hash;

#[derive(Debug)]
pub struct Newest<P, T = ()> {
    /// Never starts again, so an old number never fits a later question.
    count: u64,
    waiting: HashMap<P, (u64, T)>,
}

impl<P, T> Default for Newest<P, T> {
    fn default() -> Self {
        Self { count: 0, waiting: HashMap::new() }
    }
}

impl<P: Eq + Hash + Clone, T> Newest<P, T> {
    /// Returns the number that has to come back with the answer.
    pub fn ask(&mut self, place: P, about: T) -> u64 {
        self.count += 1;
        self.waiting.insert(place, (self.count, about));
        self.count
    }

    /// The question of this answer, once. `None` when a newer one took its place.
    pub fn answered(&mut self, number: u64) -> Option<(P, T)> {
        let place = self.waiting.iter().find(|(_, (asked, _))| *asked == number)?.0.clone();
        self.waiting.remove(&place).map(|(_, about)| (place, about))
    }

    pub fn is_waiting(&self, place: &P) -> bool {
        self.waiting.contains_key(place)
    }

    pub fn cancel(&mut self, place: &P) -> Option<T> {
        self.waiting.remove(place).map(|(_, about)| about)
    }

    pub fn cancel_all(&mut self, which: impl Fn(&P) -> bool) {
        self.waiting.retain(|place, _| !which(place));
    }

    pub fn clear(&mut self) {
        self.waiting.clear();
    }
}
