//! The ranges of find in selection, kept in place while the text changes.

use std::ops::Range;

use handshake_text_mechanics::buffer::TextBuffer;

/// Moves `ranges` from `old` to `new`. `expected` are the edits that were asked for, as the old range and the new
/// length; when they do not explain the new text, the one stretch that differs counts as the edit. Ranges that are
/// gone are dropped.
pub(super) fn follow(
    ranges: &mut Vec<Range<usize>>,
    old: &TextBuffer,
    new: &TextBuffer,
    expected: Option<Vec<(Range<usize>, usize)>>,
) {
    let grown = |edits: &[(Range<usize>, usize)]| {
        let grow = |(range, length): &(Range<usize>, usize)| *length as i64 - range.len() as i64;
        edits.iter().map(grow).sum::<i64>()
    };
    let difference = new.len_bytes() as i64 - old.len_bytes() as i64;
    let edits = expected
        .filter(|edits| grown(edits) == difference)
        .unwrap_or_else(|| vec![changed(&old.to_string(), &new.to_string())]);
    for range in ranges.iter_mut() {
        let start = moved(range.start, &edits, false);
        let end = moved(range.end, &edits, true);
        *range = start..end.max(start);
    }
    ranges.retain(|range| !range.is_empty());
}

/// Where `at` is after `edits`. The start of a range stays before what changed there, the end goes behind it.
fn moved(at: usize, edits: &[(Range<usize>, usize)], end: bool) -> usize {
    let mut place = at;
    for (range, length) in edits {
        let before = if end {
            range.end <= at
        } else {
            range.end <= at && range.start < at
        };
        if before {
            place = place + length - range.len();
        } else if range.start < at {
            // Cut through: the changed text belongs to neither side.
            let kept = place - (at - range.start);
            return if end { kept } else { kept + length };
        }
    }
    place
}

/// The stretch in which two texts differ, and its new length.
fn changed(old: &str, new: &str) -> (Range<usize>, usize) {
    let (old, new) = (old.as_bytes(), new.as_bytes());
    let same = |(a, b): &(&u8, &u8)| a == b;
    let start = old.iter().zip(new).take_while(same).count();
    let (old_rest, new_rest) = (&old[start..], &new[start..]);
    let tail = old_rest
        .iter()
        .rev()
        .zip(new_rest.iter().rev())
        .take_while(same)
        .count();
    (start..old.len() - tail, new.len() - tail - start)
}
