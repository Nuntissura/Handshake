use std::ops::Range;

use handshake_code_editor_highlight::Edit;

use crate::{Place, Thread};

/// The store keeps at most this much of the text of the lines.
const LONGEST_QUOTE: usize = 8 * 1024;

/// A thread and where it stands in the text of now.
#[derive(Clone, Debug)]
pub struct Located {
    pub thread: Thread,
    /// The bytes of its lines, without the end of the last one.
    pub range: Range<usize>,
    /// Its lines are not in the text any more. It stands near to where they were.
    pub is_lost: bool,
}

/// The threads on one open text.
#[derive(Clone, Debug, Default)]
pub struct TextRemarks {
    threads: Vec<Located>,
}

/// The bytes of every line, without its end. There is always one.
fn lines(text: &str) -> Vec<Range<usize>> {
    let mut at = 0;
    let line = |line: &str| {
        let start = at;
        at += line.len() + 1;
        start..start + line.strip_suffix('\r').unwrap_or(line).len()
    };
    text.split('\n').map(line).collect()
}

/// The text of these lines as it is stored: with plain ends of lines, and cut off when it is long.
fn quote(text: &str, lines: &[Range<usize>]) -> String {
    let mut quote = String::new();
    for (number, line) in lines.iter().enumerate() {
        if number > 0 {
            quote.push('\n');
        }
        quote.push_str(&text[line.clone()]);
        if quote.len() > LONGEST_QUOTE {
            let end = (0..=LONGEST_QUOTE).rev().find(|at| quote.is_char_boundary(*at)).unwrap_or(0);
            quote.truncate(end);
            break;
        }
    }
    quote
}

/// The first of the lines that are this place now: the same ones, or else the nearest with the same text.
fn find(text: &str, lines: &[Range<usize>], place: &Place) -> Option<usize> {
    let count = place.last.saturating_sub(place.first) + 1;
    let starts = (lines.len() + 1).checked_sub(count)?;
    let is_here = |first: usize| {
        let head = &text[lines[first].clone()];
        // Most lines are another one already at their begin.
        (place.quote.starts_with(head) || head.starts_with(&place.quote))
            && quote(text, &lines[first..first + count]) == place.quote
    };
    (0..starts).filter(|first| is_here(*first)).min_by_key(|first| first.abs_diff(place.first))
}

fn locate(thread: Thread, text: &str, lines: &[Range<usize>]) -> Located {
    let found = find(text, lines, &thread.place);
    let first = found.unwrap_or(thread.place.first).min(lines.len() - 1);
    let last = if found.is_some() { first + thread.place.last - thread.place.first } else { first };
    Located { range: lines[first].start..lines[last].end, is_lost: found.is_none(), thread }
}

impl TextRemarks {
    /// Takes in what the store has. `text` is the text of now. A thread that was here already keeps its place, because
    /// it followed the changes; one whose lines were lost is looked for again.
    pub fn set(&mut self, threads: Vec<Thread>, text: &str) {
        let known = std::mem::take(&mut self.threads);
        let lines = lines(text);
        let place = |mut thread: Thread| {
            thread.place.last = thread.place.last.max(thread.place.first);
            match known.iter().find(|known| known.thread.id == thread.id && !known.is_lost) {
                Some(known) => Located { thread, ..known.clone() },
                None => locate(thread, text, &lines),
            }
        };
        self.threads = threads.into_iter().map(place).collect();
        self.threads.sort_by_key(|located| (located.range.start, located.thread.remarks.first().map(|first| first.at)));
    }

    /// From the top of the text to its end.
    pub fn threads(&self) -> &[Located] {
        &self.threads
    }

    pub fn thread(&self, id: &str) -> Option<&Located> {
        self.threads.iter().find(|located| located.thread.id == id)
    }

    /// The text was changed so.
    pub fn follow(&mut self, edits: &[Edit]) {
        for located in &mut self.threads {
            let had_text = !located.range.is_empty();
            for edit in edits {
                located.range = edit.moved(&located.range);
            }
            located.is_lost |= had_text && located.range.is_empty();
        }
    }

    /// The text is another one: every thread is looked for again.
    pub fn replaced(&mut self, text: &str) {
        let threads = std::mem::take(&mut self.threads).into_iter().map(|located| located.thread).collect();
        self.set(threads, text);
    }

    /// The place of these bytes of `text`, for a new thread.
    pub fn place(text: &str, range: Range<usize>) -> Place {
        let lines = lines(text);
        let line = |at: usize| lines.partition_point(|line| line.start <= at).saturating_sub(1);
        let first = line(range.start);
        // A selection that ends at the begin of a line does not take that line in.
        let last = line(if range.end > range.start { range.end - 1 } else { range.end }).max(first);
        Place { first, last, quote: quote(text, &lines[first..=last]) }
    }

    /// After `text`, the text of now, was saved: the threads that stand elsewhere than the store knows, for
    /// [`Ask::Place`](crate::Ask).
    pub fn saved(&mut self, text: &str) -> Vec<(String, Place)> {
        let threads: Vec<_> = self.threads.iter().map(|located| located.thread.clone()).collect();
        // What came back with undo is found again.
        self.set(threads, text);
        let mut changed = Vec::new();
        for located in self.threads.iter_mut().filter(|located| !located.is_lost) {
            let place = Self::place(text, located.range.clone());
            if place != located.thread.place {
                located.thread.place = place.clone();
                changed.push((located.thread.id.clone(), place));
            }
        }
        changed
    }
}
