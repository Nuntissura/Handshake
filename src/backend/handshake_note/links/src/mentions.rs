use std::collections::HashMap;
use std::ops::Range;

use handshake_note_parse::{Derived, I, K};

use crate::link::{write, Style};
use crate::names::Names;

/// Where the text has one of these names without a link, in order, and which of them it is. Capitals do not count, and
/// only whole words do. Not in code, formulas, comments, properties, tags and addresses.
pub fn mentions<'a>(text: &str, derived: &Derived, names: impl IntoIterator<Item = &'a str>) -> Vec<(Range<usize>, usize)> {
    let mut wanted: HashMap<char, Vec<(Vec<char>, usize)>> = HashMap::new();
    for (index, name) in names.into_iter().enumerate() {
        let small: Vec<char> = name.trim().chars().flat_map(char::to_lowercase).collect();
        if let Some(first) = small.first() {
            wanted.entry(*first).or_default().push((small, index));
        }
    }
    // The longest first, so that a name inside another one is not taken for it.
    wanted.values_mut().for_each(|names| names.sort_by_key(|name| std::cmp::Reverse(name.0.len())));
    let closed = closed(derived);
    let (mut found, mut from, mut next) = (Vec::new(), 0, 0);
    let mut before: Option<char> = None;
    for (at, character) in text.char_indices() {
        let previous = before.replace(character);
        while closed.get(next).is_some_and(|range| range.end <= at) {
            next += 1;
        }
        let is_inside = is_word(character) && previous.is_some_and(is_word);
        if at < from || is_inside || closed.get(next).is_some_and(|range| range.start <= at) {
            continue;
        }
        let names = character.to_lowercase().next().and_then(|first| wanted.get(&first));
        let fits = names.into_iter().flatten().find_map(|(name, index)| {
            let end = at + length(&text[at..], name)?;
            let goes_on = text[end..].chars().next().is_some_and(is_word);
            (!(goes_on && text[at..end].ends_with(is_word))).then_some((end, *index))
        });
        let Some((end, index)) = fits else { continue };
        if closed.get(next).is_none_or(|range| range.start >= end) && !in_address(text, at, end) {
            found.push((at..end, index));
            from = end;
        }
    }
    found
}

/// A letter that has to have a blank or sign beside it to end a word. Chinese, Japanese and Korean have no blanks.
fn is_word(character: char) -> bool {
    (character.is_alphanumeric() || character == '_') && !('\u{2E80}'..='\u{D7FF}').contains(&character)
}

/// How many bytes of `text` read like `name`, which is in small letters.
fn length(text: &str, name: &[char]) -> Option<usize> {
    let mut at = 0;
    for (index, character) in text.char_indices() {
        if at == name.len() {
            return Some(index);
        }
        for small in character.to_lowercase() {
            if name.get(at) != Some(&small) {
                return None;
            }
            at += 1;
        }
    }
    (at == name.len()).then_some(text.len())
}

/// Whether the word around it is a web address.
fn in_address(text: &str, start: usize, end: usize) -> bool {
    let from = text[..start].char_indices().rev().take_while(|(_, one)| !one.is_whitespace()).last();
    let to = text[end..].find(char::is_whitespace).map_or(text.len(), |at| end + at);
    text[from.map_or(start, |(at, _)| at)..to].contains("://")
}

/// The stretches where a name is no mention, in order and apart from each other.
fn closed(derived: &Derived) -> Vec<Range<usize>> {
    let (mut found, mut start) = (Vec::new(), 0);
    for segment in &derived.segs {
        let end = start + segment.len as usize;
        if segment.hidden {
            found.push(start..end);
        }
        let place = |from: u32, to: u32| start + from as usize..start + to as usize;
        let nodes = segment.nodes.iter().filter(|node| matches!(node.k, K::Front | K::Code | K::Html));
        found.extend(nodes.map(|node| place(node.start, node.end)));
        let items = segment.items().iter().filter(|item| {
            let links = matches!(item.k, I::Wiki | I::Embed | I::MdLink | I::MdImage | I::Url);
            links || matches!(item.k, I::Tag | I::BlockId | I::FootRef | I::Code | I::Math | I::Comment | I::InlineHtml | I::Prop)
        });
        found.extend(items.map(|item| place(item.start, item.end)));
        start = end;
    }
    found.sort_by_key(|range| range.start);
    let mut joined: Vec<Range<usize>> = Vec::new();
    for range in found {
        match joined.last_mut().filter(|last| range.start <= last.end) {
            Some(last) => last.end = last.end.max(range.end),
            None => joined.push(range),
        }
    }
    joined
}

/// A mention of the note `to` in the note `from` as a link that shows the same words.
pub fn linked(names: &Names, from: &str, to: &str, words: &str, style: Style) -> Option<String> {
    write(names, from, to, None, Some(words), style)
}
