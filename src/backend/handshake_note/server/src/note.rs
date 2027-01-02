//! One open note. This task has its document and its log and gives every change its place. Behind it, and never in its
//! way: the journal, the saver (log entries, in groups) and the indexer (derived rows and snapshots, only for entries
//! that are on the disk).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use handshake_note_interface::{Actor, By};
use handshake_note_parse::Derived;
use handshake_note_sync::place::{self, Piece};
use handshake_note_sync::wire::{may_say, Bytes, News, Opened, Remote, Request, What};
use handshake_note_sync::{document, Document, SharedText, Splice};
use tokio::sync::{mpsc, oneshot, watch, Notify};

use crate::house::House;
use crate::index::{self, Difference};
use crate::journal::{Journal, Kept};
use crate::log::{self, Made, Past, Record};
use crate::store::{Batch, Head, Loaded, Move, NotDone, Snapshot};

/// A window that was not heard of for so long is gone; it opens again when it comes back.
const SILENCE: Duration = Duration::from_secs(90);
const NOT_THAT_NAME: &str = "This login cannot write under that name.";
const LOOK_AROUND: Duration = Duration::from_secs(30);
/// How long a window waits for news in one request.
const LISTEN: Duration = Duration::from_secs(25);
const SNAPSHOT_EVERY: usize = 200;
/// Between two groups of derived rows, so that typing makes few commits.
const ROWS_PAUSE: Duration = Duration::from_millis(1500);
/// From so many changes at once, parsing the whole text is less work.
const MANY: usize = 40;

/// A window at the backend.
pub(crate) struct Window {
    pub workspace: String,
    pub note: String,
    pub login: Actor,
    state: Mutex<Listening>,
    wake: Notify,
}

struct Listening {
    news: VecDeque<Remote>,
    number: u64,
    heard: Instant,
    gone: bool,
}

impl Window {
    fn new(workspace: &str, note: &str, login: Actor) -> Arc<Self> {
        let state = Listening { news: VecDeque::new(), number: 0, heard: Instant::now(), gone: false };
        let (workspace, note) = (workspace.to_owned(), note.to_owned());
        Arc::new(Window { workspace, note, login, state: Mutex::new(state), wake: Notify::new() })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, Listening> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn tell(&self, update: &[u8], by: &By) {
        let mut state = self.state();
        state.number += 1;
        let number = state.number;
        state.news.push_back(Remote { number, update: Bytes(update.to_vec()), by: by.clone() });
        drop(state);
        self.wake.notify_one();
    }

    /// The news after one that the window has. Nothing when the window is gone.
    pub async fn news(&self, after: u64) -> Option<News> {
        let until = tokio::time::Instant::now() + LISTEN;
        loop {
            {
                let mut state = self.state();
                state.heard = Instant::now();
                if state.gone {
                    return None;
                }
                while state.news.front().is_some_and(|news| news.number <= after) {
                    state.news.pop_front();
                }
                if !state.news.is_empty() {
                    return Some(News { news: state.news.iter().take(256).cloned().collect() });
                }
            }
            if tokio::time::timeout_at(until, self.wake.notified()).await.is_err() {
                return Some(News { news: Vec::new() });
            }
        }
    }

    pub fn heard(&self) {
        self.state().heard = Instant::now();
    }

    pub fn leave(&self) {
        self.state().gone = true;
        self.wake.notify_one();
    }

    fn is_gone(&self) -> bool {
        let state = self.state();
        state.gone || state.heard.elapsed() > SILENCE
    }
}

/// Why a request was not carried out.
pub(crate) enum No {
    /// The window has to open again.
    Gone,
    /// The request itself is wrong and stays wrong.
    Wrong(&'static str),
}

/// Answers when everything up to a request is safe.
pub(crate) struct Safe {
    pub request: u64,
    journal: oneshot::Receiver<()>,
    /// A change that was too large for the journal is safe when this entry is in the database.
    entry: Option<(i64, watch::Receiver<i64>)>,
}

impl Safe {
    pub async fn wait(self) -> Result<u64, ()> {
        if let Some((number, mut saved)) = self.entry {
            saved.wait_for(|last| *last >= number).await.map_err(drop)?;
        }
        self.journal.await.map_err(drop)?;
        Ok(self.request)
    }
}

/// What another part of the backend needs to add an entry of its own, while this note waits.
pub(crate) struct Held {
    pub text: String,
    pub state: Vec<u8>,
    pub head: Head,
}

pub(crate) struct Added {
    pub record: Record,
    pub splices: Vec<Splice>,
}

pub(crate) enum Message {
    Open {
        login: Actor,
        may_write: bool,
        again: Option<u64>,
        reply: oneshot::Sender<Opened>,
    },
    Requests {
        window: u64,
        requests: Vec<Request>,
        reply: oneshot::Sender<Result<Safe, No>>,
    },
    Read {
        reply: oneshot::Sender<(i64, String)>,
    },
    /// From the journal, of before the program ended.
    Again(Kept),
    Hold {
        reply: oneshot::Sender<Held>,
        go: oneshot::Receiver<Option<Added>>,
    },
    /// The note was deleted or put back. Its windows open it again and learn whether they may write.
    Lock(bool),
    /// Everything of this note reaches the database, and its rows are compared with its text when `compare` is set.
    Settle {
        compare: bool,
        reply: oneshot::Sender<Result<(usize, usize), String>>,
    },
}

pub(crate) type Sender = mpsc::UnboundedSender<Message>;

struct ToSave {
    record: Record,
    journaled: bool,
}

enum ToIndex {
    Change { number: i64, splices: Vec<Splice>, state: Option<Vec<u8>> },
    Settle { compare: bool, reply: oneshot::Sender<Result<(usize, usize), String>> },
}

pub(crate) struct Note {
    house: House,
    head: Head,
    /// A deleted note can only be read.
    locked: bool,
    document: Document,
    text: String,
    since_snapshot: usize,
    windows: HashMap<u64, Arc<Window>>,
    /// The last request of every window that has its place in the log.
    requests: HashMap<u64, u64>,
    owners: HashMap<u64, String>,
    /// Whether the two lists above also hold the windows of before this note was opened.
    knows_earlier: bool,
    /// The log from number `past_from` on, as undo needs it. What is before it is read when an undo needs it.
    past: VecDeque<Past>,
    past_from: i64,
    save: mpsc::UnboundedSender<ToSave>,
    index: mpsc::UnboundedSender<ToIndex>,
    saved: watch::Sender<i64>,
}

impl Note {
    pub fn start(house: House, loaded: Loaded) -> Sender {
        let Loaded { document, text, head, since } = loaded;
        let (sender, messages) = mpsc::unbounded_channel();
        let (save, to_save) = mpsc::unbounded_channel();
        let (to_index, index) = mpsc::unbounded_channel();
        let saved = watch::Sender::new(head.number);
        tokio::spawn(save_all(house.clone(), head.clone(), to_save, saved.clone()));
        tokio::spawn(index_all(house.clone(), head.clone(), text.clone(), index, saved.subscribe()));
        let note = Note {
            house,
            locked: head.deleted_at.is_some(),
            document,
            text,
            since_snapshot: since,
            windows: HashMap::new(),
            requests: HashMap::new(),
            owners: HashMap::new(),
            knows_earlier: false,
            past: VecDeque::new(),
            past_from: head.number + 1,
            head,
            save,
            index: to_index,
            saved,
        };
        tokio::spawn(note.run(messages));
        sender
    }

    async fn run(mut self, mut messages: mpsc::UnboundedReceiver<Message>) {
        loop {
            match tokio::time::timeout(LOOK_AROUND, messages.recv()).await {
                Ok(Some(message)) => {
                    if let Err(why) = self.take(message).await {
                        let note = &self.head.note;
                        tracing::error!(target: "handshake_note", note, why, "an open note stops");
                        // The windows open it again, from what is safe.
                        self.house.forget(note);
                        self.windows.values().for_each(|window| window.leave());
                        return;
                    }
                }
                Ok(None) => return,
                Err(_) => {
                    self.look_around();
                    if self.windows.is_empty() && self.settle(false).await.is_ok() {
                        // Nobody can send a message any more once the house has forgotten this note.
                        if self.house.forget_if(&self.head.note, || messages.is_empty()) {
                            return;
                        }
                    }
                }
            }
        }
    }

    fn look_around(&mut self) {
        self.windows.retain(|id, window| {
            let gone = window.is_gone();
            if gone {
                window.leave();
                self.house.windows().remove(id);
            }
            !gone
        });
    }

    async fn settle(&mut self, compare: bool) -> Result<(usize, usize), String> {
        let (reply, settled) = oneshot::channel();
        let _ = self.index.send(ToIndex::Settle { compare, reply });
        settled.await.map_err(|_| "the rows of the note are not written any more".to_owned())?
    }

    async fn take(&mut self, message: Message) -> Result<(), String> {
        match message {
            Message::Open { login, may_write, again, reply } => {
                if again.is_some() {
                    self.learn_earlier().await?;
                }
                // Its own id again, unless another login had it.
                let id = again.filter(|id| self.owners.get(id).is_none_or(|owner| *owner == log::login_name(&login)));
                let id = id.unwrap_or_else(document::fresh_window);
                self.owners.insert(id, log::login_name(&login));
                let window = Window::new(&self.head.workspace, &self.head.note, login);
                if let Some(old) = self.windows.insert(id, window.clone()) {
                    old.leave();
                }
                self.house.windows().insert(id, window);
                let saved = self.requests.get(&id).copied().unwrap_or(0);
                let state = Bytes(self.document.state());
                let _ = reply.send(Opened { window: id, state, saved, may_write: may_write && !self.locked });
            }
            Message::Read { reply } => {
                let _ = reply.send((self.head.number, self.text.clone()));
            }
            Message::Requests { window, requests, reply } => {
                let _ = reply.send(self.requests_of(window, requests).await?);
            }
            Message::Again(Kept { made, update, .. }) => {
                self.learn_earlier().await?;
                if self.requests.get(&made.window).is_none_or(|last| *last < made.request) {
                    self.accept(made, update.0, None, 0, false)?;
                }
            }
            Message::Hold { reply, go } => {
                let number = self.head.number;
                self.saved.subscribe().wait_for(|last| *last >= number).await.map_err(|error| error.to_string())?;
                let held = Held { text: self.text.clone(), state: self.document.state(), head: self.head.clone() };
                let _ = reply.send(held);
                if let Ok(Some(Added { record, splices })) = go.await {
                    self.document.take(&record.delta).map_err(|fault| fault.0)?;
                    place::apply(&mut self.text, &place::of_splices(&splices));
                    self.saved.send_replace(record.number);
                    self.follow(record, splices, None, 0)?;
                }
            }
            Message::Lock(locked) => {
                self.locked = locked;
                for (id, window) in self.windows.drain() {
                    window.leave();
                    self.house.windows().remove(&id);
                }
            }
            Message::Settle { compare, reply } => {
                let _ = reply.send(self.settle(compare).await);
            }
        }
        Ok(())
    }

    async fn learn_earlier(&mut self) -> Result<(), String> {
        if !self.knows_earlier {
            let earlier = self.house.store.requests(&self.head.note).await.map_err(|error| format!("{error:?}"))?;
            for (window, request, login) in earlier {
                let last = self.requests.entry(window).or_default();
                *last = request.max(*last);
                self.owners.entry(window).or_insert(login);
            }
            self.knows_earlier = true;
        }
        Ok(())
    }

    async fn requests_of(&mut self, id: u64, requests: Vec<Request>) -> Result<Result<Safe, No>, String> {
        let Some(window) = self.windows.get(&id) else { return Ok(Err(No::Gone)) };
        window.heard();
        if self.locked {
            return Ok(Err(No::Wrong("This note was deleted.")));
        }
        let login = window.login.clone();
        let mut large = None;
        for Request { number, what } in requests {
            let last = self.requests.get(&id).copied().unwrap_or(0);
            if number <= last {
                continue;
            }
            if number != last + 1 {
                return Ok(Err(No::Gone));
            }
            match what {
                What::Change { update, by, what, continues } => {
                    if !may_say(&login, &by) {
                        return Ok(Err(No::Wrong(NOT_THAT_NAME)));
                    }
                    match Document::is_only_of(&update.0, id) {
                        Ok(true) => {}
                        _ => return Ok(Err(No::Wrong("The change is not one of this window."))),
                    }
                    let made = Made {
                        at: log::now(),
                        by,
                        kind: log::CHANGE.to_owned(),
                        what,
                        continues,
                        action: None,
                        login: login.clone(),
                        window: id,
                        request: number,
                    };
                    if !Journal::fits(&update.0) {
                        large = Some(self.head.number + 1);
                    }
                    self.accept(made, update.0, None, id, true)?;
                }
                What::Undo { ref who } | What::Redo { ref who } => {
                    if !may_say(&login, &By { author: who.clone(), accepted_by: None }) {
                        return Ok(Err(No::Wrong(NOT_THAT_NAME)));
                    }
                    let redo = matches!(what, What::Redo { .. });
                    self.take_back(who, redo, (&login, id, number)).await?
                }
            }
        }
        let (done, journal) = oneshot::channel();
        self.house.journal().when_safe(Box::new(move || {
            let _ = done.send(());
        }));
        let request = self.requests.get(&id).copied().unwrap_or(0);
        Ok(Ok(Safe { request, journal, entry: large.map(|number| (number, self.saved.subscribe())) }))
    }

    async fn take_back(
        &mut self,
        who: &Actor,
        redo: bool,
        (login, window, request): (&Actor, u64, u64),
    ) -> Result<(), String> {
        self.requests.insert(window, request);
        if self.past_from > 2 {
            // The first entry is the text that the note began with; it cannot be taken back.
            let until = self.past_from;
            self.saved.subscribe().wait_for(|last| *last >= until - 1).await.map_err(|error| error.to_string())?;
            let earlier = self.house.store.records(&self.head.note, 2).await.map_err(|error| format!("{error:?}"))?;
            for record in earlier.iter().filter(|record| record.number < until).rev() {
                self.past.push_front(record.past()?);
            }
            self.past_from = 2;
        }
        let past = self.past.make_contiguous();
        let Some(start) = log::step(past, who, redo) else { return Ok(()) };
        let pieces = place::net(&self.text, &log::taking_back(past, start, who));
        let (kind, what) = if redo { (log::REDO, "Redo") } else { (log::UNDO, "Undo") };
        let made = Made {
            at: log::now(),
            by: By { author: who.clone(), accepted_by: None },
            kind: kind.to_owned(),
            what: what.to_owned(),
            continues: false,
            action: None,
            login: login.clone(),
            window,
            request,
        };
        let update = self.document.change(&pieces);
        // The window that asked has to hear of it too, because it did not change its own text.
        self.accept(made, update, Some(pieces), 0, true)
    }

    /// Gives a change its place in the log. `pieces` are given when the document has the change already.
    fn accept(
        &mut self,
        made: Made,
        update: Vec<u8>,
        pieces: Option<Vec<Piece>>,
        from: u64,
        keep: bool,
    ) -> Result<(), String> {
        let pieces = match pieces {
            Some(pieces) => pieces,
            None => self.document.take(&update).map_err(|fault| fault.0)?,
        };
        let splices = place::splice(&mut self.text, &pieces);
        // First into the journal, so that nobody builds on a change that it does not know.
        let journaled = keep && Journal::fits(&update);
        if journaled {
            let kept = Kept { note: self.head.note.clone(), made: made.clone(), update: Bytes(update.clone()) };
            self.house.journal().keep(kept);
        }
        self.requests.insert(made.window, made.request);
        let record = Record::new(&self.head.note, self.head.number + 1, made, update, &splices, &self.head.hash);
        self.follow(record, splices, Some(journaled), from)
    }

    /// The log goes on with this entry, which is in the text already. `journaled` is given when it has to be saved.
    fn follow(
        &mut self,
        record: Record,
        splices: Vec<Splice>,
        journaled: Option<bool>,
        from: u64,
    ) -> Result<(), String> {
        let by = record.by();
        for (_, window) in self.windows.iter().filter(|(id, _)| **id != from) {
            window.tell(&record.delta, &by);
        }
        self.head.number = record.number;
        self.head.hash = record.hash.clone();
        self.past.push_back(Past {
            login: log::login(&by),
            kind: record.kind.clone(),
            continues: record.continues,
            splices: splices.clone(),
        });
        self.since_snapshot += 1;
        let state = (self.since_snapshot >= SNAPSHOT_EVERY).then(|| {
            self.since_snapshot = 0;
            self.document.state()
        });
        let number = record.number;
        if let Some(journaled) = journaled {
            self.save.send(ToSave { record, journaled }).map_err(|_| "the note is not saved any more".to_owned())?;
        }
        let _ = self.index.send(ToIndex::Change { number, splices, state });
        Ok(())
    }
}

/// Writes whatever waits as one transaction, over and over. Until it succeeds the changes stay in the journal.
async fn save_all(house: House, head: Head, mut queue: mpsc::UnboundedReceiver<ToSave>, saved: watch::Sender<i64>) {
    let note = head.note;
    while let Some(first) = queue.recv().await {
        let mut records = vec![first];
        while records.len() < 5000 {
            let Ok(next) = queue.try_recv() else { break };
            records.push(next);
        }
        let in_journal = records.iter().filter(|one| one.journaled);
        let in_journal: Vec<(u64, u64)> =
            in_journal.map(|one| (one.record.window as u64, one.record.request as u64)).collect();
        let records: Vec<Record> = records.into_iter().map(|one| one.record).collect();
        let (from, last) = (records[0].number - 1, records[records.len() - 1].clone());
        let to = Move { note: note.clone(), from, to: last.number, hash: last.hash.clone() };
        let batch = Batch { moves: vec![to], records, ..Batch::default() };
        let mut round = 0;
        while let Err(why) = house.store.commit(batch.clone()).await {
            // The answer may have been lost after the transaction was done.
            if house.store.head(&note).await.is_ok_and(|head| head.hash == last.hash) {
                break;
            }
            round += 1;
            tracing::error!(target: "handshake_note", note, round, ?why, "a note is not in the database yet");
            tokio::time::sleep(Duration::from_secs(round.min(10))).await;
        }
        saved.send_replace(last.number);
        // What comes from the journal at the start is not written there again, and there is no journal yet.
        if !in_journal.is_empty() {
            house.journal().reached(in_journal.into_iter());
        }
        house.anchors.put(vec![(note.clone(), last.number, last.hash)]);
    }
}

struct Indexed {
    derived: Derived,
    text: String,
    rows: index::Rows,
}

/// Derived rows and snapshots. They can be built again at any time.
async fn index_all(
    house: House,
    head: Head,
    text: String,
    mut queue: mpsc::UnboundedReceiver<ToIndex>,
    mut saved: watch::Receiver<i64>,
) {
    let (note, workspace) = (head.note, head.workspace);
    let first = tokio::task::spawn_blocking(move || {
        let derived = Derived::full(&text);
        Indexed { rows: index::rows(&derived, &text), derived, text }
    });
    let Ok(mut state) = first.await else { return };
    while let Some(first) = queue.recv().await {
        let (mut changes, mut settle, mut snapshot, mut last) = (Vec::new(), None, None, None);
        let mut next = Some(first);
        while let Some(job) = next {
            match job {
                ToIndex::Change { number, splices, state } => {
                    changes.extend(splices);
                    last = Some(number);
                    if state.is_some() {
                        snapshot = state;
                        break;
                    }
                }
                ToIndex::Settle { compare, reply } => {
                    settle = Some((compare, reply));
                    break;
                }
            }
            next = queue.try_recv().ok();
        }
        if let Some(number) = last {
            let work = tokio::task::spawn_blocking(move || {
                let difference = state.follow(&changes);
                (state, difference)
            });
            let Ok((followed, difference)) = work.await else { return };
            state = followed;
            let mut batch = Batch {
                rows: vec![(workspace.clone(), note.clone(), difference)],
                indexed: vec![(note.clone(), number, false)],
                ..Batch::default()
            };
            if let Some(bytes) = snapshot {
                let text = state.text.clone();
                batch.snapshots.push(Snapshot { note: note.clone(), number, text, state: bytes.into() });
            }
            if saved.wait_for(|last| *last >= number).await.is_err() {
                return;
            }
            while let Err(why) = house.store.commit(batch.clone()).await {
                // Perhaps it was done after all; then the rows are there, and the whole note is compared instead.
                tracing::error!(target: "handshake_note", note, ?why, "the rows of a note are not written yet");
                tokio::time::sleep(Duration::from_secs(5)).await;
                batch.rows.clear();
                let Ok(stored) = house.store.rows(&note).await else { continue };
                batch.rows.push((workspace.clone(), note.clone(), Difference::between(&stored, &state.rows)));
                if let Ok(newest) = house.store.snapshot(&note, number).await {
                    batch.snapshots.retain(|one| one.number != newest.number);
                }
            }
        }
        match settle {
            Some((true, reply)) => {
                let compared = async {
                    let stored = house.store.rows(&note).await.map_err(|error| format!("{error:?}"))?;
                    let difference = Difference::between(&stored, &state.rows);
                    let counts = (state.rows.len(), difference.len());
                    let rows = vec![(workspace.clone(), note.clone(), difference)];
                    let batch = Batch { rows, ..Batch::default() };
                    house.store.commit(batch).await.map_err(|why| format!("{why:?}"))?;
                    Ok(counts)
                };
                let _ = reply.send(compared.await);
            }
            Some((false, reply)) => {
                let _ = reply.send(Ok((state.rows.len(), 0)));
            }
            None => tokio::time::sleep(ROWS_PAUSE).await,
        }
    }
}

impl Indexed {
    fn follow(&mut self, changes: &[Splice]) -> Difference {
        let (old_text, old) = (self.text.clone(), self.derived.clone());
        for splice in changes {
            self.text.replace_range(splice.pos..splice.pos + splice.removed.len(), &splice.inserted);
            if changes.len() <= MANY {
                self.derived.edit(&self.text, splice.pos, splice.removed.len(), splice.inserted.len());
            }
        }
        if changes.len() <= MANY {
            return index::follow(&mut self.rows, (&old, &old_text), (&self.derived, &self.text));
        }
        self.derived = Derived::full(&self.text);
        let rows = index::rows(&self.derived, &self.text);
        let difference = Difference::between(&self.rows, &rows);
        self.rows = rows;
        difference
    }
}

/// What a save that did not happen means for the one who asked.
pub(crate) fn said(why: NotDone) -> String {
    match why {
        NotDone::Moved => "Someone changed these notes at the same moment.".to_owned(),
        NotDone::Failed(why) => why,
    }
}
