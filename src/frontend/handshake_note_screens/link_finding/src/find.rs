use std::collections::HashSet;
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use handshake_loom_search_query::Excluded;
use handshake_note_interface::{NoteError, NoteId};
use handshake_note_links::{
    blocks, headings, write, Form, LinkedNotes, Named, Names, Spot, SpotFound, SpotKind, Spots, Style, Tag,
};
use handshake_note_parse::{Derived, I, K};

use crate::fits::{Fit, Words};
use crate::wanted::{Wanted, What};

/// The longest list.
const MOST: usize = 50;
/// More than a note has.
const ALL: usize = 1 << 30;
/// So long names and tags count as they were read last, while someone types.
const FRESH: Duration = Duration::from_secs(3);

/// What is asked from one note.
pub struct Question {
    /// Empty for a note that the backend has not made yet.
    pub note: NoteId,
    /// The text of the note, and where the line of the cursor begins in it.
    pub text: String,
    pub line: usize,
    pub wanted: Wanted,
    /// The notes that the person excluded, as the settings give them.
    pub excluded: Vec<String>,
}

/// Something to choose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Offer {
    /// With another name of the note, when that is what fits.
    Note { id: String, other: Option<String> },
    Heading(SpotFound),
    Block(SpotFound),
    /// The link is finished with the text that it is to show.
    Shown { id: String, spot: Option<Spot> },
    Tag(Tag),
}

/// What fits, the best first.
#[derive(Clone, Default)]
pub struct Offers {
    pub names: Arc<Names>,
    pub all: Vec<Offer>,
}

/// Nothing where no link and no tag can be, such as in code.
pub type Answer = Result<Option<Offers>, String>;

struct Read<T> {
    at: Instant,
    what: T,
}

/// Finds in the notes of one workspace. All views share one, so that the names are read once.
pub struct Finder {
    notes: Arc<dyn LinkedNotes>,
    names: Mutex<Option<Read<(u64, Arc<Names>)>>>,
    tags: Mutex<Option<Read<Arc<Vec<Tag>>>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What went wrong, for the person.
pub fn why(error: NoteError) -> String {
    match error {
        NoteError::NotFound => "The note is not there any more.".to_owned(),
        NoteError::NotAllowed => "You may not do this with the note.".to_owned(),
        NoteError::Unavailable(why) => why,
    }
}

impl Finder {
    pub fn new(notes: Arc<dyn LinkedNotes>) -> Self {
        Self { notes, names: Mutex::default(), tags: Mutex::default() }
    }

    pub fn notes(&self) -> &Arc<dyn LinkedNotes> {
        &self.notes
    }

    /// The names as they were read last. This does not wait for the backend.
    pub fn known_names(&self) -> Option<Arc<Names>> {
        // Who reads them anew holds the lock for that long.
        let names = self.names.try_lock().ok()?;
        names.as_ref().map(|read| Arc::clone(&read.what.1))
    }

    /// The names of all notes. This and the functions below may wait for the backend.
    pub fn names(&self) -> Result<Arc<Names>, String> {
        let mut names = lock(&self.names);
        if let Some(read) = names.as_ref().filter(|read| read.at.elapsed() < FRESH) {
            return Ok(Arc::clone(&read.what.1));
        }
        let known = names.as_ref().map(|read| read.what.0);
        let what = match (self.notes.names(known).map_err(why)?, names.take()) {
            (Some((number, all)), _) => (number, Arc::new(Names::new(all))),
            (None, Some(read)) => read.what,
            (None, None) => return Err("The backend gave no names of notes.".to_owned()),
        };
        let all = Arc::clone(&what.1);
        *names = Some(Read { at: Instant::now(), what });
        Ok(all)
    }

    fn tags(&self) -> Result<Arc<Vec<Tag>>, String> {
        let mut tags = lock(&self.tags);
        if let Some(read) = tags.as_ref().filter(|read| read.at.elapsed() < FRESH) {
            return Ok(Arc::clone(&read.what));
        }
        let what = Arc::new(self.notes.tags().map_err(why)?);
        *tags = Some(Read { at: Instant::now(), what: Arc::clone(&what) });
        Ok(what)
    }

    /// The name of a block in another note, which gets one when it has none.
    pub fn name_block(&self, block: &SpotFound) -> Result<String, String> {
        self.notes.name_block(block).map_err(why)
    }

    /// What fits. This may wait for the backend: call it on a thread that may.
    pub fn find(&self, question: &Question) -> Answer {
        let Question { note, text, line, wanted, excluded } = question;
        let derived = Derived::full(text);
        if is_exact(&derived, line + wanted.range.start) {
            return Ok(None);
        }
        if let What::Tag { words } = &wanted.what {
            return Ok(Some(Offers { all: self.fitting_tags(words)?, ..Offers::default() }));
        }
        let mut names = self.names()?;
        // A new note is not among the names yet; it still links to its own headings and blocks.
        let is_new = names.get(&note.0).is_none();
        if is_new {
            let own = Named { id: note.0.clone(), title: "This note".to_owned(), ..Named::default() };
            names = Arc::new(Names::new(names.all().iter().cloned().chain([own]).collect()));
        }
        let excluded = Excluded::read(excluded)?;
        let is_left_out = |named: &Named| {
            if named.id == note.0 { is_new } else { excluded.has(&format!("{}.md", named.path())) }
        };
        let note_of = |path: &str| names.find(path, &note.0).map(|(named, _)| NoteId(named.id.clone()));
        // The line that is typed in is no block to link to.
        let typed = line + wanted.range.start..line + wanted.range.end;
        let own = |kind| own_spots(note, text, &derived, kind, &typed);
        let there = |kind, place: Option<NoteId>, words: &str| match place {
            Some(place) if place == *note => Ok(fitting(own(kind), words)),
            place => {
                let in_one = place.is_some();
                let limit = if in_one { ALL } else { MOST * 4 };
                // In one note the words are only compared here, so that a few letters of each are enough.
                let asked = if in_one { String::new() } else { words.to_owned() };
                let found = self.notes.spots(&Spots { kind, note: place, words: asked, limit }).map_err(why)?;
                let seen = found.into_iter().filter(|spot| names.get(&spot.note.0).is_some_and(|its| !is_left_out(its)));
                Ok::<_, String>(fitting(seen.collect(), words))
            }
        };
        let (headings, blocks) = (SpotKind::Heading, SpotKind::Block);
        let all: Vec<Offer> = match &wanted.what {
            What::Note { words } => fitting_notes(&names, &note.0, words, is_left_out),
            What::Heading { note, words } => match note_of(note) {
                Some(place) => there(headings, Some(place), words)?.into_iter().map(Offer::Heading).collect(),
                None => Vec::new(),
            },
            What::Block { note, words } => match note_of(note) {
                Some(place) => there(blocks, Some(place), words)?.into_iter().map(Offer::Block).collect(),
                None => Vec::new(),
            },
            What::AnyHeading { words } => there(headings, None, words)?.into_iter().map(Offer::Heading).collect(),
            What::AnyBlock { words } => there(blocks, None, words)?.into_iter().map(Offer::Block).collect(),
            What::Shown { address } => {
                let (path, spot) = match address.split_once('#') {
                    Some((path, spot)) => (path, Some(read_spot(spot))),
                    None => (address.as_str(), None),
                };
                note_of(path).map(|id| Offer::Shown { id: id.0, spot }).into_iter().collect()
            }
            What::Tag { .. } => Vec::new(),
        };
        Ok(Some(Offers { names, all }))
    }

    fn fitting_tags(&self, typed: &str) -> Result<Vec<Offer>, String> {
        let words = Words::new(typed);
        // The tags of most notes come first, and stay in that order among those that fit as well. What is typed
        // already is no choice.
        let tags = self.tags()?;
        let fits = tags.iter().filter(|tag| tag.name != typed).filter_map(|tag| Some((words.fit(&tag.name)?.0, tag)));
        let mut fits: Vec<(u8, &Tag)> = fits.collect();
        fits.sort_by_key(|(fit, _)| *fit);
        Ok(fits.into_iter().take(MOST).map(|(_, tag)| Offer::Tag(tag.clone())).collect())
    }
}

fn read_spot(text: &str) -> Spot {
    match text.strip_prefix('^') {
        Some(name) => Spot::Block(name.trim().to_owned()),
        None => Spot::Heading(text.split('#').map(|part| part.trim().to_owned()).collect()),
    }
}

/// Whether the text at this place counts letter by letter, as in code, so that it holds no links and tags.
fn is_exact(derived: &Derived, at: usize) -> bool {
    let mut start = 0;
    for segment in &derived.segs {
        let end = start + segment.len as usize;
        if at < end {
            let holds = |from: u32, to: u32| start + from as usize <= at && at < start + to as usize;
            let in_node = segment.nodes.iter().any(|node| {
                matches!(node.k, K::Code | K::Front | K::Html) && holds(node.start, node.end)
            });
            return in_node
                || segment.items().iter().any(|item| {
                    matches!(item.k, I::Code | I::Math | I::Comment | I::Url) && holds(item.start, item.end)
                });
        }
        start = end;
    }
    false
}

/// The headings or blocks of the note that is written in, as its text is now.
fn own_spots(note: &NoteId, text: &str, derived: &Derived, kind: SpotKind, typed: &Range<usize>) -> Vec<SpotFound> {
    let all: Vec<SpotFound> = match kind {
        SpotKind::Heading => headings(text, derived)
            .into_iter()
            .map(|one| SpotFound { note: note.clone(), range: one.range, level: one.level, text: one.text, name: None })
            .collect(),
        SpotKind::Block => blocks(text, derived)
            .into_iter()
            .map(|one| {
                // Its name stands at its end, or on a line of its own.
                let end = one.name.as_ref().map_or(one.range.end, |(_, at)| at.start.min(one.range.end));
                SpotFound {
                    note: note.clone(),
                    text: text[one.range.start..end].trim_end().to_owned(),
                    name: one.name.map(|(name, _)| name),
                    range: one.range,
                    level: 0,
                }
            })
            .collect(),
    };
    let is_typed = |spot: &SpotFound| spot.range.start < typed.end && typed.start < spot.range.end;
    all.into_iter().filter(|spot| !spot.text.trim().is_empty() && !is_typed(spot)).collect()
}

/// Without words in the order of the text, otherwise the best first.
fn fitting(spots: Vec<SpotFound>, words: &str) -> Vec<SpotFound> {
    let words = Words::new(words);
    let fit = |spot: &SpotFound| {
        let by_name = spot.name.as_ref().and_then(|name| words.fit(name));
        // A long passage has nearly any letters in this order, so a block needs the words themselves.
        let by_text = words.fit(&spot.text).filter(|fit| spot.level > 0 || fit.0 < 5);
        by_name.into_iter().chain(by_text).min()
    };
    let mut fits: Vec<(Fit, SpotFound)> = spots.into_iter().filter_map(|spot| Some((fit(&spot)?, spot))).collect();
    if !words.is_empty() {
        fits.sort_by_key(|(fit, _)| *fit);
    }
    fits.into_iter().take(MOST).map(|(_, spot)| spot).collect()
}

fn fitting_notes(names: &Names, from: &str, words: &str, is_left_out: impl Fn(&Named) -> bool) -> Vec<Offer> {
    let words = Words::new(words);
    let mut fits: Vec<(Fit, String, Offer)> = Vec::new();
    for named in names.all().iter().filter(|named| !is_left_out(named)) {
        let (id, path) = (&named.id, named.path());
        // A note is seldom linked to itself.
        let later = |(kind, length): Fit| (kind + if id == from { 6 } else { 0 }, length);
        let by_path = || words.fit(&path).map(|(kind, length)| (kind.max(3), length));
        if let Some(fit) = words.fit(&named.title).or_else(by_path) {
            let offer = Offer::Note { id: id.clone(), other: None };
            fits.push((later(fit), path.to_lowercase(), offer));
        }
        let mut own = HashSet::new();
        for other in named.others.iter().filter(|other| own.insert(other.to_lowercase())) {
            if let Some(fit) = words.fit(other).filter(|_| !words.is_empty()) {
                let offer = Offer::Note { id: id.clone(), other: Some(other.clone()) };
                fits.push((later(fit), path.to_lowercase(), offer));
            }
        }
    }
    fits.sort_by(|a, b| {
        // Without words the length says nothing.
        let of = |one: &(Fit, String, Offer)| if words.is_empty() { (one.0 .0, 0) } else { one.0 };
        of(a).cmp(&of(b)).then_with(|| a.1.cmp(&b.1))
    });
    fits.into_iter().take(MOST).map(|(_, _, offer)| offer).collect()
}

impl Offers {
    /// What a choice writes in the note `from`, in the place of `wanted.range`. `block` is the name of a block that had
    /// none. `None`: the note is not there any more, or the block still has no name.
    pub fn text(&self, offer: &Offer, from: &NoteId, wanted: &Wanted, block: Option<&str>, style: Style) -> Option<String> {
        let shown = wanted.shown.as_deref().map(str::trim).filter(|shown| !shown.is_empty());
        let link = |to: &str, spot: Option<&Spot>, shown: Option<&str>, style| {
            write(&self.names, &from.0, to, spot, shown, style)
        };
        let text = match offer {
            Offer::Note { id, other } => link(id, None, shown.or(other.as_deref()), style),
            Offer::Heading(spot) => link(&spot.note.0, Some(&Spot::Heading(vec![spot.text.clone()])), shown, style),
            Offer::Block(spot) => {
                let name = spot.name.as_deref().or(block)?;
                link(&spot.note.0, Some(&Spot::Block(name.to_owned())), shown, style)
            }
            Offer::Shown { id, spot } => link(id, spot.as_ref(), shown, style),
            Offer::Tag(tag) => return Some(format!("#{}", tag.name)),
        }?;
        // A Markdown link has no such sign of its own.
        Some(if wanted.in_table { text.replace('|', "\\|") } else { text })
    }

    /// The same, but still open behind the address, so that a heading or the shown text can be typed there.
    pub fn open_text(&self, offer: &Offer, from: &NoteId) -> Option<String> {
        let wiki = |paths| Style { form: Form::Wiki, paths };
        let link = match offer {
            Offer::Note { id, .. } => write(&self.names, &from.0, id, None, None, wiki(Default::default())),
            Offer::Heading(spot) => {
                let heading = Spot::Heading(vec![spot.text.clone()]);
                write(&self.names, &from.0, &spot.note.0, Some(&heading), None, wiki(Default::default()))
            }
            Offer::Block(SpotFound { note, name: Some(name), .. }) => {
                write(&self.names, &from.0, &note.0, Some(&Spot::Block(name.clone())), None, wiki(Default::default()))
            }
            _ => None,
        }?;
        link.strip_suffix("]]").map(str::to_owned)
    }
}
