//! The links between notes, for Loom: inside the backend as functions of [`House`], and for screens and models as routes
//! under the address of Loom. What a link means is in `handshake_note_links`; here are only the notes that it is about.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use handshake_note_interface::{Acted, Actor, NoteError, NoteId, NoteInfo};
use handshake_note_links::{
    around, blocks, headings, linked, links, mentions, title_key, Block, Edit, FromNote, LinkMentions, Mention, Move,
    Named, Names, Place, RenameBlock, RenameHeading, SpotFound, SpotKind, SpotMove, Spots, Tag,
};
use handshake_note_parse::{Derived, I};
use handshake_note_sync::document::fresh_window;
use handshake_note_sync::place::Piece;
use surrealdb_types::SurrealValue;

use crate::action::{act, Plan, Work, Worker};
use crate::held::Held;
use crate::house::House;
use crate::index;
use crate::log::Record;
use crate::order::{left, Order};
use crate::routes::{answer, at, Answer, Host};
use crate::store::{bind, unavailable, Head, NoteNow, Store};

/// So long the tags wait for texts that are still being read; then they are those of the texts that are there.
const PATIENCE: Duration = Duration::from_secs(3);

/// Texts that are read and looked through at once.
const GROUP: usize = 200;

/// The notes that a login may change. Today that is the same for all notes of a workspace.
#[derive(Clone, Copy, Debug)]
pub struct Rights {
    workspace: bool,
}

impl Rights {
    fn of_workspace(may_write: bool) -> Self {
        Rights { workspace: may_write }
    }

    fn change(&self, _: &Head) -> bool {
        self.workspace
    }
}

/// Leaves a note as it is, and names it, when the login may not change it. Its links still find a note by the name that
/// it had before.
fn within(rights: Rights, worker: Arc<Worker>) -> Arc<Worker> {
    Arc::new(move |its: &Head, text: &str, derived: &Derived, later: &[Record]| {
        let work = worker(its, text, derived, later)?;
        if work.pieces.is_empty() || rights.change(its) {
            return Ok(work);
        }
        Ok(Work { left: vec![left(&its.title, "You may only read this note.")], ..Work::default() })
    })
}

#[derive(SurrealValue)]
#[surreal(crate = "surrealdb_types")]
struct Value {
    note: String,
    text: String,
}

impl Store {
    /// The other names that notes give themselves in their properties, as JSON.
    async fn other_names(&self, workspace: &str) -> Result<Vec<Value>, NoteError> {
        let statement = "SELECT note, text FROM note_properties WHERE workspace = $workspace AND target IN $names;";
        let names: Vec<String> = ["aliases", "Aliases", "alias", "Alias"].map(str::to_owned).to_vec();
        self.read(statement, vec![bind("workspace", workspace.to_owned()), bind("names", names)]).await
    }

    /// Notes with a part, or a heading, that has all of these words, or with `any` one of them. In small letters.
    pub(crate) async fn with_words(
        &self,
        workspace: &str,
        kind: SpotKind,
        words: &[String],
        any: bool,
    ) -> Result<Vec<String>, NoteError> {
        let (table, which) = match kind {
            SpotKind::Heading => ("note_properties", "AND target IN ['h1', 'h2', 'h3', 'h4', 'h5', 'h6']"),
            SpotKind::Block => ("note_parts", ""),
        };
        let mut binds = vec![bind("workspace", workspace.to_owned())];
        let mut has = Vec::new();
        for (index, word) in words.iter().enumerate() {
            has.push(format!("string::contains(string::lowercase(text), $word{index})"));
            binds.push(bind(&format!("word{index}"), word.clone()));
        }
        let has = has.join(if any { " OR " } else { " AND " });
        let has = if has.is_empty() { String::new() } else { format!("AND ({has})") };
        let statement = format!("SELECT VALUE note FROM {table} WHERE workspace = $workspace {which} {has};");
        let mut notes: Vec<String> = self.read(&statement, binds).await?;
        notes.sort();
        notes.dedup();
        Ok(notes)
    }
}

/// The value of the property `aliases`: a list, or one line with commas.
fn listed(value: &str) -> Vec<String> {
    let names: Vec<String> = match serde_json::from_str(value) {
        Ok(serde_json::Value::Array(all)) => {
            all.iter().map(|one| one.as_str().map_or_else(|| one.to_string(), str::to_owned)).collect()
        }
        Ok(serde_json::Value::String(all)) => all.split(',').map(str::to_owned).collect(),
        _ => Vec::new(),
    };
    names.into_iter().map(|name| name.trim().to_owned()).filter(|name| !name.is_empty()).collect()
}

/// A block as it is shown in a list and recognised again: without its name.
fn words_of(text: &str, block: &Block) -> String {
    let whole = &text[block.range.clone()];
    let name =
        block.name.as_ref().map(|(_, at)| at).filter(|at| at.start >= block.range.start && at.end <= block.range.end);
    name.map_or(whole, |at| &text[block.range.start..at.start]).trim_end().to_owned()
}

/// The one of these that is nearest to a place.
fn nearest<T>(all: impl Iterator<Item = (usize, T)>, place: usize) -> Option<T> {
    all.min_by_key(|(start, _)| start.abs_diff(place)).map(|(_, one)| one)
}

/// From the end of the text to its begin, so that no piece moves the next one.
fn pieces(mut edits: Vec<Edit>) -> Vec<Piece> {
    edits.sort_by_key(|(range, _)| range.start);
    let mut pieces = Vec::new();
    for (range, new) in edits.into_iter().rev() {
        if !range.is_empty() {
            pieces.push(Piece::Delete(range.start, range.len()));
        }
        if !new.is_empty() {
            pieces.push(Piece::Insert(range.start, new));
        }
    }
    pieces
}

/// An action that leaves every note where it is.
fn plan(head: &Head, login: &Actor, what: String) -> Plan {
    Plan::new(&head.workspace, login, what, Order::default(), None)
}

const IN_DEFINITION: &str = "The address of a link is in a definition elsewhere in the note.";

type Finder = dyn Fn(&str, &str, &Derived) -> Vec<Range<usize>> + Send + Sync;

impl House {
    /// The names of all notes of a workspace.
    pub async fn names(&self, workspace: &str) -> Result<Names, NoteError> {
        let mut others: HashMap<String, Vec<String>> = HashMap::new();
        for Value { note, text } in self.store.other_names(workspace).await? {
            others.entry(note).or_default().extend(listed(&text));
        }
        let named = self.store.all(workspace).await?.into_iter().map(|head| Named {
            others: others.remove(&head.note).unwrap_or_default(),
            former: head.former,
            id: head.note,
            folder: head.folder,
            title: head.title,
        });
        Ok(Names::new(named.collect()))
    }

    /// The tags of all notes, in the texts and in their properties; those of most notes first.
    pub async fn tags(&self, workspace: &str) -> Result<Vec<Tag>, NoteError> {
        let (notes, _) = self.held(workspace, PATIENCE).await?;
        tokio::task::spawn_blocking(move || tags_of(&notes)).await.map_err(unavailable)
    }

    /// Notes with a link that can mean this note. Which of them do, only their text says.
    async fn may_link(&self, workspace: &str, note: &Named) -> Result<Vec<String>, NoteError> {
        let names = [&note.title].into_iter().chain(&note.others).chain(&note.former);
        let keys: HashSet<String> = names.map(|name| title_key(name)).collect();
        self.store.linking(workspace, &keys.into_iter().collect::<Vec<_>>()).await
    }

    /// The places that `find` gives in these notes, by the id, the text and what it consists of.
    async fn places(&self, workspace: &str, notes: Vec<String>, find: Arc<Finder>) -> Result<Vec<FromNote>, NoteError> {
        let infos = self.store.list(workspace).await?;
        let infos: HashMap<String, NoteInfo> = infos.into_iter().map(|info| (info.id.0.clone(), info)).collect();
        let notes: Vec<NoteId> = notes.into_iter().filter(|note| infos.contains_key(note)).map(NoteId).collect();
        let infos = Arc::new(infos);
        let mut out = Vec::new();
        for group in notes.chunks(GROUP) {
            let texts = self.texts(workspace, group).await?;
            let (find, infos) = (find.clone(), infos.clone());
            let found = tokio::task::spawn_blocking(move || {
                let found = texts.into_iter().filter_map(|NoteNow { id, text, .. }| {
                    let derived = Derived::full(&text);
                    let ranges = find(&id.0, &text, &derived);
                    let blocks = if ranges.is_empty() { return None } else { blocks(&text, &derived) };
                    let places = ranges.into_iter().map(|range| {
                        let (around, inside) = around(&text, &blocks, &range);
                        Place { range, around, inside }
                    });
                    Some(FromNote { note: infos[&id.0].clone(), places: places.collect() })
                });
                found.collect::<Vec<_>>()
            });
            out.extend(found.await.map_err(unavailable)?);
        }
        out.sort_by(|a, b| (&a.note.folder, &a.note.title).cmp(&(&b.note.folder, &b.note.title)));
        Ok(out)
    }

    /// Every link to a note, by whichever of its names.
    pub async fn links_to(&self, workspace: &str, note: &NoteId) -> Result<Vec<FromNote>, NoteError> {
        let names = self.names(workspace).await?;
        let may = self.may_link(workspace, names.get(&note.0).ok_or(NoteError::NotFound)?).await?;
        let to = note.0.clone();
        let find = move |from: &str, text: &str, derived: &Derived| {
            let links = links(text, derived).into_iter().filter(|link| {
                !link.path.is_empty() && names.find(&link.path, from).is_some_and(|(note, _)| note.id == to)
            });
            links.map(|link| link.range).collect()
        };
        self.places(workspace, may, Arc::new(find)).await
    }

    /// Where other notes have the title or another name of this one without a link.
    pub async fn mentions_of(&self, workspace: &str, note: &NoteId) -> Result<Vec<FromNote>, NoteError> {
        let names = self.names(workspace).await?;
        let Named { title, others, .. } = names.get(&note.0).ok_or(NoteError::NotFound)?.clone();
        let names: Vec<String> = [title].into_iter().chain(others).collect();
        let small: Vec<String> = names.iter().map(|name| name.to_lowercase()).collect();
        let mut notes = self.store.with_words(workspace, SpotKind::Block, &small, true).await?;
        notes.retain(|one| *one != note.0);
        let find = move |_: &str, text: &str, derived: &Derived| {
            mentions(text, derived, names.iter().map(String::as_str)).into_iter().map(|(range, _)| range).collect()
        };
        self.places(workspace, notes, Arc::new(find)).await
    }

    /// Headings or blocks with these words, in one note or in all.
    pub async fn spots(&self, workspace: &str, wanted: Spots) -> Result<Vec<SpotFound>, NoteError> {
        let Spots { kind, note, words, limit } = wanted;
        let words: Arc<Vec<String>> = Arc::new(words.to_lowercase().split_whitespace().map(str::to_owned).collect());
        if let Some(note) = note {
            self.head(workspace, &note.0).await?;
            let text = self.text(&note.0).await?;
            let found = tokio::task::spawn_blocking(move || spots_in(&note, &text, kind, &words));
            let mut found = found.await.map_err(unavailable)?;
            found.truncate(limit);
            return Ok(found);
        }
        let notes = self.store.with_words(workspace, kind, &words, false).await?;
        let notes: Vec<NoteId> = notes.into_iter().map(NoteId).collect();
        let mut found = Vec::new();
        for group in notes.chunks(GROUP) {
            let texts = self.texts(workspace, group).await?;
            let words = words.clone();
            let some = tokio::task::spawn_blocking(move || {
                texts.iter().flat_map(|now| spots_in(&now.id, &now.text, kind, &words)).collect::<Vec<_>>()
            });
            found.extend(some.await.map_err(unavailable)?);
            if found.len() >= limit {
                break;
            }
        }
        found.truncate(limit);
        Ok(found)
    }

    /// The name of a block for a link to it. One without a name gets one in its note.
    pub(crate) async fn name_block(
        &self,
        head: Head,
        block: SpotFound,
        login: &Actor,
        rights: Rights,
    ) -> Result<String, NoteError> {
        let text = self.text(&head.note).await?;
        let found = tokio::task::spawn_blocking(move || {
            let all = blocks(&text, &Derived::full(&text));
            let same = all.iter().filter(|one| words_of(&text, one) == block.text);
            let found = nearest(same.map(|one| (one.range.start, one.clone())), block.range.start);
            let taken: HashSet<String> = all.into_iter().filter_map(|one| Some(one.name?.0)).collect();
            (found, taken, block)
        });
        let (found, taken, block) = found.await.map_err(unavailable)?;
        let found = found.ok_or_else(|| unavailable("This block is not there any more."))?;
        if let Some((name, _)) = found.name {
            return Ok(name);
        }
        let name = std::iter::repeat_with(|| format!("{:06x}", fresh_window() & 0xff_ffff));
        let name = name.into_iter().find(|name| !taken.contains(name)).expect("the names do not end");
        let what = format!("Named a block ^{name}");
        let new = name.clone();
        let worker = move |_: &Head, text: &str, derived: &Derived, _: &[Record]| {
            let all = blocks(text, derived);
            let same = all.iter().filter(|one| one.name.is_none() && words_of(text, one) == block.text);
            let found = nearest(same.map(|one| (one.range.start, one)), block.range.start);
            let (at, name) = found.ok_or("This block is not there any more.")?.name_it(text, &new);
            Ok(Work { pieces: vec![Piece::Insert(at, name)], places: 1, left: Vec::new() })
        };
        let plan = plan(&head, login, what);
        let acted = act(self, vec![head.note.clone()], plan, within(rights, Arc::new(worker))).await?;
        if acted.notes == 0 {
            Err(NoteError::NotAllowed)
        } else {
            Ok(name)
        }
    }

    /// Changes the links to a heading or a block of `head` with the change of the note itself, which `own` gives.
    async fn move_spot(
        &self,
        head: Head,
        spot: SpotMove,
        what: String,
        own: impl Fn(&str, &Derived) -> Option<Edit> + Send + Sync + 'static,
        (login, rights): (&Actor, Rights),
    ) -> Result<Acted, NoteError> {
        let names = self.names(&head.workspace).await?;
        let mut notes = self.may_link(&head.workspace, names.get(&head.note).ok_or(NoteError::NotFound)?).await?;
        notes.push(head.note.clone());
        notes.sort();
        notes.dedup();
        let (note, moved) = (head.note.clone(), Move { before: names.clone(), after: names, spot: Some(spot) });
        let worker = move |its: &Head, text: &str, derived: &Derived, _: &[Record]| {
            let mut done = moved.relink(&its.note, text, derived);
            let mut work = Work { places: done.edits.len(), ..Work::default() };
            if its.note == note {
                let own = own(text, derived).ok_or("The note changed at the same moment. Try it again.")?;
                done.edits.retain(|(range, _)| range.end <= own.0.start || own.0.end <= range.start);
                done.edits.push(own);
            }
            work.pieces = pieces(done.edits);
            if done.left > 0 {
                work.left.push(left(&its.title, IN_DEFINITION));
            }
            Ok(work)
        };
        act(self, notes, plan(&head, login, what), within(rights, Arc::new(worker))).await
    }

    /// Gives a heading another text and changes every link to it.
    pub(crate) async fn rename_heading(
        &self,
        head: Head,
        rename: RenameHeading,
        login: &Actor,
        rights: Rights,
    ) -> Result<Acted, NoteError> {
        let RenameHeading { at, from, to } = rename;
        let to = to.trim().to_owned();
        if to.is_empty() || to.contains(['\n', '\r']) {
            return Err(unavailable("A heading is one line and cannot be empty."));
        }
        let text = self.text(&head.note).await?;
        let all = headings(&text, &Derived::full(&text));
        let same = all.iter().enumerate().filter(|(_, heading)| heading.text == from);
        let index = nearest(same.map(|(index, heading)| (heading.text_at.start, index)), at);
        let index = index.ok_or_else(|| unavailable("This heading is not there any more."))?;
        let before: Vec<(u8, String)> = all.iter().map(|one| (one.level, one.text.clone())).collect();
        let what = format!("Renamed the heading \u{201c}{from}\u{201d} to \u{201c}{to}\u{201d}");
        let spot = SpotMove::Heading { note: head.note.clone(), headings: all, index, text: to.clone() };
        let own = move |text: &str, derived: &Derived| {
            let now = headings(text, derived);
            let same = now.iter().map(|one| (one.level, &one.text)).eq(before.iter().map(|one| (one.0, &one.1)));
            same.then(|| (now[index].text_at.clone(), to.clone()))
        };
        self.move_spot(head, spot, what, own, (login, rights)).await
    }

    pub(crate) async fn rename_block(
        &self,
        head: Head,
        rename: RenameBlock,
        login: &Actor,
        rights: Rights,
    ) -> Result<Acted, NoteError> {
        let RenameBlock { from, to } = rename;
        if to.is_empty() || !to.bytes().all(|one| one.is_ascii_alphanumeric() || one == b'-') {
            return Err(unavailable("The name of a block has only letters from a to z, digits and hyphens."));
        }
        let text = self.text(&head.note).await?;
        let has = |name: &str| {
            let all = blocks(&text, &Derived::full(&text));
            all.into_iter().any(|block| block.name.is_some_and(|own| own.0.eq_ignore_ascii_case(name)))
        };
        if !has(&from) {
            return Err(unavailable("This block is not there any more."));
        }
        if !from.eq_ignore_ascii_case(&to) && has(&to) {
            return Err(unavailable("There is a block with this name already."));
        }
        let what = format!("Renamed the block ^{from} to ^{to}");
        let spot = SpotMove::Block { note: head.note.clone(), from: from.clone(), to: to.clone() };
        let own = move |text: &str, derived: &Derived| {
            let mut names = blocks(text, derived).into_iter().filter_map(|block| block.name);
            let (_, place) = names.find(|(name, _)| name.eq_ignore_ascii_case(&from))?;
            Some((place, format!("^{to}")))
        };
        self.move_spot(head, spot, what, own, (login, rights)).await
    }

    /// Makes links to a note of places where its name stands. One that changed since stays, and is named.
    pub(crate) async fn link_mentions(
        &self,
        to: Head,
        which: LinkMentions,
        login: &Actor,
        rights: Rights,
    ) -> Result<Acted, NoteError> {
        let LinkMentions { mentions: wanted, style } = which;
        let names = self.names(&to.workspace).await?;
        let Named { title, others, .. } = names.get(&to.note).ok_or(NoteError::NotFound)?.clone();
        let own: Vec<String> = [title].into_iter().chain(others).collect();
        let mut by_note: BTreeMap<String, Vec<Mention>> = BTreeMap::new();
        for mention in wanted {
            by_note.entry(mention.note.0.clone()).or_default().push(mention);
        }
        let heads = self.store.heads(&by_note.keys().cloned().collect::<Vec<_>>()).await?;
        let here = heads.into_iter().filter(|head| head.workspace == to.workspace);
        let notes: Vec<String> = here.map(|head| head.note).collect();
        let what = format!("Linked mentions of \u{201c}{}\u{201d}", to.title);
        let plan = plan(&to, login, what);
        let note = to.note;
        let worker = move |its: &Head, text: &str, derived: &Derived, _: &[Record]| {
            let there = mentions(text, derived, own.iter().map(String::as_str));
            let (mut edits, mut work) = (Vec::new(), Work::default());
            for Mention { range, words, .. } in &by_note[&its.note] {
                let is_there = there.iter().any(|(at, _)| at == range) && text.get(range.clone()) == Some(words);
                let link = is_there.then(|| linked(&names, &its.note, &note, words, style)).flatten();
                match link {
                    Some(link) => edits.push((range.clone(), link)),
                    None => work.left.push(left(&its.title, format!("\u{201c}{words}\u{201d} is not there any more."))),
                }
            }
            edits.sort_by_key(|edit| edit.0.start);
            edits.dedup();
            work.places = edits.len();
            work.pieces = pieces(edits);
            Ok(work)
        };
        act(self, notes, plan, within(rights, Arc::new(worker))).await
    }
}

fn tags_of(notes: &[Held]) -> Vec<Tag> {
    // By the tag in small letters: how many notes have it, and how often it is written in each way.
    let mut all: HashMap<String, (usize, BTreeMap<String, usize>)> = HashMap::new();
    for note in notes {
        let derived = note.derived();
        let mut own = HashSet::new();
        for item in derived.segs.iter().flat_map(|segment| segment.items()) {
            let written = match item.k {
                I::Tag => vec![item.a.trim_start_matches('#').to_owned()],
                I::Prop if matches!(item.a.to_lowercase().as_str(), "tags" | "tag") => index::tags(&item.b),
                _ => continue,
            };
            for name in written {
                let small = name.to_lowercase();
                let (notes, ways) = all.entry(small.clone()).or_default();
                *notes += usize::from(own.insert(small));
                *ways.entry(name).or_default() += 1;
            }
        }
    }
    let tags = all.into_values().filter_map(|(notes, ways)| {
        let (name, _) = ways.into_iter().max_by_key(|(_, times)| *times)?;
        Some(Tag { name, notes })
    });
    let mut tags: Vec<Tag> = tags.collect();
    tags.sort_by(|a, b| b.notes.cmp(&a.notes).then_with(|| a.name.cmp(&b.name)));
    tags
}

fn spots_in(note: &NoteId, text: &str, kind: SpotKind, words: &[String]) -> Vec<SpotFound> {
    let derived = Derived::full(text);
    let fits = |spot: &SpotFound| {
        let small = spot.text.to_lowercase();
        !small.is_empty() && words.iter().all(|word| small.contains(word))
    };
    let spots: Vec<SpotFound> = match kind {
        SpotKind::Heading => headings(text, &derived)
            .into_iter()
            .map(|one| SpotFound { note: note.clone(), range: one.range, level: one.level, text: one.text, name: None })
            .collect(),
        SpotKind::Block => blocks(text, &derived)
            .into_iter()
            .map(|one| SpotFound {
                note: note.clone(),
                text: words_of(text, &one),
                name: one.name.map(|(name, _)| name),
                range: one.range,
                level: 0,
            })
            .collect(),
    };
    spots.into_iter().filter(fits).collect()
}

/// The routes, which the host puts beside those of the notes:
///
/// - `POST /workspaces/:workspace/loom/notes/names` and `/spots`, and `/blocks/name`;
/// - `GET /workspaces/:workspace/loom/notes/tags`;
/// - `GET .../notes/:note/links` and `/mentions`, and `POST .../mentions/link`;
/// - `POST .../notes/:note/headings/rename` and `/blocks/rename`.
pub fn loom_routes<H: Host>(host: H) -> Router {
    let path = |rest: &str| format!("/workspaces/:workspace/loom/notes/{rest}");
    Router::new()
        .route(&path("names"), post(names::<H>))
        .route(&path("spots"), post(spots::<H>))
        .route(&path("tags"), get(tags::<H>))
        .route(&path("blocks/name"), post(name_block::<H>))
        .route(&path(":note/links"), get(links_to::<H>))
        .route(&path(":note/mentions"), get(mentions_of::<H>))
        .route(&path(":note/mentions/link"), post(link_mentions::<H>))
        .route(&path(":note/headings/rename"), post(rename_heading::<H>))
        .route(&path(":note/blocks/rename"), post(rename_block::<H>))
        .with_state(host)
}

/// The names with a number that changes with them; nothing when the caller has these already.
async fn names<H: Host>(
    State(host): State<H>,
    Path(workspace): Path<String>,
    headers: HeaderMap,
    Json(known): Json<Option<u64>>,
) -> Answer {
    host.login(&headers, &workspace, false).await?;
    let names = host.house().await?.names(&workspace).await;
    answer(names.map(|names| {
        let mut hasher = DefaultHasher::new();
        for Named { id, folder, title, others, former } in names.all() {
            (id, folder, title, others, former).hash(&mut hasher);
        }
        let number = hasher.finish();
        (known != Some(number)).then(|| (number, names.all().to_vec()))
    }))
}

async fn spots<H: Host>(
    State(host): State<H>,
    Path(workspace): Path<String>,
    headers: HeaderMap,
    Json(wanted): Json<Spots>,
) -> Answer {
    host.login(&headers, &workspace, false).await?;
    answer(host.house().await?.spots(&workspace, wanted).await)
}

async fn tags<H: Host>(State(host): State<H>, Path(workspace): Path<String>, headers: HeaderMap) -> Answer {
    host.login(&headers, &workspace, false).await?;
    answer(host.house().await?.tags(&workspace).await)
}

async fn name_block<H: Host>(
    State(host): State<H>,
    Path(workspace): Path<String>,
    headers: HeaderMap,
    Json(block): Json<SpotFound>,
) -> Answer {
    let (login, house, head) = at(&host, &headers, (&workspace, &block.note.0), false).await?;
    // Who may only read can still link to a block that has a name.
    let rights = Rights::of_workspace(host.may_write(&headers, &workspace).await);
    answer(house.name_block(head, block, &login, rights).await)
}

async fn links_to<H: Host>(
    State(host): State<H>,
    Path((workspace, note)): Path<(String, String)>,
    headers: HeaderMap,
) -> Answer {
    let (_, house, _) = at(&host, &headers, (&workspace, &note), false).await?;
    answer(house.links_to(&workspace, &NoteId(note)).await)
}

async fn mentions_of<H: Host>(
    State(host): State<H>,
    Path((workspace, note)): Path<(String, String)>,
    headers: HeaderMap,
) -> Answer {
    let (_, house, _) = at(&host, &headers, (&workspace, &note), false).await?;
    answer(house.mentions_of(&workspace, &NoteId(note)).await)
}

async fn link_mentions<H: Host>(
    State(host): State<H>,
    Path((workspace, note)): Path<(String, String)>,
    headers: HeaderMap,
    Json(which): Json<LinkMentions>,
) -> Answer {
    let (login, house, head) = at(&host, &headers, (&workspace, &note), true).await?;
    let rights = Rights::of_workspace(host.may_write(&headers, &workspace).await);
    answer(house.link_mentions(head, which, &login, rights).await)
}

async fn rename_heading<H: Host>(
    State(host): State<H>,
    Path((workspace, note)): Path<(String, String)>,
    headers: HeaderMap,
    Json(rename): Json<RenameHeading>,
) -> Answer {
    let (login, house, head) = at(&host, &headers, (&workspace, &note), true).await?;
    let rights = Rights::of_workspace(host.may_write(&headers, &workspace).await);
    answer(house.rename_heading(head, rename, &login, rights).await)
}

async fn rename_block<H: Host>(
    State(host): State<H>,
    Path((workspace, note)): Path<(String, String)>,
    headers: HeaderMap,
    Json(rename): Json<RenameBlock>,
) -> Answer {
    let (login, house, head) = at(&host, &headers, (&workspace, &note), true).await?;
    let rights = Rights::of_workspace(host.may_write(&headers, &workspace).await);
    answer(house.rename_block(head, rename, &login, rights).await)
}
