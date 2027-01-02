//! The lists as rows.

use std::collections::HashSet;
use std::ops::Range;

use handshake_note_links::Place;
use handshake_page_view::{Button, Look, Row, Words};
use handshake_search_rows::button;

use crate::gather::{Group, Section, SECTIONS};

pub(crate) const SECTION: &str = "note-links.section.";
pub(crate) const FOLD: &str = "note-links.fold.";
pub(crate) const LINK: &str = "note-links.link.";
/// Characters before the place, on one line.
const BEFORE: usize = 50;

/// What a row is: a section, a group of it, or a place of that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum At {
    Section,
    Group(usize),
    Place(usize, usize),
}

#[derive(Default)]
pub(crate) struct View {
    pub filter: String,
    pub more_context: bool,
    pub fold_all: bool,
    /// The groups, by their key, that are folded otherwise than `fold_all` says.
    pub otherwise: HashSet<String>,
    pub folded_sections: HashSet<Section>,
}

fn named(id: String, label: &str, name: String) -> Option<Button> {
    Some(Button { name, ..button(&id, label, None) })
}

/// `is_file`: the lists are about a file, which has only its uses.
pub(crate) fn rows(groups: &[Group], view: &View, is_file: bool) -> (Vec<Row>, Vec<At>) {
    let words: Vec<String> = view.filter.split_whitespace().map(str::to_lowercase).collect();
    let fits = |text: &str| {
        let small = text.to_lowercase();
        words.iter().all(|word| small.contains(word))
    };
    let (mut rows, mut at) = (Vec::new(), Vec::new());
    for (number, (section, title)) in SECTIONS.iter().enumerate() {
        if (*section == Section::Uses) != is_file {
            continue;
        }
        let own = groups.iter().enumerate().filter(|(_, group)| group.section == *section);
        let own = own.filter_map(|(index, group)| {
            let whole = fits(&group.title);
            let places = group.places.iter().enumerate().filter(|(_, place)| whole || fits(&place.around));
            let places: Vec<usize> = places.map(|(place, _)| place).collect();
            (!places.is_empty()).then_some((index, group, places))
        });
        let own: Vec<_> = own.collect();
        let count: usize = own.iter().map(|(_, _, places)| places.len()).sum();
        let is_folded = view.folded_sections.contains(section);
        let label = if is_folded { "Show" } else { "Fold" };
        rows.push(Row {
            words: vec![Words::new(*title, Look::Strong), Words::new(format!("  {count}"), Look::Quiet)],
            button: if count > 0 { named(format!("{SECTION}{number}"), label, format!("{label} {title}")) } else { None },
            ..Row::default()
        });
        at.push(At::Section);
        if is_folded {
            continue;
        }
        for (index, group, places) in own {
            let is_folded = view.fold_all != view.otherwise.contains(&group.key());
            let label = if is_folded { "Show" } else { "Fold" };
            let mut words = vec![Words::new(group.title.clone(), Look::Normal)];
            words.push(Words::new(format!("  {}", places.len()), Look::Quiet));
            match &group.note {
                Some(_) if group.folder.is_empty() => {}
                Some(_) => words.push(Words::new(format!("  {}", group.folder), Look::Quiet)),
                None => words.push(Words::new("  not there yet", Look::Quiet)),
            }
            let fold = named(format!("{FOLD}{index}"), label, format!("{label} the places of {}", group.title));
            rows.push(Row { words, level: 1, button: fold, ..Row::default() });
            at.push(At::Group(index));
            if is_folded {
                continue;
            }
            for place in places {
                let button = matches!(section, Section::MentionsHere | Section::MentionsAway).then(|| {
                    named(format!("{LINK}{index}.{place}"), "Link", format!("Make a link of this name of {}", group.title))
                });
                let lines = place_rows(&group.places[place], view.more_context, button.flatten());
                at.extend(lines.iter().map(|_| At::Place(index, place)));
                rows.extend(lines);
            }
        }
    }
    (rows, at)
}

/// The line with the place, or with more context all lines of its passage.
fn place_rows(place: &Place, more: bool, mut button: Option<Button>) -> Vec<Row> {
    let text = &place.around;
    let mut rows = Vec::new();
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        let own = start..start + line.trim_end().len();
        start += line.len();
        let is_it = own.start <= place.inside.start && place.inside.start <= own.end;
        if (!is_it && !more) || (own.is_empty() && !is_it) {
            continue;
        }
        let words = if is_it { marked(text, own, &place.inside, more) } else { vec![Words::new(flat(&text[own]), Look::Quiet)] };
        rows.push(Row { words, level: 2, button: if is_it { button.take() } else { None }, ..Row::default() });
    }
    rows
}

fn flat(text: &str) -> String {
    text.replace('\t', "    ")
}

fn marked(text: &str, line: Range<usize>, mark: &Range<usize>, whole: bool) -> Vec<Words> {
    let end = mark.end.min(line.end).max(mark.start);
    let before = &text[line.start..mark.start];
    let cut = before.char_indices().rev().nth(BEFORE).map(|(at, _)| at).filter(|_| !whole);
    let before = match cut {
        Some(at) => format!("\u{2026}{}", flat(&before[at..])),
        None => flat(before.trim_start()),
    };
    let words = [(before, Look::Normal), (flat(&text[mark.start..end]), Look::Found), (flat(&text[end..line.end]), Look::Normal)];
    words.into_iter().filter(|(text, _)| !text.is_empty()).map(|(text, look)| Words::new(text, look)).collect()
}
