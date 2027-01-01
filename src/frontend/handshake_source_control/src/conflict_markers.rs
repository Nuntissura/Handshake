//! Git's markers in a file that is open in the editor: where they are, and the edit for a choice above them.

use std::ops::Range;

use crate::{Choice, TextEdit};

/// One conflict between `<<<<<<<` and `>>>>>>>`. All lines are counted from 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkedConflict {
    /// With the markers themselves.
    pub lines: Range<usize>,
    pub current: Range<usize>,
    /// Only there when Git is set to show it.
    pub base: Option<Range<usize>>,
    pub incoming: Range<usize>,
    pub current_name: String,
    pub incoming_name: String,
}

pub fn find(text: &str) -> Vec<MarkedConflict> {
    /// What is known of a conflict while its end is not reached.
    struct Open {
        start: usize,
        name: String,
        base: Option<usize>,
        middle: Option<usize>,
    }
    let marker = |line: &str, sign: &str| {
        let rest = line.strip_prefix(sign)?;
        (rest.is_empty() || rest.starts_with(' ')).then(|| rest.trim().to_owned())
    };
    let mut found = Vec::new();
    let mut open: Option<Open> = None;
    for (at, line) in text.lines().enumerate() {
        if let Some(name) = marker(line, "<<<<<<<") {
            open = Some(Open { start: at, name, base: None, middle: None });
            continue;
        }
        let Some(conflict) = &mut open else { continue };
        if conflict.middle.is_none() {
            if marker(line, "|||||||").is_some() && conflict.base.is_none() {
                conflict.base = Some(at);
            } else if line == "=======" {
                conflict.middle = Some(at);
            }
        } else if let (Some(incoming_name), Some(middle)) = (marker(line, ">>>>>>>"), conflict.middle) {
            found.push(MarkedConflict {
                lines: conflict.start..at + 1,
                current: conflict.start + 1..conflict.base.unwrap_or(middle),
                base: conflict.base.map(|base| base + 1..middle),
                incoming: middle + 1..at,
                current_name: std::mem::take(&mut conflict.name),
                incoming_name,
            });
            open = None;
        }
    }
    found
}

/// Replace a conflict with its markers by the choice. `None` when the base is chosen and not in the file.
pub fn accept(text: &str, conflict: &MarkedConflict, choice: &Choice) -> Option<TextEdit> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let part = |range: &Range<usize>| lines.get(range.clone()).map(|lines| lines.concat());
    let (current, incoming) = (part(&conflict.current)?, part(&conflict.incoming)?);
    let text = match choice {
        Choice::Current => current,
        Choice::Incoming => incoming,
        Choice::CurrentThenIncoming => current + &incoming,
        Choice::IncomingThenCurrent => incoming + &current,
        Choice::Base => part(conflict.base.as_ref()?)?,
        Choice::Text(text) => text.clone(),
    };
    Some(TextEdit { lines: conflict.lines.clone(), text })
}
