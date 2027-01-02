//! The notes in the database. The host opens it and runs the statements as the system.

use std::sync::Arc;
use std::time::Duration;

use handshake_note_interface::{Actor, NoteError, NoteId, NoteInfo};
use handshake_note_parse::Derived;
use handshake_note_sync::{Document, SharedText};
use surrealdb_types::{Array, Bytes, Object, RecordId, SurrealValue, Value};

use crate::index::{self, Difference, Row, Rows, TABLES};
use crate::log::Record;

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

#[derive(Clone)]
pub(crate) struct Store(pub Arc<dyn Database>);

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
}

const HEAD: &str = "SELECT record::id(id) AS note, workspace, folder, title, number, hash FROM";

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
    pub note: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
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
    pub retitle: Option<(String, String)>,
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
        if let Some((note, title)) = self.retitle {
            text.push_str("UPDATE $retitled SET title = $title, name = string::lowercase($title) RETURN NONE;");
            binds.push(bind("retitled", RecordId::new("note_heads", note)));
            binds.push(bind("title", title));
        }
        text.push_str("COMMIT;");
        (text, binds)
    }
}

impl Store {
    async fn read<R: SurrealValue>(&self, statement: &str, binds: Binds) -> Result<Vec<R>, NoteError> {
        let rows = self.0.rows(statement.to_owned(), binds).await.map_err(unavailable)?;
        rows.into_iter().map(|row| R::from_value(row).map_err(unavailable)).collect()
    }

    /// Tries again when another transaction touched the same rows at the same moment.
    pub async fn commit(&self, batch: Batch) -> Result<(), NotDone> {
        let (statements, binds) = batch.statements();
        for round in 1.. {
            let Err(why) = self.0.run(statements.clone(), binds.clone()).await else { break };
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

    pub async fn all(&self, workspace: &str) -> Result<Vec<Head>, NoteError> {
        let statement = format!("{HEAD} note_heads WHERE workspace = $workspace;");
        self.read(&statement, vec![bind("workspace", workspace.to_owned())]).await
    }

    pub async fn list(&self, workspace: &str) -> Result<Vec<NoteInfo>, NoteError> {
        let mut notes: Vec<NoteInfo> = self
            .all(workspace)
            .await?
            .into_iter()
            .map(|head| NoteInfo { id: NoteId(head.note), title: head.title, folder: head.folder })
            .collect();
        notes.sort_by(|a, b| (&a.folder, &a.title).cmp(&(&b.folder, &b.title)));
        Ok(notes)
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
    pub async fn requests(&self, note: &str) -> Result<Vec<(u64, u64, Actor)>, NoteError> {
        #[derive(SurrealValue)]
        #[surreal(crate = "surrealdb_types")]
        struct Last {
            window: i64,
            request: i64,
            author_kind: String,
            author: String,
            accepted_by: Option<String>,
        }
        let statement = "SELECT window, math::max(request) AS request, author_kind, author, accepted_by \
                         FROM note_log:[$note, 1]..[$note, 9007199254740991] \
                         GROUP BY window, author_kind, author, accepted_by;";
        let last: Vec<Last> = self.read(statement, vec![bind("note", note.to_owned())]).await?;
        let login = |one: Last| {
            let login = match one.accepted_by {
                Some(person) => Actor::Person(person),
                None if one.author_kind == "person" => Actor::Person(one.author),
                None => Actor::Model(one.author),
            };
            (one.window as u64, one.request as u64, login)
        };
        Ok(last.into_iter().map(login).collect())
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

    /// Notes that link to one of these names.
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
                document.take(&record.update).map_err(|fault| damaged(fault.0))?;
            }
            Ok(Loaded { text: document.text(), document, head, since })
        });
        loaded.await.map_err(unavailable)?
    }

    /// Brings the rows of these notes up to their logs, and says how many rows there are and were not right.
    pub async fn index(&self, notes: &[String]) -> Result<(usize, usize), NoteError> {
        let (mut batch, mut all, mut wrong) = (Batch::default(), 0, 0);
        for note in notes {
            let Loaded { text, head, .. } = self.load(note, 1).await?;
            let now = tokio::task::spawn_blocking(move || index::rows(&Derived::full(&text), &text)).await;
            let now = now.map_err(unavailable)?;
            let difference = Difference::between(&self.rows(note).await?, &now);
            all += now.len();
            wrong += difference.len();
            let is_new = self.indexed(note).await?.is_none();
            batch.rows.push((head.workspace, note.clone(), difference));
            batch.indexed.push((note.clone(), head.number, is_new));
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
