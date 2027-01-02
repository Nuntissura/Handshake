//! What is different between two texts.

use std::collections::HashMap;
use std::ops::Range;
use std::time::{Duration, Instant};

use similar::{capture_diff_slices_deadline, Algorithm, DiffTag};

/// Two very different texts are compared more roughly after this time.
const LONGEST: Duration = Duration::from_secs(5);
/// In longer changes, in bytes, only the lines are marked.
const MOST_TO_MARK: usize = 20_000;
/// Fewer lines or letters are often the same by chance, so that they do not count as moved.
const MOVED_LINES: usize = 3;
const MOVED_LETTERS: usize = 20;
/// The lines that stay in sight around a change.
const AROUND: usize = 3;
/// Fewer unchanged lines than these are not worth hiding.
const WORTH_HIDING: usize = 4;

/// Lines that differ: `old` became `new`. One of them can be empty. Counted from 0.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Change {
    pub old: Range<usize>,
    pub new: Range<usize>,
    /// The words that differ, in bytes of each text. Empty when a whole side is.
    pub old_words: Vec<Range<usize>>,
    pub new_words: Vec<Range<usize>>,
}

/// Lines that stand at another place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Moved {
    pub old: Range<usize>,
    pub new: Range<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    /// In order.
    pub changes: Vec<Change>,
    pub moved: Vec<Moved>,
    /// How many lines each text has.
    pub old_lines: usize,
    pub new_lines: usize,
}

struct Line<'a> {
    start: usize,
    /// Without the line end.
    text: &'a str,
}

/// As an editor counts them: after a line end there is one more line, which can be empty.
fn lines(text: &str) -> Vec<Line<'_>> {
    let mut start = 0;
    let line = |line: &'_ str| {
        let at = start;
        start += line.len() + 1;
        (at, line.len())
    };
    let places: Vec<_> = text.split('\n').map(line).collect();
    places.into_iter().map(|(start, len)| Line { start, text: text[start..start + len].trim_end_matches('\r') }).collect()
}

impl Changes {
    /// `blanks`: whether blanks at the start and end of a line count. How lines end never does.
    pub fn between(old: &str, new: &str, blanks: bool) -> Self {
        let (old_lines, new_lines) = (lines(old), lines(new));
        let key = |line: &Line<'_>| if blanks { line.text.to_owned() } else { line.text.trim().to_owned() };
        let old_keys: Vec<String> = old_lines.iter().map(key).collect();
        let new_keys: Vec<String> = new_lines.iter().map(key).collect();
        let deadline = Some(Instant::now() + LONGEST);
        let mut changes: Vec<Change> = Vec::new();
        for part in capture_diff_slices_deadline(Algorithm::Myers, &old_keys, &new_keys, deadline) {
            if part.tag() == DiffTag::Equal {
                continue;
            }
            match changes.last_mut() {
                Some(last) if last.old.end == part.old_range().start && last.new.end == part.new_range().start => {
                    last.old.end = part.old_range().end;
                    last.new.end = part.new_range().end;
                }
                _ => changes.push(Change { old: part.old_range(), new: part.new_range(), ..Change::default() }),
            }
        }
        for change in &mut changes {
            if let (Some(old_bytes), Some(new_bytes)) = (bytes(&old_lines, &change.old), bytes(&new_lines, &change.new)) {
                (change.old_words, change.new_words) = words_that_differ(old, old_bytes, new, new_bytes);
            }
        }
        let moved = moved(&changes, &old_keys, &new_keys);
        Self { changes, moved, old_lines: old_lines.len(), new_lines: new_lines.len() }
    }

    /// Lines that can be hidden, with the lines around the changes left out: as they are in the old and the new text,
    /// both of the same length. None when nothing differs.
    pub fn unchanged(&self) -> Vec<(Range<usize>, Range<usize>)> {
        let mut found = Vec::new();
        let (mut old, mut new) = (0, 0);
        let ends = self.changes.iter().map(|change| (change.old.clone(), change.new.clone()));
        for (next_old, next_new) in ends.chain([(self.old_lines..self.old_lines, self.new_lines..self.new_lines)]) {
            let (first, last) = (new == 0 && old == 0, next_new.start == self.new_lines && next_old.start == self.old_lines);
            let from = if first { 0 } else { AROUND };
            let to = (next_new.start - new).saturating_sub(if last { 0 } else { AROUND });
            if !self.changes.is_empty() && to >= from + WORTH_HIDING {
                found.push((old + from..old + to, new + from..new + to));
            }
            (old, new) = (next_old.end, next_new.end);
        }
        found
    }

    /// Lines that were added, and lines that were taken away.
    pub fn counts(&self) -> (usize, usize) {
        let count = |counts: (usize, usize), change: &Change| (counts.0 + change.new.len(), counts.1 + change.old.len());
        self.changes.iter().fold((0, 0), count)
    }
}

/// The bytes of these lines; `None` when there are none.
fn bytes(lines: &[Line<'_>], range: &Range<usize>) -> Option<Range<usize>> {
    let last = lines.get(range.clone())?.last()?;
    Some(lines[range.start].start..last.start + last.text.len())
}

/// A word, or one other character.
fn words(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(first) = rest.chars().next() {
        let in_word = |letter: char| letter.is_alphanumeric() || letter == '_';
        let end = if in_word(first) { rest.find(|letter| !in_word(letter)).unwrap_or(rest.len()) } else { first.len_utf8() };
        let (word, behind) = rest.split_at(end);
        found.push(word);
        rest = behind;
    }
    found
}

fn words_that_differ(old: &str, old_at: Range<usize>, new: &str, new_at: Range<usize>) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    if old_at.len() + new_at.len() > MOST_TO_MARK {
        return Default::default();
    }
    let (old_words, new_words) = (words(&old[old_at.clone()]), words(&new[new_at.clone()]));
    let starts = |words: &[&str], first: usize| {
        let mut at = first;
        let mut starts = vec![at];
        starts.extend(words.iter().map(|word| {
            at += word.len();
            at
        }));
        starts
    };
    let (old_starts, new_starts) = (starts(&old_words, old_at.start), starts(&new_words, new_at.start));
    let (mut old_found, mut new_found) = (Vec::new(), Vec::new());
    for part in capture_diff_slices_deadline(Algorithm::Myers, &old_words, &new_words, Some(Instant::now() + LONGEST)) {
        if part.tag() != DiffTag::Equal {
            old_found.push(old_starts[part.old_range().start]..old_starts[part.old_range().end]);
            new_found.push(new_starts[part.new_range().start]..new_starts[part.new_range().end]);
        }
    }
    old_found.retain(|range| !range.is_empty());
    new_found.retain(|range| !range.is_empty());
    (old_found, new_found)
}

/// Runs of lines that were taken away at one place and put in at another.
fn moved(changes: &[Change], old: &[String], new: &[String]) -> Vec<Moved> {
    let mut places: HashMap<&str, Vec<usize>> = HashMap::new();
    for line in changes.iter().flat_map(|change| change.new.clone()) {
        places.entry(new[line].trim()).or_default().push(line);
    }
    let mut taken = vec![false; new.len()];
    let mut found = Vec::new();
    for change in changes {
        let mut at = change.old.start;
        while at < change.old.end {
            let run_at = |place: usize| {
                let here = changes.partition_point(|change| change.new.end <= place);
                let most = (change.old.end - at).min(changes[here].new.end - place);
                (0..most).take_while(|step| !taken[place + step] && old[at + step].trim() == new[place + step].trim()).count()
            };
            let starts = places.get(old[at].trim()).into_iter().flatten().filter(|_| !old[at].trim().is_empty());
            let best = starts.map(|place| (run_at(*place), *place)).max_by_key(|(length, place)| (*length, usize::MAX - place));
            let letters = |length: usize| old[at..at + length].iter().map(|line| line.trim().len()).sum::<usize>();
            match best {
                Some((length, place)) if length >= MOVED_LINES && letters(length) >= MOVED_LETTERS => {
                    taken[place..place + length].fill(true);
                    found.push(Moved { old: at..at + length, new: place..place + length });
                    at += length;
                }
                _ => at += 1,
            }
        }
    }
    found
}
