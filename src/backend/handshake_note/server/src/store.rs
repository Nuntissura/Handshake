//! The notes in the database. The host opens it and runs the statements as the system.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use handshake_note_interface::{Deleted, NoteError, NoteId, NoteInfo};
use handshake_note_parse::Derived;
use handshake_note_sync::place;
use handshake_note_sync::{Document, SharedText, Splice};
use surrealdb_types::{Array, Bytes, Object, RecordId, SurrealValue, Value};
use tokio::task::JoinSet;

use crate::index::{self, Difference, Row, Rows, TABLES};
use crate::log::Record;
use crate::order::{joined, Order};

pub type Binds = Vec<(String, Value)>;

/// The database of the host, for the statements of this crate. They run as the system and not as a login, and every
/// commit is on the disk when the answer comes.
#[async_trait::async_trait]
pub trait Database: Send + Sync + 'static {
    /// The rows of the first statement.
    async fn rows(&self, statement: String, binds: Binds) -> Result<Vec<Value>, String>;
    /// Several statements as one transaction; an error means that nothing was changed, or that it is not known.
    async fn run(&self, statements: String, binds: Binds) -> Result<(), String>;
}

/// Notes that are read at the same time.
pub(crate) const AT_ONCE: usize = 12;

#[derive(Clone)]
pub(crate) struct Store {
    database: Arc<dyn Database>,
    /// Goes up after every commit that changes a text, a title or which notes there are.
    revision: Arc<AtomicU64>,
}

pub(crate) fn bind(name: &str, value: impl SurrealValue) -> (String, Value) {
    (name.to_owned(), value.into_value())
}

pub(crate) fn unavailable(why: impl ToString) -> NoteError {
    NoteError::Unavailable(why.to_string())
}

/// Where the log of a note ends.
#[derive(SurrealValue, Clone, Debug, PartialEq, Eq)]
#[surreal(crate = "surrealdb_types")]
pub(crate) struct Head {
    pub note: String,
    pub workspace: String,
    pub folder: String,
    pub title: String,
    pub number: i64,
    pub hash: String,
    pub deleted_at: Option<i64>,
    /// The paths that it had before, the newest last.
    pub former: Vec<String>,
}

const HEAD: &str = "SELECT record::id(id) AS note, workspace, folder, title, number, hash, deleted_at, former FROM";

#[derive(SurrealValue, Clone, Debug)]
#[surreal(crate = "surrealdb_types")]
pub(crate) struct Snapshot {
    pub note: String,
    pub number: i64,
    pub text: String,
    pub state: Bytes,
}

/// The end of the log of a note moves from one entry to another.
#[derive(Clone, Debug)]
pub(crate) struct Move {
    pub note: String,
    pub from: i64,
    pub to: i64,
    pub hash: String,
}

#[derive(SurrealValue, Clone, Debug)]
#[surreal(crate = "surrealdb_types")]
pub(crate) struct Action {
    pub workspace: String,
    pub at: i64,
    pub author_kind: String,
    pub author: String,
    pub what: String,
    /// [`Order`] as JSON.
    pub arranged: String,
    pub takes_back: Option<String>,
}

/// One transaction: everything in it or nothing.
#[derive(Default, Clone)]
pub(crate) struct Batch {
    pub heads: Vec<Head>,
    pub moves: Vec<Move>,
    pub records: Vec<Record>,
    pub snapshots: Vec<Snapshot>,
    /// Of a note in a workspace.
    pub rows: Vec<(String, String, Difference)>,
    /// Up to where the rows of a note are right, and whether the note is new.
    pub indexed: Vec<(String, i64, bool)>,
    pub action: Option<(String, Action)>,
    /// Of this workspace.
    pub order: (String, Order),
    /// Notes whose logs must still end here.
    pub still: Vec<(String, i64)>,
}

/// A commit that did not happen.
#[derive(Debug)]
pub(crate) enum NotDone {
    /// The log of a note is longer than was thought.
    Moved,
    Failed(String),
}

fn id(table: &str, note: &str, key: impl SurrealValue) -> RecordId {
    RecordId::new(table, Array::from(vec![note.to_owned().into_value(), key.into_value()]))
}

fn with_id(id: RecordId, row: impl SurrealValue) -> Value {
    match row.into_value() {
        Value::Object(mut object) => {
            object.insert("id", id);
            Value::Object(object)
        }
        other => other,
    }
}

fn object(fields: Vec<(&str, Value)>) -> Value {
    let mut object = Object::new();
    for (name, value) in fields {
        object.insert(name, value);
    }
    Value::Object(object)
}

impl Batch {
    /// New rows come by INSERT and existing ones change by UPDATE. UPSERT and ON DUPLICATE KEY try, fail and go back for
    /// every row that exists, which becomes slower with everything that the transaction has written already.
    fn statements(self) -> (String, Binds) {
        let mut text = String::from("BEGIN;");
        let mut binds = Binds::new();
        let mut insert = |text: &mut String, table: &str, rows: Vec<Value>| {
            if !rows.is_empty() {
                text.push_str(&format!("INSERT INTO {table} $new_{table} RETURN NONE;"));
                binds.push((format!("new_{table}"), rows.into_value()));
            }
        };
        let heads = self.heads.into_iter().map(|head| {
            object(vec![
                ("id", RecordId::new("note_heads", head.note).into_value()),
                ("workspace", head.workspace.into_value()),
                ("folder", head.folder.into_value()),
                ("name", head.title.to_lowercase().into_value()),
                ("title", head.title.into_value()),
                ("number", head.number.into_value()),
                ("hash", head.hash.into_value()),
            ])
        });
        insert(&mut text, "note_heads", heads.collect());
        let records = self.records.into_iter().map(|one| with_id(id("note_log", &one.note, one.number), one));
        insert(&mut text, "note_log", records.collect());
        let snapshots = self.snapshots.into_iter().map(|one| with_id(id("note_snapshots", &one.note, one.number), one));
        insert(&mut text, "note_snapshots", snapshots.collect());
        let new = self.indexed.iter().filter(|one| one.2).map(|(note, number, _)| {
            object(vec![
                ("id", RecordId::new("note_indexed", note.as_str()).into_value()),
                ("number", number.into_value()),
            ])
        });
        insert(&mut text, "note_indexed", new.collect());
        let mut changes = Vec::new();
        for table in TABLES {
            let (mut add, mut update, mut remove) = (Vec::new(), Vec::new(), Vec::<RecordId>::new());
            for (workspace, note, difference) in &self.rows {
                let row = |(_, key, content): &(&str, String, index::Content)| {
                    let row = Row {
                        workspace: workspace.clone(),
                        note: note.clone(),
                        key: key.clone(),
                        target: content.target.clone(),
                        text: content.text.clone(),
                        count: content.count,
                    };
                    with_id(id(table, note, key.clone()), row)
                };
                add.extend(difference.add.iter().filter(|one| one.0 == table).map(row));
                update.extend(difference.update.iter().filter(|one| one.0 == table).map(row));
                let gone = difference.remove.iter().filter(|one| one.0 == table);
                remove.extend(gone.map(|(_, key)| id(table, note, key.clone())));
            }
            if !remove.is_empty() {
                text.push_str(&format!("DELETE $old_{table} RETURN NONE;"));
                changes.push((format!("old_{table}"), remove.into_value()));
            }
            insert(&mut text, table, add);
            if !update.is_empty() {
                text.push_str(&format!(
                    "FOR $row IN $now_{table} {{ UPDATE $row.id SET target = $row.target, text = $row.text, \
                     count = $row.count RETURN NONE }};"
                ));
                changes.push((format!("now_{table}"), update.into_value()));
            }
        }
        binds.append(&mut changes);
        if !self.moves.is_empty() {
            let ids: Vec<RecordId> =
                self.moves.iter().map(|one| RecordId::new("note_heads", one.note.as_str())).collect();
            let moves: Vec<Value> = self
                .moves
                .iter()
                .zip(&ids)
                .map(|(one, id)| {
                    object(vec![
                        ("id", id.clone().into_value()),
                        ("from", one.from.into_value()),
                        ("to", one.to.into_value()),
                        ("hash", one.hash.clone().into_value()),
                    ])
                })
                .collect();
            text.push_str(
                "FOR $move IN $moves { LET $moved = UPDATE ONLY $move.id SET number = $move.to, hash = $move.hash \
                 WHERE number = $move.from RETURN VALUE id; IF $moved = NONE { THROW 'note_moved' } };",
            );
            binds.push(bind("moves", moves));
        }
        let old: Vec<Value> = self
            .indexed
            .iter()
            .filter(|one| !one.2)
            .map(|(note, number, _)| {
                object(vec![
                    ("id", RecordId::new("note_indexed", note.as_str()).into_value()),
                    ("number", number.into_value()),
                ])
            })
            .collect();
        if !old.is_empty() {
            text.push_str("FOR $one IN $indexed { UPDATE $one.id SET number = $one.number RETURN NONE };");
            binds.push(bind("indexed", old));
        }
        if let Some((action, row)) = self.action {
            text.push_str("INSERT INTO note_actions $action RETURN NONE;");
            binds.push(bind("action", vec![with_id(RecordId::new("note_actions", action), row)]));
        }
        if !self.still.is_empty() {
            let still = self.still.into_iter().map(|(note, number)| {
                object(vec![("id", RecordId::new("note_heads", note).into_value()), ("number", number.into_value())])
            });
            text.push_str(
                "FOR $one IN $still { LET $is = (SELECT VALUE number FROM ONLY $one.id); \
                 IF $is != $one.number { THROW 'note_moved' } };",
            );
            binds.push(bind("still", still.collect::<Vec<Value>>()));
        }
        let (workspace, order) = self.order;
        let places = order.places.into_iter().filter_map(|one| {
            let from = one.from?;
            let path = joined(&from.folder, &from.title);
            let former = (path != joined(&one.to.folder, &one.to.title)).then_some(path);
            Some(object(vec![
                ("former", former.into_value()),
                ("id", RecordId::new("note_heads", one.note).into_value()),
                ("folder", one.to.folder.into_value()),
                ("name", one.to.title.to_lowercase().into_value()),
                ("title", one.to.title.into_value()),
                ("deleted_at", one.to.deleted_at.into_value()),
            ]))
        });
        let places: Vec<Value> = places.collect();
        if !places.is_empty() {
            text.push_str(
                "FOR $one IN $places { UPDATE $one.id SET folder = $one.folder, title = $one.title, \
                 name = $one.name, deleted_at = $one.deleted_at, former = IF $one.former = NONE { former } \
                 ELSE { array::append(array::complement(former, [$one.former]), $one.former) } RETURN NONE };",
            );
            binds.push(bind("places", places));
        }
        let folder = |path: &String| id("note_folders", &workspace, path.to_lowercase());
        if !order.folders_gone.is_empty() {
            text.push_str("DELETE $folders_gone RETURN NONE;");
            binds.push(bind("folders_gone", order.folders_gone.iter().map(folder).collect::<Vec<_>>()));
        }
        let rows = order.folders_new.iter().chain(&order.folders_kept).map(|path| {
            object(vec![
                ("id", folder(path).into_value()),
                ("workspace", workspace.clone().into_value()),
                ("path", path.clone().into_value()),
            ])
        });
        let rows: Vec<Value> = rows.collect();
        if !rows.is_empty() {
            text.push_str("INSERT IGNORE INTO note_folders $folders_new RETURN NONE;");
            binds.push(bind("folders_new", rows));
        }
        text.push_str("COMMIT;");
        (text, binds)
    }
}

/// A note and where its log ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoteState {
    pub id: NoteId,
    pub folder: String,
    pub title: String,
    pub number: u64,
}

/// The text of a note as the database has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoteNow {
    pub id: NoteId,
    /// The entry of the log that the text belongs to, and when it was made, in milliseconds since 1970.
    pub number: u64,
    pub changed_at: i64,
    pub text: String,
}

impl Store {
    pub fn new(database: Arc<dyn Database>) -> Self {
        Store { database, revision: Arc::new(AtomicU64::new(1)) }
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub async fn read<R: SurrealValue>(&self, statement: &str, binds: Binds) -> Result<Vec<R>, NoteError> {
        let rows = self.database.rows(statement.to_owned(), binds).await.map_err(unavailable)?;
        rows.into_iter().map(|row| R::from_value(row).map_err(unavailable)).collect()
    }

    /// Tries again when another transaction touched the same rows at the same moment.
    pub async fn commit(&self, batch: Batch) -> Result<(), NotDone> {
        let counts = !batch.heads.is_empty() || !batch.moves.is_empty() || batch.order.1 != Order::default();
        let done = self.commit_batch(batch).await;
        // Also when it failed: the answer may have been lost after the transaction was done.
        if counts {
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        done
    }

    async fn commit_batch(&self, batch: Batch) -> Result<(), NotDone> {
        let (statements, binds) = batch.statements();
        for round in 1.. {
            let Err(why) = self.database.run(statements.clone(), binds.clone()).await else { break };
            if why.contains("note_moved") {
                return Err(NotDone::Moved);
            }
            let small = why.to_lowercase();
            if round > 50 || !(small.contains("conflict") || small.contains("can be retried")) {
                return Err(NotDone::Failed(why));
            }
            tokio::time::sleep(Duration::from_millis(5 * round)).await;
        }
        Ok(())
    }

    pub async fn head(&self, note: &str) -> Result<Head, NoteError> {
        let binds = vec![bind("id", RecordId::new("note_heads", note))];
        self.read(&format!("{HEAD} $id;"), binds).await?.pop().ok_or(NoteError::NotFound)
    }

    pub async fn heads(&self, notes: &[String]) -> Result<Vec<Head>, NoteError> {
        let ids: Vec<RecordId> = notes.iter().map(|note| RecordId::new("note_heads", note.as_str())).collect();
        self.read(&format!("{HEAD} $ids;"), vec![bind("ids", ids)]).await
    }

    /// The notes that are not deleted.
    pub async fn all(&self, workspace: &str) -> Result<Vec<Head>, NoteError> {
        let statement = format!("{HEAD} note_heads WHERE workspace = $workspace AND deleted_at = NONE;");
        self.read(&statement, vec![bind("workspace", workspace.to_owned())]).await
    }

    async fn infos(&self, workspace: &str, which: &str) -> Result<Vec<Deleted>, NoteError> {
        #[derive(SurrealValue)]
        #[surreal(crate = "surrealdb_types")]
        struct Info {
            note: String,
            folder: String,
            title: String,
            deleted_at: Option<i64>,
            made_at: i64,
            changed_at: i64,
        }
        let statement = format!(
            "SELECT record::id(id) AS note, folder, title, deleted_at, \
             type::record('note_log', [record::id(id), 1]).at AS made_at, \
             type::record('note_log', [record::id(id), number]).at AS changed_at \
             FROM note_heads WHERE workspace = $workspace AND deleted_at {which} NONE;"
        );
        let infos: Vec<Info> = self.read(&statement, vec![bind("workspace", workspace.to_owned())]).await?;
        let info = |info: Info| {
            let Info { note, folder, title, deleted_at, made_at, changed_at } = info;
            let note = NoteInfo { id: NoteId(note), title, folder, made_at, changed_at };
            Deleted { note, at: deleted_at.unwrap_or_default() }
        };
        Ok(infos.into_iter().map(info).collect())
    }

    pub async fn list(&self, workspace: &str) -> Result<Vec<NoteInfo>, NoteError> {
        let mut notes: Vec<NoteInfo> = self.infos(workspace, "=").await?.into_iter().map(|one| one.note).collect();
        notes.sort_by(|a, b| (&a.folder, &a.title).cmp(&(&b.folder, &b.title)));
        Ok(notes)
    }

    pub async fn deleted(&self, workspace: &str) -> Result<Vec<Deleted>, NoteError> {
        let mut notes = self.infos(workspace, "!=").await?;
        notes.sort_by_key(|one| std::cmp::Reverse(one.at));
        Ok(notes)
    }

    /// The folders that stay without a note; the others follow from the notes.
    pub async fn kept_folders(&self, workspace: &str) -> Result<Vec<String>, NoteError> {
        let statement = "SELECT VALUE path FROM note_folders WHERE workspace = $workspace;";
        self.read(statement, vec![bind("workspace", workspace.to_owned())]).await
    }

    /// The texts of several notes, read at once. A note that is gone or in another workspace is left out.
    pub async fn texts(&self, workspace: &str, notes: &[NoteId]) -> Result<Vec<NoteNow>, NoteError> {
        #[derive(SurrealValue)]
        #[surreal(crate = "surrealdb_types")]
        struct Text {
            note: String,
            number: i64,
            text: String,
        }
        #[derive(SurrealValue)]
        #[surreal(crate = "surrealdb_types")]
        struct Later {
            number: i64,
            at: i64,
            changes: String,
        }
        let names: Vec<String> = notes.iter().map(|note| note.0.clone()).collect();
        let heads = self.heads(&names).await?;
        let (mut wanted, mut binds) = (Vec::new(), Binds::new());
        let heads = heads.into_iter().filter(|head| head.workspace == workspace && head.deleted_at.is_none());
        for (index, head) in heads.enumerate() {
            wanted.push(format!(
                "(SELECT note, number, text FROM note_snapshots:[$n{index}, 1]..[$n{index}, 9007199254740991] \
                 ORDER BY number DESC LIMIT 1)[0]"
            ));
            binds.push(bind(&format!("n{index}"), head.note));
        }
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let texts: Vec<Option<Text>> = self.read(&format!("RETURN [{}];", wanted.join(", ")), binds).await?;
        let texts: Vec<Text> = texts.into_iter().flatten().collect();
        let (mut wanted, mut binds) = (Vec::new(), Binds::new());
        for (index, Text { note, number, .. }) in texts.iter().enumerate() {
            wanted.push(format!(
                "(SELECT number, at, changes FROM note_log:[$n{index}, $f{index}]..[$n{index}, 9007199254740991])"
            ));
            binds.push(bind(&format!("n{index}"), note.clone()));
            binds.push(bind(&format!("f{index}"), *number));
        }
        let later: Vec<Vec<Later>> = self.read(&format!("RETURN [{}];", wanted.join(", ")), binds).await?;
        let mut out = Vec::new();
        for (Text { note, number, mut text }, later) in texts.into_iter().zip(later) {
            let Some(last) = later.last() else { continue };
            let (newest, changed_at) = (last.number as u64, last.at);
            for entry in later.iter().filter(|entry| entry.number > number) {
                let changes: Vec<Splice> = serde_json::from_str(&entry.changes).map_err(unavailable)?;
                place::apply(&mut text, &place::of_splices(&changes));
            }
            out.push(NoteNow { id: NoteId(note), number: newest, changed_at, text });
        }
        Ok(out)
    }

    /// The entries from one number on, in order.
    pub async fn records(&self, note: &str, from: i64) -> Result<Vec<Record>, NoteError> {
        let binds = vec![bind("note", note.to_owned()), bind("from", from)];
        self.read("SELECT * FROM note_log:[$note, $from]..[$note, 9007199254740991];", binds).await
    }

    /// The entries before one number, the newest first.
    pub async fn page(&self, note: &str, before: i64, limit: usize) -> Result<Vec<Record>, NoteError> {
        let from = before.saturating_sub(limit as i64).max(1);
        let binds = vec![bind("note", note.to_owned()), bind("from", from), bind("before", before)];
        let mut page: Vec<Record> =
            self.read("SELECT * FROM note_log:[$note, $from]..[$note, $before];", binds).await?;
        page.reverse();
        Ok(page)
    }

    /// The last entry of an action in every note that it changed.
    pub async fn of_action(&self, action: &str) -> Result<Vec<Record>, NoteError> {
        self.read("SELECT * FROM note_log WHERE action = $action;", vec![bind("action", action.to_owned())]).await
    }

    pub async fn action(&self, action: &str) -> Result<Action, NoteError> {
        let binds = vec![bind("id", RecordId::new("note_actions", action))];
        self.read("SELECT * FROM $id;", binds).await?.pop().ok_or(NoteError::NotFound)
    }

    /// Whether an action was taken back.
    pub async fn is_taken_back(&self, workspace: &str, action: &str) -> Result<bool, NoteError> {
        let binds = vec![bind("workspace", workspace.to_owned()), bind("action", action.to_owned())];
        let statement = "SELECT * FROM note_actions WHERE workspace = $workspace AND takes_back = $action LIMIT 1;";
        Ok(!self.read::<Action>(statement, binds).await?.is_empty())
    }

    /// The last request of each window that is in the log, and the login that it had.
    pub async fn requests(&self, note: &str) -> Result<Vec<(u64, u64, String)>, NoteError> {
        #[derive(SurrealValue)]
        #[surreal(crate = "surrealdb_types")]
        struct Last {
            window: i64,
            request: i64,
            login: String,
        }
        let statement = "SELECT window, login, math::max(request) AS request \
                         FROM note_log:[$note, 1]..[$note, 9007199254740991] GROUP BY window, login;";
        let last: Vec<Last> = self.read(statement, vec![bind("note", note.to_owned())]).await?;
        Ok(last.into_iter().map(|one| (one.window as u64, one.request as u64, one.login)).collect())
    }

    /// The newest snapshot that is not after an entry.
    pub async fn snapshot(&self, note: &str, until: i64) -> Result<Snapshot, NoteError> {
        let statement = "SELECT * FROM note_snapshots:[$note, 1]..=[$note, $until] ORDER BY id DESC LIMIT 1;";
        let binds = vec![bind("note", note.to_owned()), bind("until", until)];
        self.read(statement, binds).await?.pop().ok_or(NoteError::NotFound)
    }

    pub async fn rows(&self, note: &str) -> Result<Rows, NoteError> {
        let mut out = Rows::new();
        for table in TABLES {
            let statement = format!("SELECT * FROM {table}:[$note, '']..[$note, '~'];");
            let rows: Vec<Row> = self.read(&statement, vec![bind("note", note.to_owned())]).await?;
            for Row { key, target, text, count, .. } in rows {
                out.insert((table, key), index::Content { target, text, count });
            }
        }
        Ok(out)
    }

    pub async fn indexed(&self, note: &str) -> Result<Option<i64>, NoteError> {
        let binds = vec![bind("id", RecordId::new("note_indexed", note))];
        Ok(self.read::<i64>("SELECT VALUE number FROM $id;", binds).await?.pop())
    }

    /// The notes with links that end in one of these titles, in small letters.
    pub async fn linking(&self, workspace: &str, names: &[String]) -> Result<Vec<String>, NoteError> {
        let statement = "SELECT VALUE note FROM note_links WHERE workspace = $workspace AND target IN $names;";
        let binds = vec![bind("workspace", workspace.to_owned()), bind("names", names.to_vec())];
        let mut notes: Vec<String> = self.read(statement, binds).await?;
        notes.sort();
        notes.dedup();
        Ok(notes)
    }

    /// A note as its log says, for a window or the backend with this id.
    pub async fn load(&self, note: &str, window: u64) -> Result<Loaded, NoteError> {
        let head = self.head(note).await?;
        let snapshot = self.snapshot(note, head.number).await?;
        let records = self.records(note, snapshot.number + 1).await?;
        let damaged = |why: String| NoteError::Unavailable(format!("The note cannot be read: {why}."));
        let since = records.len();
        let loaded = tokio::task::spawn_blocking(move || {
            let mut document = Document::load(&snapshot.state, window).map_err(|fault| damaged(fault.0))?;
            // An entry that came after the head was read belongs to the next one who reads.
            for record in records.iter().filter(|record| record.number <= head.number) {
                document.take(&record.delta).map_err(|fault| damaged(fault.0))?;
            }
            Ok(Loaded { text: document.text(), document, head, since })
        });
        loaded.await.map_err(unavailable)?
    }

    /// Brings the rows of these notes up to their logs, and says how many rows there are and were not right.
    pub async fn index(&self, notes: &[String]) -> Result<(usize, usize), NoteError> {
        let (mut batch, mut all, mut wrong) = (Batch::default(), 0, 0);
        let mut reading = JoinSet::new();
        let mut queue = notes.iter();
        loop {
            while reading.len() < AT_ONCE {
                let Some(note) = queue.next().cloned() else { break };
                let store = self.clone();
                reading.spawn(async move {
                    let Loaded { text, head, .. } = store.load(&note, 1).await?;
                    let now = tokio::task::spawn_blocking(move || index::rows(&Derived::full(&text), &text)).await;
                    let now = now.map_err(unavailable)?;
                    let difference = Difference::between(&store.rows(&note).await?, &now);
                    Ok::<_, NoteError>((head, now.len(), difference, store.indexed(&note).await?.is_none()))
                });
            }
            let Some(one) = reading.join_next().await else { break };
            let (head, rows, difference, is_new) = one.map_err(unavailable)??;
            all += rows;
            wrong += difference.len();
            batch.rows.push((head.workspace, head.note.clone(), difference));
            batch.indexed.push((head.note, head.number, is_new));
        }
        self.commit(batch).await.map_err(|why| unavailable(format!("{why:?}")))?;
        Ok((all, wrong))
    }

    /// Notes whose rows are behind their log, because the program ended in between.
    pub async fn behind(&self) -> Result<Vec<String>, NoteError> {
        let statement = "SELECT VALUE record::id(id) FROM note_heads \
                         WHERE number != type::record('note_indexed', record::id(id)).number;";
        self.read(statement, Vec::new()).await
    }
}

pub(crate) struct Loaded {
    pub document: Document,
    pub text: String,
    pub head: Head,
    /// Entries since the last snapshot.
    pub since: usize,
}
