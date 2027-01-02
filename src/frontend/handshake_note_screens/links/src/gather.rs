//! What links to a note, what it links to, and where names of notes stand without a link.

use std::collections::HashMap;
use std::ops::Range;

use handshake_loom_search_query::Excluded;
use handshake_note_interface::{AllNotes, NoteId, NoteInfo, Notes as _};
use handshake_note_links::{around, blocks, links, mentions, FromNote, LinkedNotes, Mention, Place};
use handshake_note_media::uses;
use handshake_note_parse::Derived;

use crate::desk::{why, Notes};

/// What a list is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Section {
    Uses,
    LinksHere,
    MentionsHere,
    LinksAway,
    MentionsAway,
}

pub(crate) const SECTIONS: [(Section, &str); 5] = [
    (Section::Uses, "Notes that use this file"),
    (Section::LinksHere, "Links to this note"),
    (Section::MentionsHere, "Names of this note without a link"),
    (Section::LinksAway, "Links in this note"),
    (Section::MentionsAway, "Names of other notes without a link"),
];

/// The places that belong to one other note.
#[derive(Clone, Debug)]
pub(crate) struct Group {
    pub section: Section,
    /// None: a link in this note to one that is not there.
    pub note: Option<NoteId>,
    pub title: String,
    pub folder: String,
    pub made_at: i64,
    pub changed_at: i64,
    /// The note that the places are in.
    pub inside: NoteId,
    pub places: Vec<Place>,
}

impl Group {
    /// The same after everything was gathered anew.
    pub fn key(&self) -> String {
        let note = self.note.as_ref().map_or(&self.title, |note| &note.0);
        format!("{:?} {note}", self.section)
    }

    /// For the note that the name means, and what is to become a link to it.
    pub fn mention(&self, place: usize, subject: &NoteId) -> Option<(NoteId, Mention)> {
        let to = match self.section {
            Section::MentionsHere => subject.clone(),
            Section::MentionsAway => self.note.clone()?,
            Section::Uses | Section::LinksHere | Section::LinksAway => return None,
        };
        let place = self.places.get(place)?;
        let words = place.around.get(place.inside.clone())?.to_owned();
        Some((to, Mention { note: self.inside.clone(), range: place.range.clone(), words }))
    }
}

pub(crate) struct Question {
    pub note: NoteId,
    /// Its text, when it is open.
    pub text: Option<String>,
    pub excluded: Vec<String>,
}

fn text_of(notes: &Notes, note: &NoteId) -> Result<String, String> {
    match notes.client.history(note, None, 1).map_err(why)?.first() {
        Some(last) => notes.client.text_at(note, last.number).map_err(why),
        None => Ok(String::new()),
    }
}

fn from_note(section: Section, from: FromNote) -> Group {
    Group {
        section,
        inside: from.note.id.clone(),
        note: Some(from.note.id),
        title: from.note.title,
        folder: from.note.folder,
        made_at: from.note.made_at,
        changed_at: from.note.changed_at,
        places: from.places,
    }
}

/// The notes that use a file of Notes Media. Waits for the backend.
pub(crate) fn gather_uses(notes: &Notes, file: &str) -> Result<Vec<Group>, String> {
    Ok(uses(&notes.client, file).map_err(why)?.into_iter().map(|from| from_note(Section::Uses, from)).collect())
}

/// Waits for the backend.
pub(crate) fn gather(notes: &Notes, question: Question) -> Result<Vec<Group>, String> {
    let Question { note, text, excluded } = question;
    let excluded = Excluded::read(excluded)?;
    let text = text.map_or_else(|| text_of(notes, &note), Ok)?;
    let is_left_out = |folder: &str, title: &str| {
        excluded.has(&if folder.is_empty() { format!("{title}.md") } else { format!("{folder}/{title}.md") })
    };
    let links_here = notes.client.links_to(&note).map_err(why)?;
    let mut groups: Vec<Group> = links_here.into_iter().map(|from| from_note(Section::LinksHere, from)).collect();
    let mentions_here = notes.client.mentions_of(&note).map_err(why)?;
    let mentions_here = mentions_here.into_iter().filter(|from| !is_left_out(&from.note.folder, &from.note.title));
    groups.extend(mentions_here.map(|from| from_note(Section::MentionsHere, from)));

    let names = notes.finder.names()?;
    let times: HashMap<String, NoteInfo> =
        notes.client.list().map_err(why)?.into_iter().map(|info| (info.id.0.clone(), info)).collect();
    let derived = Derived::full(&text);
    let all_blocks = blocks(&text, &derived);
    let mut own: Vec<Group> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut put = |section, to: Option<&handshake_note_links::Named>, written: &str, range: Range<usize>| {
        let (around, inside) = around(&text, &all_blocks, &range);
        let place = Place { range, around, inside };
        let info = to.and_then(|named| times.get(&named.id));
        let group = Group {
            section,
            note: to.map(|named| NoteId(named.id.clone())),
            title: to.map_or(written, |named| &named.title).to_owned(),
            folder: to.map(|named| named.folder.clone()).unwrap_or_default(),
            made_at: info.map_or(0, |info| info.made_at),
            changed_at: info.map_or(0, |info| info.changed_at),
            inside: note.clone(),
            places: Vec::new(),
        };
        let index = *at.entry(group.key()).or_insert_with(|| {
            own.push(group);
            own.len() - 1
        });
        own[index].places.push(place);
    };
    for link in links(&text, &derived).into_iter().filter(|link| !link.path.is_empty()) {
        let found = names.find(&link.path, &note.0).map(|(named, _)| named);
        put(Section::LinksAway, found, &link.path, link.range);
    }
    let others = names.all().iter().filter(|named| named.id != note.0 && !is_left_out(&named.folder, &named.title));
    let called: Vec<_> =
        others.flat_map(|named| [&named.title].into_iter().chain(&named.others).map(move |name| (name.as_str(), named))).collect();
    for (range, index) in mentions(&text, &derived, called.iter().map(|(name, _)| *name)) {
        put(Section::MentionsAway, Some(called[index].1), "", range);
    }
    groups.append(&mut own);
    Ok(groups)
}
