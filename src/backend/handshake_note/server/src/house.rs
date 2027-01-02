//! All notes of this backend: which are open, the journal, and what the routes do with them.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use handshake_note_interface::{Actor, By, Entry, Left, NoteError, NoteId, Rebuilt, Tampered};
use handshake_note_parse::Derived;
use handshake_note_sync::place::{self, Piece};
use handshake_note_sync::wire::{NewNote, Opened, Request};
use handshake_note_sync::{document, Document, SharedText};
use tokio::sync::{oneshot, RwLock};

use crate::anchor::{self, Anchors};
use crate::held::Held;
use crate::index::{self, Difference, Rows};
use crate::journal::{self, Journal, Kept};
use crate::log::{self, Made, Record};
use crate::note::{said, Message, No, Note, Safe, Sender, Window};
use crate::order::Order;
use crate::store::{unavailable, Batch, Database, Head, NoteNow, NoteState, Snapshot, Store};

#[derive(Clone)]
pub struct House(Arc<Shared>);

pub struct Shared {
    pub(crate) store: Store,
    pub(crate) anchors: Anchors,
    /// Written from the moment that everything in it has reached the database.
    journal: std::sync::OnceLock<Journal>,
    open: Mutex<HashMap<String, Sender>>,
    windows: Mutex<HashMap<u64, Arc<Window>>>,
    opening: tokio::sync::Mutex<()>,
    /// Names and places are given out one action at a time.
    pub(crate) arranging: tokio::sync::Mutex<()>,
    held: Arc<crate::held::All>,
    /// An action over many notes holds it, so that no note opens halfway.
    pub(crate) gate: Arc<RwLock<()>>,
}

impl std::ops::Deref for House {
    type Target = Shared;
    fn deref(&self) -> &Shared {
        &self.0
    }
}

/// Notes in one transaction when many are made, or indexed again.
const GROUP: usize = 50;

impl House {
    /// Opens the notes. What had only reached the journal when the program ended goes into the database first.
    pub async fn open(database: Arc<dyn Database>, folder: &Path) -> Result<Self, NoteError> {
        std::fs::create_dir_all(folder).map_err(unavailable)?;
        let house = House(Arc::new(Shared {
            store: Store::new(database),
            anchors: Anchors::open(&folder.join("newest-hashes.txt")).map_err(unavailable)?,
            journal: std::sync::OnceLock::new(),
            open: Mutex::default(),
            windows: Mutex::default(),
            opening: tokio::sync::Mutex::default(),
            arranging: tokio::sync::Mutex::default(),
            held: Arc::default(),
            gate: Arc::default(),
        }));
        let path = folder.join("journal.bin");
        let (kept, round) = journal::read(&path).map_err(unavailable)?;
        let mut by_note: BTreeMap<String, Vec<Kept>> = BTreeMap::new();
        for one in kept {
            by_note.entry(one.note.clone()).or_default().push(one);
        }
        for (note, kept) in by_note {
            let sender = house.note(&note).await?;
            for one in kept {
                let _ = sender.send(Message::Again(one));
            }
            house.settle(&sender, false).await?;
        }
        let journal = Journal::start(&path, round).map_err(unavailable)?;
        let _ = house.journal.set(journal);
        let later = house.clone();
        tokio::spawn(async move {
            let caught_up = async { later.catch_up(later.store.behind().await?).await };
            if let Err(error) = caught_up.await {
                tracing::error!(target: "handshake_note", ?error, "the rows of some notes are behind their text");
            }
        });
        Ok(house)
    }

    /// Goes up with every saved change of a text, a title or which notes there are, in any workspace. Only for as long
    /// as the backend runs.
    pub fn revision(&self) -> u64 {
        self.store.revision()
    }

    /// Every note of a workspace and where its log ends.
    pub async fn states(&self, workspace: &str) -> Result<Vec<NoteState>, NoteError> {
        let state = |head: Head| NoteState {
            id: NoteId(head.note),
            folder: head.folder,
            title: head.title,
            number: head.number as u64,
        };
        Ok(self.store.all(workspace).await?.into_iter().map(state).collect())
    }

    /// The saved texts of several notes, read at once. A note that is gone or in another workspace is left out.
    pub async fn texts(&self, workspace: &str, notes: &[NoteId]) -> Result<Vec<NoteNow>, NoteError> {
        self.store.texts(workspace, notes).await
    }

    /// The saved notes of a workspace, kept in memory while they are searched, and whether they are still being read.
    pub async fn held(&self, workspace: &str, patience: Duration) -> Result<(Arc<Vec<Held>>, bool), NoteError> {
        self.held.held(self, workspace, patience).await
    }

    pub(crate) fn journal(&self) -> &Journal {
        self.journal.get().expect("nothing is asked of a note before the journal is there")
    }

    fn opened(&self) -> MutexGuard<'_, HashMap<String, Sender>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn windows(&self) -> MutexGuard<'_, HashMap<u64, Arc<Window>>> {
        self.windows.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn forget(&self, note: &str) {
        self.opened().remove(note);
    }

    /// Forgets the note if that holds while nobody can find it.
    pub(crate) fn forget_if(&self, note: &str, holds: impl FnOnce() -> bool) -> bool {
        let mut open = self.opened();
        let holds = holds();
        if holds {
            open.remove(note);
        }
        holds
    }

    pub(crate) fn is_open(&self, note: &str) -> bool {
        self.opened().contains_key(note)
    }

    pub(crate) fn senders(&self, notes: &[String]) -> Vec<(String, Sender)> {
        let open = self.opened();
        notes.iter().filter_map(|note| Some((note.clone(), open.get(note)?.clone()))).collect()
    }

    async fn note(&self, note: &str) -> Result<Sender, NoteError> {
        let _one = self.opening.lock().await;
        if let Some(sender) = self.opened().get(note) {
            return Ok(sender.clone());
        }
        let _gate = self.gate.read().await;
        let loaded = self.store.load(note, document::fresh_window()).await?;
        if self.store.indexed(note).await? != Some(loaded.head.number) {
            self.store.index(&[note.to_owned()]).await?;
        }
        let sender = Note::start(self.clone(), loaded);
        self.opened().insert(note.to_owned(), sender.clone());
        Ok(sender)
    }

    async fn settle(&self, sender: &Sender, compare: bool) -> Result<(usize, usize), NoteError> {
        let (reply, settled) = oneshot::channel();
        let _ = sender.send(Message::Settle { compare, reply });
        settled.await.map_err(|_| unavailable("The note was closed."))?.map_err(NoteError::Unavailable)
    }

    /// The note, if it is in this workspace.
    pub(crate) async fn head(&self, workspace: &str, note: &str) -> Result<Head, NoteError> {
        let head = self.store.head(note).await?;
        if head.workspace == workspace {
            Ok(head)
        } else {
            Err(NoteError::NotFound)
        }
    }

    pub(crate) async fn open_window(
        &self,
        note: &str,
        login: &Actor,
        may_write: bool,
        again: Option<u64>,
    ) -> Result<Opened, NoteError> {
        // A note that nobody uses may close at the same moment; then it opens anew.
        for _ in 0..3 {
            let (reply, opened) = oneshot::channel();
            let sender = self.note(note).await?;
            let _ = sender.send(Message::Open { login: login.clone(), may_write, again, reply });
            if let Ok(opened) = opened.await {
                return Ok(opened);
            }
        }
        Err(unavailable("The note could not be opened."))
    }

    /// The window of this login at this note.
    pub(crate) fn window(&self, (workspace, note): (&str, &str), window: u64, login: &Actor) -> Option<Arc<Window>> {
        let window = self.windows().get(&window).cloned()?;
        let same = window.workspace == workspace && window.note == note && window.login == *login;
        same.then_some(window)
    }

    pub(crate) async fn requests(&self, note: &str, window: u64, requests: Vec<Request>) -> Result<Safe, No> {
        let sender = self.opened().get(note).cloned().ok_or(No::Gone)?;
        let (reply, taken) = oneshot::channel();
        let _ = sender.send(Message::Requests { window, requests, reply });
        taken.await.map_err(|_| No::Gone)?
    }

    /// Makes notes, a group at a time. A name that a folder has already is left out.
    pub(crate) async fn create(
        &self,
        workspace: &str,
        notes: Vec<NewNote>,
        by: &By,
        what: &str,
    ) -> Result<(Vec<NoteId>, Vec<Left>), NoteError> {
        let _one = self.arranging.lock().await;
        let taken = self.store.all(workspace).await?;
        let mut taken: std::collections::HashSet<(String, String)> =
            taken.into_iter().map(|head| (head.folder.to_lowercase(), head.title.to_lowercase())).collect();
        let (mut made, mut left, mut fresh) = (Vec::new(), Vec::new(), Vec::new());
        for note in notes {
            if taken.insert((note.folder.to_lowercase(), note.title.to_lowercase())) {
                fresh.push(note);
            } else {
                let name = if note.folder.is_empty() { note.title } else { format!("{}/{}", note.folder, note.title) };
                left.push(Left { name, reason: "There is a note with this name already.".to_owned() });
            }
        }
        while !fresh.is_empty() {
            let group: Vec<NewNote> = fresh.drain(..fresh.len().min(GROUP)).collect();
            let (workspace, by, what) = (workspace.to_owned(), by.clone(), what.to_owned());
            let batch = tokio::task::spawn_blocking(move || {
                let mut batch = Batch::default();
                let mut folders: Vec<String> = group.iter().map(|note| note.folder.clone()).collect();
                folders.retain(|folder| !folder.is_empty());
                folders.sort();
                folders.dedup();
                batch.order = (workspace.clone(), Order { folders_kept: folders, ..Order::default() });
                for note in group {
                    add_new(&mut batch, &workspace, fresh_note(), note, &by, &what);
                }
                batch
            });
            let batch = batch.await.map_err(unavailable)?;
            let heads = batch.heads.clone();
            self.store.commit(batch).await.map_err(|why| NoteError::Unavailable(said(why)))?;
            self.anchors.put(heads.iter().map(|head| (head.note.clone(), head.number, head.hash.clone())).collect());
            made.extend(heads.into_iter().map(|head| NoteId(head.note)));
        }
        Ok((made, left))
    }

    pub(crate) async fn history(&self, note: &str, before: Option<u64>, limit: usize) -> Result<Vec<Entry>, NoteError> {
        // What was only just typed belongs to it too, unless the database does not answer.
        let open = self.opened().get(note).cloned();
        if let (None, Some(open)) = (before, open) {
            let _ = tokio::time::timeout(Duration::from_secs(3), self.settle(&open, false)).await;
        }
        let before = before.map_or(i64::MAX >> 11, |before| before as i64);
        let before = before.min(self.store.head(note).await?.number + 1);
        let page = self.store.page(note, before, limit).await?;
        page.iter().map(|record| record.entry().map_err(NoteError::Unavailable)).collect()
    }

    /// The text as it is now, with what was only just typed.
    pub(crate) async fn text(&self, note: &str) -> Result<String, NoteError> {
        Ok(self.now(note).await?.1)
    }

    /// The last entry of the log, and the text after it.
    pub(crate) async fn now(&self, note: &str) -> Result<(i64, String), NoteError> {
        let open = self.opened().get(note).cloned();
        if let Some(sender) = open {
            let (reply, text) = oneshot::channel();
            let _ = sender.send(Message::Read { reply });
            if let Ok(text) = text.await {
                return Ok(text);
            }
        }
        let loaded = self.store.load(note, 1).await?;
        Ok((loaded.head.number, loaded.text))
    }

    pub(crate) async fn text_at(&self, note: &str, entry: u64) -> Result<String, NoteError> {
        let snapshot = self.store.snapshot(note, entry as i64).await?;
        let mut text = snapshot.text;
        let later = self.store.records(note, snapshot.number + 1).await?;
        for record in later.iter().filter(|record| record.number <= entry as i64) {
            let pieces = place::of_splices(&record.splices().map_err(NoteError::Unavailable)?);
            place::apply(&mut text, &pieces);
        }
        Ok(text)
    }

    /// Reads the whole log and compares it with its hashes, with the hash outside the database and with the text.
    pub(crate) async fn check(&self, note: &str) -> Result<Option<Tampered>, NoteError> {
        let anchor = self.anchors.of(note);
        let head = self.store.head(note).await?;
        let log = self.store.records(note, 1).await?;
        let later = self.store.head(note).await?.number;
        let tampered = |(entry, reason): (u64, String)| Tampered { note: NoteId(note.to_owned()), entry, reason };
        if let Some(wrong) = anchor::first_wrong(&log, anchor, (head.number, &head.hash), later) {
            return Ok(Some(tampered(wrong)));
        }
        // The entries are right, so the snapshot has to give the same text as they do.
        let snapshot = self.store.snapshot(note, head.number).await?;
        let wrong = tokio::task::spawn_blocking(move || {
            let differs = |number: i64, reason: &str| Some((number as u64, reason.to_owned()));
            let mut document = Document::new(1 << 41);
            for record in &log {
                if document.take(&record.delta).is_err() {
                    return differs(record.number, "This entry cannot be read.");
                }
                if record.number == snapshot.number {
                    let same = document.text() == snapshot.text
                        && Document::load(&snapshot.state, 1 << 41).is_ok_and(|state| state.text() == snapshot.text);
                    if !same {
                        return differs(record.number, "The text that was kept with this entry is not its text.");
                    }
                }
            }
            None
        });
        Ok(wrong.await.map_err(unavailable)?.map(tampered))
    }

    /// Compares the rows of every note of a workspace with its text and repairs them.
    pub(crate) async fn rebuild(&self, workspace: &str) -> Result<Rebuilt, NoteError> {
        let mut out = Rebuilt::default();
        let notes: Vec<String> = self.store.all(workspace).await?.into_iter().map(|head| head.note).collect();
        for group in notes.chunks(GROUP) {
            // No note opens or closes while its rows are compared.
            let _one = self.opening.lock().await;
            let open = self.senders(group);
            let closed: Vec<String> =
                group.iter().filter(|note| !open.iter().any(|one| one.0 == **note)).cloned().collect();
            let mut done = self.store.index(&closed).await?;
            for (_, sender) in &open {
                let (rows, repaired) = self.settle(sender, true).await?;
                done = (done.0 + rows, done.1 + repaired);
            }
            out.notes += group.len();
            out.rows += done.0;
            out.repaired += done.1;
        }
        Ok(out)
    }

    /// The rows of many notes, a group at a time. A note that is open writes its own.
    pub(crate) async fn catch_up(&self, notes: Vec<String>) -> Result<(), NoteError> {
        for group in notes.chunks(GROUP) {
            let _one = self.opening.lock().await;
            let closed: Vec<String> = group.iter().filter(|note| !self.is_open(note)).cloned().collect();
            if !closed.is_empty() {
                self.store.index(&closed).await?;
            }
        }
        Ok(())
    }
}

pub(crate) fn fresh_note() -> String {
    format!("{:013x}{:x}", log::now(), document::fresh_window())
}

pub(crate) fn add_new(batch: &mut Batch, workspace: &str, note: String, new: NewNote, by: &By, what: &str) {
    let window = document::fresh_window();
    let mut document = Document::new(window);
    let begin = if new.text.is_empty() { Vec::new() } else { vec![Piece::Insert(0, new.text.clone())] };
    let update = document.change(&begin);
    let made = Made {
        at: log::now(),
        by: by.clone(),
        kind: log::START.to_owned(),
        what: what.to_owned(),
        continues: false,
        action: None,
        login: log::login(by),
        window: 0,
        request: 0,
    };
    // The text itself is in the snapshot.
    let record = Record::new(&note, 1, made, update, &[], "");
    let rows = index::rows(&Derived::full(&new.text), &new.text);
    batch.rows.push((workspace.to_owned(), note.clone(), Difference::between(&Rows::new(), &rows)));
    batch.indexed.push((note.clone(), 1, true));
    let state = document.state().into();
    batch.snapshots.push(Snapshot { note: note.clone(), number: 1, text: new.text, state });
    batch.heads.push(Head {
        note,
        workspace: workspace.to_owned(),
        folder: new.folder,
        title: new.title,
        number: 1,
        hash: record.hash.clone(),
        deleted_at: None,
        former: Vec::new(),
    });
    batch.records.push(record);
}
