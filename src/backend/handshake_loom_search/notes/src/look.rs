use std::cmp::Reverse;
use std::time::{Duration, Instant};

use handshake_loom_search_query::wire::{Answer, Ask, Hit, Sort};
use handshake_loom_search_query::{Excluded, Found, Note, Query};
use handshake_note_server::Held;

use crate::excerpt::excerpts;

/// After so long a search ends with what it has.
const LONGEST: Duration = Duration::from_secs(10);
/// So many notes are given at once.
const MOST_NOTES: usize = 500;
/// More threads do not help; the memory is the limit then.
const MOST_THREADS: usize = 8;

struct Fit<'a> {
    held: &'a Held,
    /// `folder/title.md`.
    path: String,
    title_at: usize,
    found: Found,
}

type Fits<'a> = Vec<Fit<'a>>;

pub fn look(notes: &[Held], query: &Query, excluded: &Excluded, ask: &Ask) -> Answer {
    let (mut fits, cut_short) = find(notes, query, excluded);
    sort(&mut fits, ask.sort);
    let places = fits.iter().map(|fit| fit.found.text.len()).sum();
    let answer = Answer { notes: fits.len(), places, cut_short, ..Answer::default() };
    if ask.only_paths {
        return Answer { paths: fits.iter().map(|fit| fit.path.clone()).collect(), ..answer };
    }
    let hits = fits.iter().skip(ask.from).take(ask.notes.min(MOST_NOTES));
    let hits = hits.map(|Fit { held, path, found, .. }| Hit {
        note: held.id.0.clone(),
        path: path.clone(),
        path_marks: found.path.clone(),
        made_at: made_at(held),
        changed_at: held.changed_at,
        places: found.text.len(),
        excerpts: excerpts(&held.text, &found.text, ask.more_context),
    });
    Answer { hits: hits.collect(), ..answer }
}

/// The notes that fit, and whether there was not enough time for all.
fn find<'a>(notes: &'a [Held], query: &Query, excluded: &Excluded) -> (Fits<'a>, bool) {
    let end = Instant::now() + LONGEST;
    let threads = std::thread::available_parallelism().map_or(1, usize::from).min(MOST_THREADS);
    let look = |part: &'a [Held]| {
        let mut fits = Fits::new();
        for held in part {
            if Instant::now() > end {
                return (fits, true);
            }
            let derived = || held.derived();
            let note = Note::new(&held.folder, &held.title, &held.text, &derived);
            let (path, title_at) = (note.path(), note.title_at());
            if !excluded.has(path) {
                fits.extend(query.find(&note).map(|found| Fit { held, path: path.to_owned(), title_at, found }));
            }
        }
        (fits, false)
    };
    let mut all = (Fits::new(), false);
    std::thread::scope(|scope| {
        let parts = notes.chunks(notes.len().div_ceil(threads).max(1));
        let parts: Vec<_> = parts.map(|part| scope.spawn(move || look(part))).collect();
        for part in parts {
            let (fits, cut_short) = part.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            all.0.extend(fits);
            all.1 |= cut_short;
        }
    });
    all
}

fn sort(fits: &mut Fits, by: Sort) {
    // First by name, so that what is otherwise equal has a fixed order.
    fits.sort_by_cached_key(|fit| (fit.path[fit.title_at..].to_lowercase(), fit.path.clone()));
    match by {
        Sort::Relevance => fits.sort_by_key(|Fit { title_at, found, .. }| {
            let in_title = found.path.iter().any(|mark| mark.end > *title_at);
            Reverse((in_title, found.text.len() + found.path.len()))
        }),
        Sort::NameUp => {}
        Sort::NameDown => fits.reverse(),
        Sort::ChangedNewest => fits.sort_by_key(|fit| Reverse(fit.held.changed_at)),
        Sort::ChangedOldest => fits.sort_by_key(|fit| fit.held.changed_at),
        Sort::MadeNewest => fits.sort_by_key(|fit| Reverse(made_at(fit.held))),
        Sort::MadeOldest => fits.sort_by_key(|fit| made_at(fit.held)),
    }
}

/// The id of a note begins with the time it was made, in 13 digits.
fn made_at(held: &Held) -> i64 {
    held.id.0.get(..13).and_then(|time| i64::from_str_radix(time, 16).ok()).unwrap_or(0)
}
