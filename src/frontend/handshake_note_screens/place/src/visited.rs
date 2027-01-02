/// A note that was open, and where the cursor was in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Visit {
    pub note: String,
    pub at: usize,
}

/// More are not kept.
const MOST: usize = 200;

/// The notes that were open one after another, to go back and forward through them.
#[derive(Clone, Debug, Default)]
pub struct Visited {
    all: Vec<Visit>,
    now: usize,
    /// Where the last step went from, until that note is open.
    from: Option<usize>,
}

impl Visited {
    /// This note is open with its cursor here. Call it often; not while a note is still opening.
    pub fn is_at(&mut self, note: &str, at: usize) {
        let from = self.from.take();
        if let Some(visit) = self.all.get_mut(self.now).filter(|visit| visit.note == note) {
            visit.at = at;
            return;
        }
        if let Some(from) = from.filter(|from| self.all.get(*from).is_some_and(|visit| visit.note == note)) {
            // The note of the step is not there any more.
            self.all.remove(self.now);
            self.now = if from > self.now { from - 1 } else { from };
            // The notes on both sides of it can be the same.
            self.all.dedup_by(|next, before| next.note == before.note);
            self.now = self.now.min(self.all.len() - 1);
            if self.all[self.now].note != note {
                self.now = self.all.iter().rposition(|visit| visit.note == note).unwrap_or(self.now);
            }
            return;
        }
        self.all.truncate(self.now + 1);
        self.all.push(Visit { note: note.to_owned(), at });
        if self.all.len() > MOST {
            self.all.remove(0);
        }
        self.now = self.all.len() - 1;
    }

    /// One step back or forward. None: there is nothing in that direction.
    pub fn step(&mut self, back: bool) -> Option<Visit> {
        let to = if back { self.now.checked_sub(1)? } else { self.now + 1 };
        let visit = self.all.get(to)?.clone();
        // With several steps before the note is open, it is still the first one that they went from.
        self.from = self.from.or(Some(self.now));
        self.now = to;
        Some(visit)
    }
}
