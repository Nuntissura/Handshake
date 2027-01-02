//! One action over many notes. The entries of all of them are saved in one transaction, so for all or for none; the
//! derived rows follow in groups. Typing in a note goes on meanwhile.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use handshake_note_interface::{Acted, Actor, By, Left, NoteError, NoteId};
use handshake_note_parse::Derived;
use handshake_note_sync::place::{self, Piece};
use handshake_note_sync::{document, Document, SharedText, Splice};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

use crate::house::House;
use crate::log::{self, Made, Record};
use crate::note::{said, Added, Held, Message};
use crate::order::{left, Order};
use crate::store::{unavailable, Action, Batch, Head, Loaded, Move, NotDone, AT_ONCE};

pub(crate) const REQUEST_PREFIX: &str = "request-v1-";

/// What the action does in one note.
#[derive(Default)]
pub(crate) struct Work {
    pub pieces: Vec<Piece>,
    pub places: usize,
    pub left: Vec<Left>,
}

#[derive(Serialize)]
pub(crate) enum Intent<'a> {
    FilesMoved(&'a [(String, String)]),
    TakeBack(&'a str),
}

fn digest(value: impl Serialize) -> String {
    let bytes = serde_json::to_vec(&value).expect("text and lists");
    format!("{:x}", Sha256::digest(bytes))
}

pub(crate) fn request_id(workspace: &str, actor: &Actor, key: &str) -> String {
    format!("{REQUEST_PREFIX}{}", digest((workspace, actor, key)))
}

#[derive(Clone)]
pub(crate) struct ActionRequest {
    id: String,
    intent: String,
}

impl ActionRequest {
    pub(crate) fn new(workspace: &str, actor: &Actor, key: &str, intent: Intent<'_>) -> Self {
        Self { id: request_id(workspace, actor, key), intent: digest(intent) }
    }

    pub(crate) async fn find(&self, house: &House, workspace: &str, actor: &Actor) -> Result<Option<Receipt>, NoteError> {
        read_receipt(house, workspace, actor, &self.id).await
    }

    pub(crate) fn matches(&self, receipt: &Receipt) -> bool {
        self.intent == receipt.intent
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Receipt {
    intent: String,
    attempt: u64,
    pub(crate) outcome: Acted,
}

#[derive(Serialize)]
struct OrderWithReceipt<'a> {
    #[serde(flatten)]
    order: &'a Order,
    request_v1: Receipt,
}

#[derive(Deserialize)]
struct ReceiptSlot {
    request_v1: Option<Receipt>,
}

pub(crate) fn stored_receipt(row: &Action) -> Result<Option<Receipt>, NoteError> {
    let slot: ReceiptSlot = serde_json::from_str(&row.arranged)
        .map_err(|_| unavailable("The stored note action receipt could not be read."))?;
    Ok(slot.request_v1)
}

fn author(actor: &Actor) -> (&'static str, &str) {
    match actor {
        Actor::Person(id) => ("person", id),
        Actor::Model(id) => ("model", id),
    }
}

pub(crate) async fn read_receipt(
    house: &House,
    workspace: &str,
    actor: &Actor,
    id: &str,
) -> Result<Option<Receipt>, NoteError> {
    let row = match house.store.action(id).await {
        Ok(row) => row,
        Err(NoteError::NotFound) => return Ok(None),
        Err(_) => return Err(unavailable("The note request outcome could not be read.")),
    };
    let (kind, actor) = author(actor);
    if row.workspace != workspace || row.author_kind != kind || row.author != actor {
        return Ok(None);
    }
    match stored_receipt(&row)? {
        Some(receipt) if receipt.outcome.action.is_empty() || receipt.outcome.action == id => Ok(Some(receipt)),
        _ => Err(unavailable("The stored note action receipt does not match the request.")),
    }
}

pub(crate) struct Plan {
    id: String,
    by: By,
    workspace: String,
    at: i64,
    /// In the words of the history.
    what: String,
    takes_back: Option<String>,
    pub order: Order,
    /// Notes that the action makes, with everything of them.
    pub fresh: Batch,
    /// For a note, the entry after which its later entries matter to the work.
    pub since: HashMap<String, i64>,
    /// Notes that were read for the action and must end with this entry until it is done.
    pub still: HashMap<String, i64>,
    request: Option<ActionRequest>,
    pub(crate) left: Vec<Left>,
}

impl Plan {
    pub fn new(workspace: &str, login: &Actor, what: String, order: Order, takes_back: Option<&str>) -> Self {
        Plan {
            id: format!("{:013x}{:x}", log::now(), document::fresh_window()),
            by: By { author: login.clone(), accepted_by: None },
            workspace: workspace.to_owned(),
            at: log::now(),
            what,
            takes_back: takes_back.map(str::to_owned),
            order,
            fresh: Batch::default(),
            since: HashMap::new(),
            still: HashMap::new(),
            request: None,
            left: Vec::new(),
        }
    }

    pub(crate) fn with_request(mut self, request: Option<&ActionRequest>) -> Self {
        if let Some(request) = request {
            self.id.clone_from(&request.id);
            self.request = Some(request.clone());
        }
        self
    }

    fn row(&self, outcome: &Acted, attempt: u64) -> Action {
        let (kind, author) = author(&self.by.author);
        let arranged = match &self.request {
            Some(request) => serde_json::to_string(&OrderWithReceipt {
                order: &self.order,
                request_v1: Receipt { intent: request.intent.clone(), attempt, outcome: outcome.clone() },
            }),
            None => serde_json::to_string(&self.order),
        };
        Action {
            workspace: self.workspace.clone(),
            at: self.at,
            author_kind: kind.to_owned(),
            author: author.to_owned(),
            what: self.what.clone(),
            arranged: arranged.expect("text and numbers"),
            takes_back: self.takes_back.clone(),
        }
    }
}

/// Someone was faster. Nothing was done.
pub(crate) fn changed() -> NoteError {
    unavailable("A note of this action changed at the same moment. Try it again.")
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
    if plan.still.get(&head.note).is_some_and(|number| *number != head.number) {
        return Err(changed());
    }
    let Work { pieces, places, left } =
        worker(&head, &text, &Derived::full(&text), later).map_err(NoteError::Unavailable)?;
    if pieces.is_empty() {
        return Ok(Err(left));
    }
    let mut document = Document::load(&state, window).map_err(|fault| unavailable(fault.0))?;
    let update = document.change(&pieces);
    let splices = place::splice(&mut text, &pieces);
    let made = Made {
        at: plan.at,
        by: plan.by.clone(),
        kind: log::ACTION.to_owned(),
        what: plan.what.clone(),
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

/// Carries the plan out, with the work of `worker` in these notes.
pub(crate) async fn act(
    house: &House,
    mut notes: Vec<String>,
    plan: Plan,
    worker: Arc<Worker>,
) -> Result<Acted, NoteError> {
    notes.extend(plan.still.keys().cloned());
    notes.sort();
    notes.dedup();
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
        let mut batch = plan.fresh.clone();
        batch.moves = moves.collect();
        batch.records.extend(ready.values().map(|one| one.record.clone()));
        let has_changes = !ready.is_empty() || !plan.fresh.heads.is_empty() || plan.order != Order::default();
        let action = if plan.request.is_some() && !has_changes {
            String::new()
        } else {
            plan.id.clone()
        };
        let mut left = ready.values().flat_map(|one| one.left.iter().cloned()).collect::<Vec<_>>();
        left.extend(untouched.values().flatten().cloned());
        left.extend(plan.left.iter().cloned());
        let outcome = Acted {
            action,
            notes: ready.len(),
            places: ready.values().map(|one| one.places).sum(),
            left,
            made: plan.fresh.heads.iter().map(|head| NoteId(head.note.clone())).collect(),
        };
        // A new token for each prepared transaction, including re-preparation after a conflict.
        let attempt = plan.request.as_ref().map_or(0, |_| document::fresh_window());
        batch.action = Some((plan.id.clone(), plan.row(&outcome, attempt)));
        batch.order = (plan.workspace.clone(), plan.order.clone());
        let read = plan.still.iter().filter(|(note, _)| !ready.contains_key(*note));
        batch.still = read.map(|(note, number)| (note.clone(), *number)).collect();
        let result = house.store.commit(batch).await;
        let result = match (&plan.request, result) {
            (Some(request), Err(error)) => match request.find(house, &plan.workspace, &plan.by.author).await {
                Ok(Some(receipt))
                    if request.matches(&receipt) && receipt.attempt == attempt && receipt.outcome == outcome =>
                {
                    Ok(())
                }
                Ok(Some(_)) => return Err(unavailable("A receipt for this note request already exists.")),
                _ => Err(error),
            },
            (_, result) => result,
        };
        match result {
            Ok(()) => {
                let newest = ready.values().map(|one| &one.record).chain(&plan.fresh.records);
                house.anchors.put(newest.map(|one| (one.note.clone(), one.number, one.hash.clone())).collect());
                for (note, go) in waiting {
                    let added = ready.get(&note).map(|one| {
                        let (record, splices) = (one.record.clone(), one.splices.clone());
                        Added { record, splices }
                    });
                    let _ = go.send(added);
                }
                for placed in &plan.order.places {
                    let Some(from) = &placed.from else { continue };
                    let gone = placed.to.deleted_at.is_some();
                    if from.deleted_at.is_some() != gone {
                        for (_, sender) in house.senders(std::slice::from_ref(&placed.note)) {
                            let _ = sender.send(Message::Lock(gone));
                        }
                    }
                }
                break outcome;
            }
            Err(NotDone::Moved) => {
                // Somebody typed in a note that closed since. Only those notes are done again.
                drop(waiting);
                drop(gate);
                let heads = house.store.heads(&ready.keys().cloned().collect::<Vec<_>>()).await?;
                let read: Vec<String> = plan.still.keys().cloned().collect();
                let mut read = house.store.heads(&read).await?.into_iter();
                if read.any(|head| plan.still[&head.note] != head.number) {
                    return Err(changed());
                }
                let moved = heads.into_iter().filter(|head| ready[&head.note].record.number != head.number + 1);
                todo = moved.map(|head| head.note).collect();
            }
            Err(_) if plan.request.is_some() => {
                return Err(unavailable("The outcome of this note request could not be confirmed."));
            }
            Err(why) => return Err(NoteError::Unavailable(said(why))),
        }
    };
    let fresh = plan.fresh.heads.iter().map(|head| head.note.clone());
    if house.catch_up(ready.into_keys().chain(fresh).collect()).await.is_err() {
        tracing::warn!(target: "handshake_note", "the note action was saved but the index could not be refreshed");
        done.left.push(left("Notes index", "The note changes were saved. The index could not be refreshed."));
    }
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
