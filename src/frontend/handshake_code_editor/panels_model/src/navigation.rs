//! Steps through the problems of a document.

/// The next line with a problem after `cursor_line`, or the first one after the last.
pub fn next_problem(lines: impl IntoIterator<Item = usize>, cursor_line: usize) -> Option<usize> {
    let (mut next, mut first) = (None::<usize>, None::<usize>);
    for line in lines {
        first = Some(first.map_or(line, |found| found.min(line)));
        if line > cursor_line {
            next = Some(next.map_or(line, |found| found.min(line)));
        }
    }
    next.or(first)
}

/// The last line with a problem before `cursor_line`, or the last one before the first.
pub fn previous_problem(
    lines: impl IntoIterator<Item = usize>,
    cursor_line: usize,
) -> Option<usize> {
    let (mut previous, mut last) = (None::<usize>, None::<usize>);
    for line in lines {
        last = last.max(Some(line));
        if line < cursor_line {
            previous = previous.max(Some(line));
        }
    }
    previous.or(last)
}
