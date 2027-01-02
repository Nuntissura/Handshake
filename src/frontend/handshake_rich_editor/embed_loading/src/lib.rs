//! What one open note embeds: finds it, loads it, and says what is shown. No screen here: the page draws an [`Embed`]
//! and gives back what the person does with it.
//!
//! Once per frame: [`NoteEmbeds::refresh`], then [`NoteEmbeds::embed`] for every embed in view, and
//! [`NoteEmbeds::enlarged`]. Nothing here waits; what is asked for arrives later and wakes the page.

mod note;
mod pictures;
mod source;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

use handshake_asset_resolver::{
    resolve_one, resolve_sequence_with_budget, validate_asset_ref, AssetMetadataFetcher, EmbedError, MediaEmbedKind,
    MediaTier, SequenceItem, MAX_CONCURRENT_RESOLUTIONS,
};
use handshake_embed_views_model::{
    asked_size, Asked, Embed, EmbedAct, Enlarged, Failure, Line, Shown, SlideshowViewState, Tile, View, ALBUM_COLUMNS, ALBUM_GAP,
    ENLARGED_MARGIN,
};
use tokio::runtime::Handle;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

pub use handshake_embed_views_model as model;
pub use pictures::FIRST_IMAGE;
pub use source::{shows_file, EmbedSource};

use pictures::{Owner, Pictures, Wish};
use source::Target;

pub type Answer<'a, T> = Pin<Box<dyn Future<Output = Result<T, EmbedError>> + Send + 'a>>;

/// The files of a workspace.
pub trait EmbedFiles: AssetMetadataFetcher {
    /// The ids of all files with this name (a path matches by its last part), the newest first.
    fn find<'a>(&'a self, workspace: &'a str, name: &'a str) -> Answer<'a, Vec<String>>;
}

/// The notes that the reader may see.
pub trait EmbedNotes: Send + Sync {
    /// The Markdown text of the note that a link with this name leads to. `NotFound` when there is none.
    fn text<'a>(&'a self, name: &'a str) -> Answer<'a, String>;
}

/// The space on the screen, in logical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Room {
    /// The width of the text.
    pub width: f32,
    /// The whole page; a picture is never higher, and an enlarged one fills it.
    pub page: (f32, f32),
    /// Pixels of the screen to a logical one.
    pub scale: f32,
}

/// What the page itself has to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EmbedWish {
    /// Open what this target names.
    Open(String),
    /// Take the embed with this key out of the text.
    Remove(u64),
}

enum Loaded {
    /// `same_name`: how many files have the name.
    Media { kind: MediaEmbedKind, items: Vec<SequenceItem>, same_name: usize },
    Note { lines: Arc<Vec<Line>>, more: bool },
    File { same_name: usize },
}

struct Thing {
    target: Target,
    /// None until the first answer.
    state: Option<Result<Loaded, EmbedError>>,
    busy: bool,
}

enum Arrived {
    Thing(String, Result<Loaded, EmbedError>),
    Picture(pictures::Arrived),
}

struct Big {
    item: SequenceItem,
}

pub struct NoteEmbeds {
    workspace: Arc<str>,
    files: Arc<dyn EmbedFiles>,
    notes: Arc<dyn EmbedNotes>,
    runtime: Handle,
    /// Everything that still runs for this note; dropping it ends that.
    tasks: JoinSet<()>,
    budget: Arc<Semaphore>,
    wake: Arc<dyn Fn() + Send + Sync>,
    send: Sender<Arrived>,
    receive: Receiver<Arrived>,
    /// By what the text names, so the same embed in two places is loaded once.
    things: HashMap<String, Thing>,
    slideshows: HashMap<u64, SlideshowViewState>,
    pictures: Pictures,
    enlarged: Option<Big>,
    room: Room,
}

impl NoteEmbeds {
    /// For one note, one workspace and one sign-in: make a new one when any of these changes. `wake` is called on other
    /// threads when there is something new to show.
    pub fn new(
        workspace: &str,
        files: Arc<dyn EmbedFiles>,
        notes: Arc<dyn EmbedNotes>,
        runtime: Handle,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let (send, receive) = channel();
        Self {
            workspace: workspace.into(),
            files,
            notes,
            runtime,
            tasks: JoinSet::new(),
            budget: Arc::new(Semaphore::new(MAX_CONCURRENT_RESOLUTIONS)),
            wake,
            send,
            receive,
            things: HashMap::new(),
            slideshows: HashMap::new(),
            pictures: Pictures::default(),
            enlarged: None,
            room: Room { width: 1.0, page: (1.0, 1.0), scale: 1.0 },
        }
    }

    /// Takes in what was loaded, and lets go of pictures that were long out of view.
    pub fn refresh(&mut self, room: Room) {
        self.room = room;
        while self.tasks.try_join_next().is_some() {}
        while let Ok(arrived) = self.receive.try_recv() {
            match arrived {
                Arrived::Thing(name, state) => {
                    if let Some(thing) = self.things.get_mut(&name) {
                        thing.state = Some(state);
                        thing.busy = false;
                    }
                }
                Arrived::Picture(arrived) => self.pictures.take(arrived),
            }
        }
        self.pictures.next_frame();
    }

    /// What is shown at this place of the note now.
    pub fn embed(&mut self, source: &EmbedSource) -> Embed {
        let (words, asked) = asked_size(source.alias_or_size.as_deref().unwrap_or_default());
        let target = self.ask(&source.target);
        let name = words.map_or_else(|| target.title(), str::to_owned);
        if let Target::Web(_) = target {
            return Embed { name, shown: Shown::Web, hint: None };
        }
        // Taken out and put back, so that loading its pictures can change the rest.
        let thing = self.things.remove(&source.target);
        let state = thing.as_ref().and_then(|thing| thing.state.as_ref());
        let (shown, same_name) = match state {
            None => (Shown::Loading, 1),
            Some(Err(error)) => (Shown::Failed(failure(error, &target.title())), 1),
            Some(Ok(Loaded::Note { lines, more })) => (Shown::Note { lines: lines.clone(), more: *more }, 1),
            Some(Ok(Loaded::File { same_name })) => (Shown::File, *same_name),
            Some(Ok(Loaded::Media { kind, items, same_name })) => (self.media(source.key, *kind, items, asked), *same_name),
        };
        if let Some(thing) = thing {
            self.things.insert(source.target.clone(), thing);
        }
        let hint = (same_name > 1).then(|| format!("{same_name} files have this name. This is the newest."));
        Embed { name, shown, hint }
    }

    fn media(&mut self, key: u64, kind: MediaEmbedKind, items: &[SequenceItem], asked: Asked) -> Shown {
        let owner = Owner::Place(key);
        let all = (self.room.width, self.room.page.1);
        match kind {
            MediaEmbedKind::Images | MediaEmbedKind::Video => {
                let Some(item) = items.first() else { return Shown::Loading };
                let tier = if kind == MediaEmbedKind::Video { MediaTier::Poster } else { MediaTier::Full };
                let view = self.picture(owner, item, kind, tier, asked, all);
                match (kind, view) {
                    (MediaEmbedKind::Video, view) => Shown::Video(view),
                    (_, View::Ready(picture)) => Shown::Picture(picture),
                    (_, View::Failed(failure)) => Shown::Failed(failure),
                    (_, View::Loading) => Shown::Loading,
                }
            }
            MediaEmbedKind::Album => {
                let gaps = ALBUM_GAP * (ALBUM_COLUMNS - 1) as f32;
                let side = ((self.room.width - gaps) / ALBUM_COLUMNS as f32).max(1.0);
                let tile = |item| Tile {
                    name: item_name(item),
                    view: self.picture(owner, item, MediaEmbedKind::Images, MediaTier::Thumbnail, Asked::default(), (side, side)),
                };
                Shown::Album(items.iter().map(tile).collect())
            }
            MediaEmbedKind::Slideshow => {
                let at = self.slideshows.entry(key).or_default().clamped_index(items.len());
                let Some(item) = items.get(at) else { return Shown::Loading };
                let view = self.picture(owner, item, MediaEmbedKind::Images, MediaTier::Full, asked, all);
                Shown::Slideshow { at, count: items.len(), tile: Tile { name: item_name(item), view } }
            }
        }
    }

    fn picture(
        &mut self,
        owner: Owner,
        item: &SequenceItem,
        kind: MediaEmbedKind,
        tier: MediaTier,
        asked: Asked,
        room: (f32, f32),
    ) -> View {
        let asset = match &item.resolution {
            Ok(resolved) => &resolved.asset,
            Err(error) => return View::Failed(failure(error, &item_name(item))),
        };
        let known = asset.width.zip(asset.height).filter(|_| tier == MediaTier::Full);
        let wish = Wish { asked, room, scale: self.room.scale };
        let (view, work) = self.pictures.view(owner, &asset.asset_id, tier, known, wish);
        match work {
            None => {}
            Some(pictures::Work::Load) => {
                let (files, workspace, budget) = (self.files.clone(), self.workspace.clone(), self.budget.clone());
                let asset_id = asset.asset_id.clone();
                self.start(async move {
                    let bytes = match budget.acquire().await {
                        Ok(_permit) => files.fetch_tier(&workspace, &asset_id, kind, tier).await,
                        Err(_) => Err(EmbedError::ServerError("loading has ended".to_owned())),
                    };
                    Arrived::Picture(pictures::Arrived::Bytes(asset_id, tier, bytes))
                });
            }
            Some(pictures::Work::Decode(job)) => self.start(async move { Arrived::Picture(job.run().await) }),
        }
        view.map_err(|error| View::Failed(failure(&error, &item_name(item)))).map_or_else(|failed| failed, View::Ready)
    }

    /// What a person does with the embed at this place.
    pub fn act(&mut self, source: &EmbedSource, act: EmbedAct) -> Option<EmbedWish> {
        match act {
            EmbedAct::Open => return Some(EmbedWish::Open(source.target.clone())),
            EmbedAct::Remove => return Some(EmbedWish::Remove(source.key)),
            EmbedAct::Retry => self.retry(&source.target),
            EmbedAct::Previous | EmbedAct::Next => {
                let count = self.items(&source.target).len();
                let show = self.slideshows.entry(source.key).or_default();
                match act {
                    EmbedAct::Next => show.next(count),
                    _ => show.prev(count),
                }
            }
            EmbedAct::Enlarge(at) => {
                let item = self.items(&source.target).get(at).filter(|item| item.resolution.is_ok());
                self.enlarged = item.cloned().map(|item| Big { item });
            }
        }
        None
    }

    fn items(&self, name: &str) -> &[SequenceItem] {
        match self.things.get(name).and_then(|thing| thing.state.as_ref()) {
            Some(Ok(Loaded::Media { items, .. })) => items,
            _ => &[],
        }
    }

    fn retry(&mut self, name: &str) {
        for item in self.items(name).to_vec() {
            if let Ok(resolved) = &item.resolution {
                self.pictures.forget_failures(&resolved.asset.asset_id);
            }
        }
        let missing = |state: &Result<Loaded, EmbedError>| match state {
            Ok(Loaded::Media { items, .. }) => items.iter().any(|item| item.resolution.is_err()),
            Ok(_) => false,
            Err(_) => true,
        };
        if self.things.get(name).is_some_and(|thing| !thing.busy && thing.state.as_ref().is_some_and(missing)) {
            self.things.remove(name);
        }
    }

    /// The picture that is shown at its full size, above the page.
    pub fn enlarged(&mut self) -> Option<Enlarged> {
        let item = self.enlarged.as_ref()?.item.clone();
        let page = (self.room.page.0 - 2.0 * ENLARGED_MARGIN, self.room.page.1 - 2.0 * ENLARGED_MARGIN);
        let view = self.picture(Owner::Enlarged, &item, MediaEmbedKind::Images, MediaTier::Full, Asked::default(), page);
        Some(Enlarged { tile: Tile { name: item_name(&item), view } })
    }

    pub fn close_enlarged(&mut self) {
        self.enlarged = None;
        self.pictures.drop_enlarged();
    }

    pub fn retry_enlarged(&mut self) {
        if let Some(Big { item: SequenceItem { resolution: Ok(resolved), .. } }) = &self.enlarged {
            self.pictures.forget_failures(&resolved.asset.asset_id);
        }
    }

    /// The pixels of a picture, by the number in [`model::Picture`]: width, height, and four bytes for each pixel.
    pub fn image(&self, number: u32) -> Option<(u32, u32, &[u8])> {
        self.pictures.image(number).map(|pixels| (pixels.width, pixels.height, pixels.rgba.as_slice()))
    }

    /// A note or file with this name was changed, made or removed: what is shown of it is loaded again. Until then the
    /// old stays.
    pub fn changed(&mut self, name: &str) {
        let wanted = source::file_name(name).to_lowercase();
        let about = |thing: &Thing| match &thing.target {
            Target::Named(_, name) | Target::OtherFile(name) | Target::Note { name, .. } => {
                source::file_name(name).to_lowercase() == wanted
            }
            Target::Item(..) | Target::Web(_) => false,
        };
        let names: Vec<String> = self.things.iter().filter(|(_, thing)| about(thing)).map(|(name, _)| name.clone()).collect();
        for name in names {
            self.load(&name);
        }
    }

    /// Starts loading at the first call.
    fn ask(&mut self, name: &str) -> Target {
        if let Some(thing) = self.things.get(name) {
            return thing.target.clone();
        }
        let target = Target::read(name);
        if !matches!(target, Target::Web(_)) {
            self.things.insert(name.to_owned(), Thing { target: target.clone(), state: None, busy: false });
            self.load(name);
        }
        target
    }

    fn load(&mut self, name: &str) {
        let Some(thing) = self.things.get_mut(name) else { return };
        thing.busy = true;
        let (target, name) = (thing.target.clone(), name.to_owned());
        let (files, notes) = (self.files.clone(), self.notes.clone());
        let (workspace, budget) = (self.workspace.clone(), self.budget.clone());
        self.start(async move { Arrived::Thing(name, load(target, files, notes, &workspace, budget).await) });
    }

    fn start(&mut self, work: impl Future<Output = Arrived> + Send + 'static) {
        let (send, wake) = (self.send.clone(), self.wake.clone());
        let task = async move {
            // No receiver: the note was closed.
            if send.send(work.await).is_ok() {
                wake();
            }
        };
        self.tasks.spawn_on(task, &self.runtime);
    }
}

async fn load(
    target: Target,
    files: Arc<dyn EmbedFiles>,
    notes: Arc<dyn EmbedNotes>,
    workspace: &str,
    budget: Arc<Semaphore>,
) -> Result<Loaded, EmbedError> {
    let ended = |_| EmbedError::ServerError("loading has ended".to_owned());
    match target {
        Target::Named(kind, name) => {
            let _permit = budget.acquire().await.map_err(ended)?;
            let found = files.find(workspace, &name).await?;
            let newest = found.first().ok_or(EmbedError::NotFound(name))?;
            let resolution = Ok(resolve_one(kind, workspace, newest, "", files.as_ref()).await?);
            let item = SequenceItem { ref_value: newest.clone(), resolution };
            Ok(Loaded::Media { kind, items: vec![item], same_name: found.len() })
        }
        Target::Item(kind, id) if kind.is_sequence() => {
            let items = resolve_sequence_with_budget(kind, workspace, &id, "", files, budget).await?;
            Ok(Loaded::Media { kind, items, same_name: 1 })
        }
        Target::Item(kind, id) => {
            let _permit = budget.acquire().await.map_err(ended)?;
            let id = validate_asset_ref(&id)?;
            let resolution = Ok(resolve_one(kind, workspace, &id, "", files.as_ref()).await?);
            Ok(Loaded::Media { kind, items: vec![SequenceItem { ref_value: id, resolution }], same_name: 1 })
        }
        Target::OtherFile(name) => {
            let _permit = budget.acquire().await.map_err(ended)?;
            match files.find(workspace, &name).await?.len() {
                0 => Err(EmbedError::NotFound(name)),
                same_name => Ok(Loaded::File { same_name }),
            }
        }
        Target::Note { name, part } => {
            let text = {
                let _permit = budget.acquire().await.map_err(ended)?;
                notes.text(&name).await?
            };
            let read = tokio::task::spawn_blocking(move || note::read(&text, part.as_deref())).await;
            let part = read.map_err(|error| EmbedError::MediaLoadFailed(error.to_string()))?;
            let part = part.ok_or_else(|| EmbedError::KindMismatch(format!("no such part in {name}")))?;
            Ok(Loaded::Note { lines: Arc::new(part.lines), more: part.more })
        }
        Target::Web(address) => Err(EmbedError::SchemeRejected(address)),
    }
}

fn item_name(item: &SequenceItem) -> String {
    let named = item.resolution.as_ref().ok().and_then(|resolved| resolved.asset.original_filename.clone());
    named.filter(|name| !name.trim().is_empty()).unwrap_or_else(|| item.ref_value.clone())
}

/// For the person who reads the note.
fn failure(error: &EmbedError, name: &str) -> Failure {
    let (why, retry) = match error {
        EmbedError::NotFound(_) => (format!("There is nothing with the name {name}."), true),
        EmbedError::Forbidden(_) => (format!("You may not see {name}. Sign in with an account that may."), true),
        EmbedError::NetworkError(_) | EmbedError::ServerError(_) => (format!("{name} could not be loaded."), true),
        EmbedError::TimedOut(_) => (format!("Loading {name} took too long."), true),
        EmbedError::KindMismatch(_) => (format!("{name} is not in the note or file any more, or is of another kind."), true),
        EmbedError::MediaLoadFailed(_) => (format!("{name} cannot be read as a picture."), true),
        EmbedError::ResourceLimit(_) => (format!("{name} is too large to show here. Open it instead."), false),
        EmbedError::NoWorkspace => ("Open a workspace to see this.".to_owned(), false),
        EmbedError::EmptyRef
        | EmbedError::AbsolutePathRejected(_)
        | EmbedError::TraversalRejected(_)
        | EmbedError::SchemeRejected(_)
        | EmbedError::InvalidRef(_) => (format!("{name} does not name anything in this workspace."), false),
    };
    Failure { why, retry }
}
