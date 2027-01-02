//! The notes of the workspaces that are searched. Only what changed since the last search is read again.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use handshake_loom_search_query::Note;
use handshake_note_interface::NoteId;
use handshake_note_server::{House, NoteState};
use tokio::sync::Mutex as Turn;

/// The texts of a workspace that nobody searched for so long are let go.
const UNUSED: Duration = Duration::from_secs(15 * 60);
/// So many texts are read at once; after each time a search can look in them.
const AT_ONCE: usize = 250;

#[derive(Clone)]
pub struct Kept {
    pub id: NoteId,
    pub made_at: i64,
    pub changed_at: i64,
    pub note: Note,
    number: u64,
}

type Notes = Arc<Vec<Kept>>;

#[derive(Default)]
pub struct Shelves(Mutex<HashMap<String, Arc<Shelf>>>);

struct Shelf {
    now: Mutex<Now>,
    /// One reads at a time. It has the revision that was read to the end.
    reading: Turn<Option<u64>>,
}

struct Now {
    notes: Notes,
    used: Instant,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shelves {
    /// The notes, and whether they are still being read. That goes on when nobody waits for it any more.
    pub async fn notes(self: &Arc<Self>, house: House, workspace: &str, patience: Duration) -> Result<(Notes, bool), String> {
        let shelf = self.shelf(workspace);
        let reading = tokio::spawn({
            let (shelf, workspace) = (shelf.clone(), workspace.to_owned());
            async move { shelf.read(&house, &workspace).await }
        });
        let loading = match tokio::time::timeout(patience, reading).await {
            Ok(done) => {
                done.map_err(|error| error.to_string())??;
                false
            }
            Err(_) => true,
        };
        let notes = lock(&shelf.now).notes.clone();
        Ok((notes, loading))
    }

    fn shelf(self: &Arc<Self>, workspace: &str) -> Arc<Shelf> {
        let mut shelves = lock(&self.0);
        if let Some(shelf) = shelves.get(workspace) {
            lock(&shelf.now).used = Instant::now();
            return shelf.clone();
        }
        let now = Now { notes: Arc::default(), used: Instant::now() };
        let shelf = Arc::new(Shelf { now: Mutex::new(now), reading: Turn::new(None) });
        shelves.insert(workspace.to_owned(), shelf.clone());
        tokio::spawn(self.clone().let_go(workspace.to_owned(), shelf.clone()));
        shelf
    }

    async fn let_go(self: Arc<Self>, workspace: String, shelf: Arc<Shelf>) {
        loop {
            let used = lock(&shelf.now).used;
            tokio::time::sleep_until((used + UNUSED).into()).await;
            let mut shelves = lock(&self.0);
            if lock(&shelf.now).used == used {
                shelves.remove(&workspace);
                return;
            }
        }
    }
}

impl Shelf {
    async fn read(&self, house: &House, workspace: &str) -> Result<(), String> {
        let mut done = self.reading.lock().await;
        let revision = house.revision();
        if *done == Some(revision) {
            return Ok(());
        }
        let states = house.states(workspace).await.map_err(|error| format!("{error:?}"))?;
        let before = lock(&self.now).notes.clone();
        let before: HashMap<&NoteId, &Kept> = before.iter().map(|kept| (&kept.id, kept)).collect();
        let (mut notes, mut missing) = (Vec::with_capacity(states.len()), HashMap::new());
        for state in states {
            match before.get(&state.id).filter(|kept| kept.number == state.number) {
                Some(kept) => notes.push(Kept { note: kept.note.renamed(&state.folder, &state.title), ..(*kept).clone() }),
                None => {
                    missing.insert(state.id.clone(), state);
                }
            }
        }
        self.show(&notes);
        // The newest first: they are looked for most.
        let mut wanted: Vec<NoteId> = missing.keys().cloned().collect();
        wanted.sort_by(|one, other| other.cmp(one));
        for wanted in wanted.chunks(AT_ONCE) {
            let texts = house.texts(workspace, wanted).await.map_err(|error| format!("{error:?}"))?;
            notes.extend(texts.into_iter().filter_map(|now| {
                let NoteState { id, folder, title, .. } = missing.remove(&now.id)?;
                let note = Note::new(&folder, &title, now.text);
                Some(Kept { made_at: made_at(&id), id, changed_at: now.changed_at, note, number: now.number })
            }));
            self.show(&notes);
        }
        *done = Some(revision);
        Ok(())
    }

    fn show(&self, notes: &[Kept]) {
        lock(&self.now).notes = Arc::new(notes.to_vec());
    }
}

/// The id of a note begins with the time it was made.
fn made_at(id: &NoteId) -> i64 {
    id.0.get(..13).and_then(|time| i64::from_str_radix(time, 16).ok()).unwrap_or(0)
}
