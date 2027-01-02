//! Going through the stops of an inserted snippet while the document changes.

use std::ops::Range;

use crate::expand::{Inserted, Stop};

/// An inserted snippet whose stops are being filled in. All ranges are bytes in the document.
#[derive(Debug, Clone)]
pub struct Session {
    whole: Range<usize>,
    stops: Vec<Stop>,
    current: usize,
}

/// How one place lies to the place that is typed in.
enum Side {
    Before,
    After,
    Around,
    Inside,
}

impl Session {
    /// `at` is where the text was inserted. `None` when there is nothing to fill in; the cursor then goes to
    /// the only place of the only stop.
    pub fn start(inserted: &Inserted, at: usize) -> Option<Self> {
        if inserted.stops.len() < 2 {
            return None;
        }
        let mut stops = inserted.stops.clone();
        for place in stops.iter_mut().flat_map(|stop| &mut stop.places) {
            place.range = place.range.start + at..place.range.end + at;
        }
        Some(Self { whole: at..at + inserted.text.len(), stops, current: 0 })
    }

    /// The stop to fill in. Each of its places is selected.
    pub fn current(&self) -> &Stop {
        &self.stops[self.current]
    }

    /// The last stop ends the snippet.
    pub fn at_end(&self) -> bool {
        self.current + 1 == self.stops.len()
    }

    /// What the transforms make of the places of this stop, from the last place to the first. Apply them, with
    /// [`edited`](Self::edited) for each, before going to another stop.
    pub fn transforms(&self, text_of: impl Fn(Range<usize>) -> String) -> Vec<(Range<usize>, String)> {
        let mut edits: Vec<_> = self
            .current()
            .places
            .iter()
            .filter_map(|place| {
                let old = text_of(place.range.clone());
                let new = place.transform.as_ref()?.apply(&old);
                (new != old).then(|| (place.range.clone(), new))
            })
            .collect();
        edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
        edits
    }

    /// The whole snippet.
    pub fn range(&self) -> Range<usize> {
        self.whole.clone()
    }

    /// The document changed before the snippet: `range` became `length` bytes.
    pub fn shifted(&mut self, range: Range<usize>, length: usize) {
        let move_range = |own: &mut Range<usize>| {
            *own = own.start - range.len() + length..own.end - range.len() + length;
        };
        move_range(&mut self.whole);
        self.stops.iter_mut().flat_map(|stop| &mut stop.places).for_each(|place| move_range(&mut place.range));
    }

    /// Goes to the next stop, or to the one before. False when there is none.
    pub fn go(&mut self, forward: bool) -> bool {
        let to = if forward { self.current.checked_add(1) } else { self.current.checked_sub(1) };
        let Some(to) = to.filter(|to| *to < self.stops.len()) else { return false };
        self.current = to;
        true
    }

    /// The document changed: `range` became `length` bytes. With several cursors this is called for each
    /// change, in the order in which they are applied. False when it was outside the snippet, which ends it.
    pub fn edited(&mut self, range: Range<usize>, length: usize) -> bool {
        if range.start < self.whole.start || range.end > self.whole.end {
            return false;
        }
        let moved = |at: usize| at - range.len() + length;
        self.whole.end = moved(self.whole.end);
        let own = self.stops[self.current]
            .places
            .iter()
            .find(|place| place.range.start <= range.start && range.end <= place.range.end)
            .map(|place| place.order);
        for place in self.stops.iter_mut().flat_map(|stop| &mut stop.places) {
            let (first, last) = place.order;
            // Places can touch or be empty, so the order of writing decides, not only the numbers.
            let side = match own {
                Some((own_first, own_last)) if first <= own_first && own_last <= last => Side::Around,
                Some((own_first, _)) if last < own_first => Side::Before,
                Some((_, own_last)) if own_last < first => Side::After,
                Some(_) => Side::Inside,
                None if place.range.end <= range.start => Side::Before,
                None if range.end <= place.range.start => Side::After,
                None if place.range.start <= range.start && range.end <= place.range.end => Side::Around,
                None => Side::Inside,
            };
            place.range = match side {
                Side::Before => place.range.clone(),
                Side::After => moved(place.range.start)..moved(place.range.end),
                Side::Around => place.range.start..moved(place.range.end),
                Side::Inside if place.range.end <= range.start => place.range.clone(),
                Side::Inside if range.end <= place.range.start => moved(place.range.start)..moved(place.range.end),
                Side::Inside if place.range.start <= range.start && range.end <= place.range.end => {
                    place.range.start..moved(place.range.end)
                }
                // Its text was replaced together with what is around it.
                Side::Inside => {
                    let end = range.start + length;
                    end..end
                }
            };
        }
        true
    }
}
