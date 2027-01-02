use std::ops::Range;

use handshake_note_parse::{Derived, I, K};

/// A heading of a note.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Heading {
    /// 1 to 6.
    pub level: u8,
    /// Without its signs and without the name of a block behind it.
    pub text: String,
    /// The text in the note, and the whole heading.
    pub text_at: Range<usize>,
    pub range: Range<usize>,
}

/// A paragraph, a heading, a list item, or a whole quote, table or code block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub range: Range<usize>,
    /// The name that a link can use, without the `^`, and where it stands with it.
    pub name: Option<(String, Range<usize>)>,
    /// A name needs a line of its own behind it.
    alone: bool,
}

impl Block {
    /// What is put in the text, and where, to give the block a name.
    pub fn name_it(&self, text: &str, name: &str) -> (usize, String) {
        let line = if text.contains("\r\n") { "\r\n" } else { "\n" };
        (self.range.end, if self.alone { format!("{line}{line}^{name}{line}") } else { format!(" ^{name}") })
    }
}

/// A heading as a link writes it: the signs that mean something in a link become a blank.
pub fn clean(heading: &str) -> String {
    let plain = heading.replace(['#', '|', '^', ':', '%', '[', ']', '\\'], " ");
    plain.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The headings in order.
pub fn headings(text: &str, derived: &Derived) -> Vec<Heading> {
    let (mut found, mut start) = (Vec::new(), 0);
    for segment in &derived.segs {
        for node in segment.nodes.iter() {
            let K::Heading(level) = node.k else { continue };
            let range = start + node.start as usize..start + node.end as usize;
            let Some(own) = text.get(range.clone()) else { continue };
            let inner = heading_text(own);
            let text_at = range.start + inner.start..range.start + inner.end;
            found.push(Heading { level, text: own[inner].to_owned(), text_at, range });
        }
        start += segment.len as usize;
    }
    found
}

fn heading_text(own: &str) -> Range<usize> {
    let trimmed = |range: Range<usize>| {
        let part = &own[range.clone()];
        let start = range.start + part.len() - part.trim_start().len();
        start..(range.start + part.trim_end().len()).max(start)
    };
    let mut at = if own.starts_with('#') {
        let all = trimmed(own.len() - own.trim_start_matches('#').len()..own.len());
        // Signs behind it close it, when a blank stands before them.
        let open = own[all.clone()].trim_end_matches('#').len();
        let closes = open == 0 || own[..all.start + open].ends_with([' ', '\t']);
        if closes { trimmed(all.start..all.start + open) } else { all }
    } else {
        // The line of = or - below it is its sign.
        trimmed(0..own.trim_end().rfind('\n').unwrap_or(own.len()))
    };
    if let Some(sign) = own[at.clone()].rfind('^').map(|sign| at.start + sign) {
        let name = &own[sign + 1..at.end];
        let is_name = !name.is_empty() && name.bytes().all(|one| one.is_ascii_alphanumeric() || one == b'-');
        if is_name && (sign == at.start || own[..sign].ends_with([' ', '\t'])) {
            at = trimmed(at.start..sign);
        }
    }
    at
}

/// The headings that the parts of a link mean, by their index; the last one is where the link goes.
pub fn find_heading(headings: &[Heading], parts: &[String]) -> Option<Vec<usize>> {
    let same = |a: &str, b: &str| clean(a).to_lowercase() == clean(b).to_lowercase();
    let mut found: Vec<usize> = Vec::new();
    for part in parts {
        let (from, level) = found.last().map_or((0, 0), |last| (last + 1, headings[*last].level));
        let under = headings[from..].iter().take_while(|heading| heading.level > level);
        found.push(from + under.enumerate().find(|(_, heading)| same(&heading.text, part))?.0);
    }
    (!found.is_empty()).then_some(found)
}

/// The heading with everything under it, up to the next one that is not deeper.
pub fn section(text: &str, headings: &[Heading], index: usize) -> Range<usize> {
    let heading = &headings[index];
    let next = headings[index + 1..].iter().find(|next| next.level <= heading.level);
    heading.range.start..next.map_or(text.len(), |next| next.range.start)
}

/// The blocks that a link can mean, in order.
pub fn blocks(text: &str, derived: &Derived) -> Vec<Block> {
    let (mut found, mut start): (Vec<Block>, usize) = (Vec::new(), 0);
    for segment in &derived.segs {
        let names = segment.items().iter().filter(|item| item.k == I::BlockId);
        let names: Vec<(String, Range<usize>)> =
            names.map(|item| (item.a.clone(), start + item.start as usize..start + item.end as usize)).collect();
        for (index, node) in segment.nodes.iter().enumerate() {
            let range = start + node.start as usize..start + node.end as usize;
            let (end, alone) = match node.k {
                K::Para | K::Heading(_) if node.depth == 0 => (range.end, false),
                // An item ends where a list in it begins.
                K::Item => {
                    let mut under = segment.nodes[index + 1..].iter().take_while(|one| one.depth > node.depth);
                    let deeper = under.find(|one| one.k != K::Para).map(|one| start + one.start as usize);
                    (deeper.map_or(range.end, |deeper| deeper.min(range.end)), false)
                }
                K::Quote | K::Callout | K::Code | K::Table if node.depth == 0 => (range.end, true),
                _ => continue,
            };
            let Some(own) = text.get(range.start..end) else { continue };
            let range = range.start..range.start + own.trim_end().len();
            let name = names.iter().find(|(_, at)| range.start <= at.start && at.end <= range.end).cloned();
            // A name on a line of its own belongs to what stands before it.
            if name.as_ref().is_some_and(|name| name.1 == range) {
                if let Some(before) = found.last_mut().filter(|before| before.alone && before.name.is_none()) {
                    before.name = name;
                    continue;
                }
            }
            found.push(Block { range, name, alone });
        }
        start += segment.len as usize;
    }
    found
}

/// The passage around a place, to show it in a list, and where the place is in it: its block when that is not too long.
pub fn around(text: &str, blocks: &[Block], place: &Range<usize>) -> (String, Range<usize>) {
    /// Bytes on each side.
    const MOST: usize = 400;
    let holds = |block: &&Block| block.range.start <= place.start && place.end <= block.range.end;
    let block = blocks.iter().rev().find(holds).map(|block| block.range.clone()).unwrap_or_else(|| {
        let start = text[..place.start].rfind('\n').map_or(0, |at| at + 1);
        start..text[place.end..].find('\n').map_or(text.len(), |at| place.end + at)
    });
    let start = (block.start.max(place.start.saturating_sub(MOST))..=place.start).find(|at| text.is_char_boundary(*at));
    let start = start.unwrap_or(place.start);
    let end = (place.end..=block.end.min(place.end + MOST)).rev().find(|at| text.is_char_boundary(*at));
    let end = end.unwrap_or(place.end);
    (text[start..end].to_owned(), place.start - start..place.end - start)
}
