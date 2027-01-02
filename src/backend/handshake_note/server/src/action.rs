//! One action over many notes. The entries of all of them are saved in one transaction, so for all or for none; the
//! derived rows follow in groups. Typing in a note goes on meanwhile.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use handshake_note_interface::{Acted, Actor, By, Left, NoteError};
use handshake_note_parse::{Derived, I};
use handshake_note_sync::place::{self, both, Piece};
use handshake_note_sync::{document, Document, SharedText, Splice};
use tokio::sync::oneshot;

use crate::house::House;
use crate::index::link_name;
use crate::log::{self, Made, Record};
use crate::note::{said, Added, Held, Message};
use crate::store::{unavailable, Action, Batch, Head, Loaded, Move, NotDone};

/// Notes that are read at the same time.
const AT_ONCE: usize = 12;

/// What the action does in one note.
#[derive(Default)]
pub(crate) struct Work {
    pub pieces: Vec<Piece>,
    pub places: usize,
    pub left: Vec<Left>,
}

pub(crate) struct Plan {
    pub id: String,
    pub by: By,
    pub row: Action,
    pub retitle: Option<(String, String)>,
    /// For a note, the entry after which its later entries matter to the work.
    pub since: HashMap<String, i64>,
}

struct Ready {
    record: Record,
    splices: Vec<Splice>,
    places: usize,
    left: Vec<Left>,
}

/// Says what to do in a note: its head, its text, what the text consists of, and the later entries.
pub(crate) type Worker = dyn Fn(&Head, &str, &Derived, &[Record]) -> Result<Work, String> + Send + Sync;

fn prepare(
    plan: &Plan,
    worker: &Worker,
    held: Held,
    later: &[Record],
    window: u64,
) -> Result<Result<Ready, Vec<Left>>, NoteError> {
    let Held { mut text, state, head } = held;
    let Work { pieces, places, left } =
        worker(&head, &text, &Derived::full(&text), later).map_err(NoteError::Unavailable)?;
    if pieces.is_empty() {
        return Ok(Err(left));
    }
    let mut document = Document::load(&state, window).map_err(|fault| unavailable(fault.0))?;
    let update = document.change(&pieces);
    let splices = place::splice(&mut text, &pieces);
    let made = Made {
        at: plan.row.at,
        by: plan.by.clone(),
        kind: log::ACTION.to_owned(),
        what: plan.row.what.clone(),
        continues: false,
        action: Some(plan.id.clone()),
        login: log::login(&plan.by),
        window: 0,
        request: 0,
    };
    let record = Record::new(&head.note, head.number + 1, made, update, &splices, &head.hash);
    Ok(Ok(Ready { record, splices, places, left }))
}

async fn later(house: &House, plan: &Plan, note: &str) -> Result<Vec<Record>, NoteError> {
    match plan.since.get(note) {
        Some(since) => house.store.records(note, since + 1).await,
        None => Ok(Vec::new()),
    }
}

pub(crate) async fn act(
    house: &House,
    notes: Vec<String>,
    plan: Plan,
    worker: Arc<Worker>,
) -> Result<Acted, NoteError> {
    let plan = Arc::new(plan);
    // One id for the whole action: no note knows it yet.
    let window = document::fresh_window();
    let mut ready: BTreeMap<String, Ready> = BTreeMap::new();
    let mut untouched: BTreeMap<String, Vec<Left>> = BTreeMap::new();
    let mut todo = notes.clone();
    let mut done = loop {
        let mut reading = tokio::task::JoinSet::new();
        let mut queue = std::mem::take(&mut todo).into_iter();
        loop {
            while reading.len() < AT_ONCE {
                let Some(note) = queue.next() else { break };
                let (house, plan, worker) = (house.clone(), plan.clone(), worker.clone());
                reading.spawn(async move {
                    let Loaded { document, text, head, .. } = house.store.load(&note, window).await?;
                    let later = later(&house, &plan, &note).await?;
                    let work = tokio::task::spawn_blocking(move || {
                        let held = Held { text, state: document.state(), head };
                        prepare(&plan, &*worker, held, &later, window)
                    });
                    Ok::<_, NoteError>((note, work.await.map_err(unavailable)??))
                });
            }
            let Some(one) = reading.join_next().await else { break };
            let (note, work) = one.map_err(unavailable)??;
            put(&mut ready, &mut untouched, note, work);
        }
        // From here no note opens, and the open ones wait with saving.
        let gate = house.gate.clone().write_owned().await;
        let mut waiting = Vec::new();
        for (note, sender) in house.senders(&notes) {
            let ((reply, held), (go, wait)) = (oneshot::channel(), oneshot::channel());
            let _ = sender.send(Message::Hold { reply, go: wait });
            // It closed at this moment; then it is as it was read, or the transaction finds out.
            let Ok(held) = held.await else { continue };
            let later = later(house, &plan, &note).await?;
            let work = prepare(&plan, &*worker, held, &later, window)?;
            put(&mut ready, &mut untouched, note.clone(), work);
            waiting.push((note, go));
        }
        let moves = ready.values().map(|one| Move {
            note: one.record.note.clone(),
            from: one.record.number - 1,
            to: one.record.number,
            hash: one.record.hash.clone(),
        });
        let batch = Batch {
            moves: moves.collect(),
            records: ready.values().map(|one| one.record.clone()).collect(),
            action: Some((plan.id.clone(), plan.row.clone())),
            retitle: plan.retitle.clone(),
            ..Batch::default()
        };
        match house.store.commit(batch).await {
            Ok(()) => {
                let newest = ready.values().map(|one| &one.record);
                house.anchors.put(newest.map(|one| (one.note.clone(), one.number, one.hash.clone())).collect());
                for (note, go) in waiting {
                    let added = ready.get(&note).map(|one| {
                        let (record, splices) = (one.record.clone(), one.splices.clone());
                        Added { record, splices }
                    });
                    let _ = go.send(added);
                }
                break Acted { action: plan.id.clone(), notes: ready.len(), places: 0, left: Vec::new() };
            }
            Err(NotDone::Moved) => {
                // Somebody typed in a note that closed since. Only those notes are done again.
                drop(waiting);
                drop(gate);
                let heads = house.store.heads(&ready.keys().cloned().collect::<Vec<_>>()).await?;
                let moved = heads.into_iter().filter(|head| ready[&head.note].record.number != head.number + 1);
                todo = moved.map(|head| head.note).collect();
            }
            Err(why) => return Err(NoteError::Unavailable(said(why))),
        }
    };
    for (_, one) in &mut ready {
        done.places += one.places;
        done.left.append(&mut one.left);
    }
    done.left.extend(untouched.into_values().flatten());
    house.catch_up(ready.into_keys().collect()).await?;
    Ok(done)
}

fn put(
    ready: &mut BTreeMap<String, Ready>,
    untouched: &mut BTreeMap<String, Vec<Left>>,
    note: String,
    work: Result<Ready, Vec<Left>>,
) {
    ready.remove(&note);
    untouched.remove(&note);
    match work {
        Ok(work) => drop(ready.insert(note, work)),
        Err(left) => drop(untouched.insert(note, left)),
    }
}

/// The names by which links can mean a note.
struct Names {
    /// Only when no other note has this title; otherwise it is not certain which one a link means.
    title: Option<String>,
    path: String,
}

impl Names {
    async fn of(house: &House, head: &Head, title: &str) -> Result<Self, NoteError> {
        let title = title.to_lowercase();
        let all = house.store.all(&head.workspace).await?;
        let other = all.iter().any(|one| one.note != head.note && one.title.to_lowercase() == title);
        let folder = head.folder.to_lowercase();
        let path = if folder.is_empty() { title.clone() } else { format!("{folder}/{title}") };
        Ok(Names { title: (!other).then_some(title), path })
    }

    fn all(&self) -> Vec<String> {
        self.title.iter().cloned().chain([self.path.clone()]).collect()
    }

    fn mean(&self, name: &str) -> bool {
        name == self.path || self.title.as_deref() == Some(name)
    }
}

struct Place {
    at: usize,
    length: usize,
    /// In the address of a Markdown link, where a blank is written as %20.
    encoded: bool,
}

/// Where the title stands in every link to the note, and how many links have it somewhere else.
fn places(text: &str, derived: &Derived, names: &Names) -> (Vec<Place>, usize) {
    let (mut out, mut elsewhere, mut at) = (Vec::new(), 0, 0);
    for segment in &derived.segs {
        for item in segment.items() {
            let is_link = matches!(item.k, I::Wiki | I::Embed | I::MdLink | I::MdImage);
            if !is_link || !names.mean(&link_name(item.k, &item.a)) {
                continue;
            }
            let markdown = matches!(item.k, I::MdLink | I::MdImage);
            let raw = &text[at + item.start as usize..at + item.end as usize];
            let name = item.a.split('#').next().unwrap_or_default().trim_end();
            let name = name.strip_suffix(".md").unwrap_or(name);
            let title = name.rsplit('/').next().unwrap_or(name);
            let from = if markdown { raw.rfind("](").map_or(raw.len(), |place| place + 2) } else { 0 };
            match raw[from..].find(name) {
                Some(place) => out.push(Place {
                    at: at + item.start as usize + from + place + name.len() - title.len(),
                    length: title.len(),
                    encoded: markdown && !raw[from..].starts_with('<'),
                }),
                // The address is in a definition elsewhere in the note.
                None => elsewhere += 1,
            }
        }
        at += segment.len as usize;
    }
    out.sort_by_key(|place| place.at);
    out.dedup_by_key(|place| place.at);
    (out, elsewhere)
}

fn encoded(title: &str) -> String {
    let mut out = String::new();
    for letter in title.chars() {
        if matches!(letter, ' ' | '(' | ')' | '<' | '>' | '%' | '"') {
            out.push_str(&format!("%{:02X}", letter as u32));
        } else {
            out.push(letter);
        }
    }
    out
}

pub(crate) fn left(head: &Head, reason: impl Into<String>) -> Left {
    Left { name: head.title.clone(), reason: reason.into() }
}

pub(crate) fn row(
    head: &Head,
    login: &Actor,
    what: String,
    from: &str,
    to: &str,
    takes_back: Option<String>,
) -> Action {
    let (kind, author) = match login {
        Actor::Person(id) => ("person", id),
        Actor::Model(id) => ("model", id),
    };
    Action {
        workspace: head.workspace.clone(),
        at: log::now(),
        author_kind: kind.to_owned(),
        author: author.clone(),
        what,
        note: Some(head.note.clone()),
        from: Some(from.to_owned()),
        to: Some(to.to_owned()),
        takes_back,
    }
}

pub(crate) fn action_id() -> String {
    format!("{:013x}{:x}", log::now(), document::fresh_window())
}

/// Why a title cannot be one; a note has to fit in a file and in a link.
fn wrong_title(title: &str) -> Option<&'static str> {
    if title.trim() != title || title.is_empty() || title.ends_with('.') {
        return Some("A title cannot be empty, begin or end with a blank, or end with a dot.");
    }
    let wrong = |letter: char| letter.is_control() || "\\/:*?\"<>|#^[]".contains(letter);
    title.chars().any(wrong).then_some("A title cannot have one of these: \\ / : * ? \" < > | # ^ [ ]")
}

impl House {
    /// Gives a note another title and changes every link to it.
    pub(crate) async fn rename(&self, head: Head, title: &str, login: &Actor) -> Result<Acted, NoteError> {
        if let Some(why) = wrong_title(title) {
            return Err(unavailable(why));
        }
        let same = |one: &Head| {
            one.note != head.note
                && one.folder.to_lowercase() == head.folder.to_lowercase()
                && one.title.to_lowercase() == title.to_lowercase()
        };
        if self.store.all(&head.workspace).await?.iter().any(same) {
            return Err(unavailable("There is a note with this name already."));
        }
        let names = Names::of(self, &head, &head.title).await?;
        let notes = self.store.linking(&head.workspace, &names.all()).await?;
        let what = format!("Renamed \u{201c}{}\u{201d} to \u{201c}{title}\u{201d}", head.title);
        let plan = Plan {
            id: action_id(),
            by: By { author: login.clone(), accepted_by: None },
            row: row(&head, login, what, &head.title, title, None),
            retitle: Some((head.note.clone(), title.to_owned())),
            since: HashMap::new(),
        };
        let unsure = names.title.is_none();
        let (new, in_address) = (title.to_owned(), encoded(title));
        let worker = move |its: &Head, text: &str, derived: &Derived, _: &[Record]| {
            let (places, elsewhere) = places(text, derived, &names);
            let mut work = Work { places: places.len(), ..Work::default() };
            for place in places.iter().rev() {
                work.pieces.push(Piece::Delete(place.at, place.length));
                let new = if place.encoded { &in_address } else { &new };
                work.pieces.push(Piece::Insert(place.at, new.clone()));
            }
            if elsewhere > 0 {
                work.left.push(left(its, "The address of a link is in a definition elsewhere in the note."));
            }
            Ok(work)
        };
        let mut acted = act(self, notes, plan, Arc::new(worker)).await?;
        if unsure {
            acted.left.push(left(&head, "Another note has the same title, so links by title alone stay as they are."));
        }
        Ok(acted)
    }

    /// Takes back an action as one. Only what still is as the action left it changes; the rest is named.
    pub(crate) async fn take_back(&self, workspace: &str, action: &str, login: &Actor) -> Result<Acted, NoteError> {
        let done = self.store.action(action).await?;
        let (Some(note), Some(from), Some(to)) = (done.note, done.from, done.to) else {
            return Err(NoteError::NotFound);
        };
        if done.workspace != workspace {
            return Err(NoteError::NotFound);
        }
        if self.store.is_taken_back(workspace, action).await? {
            return Err(unavailable("This was taken back already."));
        }
        let head = self.store.head(&note).await?;
        let mut stays = Vec::new();
        if head.title != to {
            stays.push(left(&head, "The note has another title by now and keeps it."));
        }
        let records = self.store.of_action(action).await?;
        let since = records.iter().map(|record| (record.note.clone(), record.number)).collect();
        let mut own = HashMap::new();
        for record in &records {
            own.insert(record.note.clone(), record.splices().map_err(NoteError::Unavailable)?);
        }
        let plan = Plan {
            id: action_id(),
            by: By { author: login.clone(), accepted_by: None },
            row: row(&head, login, format!("Taken back: {}", done.what), &to, &from, Some(action.to_owned())),
            retitle: stays.is_empty().then(|| (note.clone(), from)),
            since,
        };
        let worker = move |its: &Head, text: &str, _: &Derived, later: &[Record]| {
            let mut work = Work::default();
            let mut places = Vec::new();
            // The entry holds pairs, the old title out and the new one in, from the end of the note to its begin.
            for (index, pair) in own[&its.note].chunks(2).enumerate() {
                let [out, new] = pair else { return Err("the entry of the action is not whole".to_owned()) };
                let mut moved = vec![Piece::Delete(new.pos, new.inserted.len())];
                moved = both(&moved, &place::of_splices(&own[&its.note][2 * index + 2..])).0;
                for record in later {
                    moved = both(&moved, &place::of_splices(&record.splices()?)).0;
                }
                match moved[..] {
                    [Piece::Delete(at, length)] if text.get(at..at + length) == Some(&new.inserted) => {
                        places.push((at, length, out.removed.clone()));
                    }
                    _ => work.left.push(left(its, "A link was changed or removed since.")),
                }
            }
            places.sort();
            work.places = places.len();
            for (at, length, before) in places.into_iter().rev() {
                work.pieces.push(Piece::Delete(at, length));
                work.pieces.push(Piece::Insert(at, before));
            }
            Ok(work)
        };
        let notes = records.into_iter().map(|record| record.note).collect();
        let mut acted = act(self, notes, plan, Arc::new(worker)).await?;
        acted.left.append(&mut stays);
        Ok(acted)
    }
}
