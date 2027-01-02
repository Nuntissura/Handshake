//! Tags: the closing one comes by itself, and both ends of an element keep the same name.

use std::ops::Range;

use handshake_code_editor_highlight::{Language, Tags};

use crate::apply::{Change, Replace};
use crate::code::{reading_end, Code, VOID};
use crate::pairs::around;
use crate::{Place, Typing};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Open,
    Close,
}

struct Tag {
    name: Range<usize>,
    end: usize,
    kind: Kind,
    /// The index of the tag at the other end.
    partner: Option<usize>,
}

fn in_name(character: char) -> bool {
    character.is_alphanumeric() || "_-.:".contains(character)
}

/// The byte behind the `>` of the tag whose name ends at `at`, and whether the tag closes itself. `None` for a tag
/// that is not finished.
fn tag_end(source: &str, at: usize, jsx: bool) -> Option<(usize, bool)> {
    let mut quote = None;
    let mut braces = 0usize;
    let mut previous = ' ';
    for (index, character) in source[at..].char_indices() {
        match (quote, character) {
            (Some(open), _) => {
                if character == open {
                    quote = None;
                }
            }
            (None, '"' | '\'') => quote = Some(character),
            (None, '`') if braces > 0 => quote = Some(character),
            (None, '{') if jsx => braces += 1,
            (None, '}') if jsx => braces = braces.saturating_sub(1),
            (None, '>') if braces == 0 => return Some((at + index + 1, previous == '/')),
            (None, '<') if braces == 0 => return None,
            _ => {}
        }
        previous = character;
    }
    None
}

/// The finished tags that open or close an element, each with the one at its other end.
fn tags(code: &Code, language: &Language) -> Vec<Tag> {
    let source = code.source();
    let (html, jsx) = (language.tags == Tags::Html, language.tags == Tags::Jsx);
    let same = |a: &Range<usize>, b: &Range<usize>| {
        let (a, b) = (&source[a.clone()], &source[b.clone()]);
        a == b || (html && a.eq_ignore_ascii_case(b))
    };
    let mut found: Vec<Tag> = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    let mut at = 0;
    while let Some(next) = source[at..].find('<') {
        let start = at + next;
        at = start + 1;
        if code.quiet_at(code.from + at).is_some() {
            continue;
        }
        // `Array<string>` is a type.
        let behind_word = source[..start].ends_with(|c: char| c.is_alphanumeric() || c == '_');
        if jsx && behind_word {
            continue;
        }
        let closes = source[at..].starts_with('/');
        let from = at + usize::from(closes);
        let name = from..source.len() - source[from..].trim_start_matches(in_name).len();
        let named = source[name.clone()].starts_with(|c: char| c.is_alphabetic() || c == '_');
        if !named && !source[from..].starts_with('>') {
            continue;
        }
        let Some((end, alone)) = tag_end(source, name.end, jsx) else {
            continue;
        };
        at = end;
        let lower = source[name.clone()].to_ascii_lowercase();
        if alone || (html && VOID.contains(&lower.as_str())) {
            continue;
        }
        let index = found.len();
        let mut partner = None;
        if closes {
            partner = open
                .iter()
                .rposition(|&held| same(&found[held].name, &name));
            if let Some(depth) = partner {
                partner = Some(open[depth]);
                found[open[depth]].partner = Some(index);
                open.truncate(depth);
            }
        } else {
            open.push(index);
        }
        found.push(Tag {
            name,
            end,
            kind: if closes { Kind::Close } else { Kind::Open },
            partner,
        });
        // A script or a style sheet is no markup.
        if html && !closes && matches!(lower.as_str(), "script" | "style") {
            let close = format!("</{lower}");
            let bytes = source.as_bytes()[end..].windows(close.len());
            at = bytes
                .into_iter()
                .position(|part| part.eq_ignore_ascii_case(close.as_bytes()))
                .map_or(source.len(), |found| end + found);
        }
    }
    // Until here the places counted from the start of what was read.
    for tag in &mut found {
        tag.name = tag.name.start + code.from..tag.name.end + code.from;
        tag.end += code.from;
    }
    found
}

/// The names of an element at both ends, the one with the caret first.
pub(crate) struct Linked {
    own: Range<usize>,
    other: Range<usize>,
    length: usize,
    /// What stands right behind the name.
    behind: Option<char>,
}

impl Typing {
    /// What typing `typed` at a caret does in a language with tags: `>` also closes the element, and `</` becomes
    /// the whole closing tag.
    pub(crate) fn close_tag(&self, at: usize, typed: char, place: &Place) -> Option<Change> {
        let language = place.language;
        if !self.rules.close_tags || language.tags == Tags::None || !matches!(typed, '>' | '/') {
            return None;
        }
        let (_, before, after) = around(at, place);
        if typed == '/' {
            if !before.ends_with('<') {
                return None;
            }
            let code = Code::of(at - 1..at - 1, place);
            let tags = tags(&code, language);
            let open = tags
                .iter()
                .rfind(|tag| tag.kind == Kind::Open && tag.partner.is_none())?;
            let name = code.text(open.name.clone());
            let end = if after.starts_with('>') { "" } else { ">" };
            return Some(Change::typed(at..at, format!("/{name}{end}")));
        }
        let end = at + 1;
        let code = Code::with_typed(at, ">", place);
        let tags = tags(&code, language);
        let tag = tags.iter().find(|tag| tag.end == end)?;
        let name = code.text(tag.name.clone());
        let closes = tag.kind == Kind::Open
            && tag.partner.is_none()
            && (!name.is_empty() || language.tags == Tags::Jsx);
        closes.then(|| Change::with_caret(at..at, format!("></{name}>"), 1))
    }

    /// The two names of the element whose name the only cursor is in.
    pub(crate) fn linked_names(&self, place: &Place) -> Option<Linked> {
        let [cursor] = place.selections.cursors.cursors() else {
            return None;
        };
        if !self.rules.rename_tags || place.language.tags == Tags::None {
            return None;
        }
        let (_, before, _) = around(cursor.min(), place);
        let lead = before.trim_end_matches(in_name);
        if !lead.ends_with('<') && !lead.ends_with("</") {
            return None;
        }
        let length = place.buffer.len_bytes();
        let (at, end) = (cursor.min(), reading_end(cursor.max(), place.buffer));
        let code = Code::of(at..end, place);
        let tags = tags(&code, place.language);
        let tag = tags
            .iter()
            .find(|tag| tag.name.start <= cursor.min() && cursor.max() <= tag.name.end)?;
        Some(Linked {
            own: tag.name.clone(),
            other: tags[tag.partner?].name.clone(),
            length,
            behind: code.source()[tag.name.end - code.from..].chars().next(),
        })
    }

    /// Gives the other end the name that the changed end has now. Nothing happens when the change was more than one
    /// of the name.
    pub(crate) fn rename_partner(&mut self, linked: &Linked, place: &mut Place) {
        let delta = place.buffer.len_bytes() as isize - linked.length as isize;
        let moved = |at: usize| at.checked_add_signed(delta);
        let Some(end) = moved(linked.own.end).filter(|end| *end >= linked.own.start) else {
            return;
        };
        let other = if linked.other.start > linked.own.start {
            moved(linked.other.start).zip(moved(linked.other.end))
        } else {
            Some((linked.other.start, linked.other.end))
        };
        let Some((other_start, other_end)) = other else {
            return;
        };
        let head = place.selections.cursors.primary().head;
        let name = place.buffer.byte_slice_to_string(linked.own.start..end);
        let (_, _, after) = around(end, place);
        let (_, before, _) = around(linked.own.start, place);
        let stands = before.ends_with(['<', '/'])
            && (linked.own.start..=end).contains(&head)
            && name.chars().all(in_name)
            && (after.chars().next() == linked.behind || after.is_empty());
        if stands {
            self.replace_and_follow(&[Replace::new(other_start..other_end, name)], place);
        }
    }
}
