use std::ops::Range;

use handshake_note_parse::Derived;

use crate::link::{links, Link, Spot};
use crate::names::{Found, Names};
use crate::spots::{find_heading, Heading};

/// A stretch of the text and what comes in its place.
pub type Edit = (Range<usize>, String);

/// What else than the path of a note changes.
#[derive(Clone, Debug)]
pub enum SpotMove {
    /// The heading `index` of `headings`, which are those of the note before the change, gets another text.
    Heading { note: String, headings: Vec<Heading>, index: usize, text: String },
    /// A block gets another name.
    Block { note: String, from: String, to: String },
    /// A stretch goes to another note. `names` are the names of the blocks of the note, with their places.
    Part { note: String, headings: Vec<Heading>, names: Vec<(String, Range<usize>)>, range: Range<usize>, to: String },
    /// The whole text of these notes goes into another one. They are not in the names after the change.
    Merged { notes: Vec<String>, into: String },
}

/// The names of the notes before and after the change; the same when no note gets another one.
#[derive(Clone, Debug)]
pub struct Move {
    pub before: Names,
    pub after: Names,
    pub spot: Option<SpotMove>,
}

/// What a note needs so that its links mean the same as before.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Relink {
    /// In order, each in the text as it is before all of them. None is an empty stretch.
    pub edits: Vec<Edit>,
    /// Links whose address cannot be changed in its place.
    pub left: usize,
}

impl Move {
    /// The links of the note `id`. Those in a stretch that goes to another note are written as they have to be there.
    pub fn relink(&self, id: &str, text: &str, derived: &Derived) -> Relink {
        let mut done = Relink::default();
        for link in links(text, derived) {
            let Some(new) = self.address(id, &link) else { continue };
            match link.address {
                Some(at) if !at.is_empty() => done.edits.push((at, new)),
                _ => done.left += 1,
            }
        }
        done
    }

    /// The address that the link needs, when that is another one.
    fn address(&self, id: &str, link: &Link) -> Option<String> {
        let (target, found) = self.before.find(&link.path, id)?;
        // Where the link itself is after the change, and what it means then.
        let home = match &self.spot {
            Some(SpotMove::Part { note, range, to, .. }) if note == id && range.contains(&link.range.start) => to,
            Some(SpotMove::Merged { notes, into }) if notes.iter().any(|note| note == id) => into,
            _ => id,
        };
        let (meant, spot) = self.spot_after(&target.id, link.spot.as_ref());
        let path = self.path(link, (&target.id, found), meant, home)?;
        (path != link.path || spot != link.spot).then(|| link.address_for(&path, spot.as_ref()))
    }

    fn path(&self, link: &Link, (target, found): (&str, Found), meant: &str, home: &str) -> Option<String> {
        if link.path.is_empty() && meant == home {
            return Some(String::new());
        }
        let (before, after) = (self.before.get(target)?, self.after.get(meant)?);
        // Also when only the capitals of the title are others.
        let retitled = target == meant && found == Found::ByTitle && before.title != after.title;
        let still = self.after.find(&link.path, home);
        let still = still.is_some_and(|(note, found)| note.id == meant && found != Found::ByFormerName);
        if !link.path.is_empty() && !retitled && still {
            return Some(link.path.clone());
        }
        if link.path.starts_with("./") || link.path.starts_with("../") {
            let path = self.after.relative(meant, home)?;
            return Some(if path.starts_with('.') { path } else { format!("./{path}") });
        }
        if link.path.starts_with('/') {
            return Some(format!("/{}", after.path()));
        }
        if link.path.contains('/') && link.path.to_lowercase() == before.path().to_lowercase() {
            return Some(after.path());
        }
        self.after.shortest(meant, home)
    }

    fn spot_after<'a>(&'a self, target: &'a str, spot: Option<&Spot>) -> (&'a str, Option<Spot>) {
        let same = (target, spot.cloned());
        match (&self.spot, spot) {
            (Some(SpotMove::Merged { notes, into }), _) if notes.iter().any(|note| note == target) => (into, same.1),
            (Some(SpotMove::Heading { note, headings, index, text }), Some(Spot::Heading(parts))) if note == target => {
                let Some(found) = find_heading(headings, parts) else { return same };
                let new = |(part, at): (&String, usize)| if at == *index { text.clone() } else { part.clone() };
                (target, Some(Spot::Heading(parts.iter().zip(found).map(new).collect())))
            }
            (Some(SpotMove::Block { note, from, to }), Some(Spot::Block(name))) if note == target => {
                let new = if name.eq_ignore_ascii_case(from) { to } else { name };
                (target, Some(Spot::Block(new.clone())))
            }
            (Some(SpotMove::Part { note, headings, names, range, to }), Some(spot)) if note == target => {
                let goes = |at: usize| range.contains(&at);
                let moved = match spot {
                    Spot::Heading(parts) => {
                        let Some(found) = find_heading(headings, parts) else { return same };
                        let starts: Vec<usize> = found.iter().map(|index| headings[*index].range.start).collect();
                        // The headings that stay behind are not above it any more.
                        let left = parts.iter().zip(&starts).filter(|(_, at)| goes(**at)).map(|(part, _)| part.clone());
                        starts.last().is_some_and(|at| goes(*at)).then(|| Spot::Heading(left.collect()))
                    }
                    Spot::Block(name) => {
                        let found = names.iter().find(|(own, _)| own.eq_ignore_ascii_case(name));
                        found.is_some_and(|(_, at)| goes(at.start)).then(|| spot.clone())
                    }
                    Spot::Other(_) => None,
                };
                moved.map_or(same, |spot| (to, Some(spot)))
            }
            _ => same,
        }
    }
}
