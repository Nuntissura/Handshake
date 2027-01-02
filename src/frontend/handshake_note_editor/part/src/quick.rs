//! Notes that begin in the window, such as a quick note: they can be typed in at once, and become ordinary notes of the
//! workspace as soon as the backend has made them. Until then the text and its undo steps are here.

use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use handshake_note_client::NoteClient;
use handshake_note_interface::{Actor as Who, AllNotes, Arrange, NoteError, NoteId, NoteText, Notes, Saved};
use handshake_note_media::Media;
use handshake_note_pane::embed_loading::NoteEmbeds;
use handshake_shell_backend::{Backend, Running};
use handshake_shell_part::PartWaker;
use handshake_text_view_session::{Actor, Replacement, Source, TextDocument};

use crate::embedded::Embedded;
use crate::kept::{Kept, Telling};
use crate::opened::{markdown, why, Owner};

/// The folder in which quick notes are made.
pub const FOLDER: &str = "Quick notes";
/// A longer first line is no name.
const LONGEST_NAME: usize = 60;
const FIRST_WAIT: Duration = Duration::from_secs(3);
const LONGEST_WAIT: Duration = Duration::from_secs(60);

/// How a note is doing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Keeping {
    /// It is only in this window. With what went wrong, when it was tried.
    Not(Option<String>),
    /// The note is there; the last changes are on their way.
    Saving,
    Yes,
    Failed(String),
}

/// One change, as [`Source::changed`] gave it.
struct Step {
    actor: Actor,
    what: String,
    replacements: Vec<Replacement>,
    joins: bool,
}

/// What one undo takes back: the replacements that bring back the text before, in order.
struct TakeBack {
    actor: Actor,
    replacements: Vec<Replacement>,
}

#[derive(Default)]
struct Inner {
    /// The text while the note is not there.
    text: String,
    steps: Vec<Step>,
    undo: Vec<TakeBack>,
    redo: Vec<TakeBack>,
    incoming: Vec<(Actor, Vec<Replacement>)>,
    kept: Option<(Kept, Telling)>,
}

/// Carries the replacements out, and gives those that take them back.
fn replace(text: &mut String, replacements: &[Replacement]) -> Vec<Replacement> {
    let mut back = Vec::with_capacity(replacements.len());
    for (range, new) in replacements {
        let old = text[range.clone()].to_owned();
        text.replace_range(range.clone(), new);
        back.push((range.start..range.start + new.len(), old));
    }
    back.reverse();
    back
}

impl Inner {
    /// Takes back the last step of `from` when it is of this actor, and gives the other side what takes that back.
    fn step(&mut self, actor: Actor, redo: bool) {
        let from = if redo { &mut self.redo } else { &mut self.undo };
        // What another one wrote after it stays as it is.
        let Some(back) = from.pop_if(|last| last.actor == actor) else { return };
        let again = TakeBack { actor, replacements: replace(&mut self.text, &back.replacements) };
        if redo { self.undo.push(again) } else { self.redo.push(again) }
        let what = if redo { "Redo" } else { "Undo" }.to_owned();
        self.steps.push(Step { actor, what, replacements: back.replacements.clone(), joins: false });
        self.incoming.push((actor, back.replacements));
    }

    /// The note is there, and empty: everything that was done goes into it, each step of who did it.
    fn keep(&mut self, mut kept: Kept, telling: Telling) {
        for step in std::mem::take(&mut self.steps) {
            kept.changed(step.actor, &step.what, step.replacements, step.joins);
        }
        (self.undo, self.redo) = (Vec::new(), Vec::new());
        self.keep_of((kept, telling));
    }

    /// The note is there with the text of the document.
    fn keep_of(&mut self, kept: (Kept, Telling)) {
        self.kept = Some(kept);
    }
}

#[derive(Clone, Default)]
struct Begun(Arc<Mutex<Inner>>);

impl Begun {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Source for Begun {
    fn text(&self) -> String {
        let inner = self.lock();
        inner.kept.as_ref().map_or_else(|| inner.text.clone(), |(kept, _)| kept.text())
    }

    fn changed(&mut self, actor: Actor, what: &str, replacements: Vec<Replacement>, joins: bool) {
        let mut inner = self.lock();
        if let Some((kept, _)) = &mut inner.kept {
            return kept.changed(actor, what, replacements, joins);
        }
        let mut back = replace(&mut inner.text, &replacements);
        match inner.undo.last_mut().filter(|last| joins && last.actor == actor) {
            // The newest is taken back first.
            Some(last) => {
                back.append(&mut last.replacements);
                last.replacements = back;
            }
            None => inner.undo.push(TakeBack { actor, replacements: back }),
        }
        inner.redo.clear();
        inner.steps.push(Step { actor, what: what.to_owned(), replacements, joins });
    }

    fn undo(&mut self, actor: Actor) {
        let mut inner = self.lock();
        match &mut inner.kept {
            Some((kept, _)) => kept.undo(actor),
            None => inner.step(actor, false),
        }
    }

    fn redo(&mut self, actor: Actor) {
        let mut inner = self.lock();
        match &mut inner.kept {
            Some((kept, _)) => kept.redo(actor),
            None => inner.step(actor, true),
        }
    }

    fn incoming(&mut self) -> Vec<(Actor, Vec<Replacement>)> {
        let mut inner = self.lock();
        let mut incoming = std::mem::take(&mut inner.incoming);
        if let Some((kept, _)) = &mut inner.kept {
            incoming.extend(kept.incoming());
        }
        incoming
    }
}

type Made = Result<(NoteId, Box<dyn NoteText>), String>;

enum Stage {
    /// It is made at this time.
    Waits(Instant),
    Comes(Running<Made>, NoteClient, String),
    There(There),
}

/// A note of the workspace in which it was made, also when the window has another one open now.
struct There {
    id: NoteId,
    client: NoteClient,
    workspace: String,
    /// For its view, once.
    embeds: Option<NoteEmbeds>,
}

/// A quick note that is opened again after a restart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Earlier {
    pub id: NoteId,
    /// As [`QuickNotes::name`] gave it.
    pub title: String,
    /// The person gave it a name and a place.
    pub is_saved: bool,
}

enum Opening {
    Waits(Instant),
    Comes(Running<Result<Box<dyn NoteText>, NoteError>>, NoteClient, String),
    There(Box<dyn NoteText>, NoteClient, String),
}

/// An [`Earlier`] note with its text, for [`QuickNotes::adopt`].
pub struct Back {
    earlier: Earlier,
    opening: Opening,
    wait: Duration,
}

struct One {
    number: u64,
    begun: Begun,
    /// Its name in the workspace; there it can have a number behind it.
    title: String,
    /// Its first line when it was closed.
    name: Option<String>,
    /// The person gave it a name and a place.
    is_saved: bool,
    /// Milliseconds since 1970.
    since: i64,
    stage: Stage,
    wait: Duration,
    problem: Option<String>,
    /// It was closed without a text: it goes as soon as it is there.
    goes: bool,
}

/// The notes that began in this window, by the numbers that the holder gives them.
#[derive(Default)]
pub struct QuickNotes {
    waker: Option<PartWaker>,
    backend: Option<Rc<Backend>>,
    client: Option<(Owner, NoteClient)>,
    /// Where the pictures of the notes are. The holder gives it once.
    pub media: Media,
    /// Somebody is signed in, and a workspace is open.
    can_make: bool,
    notes: Vec<One>,
    /// On their way, in the order in which they were pinned.
    earlier: VecDeque<Back>,
    acts: Vec<Running<Result<(), String>>>,
    problems: Vec<String>,
    folders: Option<Running<Result<Vec<String>, String>>>,
    saves: Option<(u64, String, Running<Result<(), String>>)>,
}

/// The first line with something in it, as the name of a note can be.
pub fn name_of(text: &str) -> String {
    let allowed = |letter: char| if letter.is_control() || "\\/:*?\"<>|#^[]".contains(letter) { ' ' } else { letter };
    let lines = text.lines().map(|line| {
        let line: String = line.chars().map(allowed).collect();
        let words: Vec<_> = line.split_whitespace().collect();
        let line: String = words.join(" ").chars().take(LONGEST_NAME).collect();
        line.trim_end_matches(['.', ' ']).to_owned()
    });
    lines.into_iter().find(|line| !line.is_empty()).unwrap_or_else(|| "Quick note".to_owned())
}

/// Gives a quick note its first line as its name. One that has another name or place by now keeps that.
fn rename(client: &NoteClient, note: &NoteId, old: &str, new: &str) -> Result<(), NoteError> {
    let all = client.list()?;
    let Some(info) = all.iter().find(|info| info.id == *note) else { return Ok(()) };
    let number = info.title.strip_prefix(old).map(str::trim_start);
    let is_ours = number.is_some_and(|number| number.chars().all(|letter| letter.is_ascii_digit()));
    if info.folder != FOLDER || !is_ours {
        return Ok(());
    }
    let is_taken = |title: &str| {
        let title = title.to_lowercase();
        all.iter().any(|other| other.id != *note && other.folder == FOLDER && other.title.to_lowercase() == title)
    };
    let mut title = new.to_owned();
    let mut number = 0;
    while is_taken(&title) {
        number += 1;
        title = format!("{new} {number}");
    }
    client.rename(note, &title).map(drop)
}

/// Makes the empty note and opens it. `tried`: an earlier answer may have been lost, so it is looked for first.
fn make(client: &NoteClient, who: &Who, title: &str, since: i64, tried: bool) -> Made {
    if tried {
        // The clock of the backend may differ a little.
        let all = client.list().map_err(why)?;
        let mine = all.into_iter().filter(|info| {
            info.folder == FOLDER && info.title.starts_with(title) && info.made_at >= since - 5_000
        });
        for info in mine {
            let note = client.open(&info.id, who).map_err(why)?;
            if note.text().is_empty() {
                return Ok((info.id, note));
            }
        }
    }
    let new = Arrange::New { folder: FOLDER.to_owned(), title: title.to_owned(), text: String::new() };
    let id = client.arrange(&new).map_err(why)?.made.pop().ok_or("The backend made no note.")?;
    let note = client.open(&id, who).map_err(why)?;
    Ok((id, note))
}

impl QuickNotes {
    pub fn started(&mut self, waker: PartWaker) {
        self.waker = Some(waker);
    }

    /// Nothing of the person who left stays.
    pub fn person_left(&mut self) {
        *self = Self { waker: self.waker.take(), ..Self::default() };
    }

    /// Begins a note with this text, which this actor wrote.
    pub fn begin(&mut self, number: u64, text: &str, actor: Actor) -> Arc<TextDocument> {
        let mut begun = Begun::default();
        if !text.is_empty() {
            begun.changed(actor, "Typing", vec![(0..0, text.to_owned())], false);
        }
        let since = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis() as i64);
        self.notes.push(One {
            number,
            begun: begun.clone(),
            title: name_of(text),
            name: None,
            is_saved: false,
            since,
            stage: Stage::Waits(Instant::now()),
            wait: FIRST_WAIT,
            problem: None,
            goes: false,
        });
        if let Some(waker) = &self.waker {
            waker.wake();
        }
        TextDocument::kept_by(Box::new(begun), text, markdown())
    }

    /// Opens these notes of the open workspace again. They come with [`QuickNotes::take_back`]; one that is not there any
    /// more does not.
    pub fn bring_back(&mut self, notes: Vec<Earlier>) {
        let now = Instant::now();
        self.earlier = notes.into_iter().map(|earlier| Back { earlier, opening: Opening::Waits(now), wait: FIRST_WAIT }).collect();
    }

    /// Those that did not come yet.
    pub fn coming_back(&self) -> impl Iterator<Item = &Earlier> {
        self.earlier.iter().map(|back| &back.earlier)
    }

    /// The next one, when it is there.
    pub fn take_back(&mut self) -> Option<Back> {
        self.earlier.pop_front_if(|back| matches!(back.opening, Opening::There(..)))
    }

    /// Gives it the number under which the holder knows it.
    pub fn adopt(&mut self, number: u64, back: Back) -> Option<Arc<TextDocument>> {
        let Opening::There(mut note, client, workspace) = back.opening else { return None };
        let (backend, (owner, _)) = (self.backend.as_ref()?, self.client.as_ref()?);
        let mut embeds = None;
        if let Some(waker) = self.waker.clone() {
            embeds = Some(Embedded::new(&workspace, &client, backend, &self.media).of(&back.earlier.id, &waker));
            note.on_news(Box::new(move || waker.wake()));
        }
        let text = note.text().to_owned();
        let begun = Begun::default();
        begun.lock().keep_of(Kept::new(note, Who::Person(owner.account.clone())));
        let Earlier { id, title, is_saved } = back.earlier;
        self.notes.push(One {
            number,
            begun: begun.clone(),
            title,
            name: None,
            is_saved,
            since: 0,
            stage: Stage::There(There { id, client, workspace, embeds }),
            wait: FIRST_WAIT,
            problem: None,
            goes: false,
        });
        Some(TextDocument::kept_by(Box::new(begun), &text, markdown()))
    }

    /// What [`QuickNotes::bring_back`] needs of it after a restart, when it is a note of this workspace.
    pub fn earlier(&self, number: u64, workspace: &str) -> Option<Earlier> {
        let one = self.one(number)?;
        let Stage::There(there) = &one.stage else { return None };
        let earlier = Earlier { id: there.id.clone(), title: one.title.clone(), is_saved: one.is_saved };
        (there.workspace == workspace).then_some(earlier)
    }

    fn one(&self, number: u64) -> Option<&One> {
        self.notes.iter().find(|one| one.number == number)
    }

    /// The id of the note, once it is there.
    pub fn id(&self, number: u64) -> Option<&NoteId> {
        match &self.one(number)?.stage {
            Stage::There(there) => Some(&there.id),
            Stage::Waits(_) | Stage::Comes(..) => None,
        }
    }

    /// Where the view of the note gets its pictures and embedded notes. Given once, when the note is there.
    pub fn take_embeds(&mut self, number: u64) -> Option<NoteEmbeds> {
        let one = self.notes.iter_mut().find(|one| one.number == number)?;
        match &mut one.stage {
            Stage::There(there) => there.embeds.take(),
            Stage::Waits(_) | Stage::Comes(..) => None,
        }
    }

    pub fn keeping(&self, number: u64) -> Keeping {
        let Some(one) = self.one(number) else { return Keeping::Not(None) };
        let Some(told) = one.begun.lock().kept.as_ref().map(|(_, telling)| telling.told()) else {
            return Keeping::Not(one.problem.clone());
        };
        match (told.refused, told.saved) {
            (Some(why), _) => Keeping::Failed(why.to_owned()),
            (None, Saved::Yes) => Keeping::Yes,
            (None, Saved::Waiting(_)) => Keeping::Saving,
            (None, Saved::Failed(why)) => Keeping::Failed(why),
        }
    }

    /// What went wrong with names and with empty notes since the last time.
    pub fn take_problems(&mut self) -> Vec<String> {
        std::mem::take(&mut self.problems)
    }

    /// Runs it on a thread that may wait, because the client waits for the backend.
    fn run<T: Send + 'static>(
        backend: &Backend,
        client: NoteClient,
        what: impl FnOnce(&NoteClient) -> Result<T, NoteError> + Send + 'static,
    ) -> Running<Result<T, String>> {
        backend.run(async move {
            let done = tokio::task::spawn_blocking(move || what(&client).map_err(why)).await;
            done.unwrap_or_else(|_| Err("The note could not be changed.".to_owned()))
        })
    }

    fn act(&mut self, client: NoteClient, what: impl FnOnce(&NoteClient) -> Result<(), NoteError> + Send + 'static) {
        if let Some(backend) = &self.backend {
            self.acts.push(Self::run(backend, client, what));
        }
    }

    /// The note was closed with this text. Its first line is its name, and without a text it goes.
    pub fn closed(&mut self, number: u64, text: &str) {
        let Some(at) = self.notes.iter().position(|one| one.number == number) else { return };
        let is_empty = text.trim().is_empty();
        if is_empty && matches!(self.notes[at].stage, Stage::Waits(_)) {
            self.notes.remove(at);
            return;
        }
        let one = &mut self.notes[at];
        (one.goes, one.name) = (is_empty, (!is_empty).then(|| name_of(text)));
        self.settle();
    }

    /// Gives closed notes their names, and lets empty ones go, when they are there.
    fn settle(&mut self) {
        let (mut renames, mut gone) = (Vec::new(), Vec::new());
        self.notes.retain_mut(|one| {
            let Stage::There(there) = &one.stage else { return true };
            if one.goes {
                gone.push((there.client.clone(), there.id.clone()));
                return false;
            }
            if let Some(name) = one.name.take().filter(|name| !one.is_saved && *name != one.title) {
                let old = std::mem::replace(&mut one.title, name.clone());
                renames.push((there.client.clone(), there.id.clone(), old, name));
            }
            true
        });
        for (client, id, old, name) in renames {
            self.act(client, move |client| rename(client, &id, &old, &name));
        }
        for (client, id) in gone {
            let what = Arrange::Delete { notes: vec![id], folders: Vec::new() };
            self.act(client, move |client| client.arrange(&what).map(drop));
        }
    }

    /// The name that the note has or gets, for the person who saves it.
    pub fn name(&self, number: u64) -> Option<String> {
        let one = self.one(number)?;
        // Until it has a name of its own it follows its first line, a moment later.
        Some(if one.is_saved { one.title.clone() } else { name_of(&one.begun.text()) })
    }

    /// Asks for the folders in which this note can be. They come with [`QuickNotes::take_folders`].
    pub fn ask_folders(&mut self, number: u64) {
        let Some(Stage::There(there)) = self.one(number).map(|one| &one.stage) else { return };
        let client = there.client.clone();
        self.folders = self.backend.as_ref().map(|backend| Self::run(backend, client, AllNotes::folders));
    }

    pub fn take_folders(&mut self) -> Option<Result<Vec<String>, String>> {
        let folders = self.folders.as_mut()?.take()?;
        self.folders = None;
        Some(folders)
    }

    /// The person gives the note a name and a folder, empty for the top. [`QuickNotes::take_saved`] says how that went.
    pub fn save(&mut self, number: u64, name: &str, folder: &str) {
        let Some(Stage::There(there)) = self.one(number).map(|one| &one.stage) else { return };
        if self.saves.is_some() {
            return;
        }
        let (client, id) = (there.client.clone(), there.id.clone());
        let (name, folder) = (name.trim().to_owned(), folder.to_owned());
        let title = name.clone();
        let save = move |client: &NoteClient| {
            let all = client.list()?;
            let info = all.iter().find(|info| info.id == id).ok_or(NoteError::NotFound)?;
            let is_taken = all.iter().any(|other| {
                other.id != id && other.folder == folder && other.title.to_lowercase() == name.to_lowercase()
            });
            if is_taken {
                return Err(NoteError::Unavailable("A note with this name is there already.".to_owned()));
            }
            if info.title != name {
                client.rename(&id, &name)?;
            }
            if info.folder != folder {
                let moved = client.arrange(&Arrange::Move { notes: vec![id], folders: Vec::new(), into: folder })?;
                if let Some(left) = moved.left.into_iter().next() {
                    return Err(NoteError::Unavailable(left.reason));
                }
            }
            Ok(())
        };
        self.saves = self.backend.as_ref().map(|backend| (number, title, Self::run(backend, client, save)));
    }

    /// Whether the note got its name and place.
    pub fn take_saved(&mut self) -> Option<Result<(), String>> {
        let done = self.saves.as_mut()?.2.take()?;
        let (number, title, _) = self.saves.take()?;
        if let Some(one) = self.notes.iter_mut().find(|one| one.number == number).filter(|_| done.is_ok()) {
            (one.title, one.is_saved) = (title, true);
        }
        Some(done)
    }

    /// Follows who is signed in and which workspace is open, and goes on with what is not kept. Call it after every wake.
    pub fn follow(&mut self, backend: &Rc<Backend>, workspace: Option<String>) {
        self.backend = Some(Rc::clone(backend));
        self.acts.retain_mut(|act| match act.take() {
            None => true,
            Some(done) => {
                self.problems.extend(done.err());
                false
            }
        });
        let account = backend.account().filter(|account| account.is_active());
        self.can_make = account.is_some() && workspace.is_some();
        let (Some(account), Some(workspace)) = (account, workspace) else {
            for one in self.notes.iter_mut().filter(|one| matches!(one.stage, Stage::Waits(_))) {
                one.problem = Some("no workspace is open".to_owned());
            }
            return;
        };
        match &mut self.client {
            Some((owner, client)) if owner.account == account.account_id && owner.workspace == workspace => {
                if owner.session != account.session_id {
                    owner.session.clone_from(&account.session_id);
                    for one in &self.notes {
                        // Those of another workspace go on as well.
                        if let Stage::There(there) = &one.stage {
                            there.client.signed_in(Arc::clone(&account));
                        }
                    }
                    client.signed_in(account);
                }
            }
            // A note that is already in another workspace goes on there with its own connection.
            _ => {
                let owner = Owner {
                    account: account.account_id.clone(),
                    workspace: workspace.clone(),
                    session: account.session_id.clone(),
                };
                let who = Who::Person(account.account_id.clone());
                let client = NoteClient::new(backend.address(), workspace, account, who, backend.runtime().clone());
                self.client = Some((owner, client));
            }
        }
        self.go_on(backend);
    }

    fn go_on(&mut self, backend: &Backend) {
        let Some((owner, client)) = &self.client else { return };
        let me = Who::Person(owner.account.clone());
        for one in &mut self.notes {
            if let Stage::Comes(coming, client, workspace) = &mut one.stage {
                match coming.take() {
                    None => {}
                    Some(Ok((id, mut note))) => {
                        let mut embeds = None;
                        if let Some(waker) = self.waker.clone() {
                            embeds = Some(Embedded::new(workspace, client, backend, &self.media).of(&id, &waker));
                            note.on_news(Box::new(move || waker.wake()));
                        }
                        let (kept, telling) = Kept::new(note, me.clone());
                        one.begun.lock().keep(kept, telling);
                        one.problem = None;
                        one.stage = Stage::There(There { id, client: client.clone(), workspace: workspace.clone(), embeds });
                    }
                    Some(Err(why)) => {
                        one.problem = Some(why);
                        one.stage = Stage::Waits(Instant::now() + one.wait);
                        one.wait = (one.wait * 2).min(LONGEST_WAIT);
                    }
                }
            }
            if matches!(&one.stage, Stage::Waits(at) if *at <= Instant::now()) {
                let (asks, who, title) = (client.clone(), me.clone(), one.title.clone());
                let (since, tried) = (one.since, one.problem.is_some());
                let made = backend.run(async move {
                    let made = tokio::task::spawn_blocking(move || make(&asks, &who, &title, since, tried)).await;
                    made.unwrap_or_else(|_| Err("Making the note failed.".to_owned()))
                });
                one.stage = Stage::Comes(made, client.clone(), owner.workspace.clone());
            }
        }
        self.settle();
        self.open_earlier(backend);
    }

    fn open_earlier(&mut self, backend: &Backend) {
        let Some((owner, client)) = &self.client else { return };
        self.earlier.retain_mut(|back| {
            if let Opening::Comes(coming, client, workspace) = &mut back.opening {
                match coming.take() {
                    None => {}
                    Some(Ok(note)) => back.opening = Opening::There(note, client.clone(), workspace.clone()),
                    Some(Err(NoteError::NotFound)) => return false,
                    Some(Err(_)) => {
                        back.opening = Opening::Waits(Instant::now() + back.wait);
                        back.wait = (back.wait * 2).min(LONGEST_WAIT);
                    }
                }
            }
            if matches!(back.opening, Opening::Waits(at) if at <= Instant::now()) {
                let (asks, who, id) = (client.clone(), Who::Person(owner.account.clone()), back.earlier.id.clone());
                let opened = backend.run(async move {
                    let opened = tokio::task::spawn_blocking(move || asks.open(&id, &who)).await;
                    opened.unwrap_or_else(|_| Err(NoteError::Unavailable("Opening the note failed.".to_owned())))
                });
                back.opening = Opening::Comes(opened, client.clone(), owner.workspace.clone());
            }
            true
        });
    }

    /// When [`QuickNotes::follow`] has to be called although nothing happens.
    pub fn again(&self) -> Option<Duration> {
        if !self.can_make {
            return None;
        }
        let waits = self.notes.iter().filter_map(|one| match &one.stage {
            Stage::Waits(at) => Some(at.saturating_duration_since(Instant::now())),
            Stage::Comes(..) | Stage::There(_) => None,
        });
        let opens = self.earlier.iter().filter_map(|back| match back.opening {
            Opening::Waits(at) => Some(at.saturating_duration_since(Instant::now())),
            Opening::Comes(..) | Opening::There(..) => None,
        });
        waits.chain(opens).min()
    }
}
