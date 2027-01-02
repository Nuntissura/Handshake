//! What a person does with notes and folders. Each is one action: done for everything in it or for nothing, and taken
//! back as one. The links to the notes change with them.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use handshake_note_interface::{Acted, Actor, Arrange, By, Leave, Left, NoteError, NoteId};
use handshake_note_links::{
    blocks, headings, is_address, title_key, write, Edit, FilesMoved, Move, Relink, SpotKind, SpotMove, Style,
};
use handshake_note_parse::{front_len, Derived, I};
use handshake_note_sync::place::{self, both, Piece};
use handshake_note_sync::wire::NewNote;
use handshake_note_sync::Splice;

use crate::action::{act, changed, stored_receipt, ActionRequest, Plan, Work, REQUEST_PREFIX};
use crate::house::{add_new, fresh_note, House};
use crate::log::{self, Record};
use crate::order::{below, check_folder, joined, left, place, split, wrong_title, Order, Place, Placed, Shelf};
use crate::store::{unavailable, Batch, Head};

const TAKEN: &str = "There is a note with this name already.";
const TAKEN_FOLDER: &str = "There is a folder with this name already.";
const NOT_THERE: &str = "It is not there any more.";

/// An action while it is planned: everything as it was, and as it will be.
struct Draft {
    workspace: String,
    before: Shelf,
    after: Shelf,
    order: Order,
    left: Vec<Left>,
}

impl Draft {
    async fn new(house: &House, workspace: &str) -> Result<Self, NoteError> {
        let before = Shelf::read(house, workspace).await?;
        let after = before.clone();
        Ok(Draft { workspace: workspace.to_owned(), before, after, order: Order::default(), left: Vec::new() })
    }

    fn put(&mut self, note: &str, from: Option<Place>, to: Place) {
        // A folder stays when its last note leaves it.
        if let Some(from) = from.as_ref().filter(|from| from.deleted_at.is_none()) {
            self.keep_folder(&from.folder.clone());
        }
        if to.deleted_at.is_none() {
            self.keep_folder(&to.folder);
        }
        let placed = Placed { note: note.to_owned(), from, to };
        self.after.put(&placed, &self.workspace);
        self.order.places.push(placed);
    }

    fn keep_folder(&mut self, folder: &str) {
        if !folder.is_empty() && !self.order.folders_kept.iter().any(|kept| kept == folder) {
            self.order.folders_kept.push(folder.to_owned());
        }
    }

    fn new_folder(&mut self, path: &str) {
        self.after.add_folder(path);
        self.order.folders_new.push(path.to_owned());
    }

    fn folder_gone(&mut self, path: String) {
        self.after.folders.remove(&path.to_lowercase());
        self.order.folders_gone.push(path);
    }

    /// The folders as they are written, without those that lie in another one of them.
    fn folders(&mut self, folders: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        for folder in folders {
            match self.before.folders.get(&folder.to_lowercase()) {
                Some(_) if folders.iter().any(|other| below(folder, other).is_some_and(|rest| !rest.is_empty())) => {}
                Some(path) if !out.contains(path) => out.push(path.clone()),
                Some(_) => {}
                None => self.left.push(left(folder, NOT_THERE)),
            }
        }
        out
    }

    /// The notes that are there and in none of these folders.
    fn notes(&mut self, notes: &[NoteId], folders: &[String]) -> Vec<Head> {
        let mut out: Vec<Head> = Vec::new();
        for NoteId(note) in notes {
            match self.before.head(note) {
                Some(head) if folders.iter().any(|folder| below(&head.folder, folder).is_some()) => {}
                Some(head) if out.iter().all(|one| one.note != *note) => out.push(head.clone()),
                Some(_) => {}
                None => self.left.push(left(note, NOT_THERE)),
            }
        }
        out
    }

    /// A folder with everything in it gets another path.
    fn carry(&mut self, folder: &str, to: &str) {
        let moved = |path: &str| match below(path, folder) {
            Some("") | None => to.to_owned(),
            Some(rest) => joined(to, rest),
        };
        let (notes, folders) = (self.after.notes_in(folder), self.after.folders_in(folder));
        self.keep_folder(split(folder).0);
        for path in &folders {
            self.folder_gone(path.clone());
        }
        for path in &folders {
            self.new_folder(&moved(path));
        }
        for head in notes {
            let to = Place { folder: moved(&head.folder), title: head.title.clone(), deleted_at: None };
            let placed = Placed { note: head.note.clone(), from: Some(place(&head)), to };
            self.after.put(&placed, &self.workspace);
            self.order.places.push(placed);
        }
    }

    /// Carries the action out and changes the links that would mean another note after it. Links to a note that is
    /// deleted stay as they are, and mean it again when it is back.
    async fn carry_out(self, house: &House, what: String, login: &Actor, fresh: Batch) -> Result<Acted, NoteError> {
        let Draft { workspace, before, after, order, mut left } = self;
        if order == Order::default() {
            return Ok(Acted { action: String::new(), notes: 0, places: 0, left, made: Vec::new() });
        }
        let (mut notes, mut titles) = (Vec::new(), Vec::new());
        for Placed { note, from, to } in order.places.iter().filter(|placed| placed.to.deleted_at.is_none()) {
            match from {
                Some(from) if from.deleted_at.is_some() => continue,
                Some(from) => {
                    notes.push(note.clone());
                    titles.extend([title_key(&from.title), title_key(&to.title)]);
                }
                // A new note takes links away from others only when they have the same title.
                None if before.has_title(&to.title) => titles.push(title_key(&to.title)),
                None => {}
            }
        }
        if !titles.is_empty() {
            notes.extend(house.store.linking(&workspace, &titles).await?);
        }
        let links = Move { before: before.names(), after: after.names(), spot: None };
        let worker = move |its: &Head, text: &str, derived: &Derived, _: &[Record]| {
            let Relink { edits, left } = links.relink(&its.note, text, derived);
            Ok(work(its, edits, left))
        };
        let mut plan = Plan::new(&workspace, login, what, order, None);
        plan.fresh = fresh;
        let mut acted = act(house, notes, plan, Arc::new(worker)).await?;
        acted.left.append(&mut left);
        Ok(acted)
    }

    async fn relink(self, house: &House, what: String, login: &Actor) -> Result<Acted, NoteError> {
        self.carry_out(house, what, login, Batch::default()).await
    }
}

/// The work of these changes, which are in order. It goes from the end of the text to its begin.
fn work(its: &Head, edits: Vec<Edit>, elsewhere: usize) -> Work {
    let mut work = Work { places: edits.len(), ..Work::default() };
    for (at, new) in edits.into_iter().rev() {
        if !at.is_empty() {
            work.pieces.push(Piece::Delete(at.start, at.len()));
        }
        if !new.is_empty() {
            work.pieces.push(Piece::Insert(at.start, new));
        }
    }
    if elsewhere > 0 {
        work.left.push(left(&its.title, "The address of a link is in a definition elsewhere in the note."));
    }
    work
}

/// The text after these changes, which are in order.
fn edited(text: &str, edits: &[Edit]) -> String {
    let (mut out, mut at) = (String::with_capacity(text.len()), 0);
    for (range, new) in edits {
        out.push_str(&text[at..range.start]);
        out.push_str(new);
        at = range.end;
    }
    out.push_str(&text[at..]);
    out
}

/// In the words of the history.
fn named(verb: &str, notes: usize, folders: &[String], first: Option<&str>) -> String {
    match (notes, folders) {
        (1, []) => format!("{verb} \u{201c}{}\u{201d}", first.unwrap_or_default()),
        (0, [folder]) => format!("{verb} folder \u{201c}{folder}\u{201d}"),
        (notes, []) => format!("{verb} {notes} notes"),
        (notes, folders) => format!("{verb} {} notes and folders", notes + folders.len()),
    }
}

fn now_deleted(head: &Head) -> Place {
    Place { deleted_at: Some(log::now()), ..place(head) }
}

impl House {
    pub(crate) async fn folders(&self, workspace: &str) -> Result<Vec<String>, NoteError> {
        Ok(Shelf::read(self, workspace).await?.folders.into_values().collect())
    }

    /// Gives a note another title and changes every link to it.
    pub(crate) async fn rename(&self, head: Head, title: &str, login: &Actor) -> Result<Acted, NoteError> {
        if let Some(why) = wrong_title(title) {
            return Err(unavailable(why));
        }
        let _one = self.arranging.lock().await;
        let mut draft = Draft::new(self, &head.workspace).await?;
        let Some(head) = draft.before.head(&head.note).cloned() else { return Err(NoteError::NotFound) };
        draft.after.heads.retain(|one| one.note != head.note);
        if draft.after.has_note(&head.folder, title) {
            return Err(unavailable(TAKEN));
        }
        let to = Place { title: title.to_owned(), ..place(&head) };
        draft.put(&head.note, Some(place(&head)), to);
        let what = format!("Renamed \u{201c}{}\u{201d} to \u{201c}{title}\u{201d}", head.title);
        draft.relink(self, what, login).await
    }

    /// The caller holds the arranging lock through request lookup and commit.
    pub(crate) async fn arrange(
        &self,
        workspace: &str,
        what: Arrange,
        login: &Actor,
        request: Option<&ActionRequest>,
    ) -> Result<Acted, NoteError> {
        let mut draft = Draft::new(self, workspace).await?;
        match what {
            Arrange::New { folder, title, text } => {
                check_folder(&folder)?;
                if let Some(why) = wrong_title(&title) {
                    return Err(unavailable(why));
                }
                let title = draft.after.free_title(&folder, &title);
                let what = format!("New note \u{201c}{title}\u{201d}");
                let (mut fresh, by) = (Batch::default(), By { author: login.clone(), accepted_by: None });
                let new = NewNote { folder: folder.clone(), title: title.clone(), text };
                let note = fresh_note();
                add_new(&mut fresh, workspace, note.clone(), new, &by, "Made");
                draft.put(&note, None, Place { folder, title, deleted_at: None });
                draft.carry_out(self, what, login, fresh).await
            }
            Arrange::NewFolder { folder } => {
                check_folder(&folder)?;
                if folder.is_empty() || draft.before.has_folder(&folder) {
                    return Err(unavailable(TAKEN_FOLDER));
                }
                draft.new_folder(&folder);
                draft.relink(self, format!("New folder \u{201c}{folder}\u{201d}"), login).await
            }
            Arrange::RenameFolder { folder, name } => {
                if let Some(why) = wrong_title(&name) {
                    return Err(unavailable(why));
                }
                let Some(path) = draft.before.folders.get(&folder.to_lowercase()).cloned() else {
                    return Err(unavailable(NOT_THERE));
                };
                let to = joined(split(&path).0, &name);
                if to.to_lowercase() != path.to_lowercase() && draft.before.has_folder(&to) {
                    return Err(unavailable(TAKEN_FOLDER));
                }
                if to != path {
                    draft.carry(&path, &to);
                }
                let what = format!("Renamed folder \u{201c}{path}\u{201d} to \u{201c}{name}\u{201d}");
                draft.relink(self, what, login).await
            }
            Arrange::Move { notes, folders, into } => {
                check_folder(&into)?;
                let folders = draft.folders(&folders);
                let notes = draft.notes(&notes, &folders);
                let what = named("Moved", notes.len(), &folders, notes.first().map(|head| head.title.as_str()));
                for path in folders {
                    let to = joined(&into, split(&path).1);
                    if to.to_lowercase() == path.to_lowercase() {
                    } else if below(&to, &path).is_some() {
                        draft.left.push(left(path, "A folder cannot go into itself."));
                    } else if draft.after.has_folder(&to) {
                        draft.left.push(left(path, TAKEN_FOLDER));
                    } else {
                        draft.carry(&path, &to);
                    }
                }
                for head in notes.iter().filter(|head| head.folder.to_lowercase() != into.to_lowercase()) {
                    if draft.after.has_note(&into, &head.title) {
                        draft.left.push(left(&head.title, TAKEN));
                    } else {
                        let to = Place { folder: into.clone(), ..place(head) };
                        draft.put(&head.note, Some(place(head)), to);
                    }
                }
                draft.relink(self, what, login).await
            }
            Arrange::Delete { notes, folders } => {
                let folders = draft.folders(&folders);
                let notes = draft.notes(&notes, &folders);
                let what = named("Deleted", notes.len(), &folders, notes.first().map(|head| head.title.as_str()));
                for head in &notes {
                    draft.put(&head.note, Some(place(head)), now_deleted(head));
                }
                for folder in folders {
                    draft.keep_folder(split(&folder).0);
                    for head in draft.after.notes_in(&folder) {
                        let placed =
                            Placed { note: head.note.clone(), from: Some(place(&head)), to: now_deleted(&head) };
                        draft.after.put(&placed, workspace);
                        draft.order.places.push(placed);
                    }
                    draft.after.folders_in(&folder).into_iter().for_each(|path| draft.folder_gone(path));
                }
                draft.relink(self, what, login).await
            }
            Arrange::PutBack { notes } => {
                let ids: Vec<String> = notes.into_iter().map(|note| note.0).collect();
                let heads = self.store.heads(&ids).await?;
                let heads: Vec<Head> =
                    heads.into_iter().filter(|head| head.workspace == workspace && head.deleted_at.is_some()).collect();
                let what = named("Put back", heads.len(), &[], heads.first().map(|head| head.title.as_str()));
                for head in heads {
                    let title = draft.after.free_title(&head.folder, &head.title);
                    if title != head.title {
                        let why = "Another note has this name by now, so it is called";
                        draft.left.push(left(&head.title, format!("{why} \u{201c}{title}\u{201d}.")));
                    }
                    let to = Place { folder: head.folder.clone(), title, deleted_at: None };
                    draft.put(&head.note, Some(place(&head)), to);
                }
                draft.relink(self, what, login).await
            }
            Arrange::Copy { notes, folders, into } => self.copy(draft, &notes, &folders, &into, login).await,
            Arrange::Merge { into, notes } => self.merge(draft, &into.0, &notes, login).await,
            Arrange::TakeOut { note, at, text, folder, title, leave } => {
                self.take_out(draft, &note.0, (at, &text), (&folder, &title), leave, login).await
            }
            Arrange::FilesMoved { moved } => self.files_moved(draft, moved, login, request).await,
        }
    }

    /// The links in all notes follow files that were moved or renamed.
    async fn files_moved(
        &self,
        draft: Draft,
        moved: Vec<(String, String)>,
        login: &Actor,
        request: Option<&ActionRequest>,
    ) -> Result<Acted, NoteError> {
        let (addresses, names): (Vec<_>, Vec<_>) = moved.iter().map(|(from, _)| from).partition(|from| is_address(from));
        let key = |name: &&String| {
            let name = title_key(name);
            name.strip_suffix(".md").map(str::to_owned).unwrap_or(name)
        };
        let names: Vec<String> = names.iter().map(key).collect();
        let mut notes = Vec::new();
        if !names.is_empty() {
            notes = self.store.linking(&draft.workspace, &names).await?;
        }
        if !addresses.is_empty() {
            // The index of links knows only the last part of an address, and a folder can have moved.
            let words = ["file:///".to_owned()];
            notes.extend(self.store.with_words(&draft.workspace, SpotKind::Block, &words, false).await?);
        }
        notes.retain(|note| draft.before.head(note).is_some());
        if notes.is_empty() && request.is_none() {
            return Ok(Acted { action: String::new(), notes: 0, places: 0, left: Vec::new(), made: Vec::new() });
        }
        let what = match &moved[..] {
            [_] => "The links follow a file that was moved or renamed".to_owned(),
            many => format!("The links follow {} files that were moved or renamed", many.len()),
        };
        let plan = Plan::new(&draft.workspace, login, what, Order::default(), None).with_request(request);
        let links = FilesMoved { names: draft.before.names(), moved };
        let worker = move |its: &Head, text: &str, derived: &Derived, _: &[Record]| {
            let Relink { edits, left: elsewhere } = links.relink(&its.note, text, derived);
            let mut work = work(its, edits, 0);
            if elsewhere > 0 {
                work.left.push(left(&its.title, "A link to a file that was moved could not be changed in this note."));
            }
            Ok(work)
        };
        let mut acted = act(self, notes, plan, Arc::new(worker)).await?;
        if acted.notes == 0 {
            // There is nothing to take back.
            acted.action.clear();
        }
        Ok(acted)
    }

    async fn copy(
        &self,
        mut draft: Draft,
        notes: &[NoteId],
        folders: &[String],
        into: &str,
        login: &Actor,
    ) -> Result<Acted, NoteError> {
        check_folder(into)?;
        let folders = draft.folders(folders);
        let notes = draft.notes(notes, &folders);
        let what = named("Copied", notes.len(), &folders, notes.first().map(|head| head.title.as_str()));
        let mut copies: Vec<(Head, String)> = notes.into_iter().map(|head| (head, into.to_owned())).collect();
        for folder in &folders {
            let to = draft.after.free_folder(into, split(folder).1);
            let moved = |path: &str| match below(path, folder) {
                Some("") | None => to.clone(),
                Some(rest) => joined(&to, rest),
            };
            for path in draft.before.folders_in(folder) {
                draft.new_folder(&moved(&path));
            }
            for head in draft.before.notes_in(folder) {
                let to = moved(&head.folder);
                copies.push((head, to));
            }
        }
        let (mut fresh, by) = (Batch::default(), By { author: login.clone(), accepted_by: None });
        for (head, folder) in copies {
            let title = draft.after.free_title(&folder, &head.title);
            let text = self.text(&head.note).await?;
            let new = NewNote { folder: folder.clone(), title: title.clone(), text };
            let what = format!("Copied from \u{201c}{}\u{201d}", head.title);
            let note = fresh_note();
            add_new(&mut fresh, &draft.workspace, note.clone(), new, &by, &what);
            draft.put(&note, None, Place { folder, title, deleted_at: None });
        }
        draft.carry_out(self, what, login, fresh).await
    }

    async fn merge(&self, mut draft: Draft, into: &str, notes: &[NoteId], login: &Actor) -> Result<Acted, NoteError> {
        let Some(target) = draft.before.head(into).cloned() else { return Err(NoteError::NotFound) };
        let mut sources = draft.notes(notes, &[]);
        sources.retain(|head| head.note != into);
        if sources.is_empty() {
            return Err(unavailable("There is no other note to merge."));
        }
        let what = match &sources[..] {
            [one] => format!("Merged \u{201c}{}\u{201d} into \u{201c}{}\u{201d}", one.title, target.title),
            many => format!("Merged {} notes into \u{201c}{}\u{201d}", many.len(), target.title),
        };
        for head in &sources {
            draft.put(&head.note, Some(place(head)), now_deleted(head));
        }
        let ids: Vec<String> = sources.iter().map(|head| head.note.clone()).collect();
        let links = Move {
            before: draft.before.names(),
            after: draft.after.names(),
            spot: Some(SpotMove::Merged { notes: ids, into: into.to_owned() }),
        };
        let (mut still, mut bodies) = (HashMap::new(), Vec::new());
        for head in &sources {
            let (number, text) = self.now(&head.note).await?;
            still.insert(head.note.clone(), number);
            bodies.push(edited(&text, &links.relink(&head.note, &text, &Derived::full(&text)).edits));
        }
        let titles: Vec<String> = sources.iter().map(|head| title_key(&head.title)).collect();
        let mut notes = self.store.linking(&draft.workspace, &titles).await?;
        notes.push(into.to_owned());
        let mut plan = Plan::new(&draft.workspace, login, what, draft.order, None);
        plan.still = still.clone();
        let (into, title) = (into.to_owned(), target.title.clone());
        let worker = move |its: &Head, text: &str, derived: &Derived, _: &[Record]| {
            if still.contains_key(&its.note) {
                return Ok(Work::default());
            }
            let Relink { mut edits, left: elsewhere } = links.relink(&its.note, text, derived);
            let places = edits.len();
            let mut clashes = Vec::new();
            if its.note == into {
                let (mut all, mut feet) = (text.to_owned(), footnotes(derived));
                for body in &bodies {
                    let own = footnotes(&Derived::full(body));
                    clashes.extend(own.intersection(&feet).cloned());
                    feet.extend(own);
                    append(&mut all, body);
                }
                edits.push((text.len()..text.len(), all[text.len()..].to_owned()));
            }
            let mut work = work(its, edits, elsewhere);
            work.places = places;
            for name in clashes {
                let why = format!("Two of the notes have a footnote called \u{201c}{name}\u{201d}.");
                work.left.push(left(&title, why));
            }
            Ok(work)
        };
        let mut acted = act(self, notes, plan, Arc::new(worker)).await?;
        acted.left.append(&mut draft.left);
        Ok(acted)
    }

    async fn take_out(
        &self,
        mut draft: Draft,
        note: &str,
        (at, passage): (usize, &str),
        (folder, title): (&str, &str),
        leave: Leave,
        login: &Actor,
    ) -> Result<Acted, NoteError> {
        let Some(head) = draft.before.head(note).cloned() else { return Err(NoteError::NotFound) };
        check_folder(folder)?;
        if let Some(why) = wrong_title(title) {
            return Err(unavailable(why));
        }
        if draft.before.has_note(folder, title) {
            return Err(unavailable(TAKEN));
        }
        // The last line end stays where it is.
        let passage = passage.trim_end_matches(['\n', '\r']).to_owned();
        if passage.is_empty() {
            return Err(unavailable("Nothing is selected."));
        }
        let (number, text) = self.now(note).await?;
        let end = at + passage.len();
        if text.get(at..end) != Some(passage.as_str()) {
            return Err(changed());
        }
        let derived = Derived::full(&text);
        let to = fresh_note();
        draft.put(&to, None, Place { folder: folder.to_owned(), title: title.to_owned(), deleted_at: None });
        // Links to a heading or block of the passage go with it, and those in it still mean what stays.
        let links = Move {
            before: draft.before.names(),
            after: draft.after.names(),
            spot: Some(SpotMove::Part {
                note: note.to_owned(),
                headings: headings(&text, &derived),
                names: blocks(&text, &derived).into_iter().filter_map(|block| block.name).collect(),
                range: at..end,
                to: to.clone(),
            }),
        };
        let inside = links.relink(note, &text, &derived).edits.into_iter();
        let inside = inside.filter(|(place, _)| at <= place.start && place.end <= end);
        let inside: Vec<Edit> = inside.map(|(place, new)| (place.start - at..place.end - at, new)).collect();
        let made = NewNote { folder: folder.to_owned(), title: title.to_owned(), text: edited(&passage, &inside) };
        let (mut fresh, by) = (Batch::default(), By { author: login.clone(), accepted_by: None });
        let what = format!("Taken out of \u{201c}{}\u{201d}", head.title);
        add_new(&mut fresh, &draft.workspace, to.clone(), made, &by, &what);

        let link = || write(&links.after, note, &to, None, None, Style::default()).unwrap_or_default();
        let in_place = match leave {
            Leave::Link => link(),
            Leave::Embed => format!("!{}", link()),
            Leave::Nothing => String::new(),
        };
        let titles = [title_key(&head.title), title_key(title)];
        let mut notes = self.store.linking(&draft.workspace, &titles).await?;
        notes.push(note.to_owned());
        let what = format!("\u{201c}{title}\u{201d} taken out of \u{201c}{}\u{201d}", head.title);
        let mut plan = Plan::new(&draft.workspace, login, what, draft.order, None);
        plan.fresh = fresh;
        // The passage was found in the text after this entry.
        plan.still = HashMap::from([(note.to_owned(), number)]);
        let note = note.to_owned();
        let worker = move |its: &Head, text: &str, derived: &Derived, _: &[Record]| {
            let Relink { mut edits, left } = links.relink(&its.note, text, derived);
            if its.note == note {
                edits.retain(|(place, _)| place.end <= at || place.start >= end);
                edits.push((at..end, in_place.clone()));
                edits.sort_by_key(|(place, _)| place.start);
            }
            Ok(work(its, edits, left))
        };
        act(self, notes, plan, Arc::new(worker)).await
    }

    /// Takes back an action as one. The caller holds the arranging lock through lookup and commit.
    pub(crate) async fn take_back(
        &self,
        workspace: &str,
        action: &str,
        login: &Actor,
        request: Option<&ActionRequest>,
    ) -> Result<Acted, NoteError> {
        let done = self.store.action(action).await?;
        if done.workspace != workspace {
            return Err(NoteError::NotFound);
        }
        if action.starts_with(REQUEST_PREFIX)
            && stored_receipt(&done)?.is_none_or(|receipt| receipt.outcome.action != action)
        {
            return Err(NoteError::NotFound);
        }
        if self.store.is_taken_back(workspace, action).await? {
            return Err(unavailable("This was taken back already."));
        }
        let order: Order = serde_json::from_str(&done.arranged).map_err(unavailable)?;
        let mut draft = Draft::new(self, workspace).await?;
        let ids: Vec<String> = order.places.iter().map(|placed| placed.note.clone()).collect();
        let heads = self.store.heads(&ids).await?;
        for Placed { note, from, to } in order.places.iter().rev() {
            let Some(head) = heads.iter().find(|head| head.note == *note) else {
                return Err(unavailable("A note of this action was removed for good, so it cannot be taken back."));
            };
            if place(head) != *to {
                draft.left.push(left(&head.title, "The note has another name or place by now and keeps it."));
                continue;
            }
            let back = from.clone().unwrap_or_else(|| now_deleted(head));
            draft.after.heads.retain(|one| one.note != *note);
            if back.deleted_at.is_none() && draft.after.has_note(&back.folder, &back.title) {
                if to.deleted_at.is_none() {
                    draft.after.heads.push(head.clone());
                }
                draft.left.push(left(&head.title, TAKEN));
                continue;
            }
            draft.put(note, Some(to.clone()), back);
        }
        // A folder that the action made goes when nothing is in it; folders in it come first.
        for folder in order.folders_new.iter().rev() {
            if draft.after.notes_in(folder).is_empty() && draft.after.folders_in(folder).len() < 2 {
                draft.folder_gone(folder.clone());
                draft.order.folders_kept.retain(|kept| below(kept, folder).is_none());
            }
        }
        for folder in &order.folders_gone {
            draft.new_folder(folder);
        }

        let records = self.store.of_action(action).await?;
        let mut own = HashMap::new();
        for record in &records {
            own.insert(record.note.clone(), record.splices().map_err(NoteError::Unavailable)?);
        }
        let what = format!("Taken back: {}", done.what);
        let mut plan = Plan::new(workspace, login, what, draft.order, Some(action)).with_request(request);
        if request.is_some() {
            plan.left = std::mem::take(&mut draft.left);
        }
        plan.since = records.iter().map(|record| (record.note.clone(), record.number)).collect();
        let worker =
            move |its: &Head, text: &str, _: &Derived, later: &[Record]| taking_back(its, text, &own[&its.note], later);
        let notes = records.into_iter().map(|record| record.note).collect();
        let mut acted = act(self, notes, plan, Arc::new(worker)).await?;
        acted.left.append(&mut draft.left);
        Ok(acted)
    }
}

/// An action goes from the end of a text to its begin. At each place something went out, came in, or both.
fn taking_back(its: &Head, text: &str, own: &[Splice], later: &[Record]) -> Result<Work, String> {
    let (mut work, mut places, mut at) = (Work::default(), Vec::new(), 0);
    while let Some(first) = own.get(at) {
        let second = own
            .get(at + 1)
            .filter(|second| first.inserted.is_empty() && second.removed.is_empty() && second.pos == first.pos);
        at += if second.is_some() { 2 } else { 1 };
        let (removed, inserted) = (&first.removed, second.map_or(&first.inserted, |second| &second.inserted));
        let mut moved = vec![if inserted.is_empty() {
            Piece::Insert(first.pos, removed.clone())
        } else {
            Piece::Delete(first.pos, inserted.len())
        }];
        moved = both(&moved, &place::of_splices(&own[at..])).0;
        for record in later {
            moved = both(&moved, &place::of_splices(&record.splices()?)).0;
        }
        match &moved[..] {
            [Piece::Delete(at, length)] if text.get(*at..at + length) == Some(inserted) => {
                places.push((*at..at + length, removed.clone()));
            }
            [Piece::Insert(at, _)] => places.push((*at..*at, removed.clone())),
            _ => work.left.push(left(&its.title, "What the action wrote here was changed or removed since.")),
        }
    }
    places.sort_by_key(|(place, _)| place.start);
    let mut done = self::work(its, places, 0);
    done.left.append(&mut work.left);
    Ok(done)
}

fn footnotes(derived: &Derived) -> HashSet<String> {
    derived.of(I::FootDef).into_iter().map(|item| item.a.to_lowercase()).collect()
}

/// Puts a note under another one, with an empty line between them. Its properties would only be text there, so they
/// stay readable as a code block.
fn append(all: &mut String, body: &str) {
    if !all.is_empty() {
        while !all.ends_with("\n\n") {
            all.push('\n');
        }
    }
    let front = front_len(body);
    if front > 0 {
        let lines: Vec<&str> = body[..front].lines().collect();
        let inside = &lines[1..lines.len() - 1];
        if !inside.is_empty() {
            all.push_str(&format!("```yaml\n{}\n```\n\n", inside.join("\n")));
        }
    }
    all.push_str(&body[front..]);
}
