//! Finds text in the whole scrollback. A line that was wrapped counts as one.

use regex::RegexBuilder;

use crate::{Place, Screen};

/// More hits than this are not listed.
pub const MOST_HITS: usize = 20_000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Search {
    pub text: String,
    pub match_case: bool,
    pub whole_word: bool,
    pub regex: bool,
}

/// From the first cell of a hit to its last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hit {
    pub from: Place,
    pub to: Place,
}

impl Screen {
    /// All hits from top to bottom. The error says what is wrong with the expression.
    pub fn find(&self, search: &Search) -> Result<Vec<Hit>, String> {
        if search.text.is_empty() {
            return Ok(Vec::new());
        }
        let mut pattern = if search.regex { search.text.clone() } else { regex::escape(&search.text) };
        if search.whole_word {
            pattern = format!(r"\b(?:{pattern})\b");
        }
        let regex = RegexBuilder::new(&pattern)
            .case_insensitive(!search.match_case)
            .build()
            .map_err(|error| error.to_string())?;
        let mut hits = Vec::new();
        let mut line = self.first_line();
        while let Some(whole) = self.whole_line(line) {
            for hit in regex.find_iter(&whole.text).filter(|hit| !hit.is_empty()) {
                hits.push(Hit { from: whole.place(hit.start()), to: whole.place(hit.end() - 1) });
                if hits.len() == MOST_HITS {
                    return Ok(hits);
                }
            }
            line = whole.last + 1;
        }
        Ok(hits)
    }
}

/// The hit after `place`, or before it when going back. Past the end it starts again at the other side.
pub fn step(hits: &[Hit], place: Place, back: bool) -> Option<usize> {
    let last = hits.len().checked_sub(1)?;
    Some(if back {
        hits.partition_point(|hit| hit.from < place).checked_sub(1).unwrap_or(last)
    } else {
        Some(hits.partition_point(|hit| hit.from <= place)).filter(|index| *index <= last).unwrap_or(0)
    })
}
