//! The texts of a workspace in memory, while somebody searches in them: a search word may be any part of a word, which the
//! index of the database cannot find. Only what changed since the last search is read again.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use handshake_note_interface::{NoteError, NoteId};
use handshake_note_parse::Derived;
use tokio::sync::Mutex as Turn;

use crate::store::{unavailable, NoteState};
use crate::House;

/// The texts of a workspace that nobody asked for so long are let go.
const UNUSED: Duration = Duration::from_secs(15 * 60);
/// So many texts are read at once; after each time they can be used.
const AT_ONCE: usize = 250;

/// A note as it was saved last. Clones share the text.
#[derive(Clone)]
pub struct Held {
    pub id: NoteId,
    pub folder: Arc<str>,
    pub title: Arc<str>,
    pub number: u64,
    /// Milliseconds since 1970.
    pub changed_at: i64,
    pub text: Arc<str>,
    derived: Arc<OnceLock<Arc<Derived>>>,
}

impl Held {
    /// Its blocks, tags and so on, made when first asked for and then kept with the text.
    pub fn derived(&self) -> Arc<Derived> {
        self.derived.get_or_init(|| Arc::new(Derived::full(&self.text))).clone()
    }
}

/// The texts of all workspaces that are searched.
#[derive(Default)]
pub struct All(Mutex<HashMap<String, Arc<Shelf>>>);

/// Those of one workspace.
struct Shelf {
    now: Mutex<Now>,
    /// One reads at a time. It has the revision that was read to the end.
    reading: Turn<Option<u64>>,
}

struct Now {
    notes: Arc<Vec<Held>>,
    used: Instant,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl All {
    /// The notes of a workspace, and whether they are still being read. Waits no longer than `patience`; the reading goes
    /// on when nobody waits for it any more.
    pub async fn held(
        self: &Arc<Self>,
        house: &House,
        workspace: &str,
        patience: Duration,
    ) -> Result<(Arc<Vec<Held>>, bool), NoteError> {
        let shelf = self.shelf(workspace);
        let reading = tokio::spawn({
            let (shelf, house, workspace) = (shelf.clone(), house.clone(), workspace.to_owned());
            async move { shelf.read(&house, &workspace).await }
        });
        let still_reading = match tokio::time::timeout(patience, reading).await {
            Ok(done) => {
                done.map_err(unavailable)??;
                false
            }
            Err(_) => true,
        };
        let notes = lock(&shelf.now).notes.clone();
        Ok((notes, still_reading))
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
    async fn read(&self, house: &House, workspace: &str) -> Result<(), NoteError> {
        let mut done = self.reading.lock().await;
        let revision = house.revision();
        if *done == Some(revision) {
            return Ok(());
        }
        let states = house.states(workspace).await?;
        let before = lock(&self.now).notes.clone();
        let before: HashMap<&NoteId, &Held> = before.iter().map(|held| (&held.id, held)).collect();
        let (mut notes, mut missing) = (Vec::with_capacity(states.len()), HashMap::new());
        for state in states {
            match before.get(&state.id).filter(|held| held.number == state.number) {
                // Another name or folder needs no reading.
                Some(&held) => {
                    notes.push(Held { folder: state.folder.into(), title: state.title.into(), ..held.clone() });
                }
                None => {
                    missing.insert(state.id.clone(), state);
                }
            }
        }
        self.show(&notes);
        // The newest first: their ids begin with the time, and they are looked for most.
        let mut wanted: Vec<NoteId> = missing.keys().cloned().collect();
        wanted.sort_by(|one, other| other.cmp(one));
        for wanted in wanted.chunks(AT_ONCE) {
            let texts = house.texts(workspace, wanted).await?;
            notes.extend(texts.into_iter().filter_map(|now| {
                let NoteState { id, folder, title, .. } = missing.remove(&now.id)?;
                Some(Held {
                    id,
                    folder: folder.into(),
                    title: title.into(),
                    number: now.number,
                    changed_at: now.changed_at,
                    text: now.text.into(),
                    derived: Arc::default(),
                })
            }));
            self.show(&notes);
        }
        *done = Some(revision);
        Ok(())
    }

    fn show(&self, notes: &[Held]) {
        lock(&self.now).notes = Arc::new(notes.to_vec());
    }
}
