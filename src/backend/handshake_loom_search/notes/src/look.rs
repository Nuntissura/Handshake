use std::cmp::Reverse;
use std::time::{Duration, Instant};

use handshake_loom_search_query::wire::{Answer, Ask, Hit, Sort};
use handshake_loom_search_query::{Excluded, Found, Query};

use crate::excerpt::excerpts;
use crate::shelf::Kept;

/// After so long a search ends with what it has.
const LONGEST: Duration = Duration::from_secs(10);
/// So many notes are given at once.
const MOST_NOTES: usize = 500;
/// More threads do not help; the memory is the limit then.
const MOST_THREADS: usize = 8;

type Fits<'a> = Vec<(&'a Kept, Found)>;

pub fn look(notes: &[Kept], query: &Query, excluded: &Excluded, ask: &Ask) -> Answer {
    let (mut fits, cut_short) = find(notes, query, excluded);
    sort(&mut fits, ask.sort);
    let places = fits.iter().map(|(_, found)| found.text.len()).sum();
    let answer = Answer { notes: fits.len(), places, cut_short, ..Answer::default() };
    if ask.only_paths {
        return Answer { paths: fits.iter().map(|(kept, _)| kept.note.path().to_owned()).collect(), ..answer };
    }
    let hits = fits.iter().skip(ask.from).take(ask.notes.min(MOST_NOTES));
    let hits = hits.map(|(kept, found)| Hit {
        note: kept.id.0.clone(),
        path: kept.note.path().to_owned(),
        path_marks: found.path.clone(),
        made_at: kept.made_at,
        changed_at: kept.changed_at,
        places: found.text.len(),
        excerpts: excerpts(kept.note.text(), &found.text, ask.more_context),
    });
    Answer { hits: hits.collect(), ..answer }
}

/// The notes that fit, and whether there was not enough time for all.
fn find<'a>(notes: &'a [Kept], query: &Query, excluded: &Excluded) -> (Fits<'a>, bool) {
    let end = Instant::now() + LONGEST;
    let threads = std::thread::available_parallelism().map_or(1, usize::from).min(MOST_THREADS);
    let look = |part: &'a [Kept]| {
        let mut fits = Fits::new();
        for kept in part {
            if Instant::now() > end {
                return (fits, true);
            }
            if !excluded.has(kept.note.path()) {
                fits.extend(query.find(&kept.note).map(|found| (kept, found)));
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
    let name = |kept: &Kept| (kept.note.path()[kept.note.title_at()..].to_lowercase(), kept.note.path().to_owned());
    // First by name, so that what is otherwise equal has a fixed order.
    fits.sort_by_cached_key(|(kept, _)| name(kept));
    match by {
        Sort::Relevance => fits.sort_by_key(|(kept, found)| {
            let in_title = found.path.iter().any(|mark| mark.end > kept.note.title_at());
            Reverse((in_title, found.text.len() + found.path.len()))
        }),
        Sort::NameUp => {}
        Sort::NameDown => fits.reverse(),
        Sort::ChangedNewest => fits.sort_by_key(|(kept, _)| Reverse(kept.changed_at)),
        Sort::ChangedOldest => fits.sort_by_key(|(kept, _)| kept.changed_at),
        Sort::MadeNewest => fits.sort_by_key(|(kept, _)| Reverse(kept.made_at)),
        Sort::MadeOldest => fits.sort_by_key(|(kept, _)| kept.made_at),
    }
}
