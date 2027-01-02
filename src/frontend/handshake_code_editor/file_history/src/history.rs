//! The queue between saving and the store, and what the person sees of the history.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use handshake_code_editor_files::Hash;
use handshake_code_editor_text_encoding::{decode, Encoding};

use crate::rules::Rules;
use crate::store::{Fault, FileKey, Store, Version, Why};
use crate::versions::{hash, lock, on_disk, Kept, Versions};

/// The bytes that may wait for the store.
const MOST_WAITING: usize = 64 * 1024 * 1024;
/// Until the store is asked again after it was away.
const AGAIN: Duration = Duration::from_secs(15);

/// How the history of a file stands, besides its versions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct State {
    /// Contents that are not kept yet.
    pub waiting: usize,
    /// Contents that could not be kept since the newest version: a gap.
    pub missed: u32,
    /// Why something waits or is missed.
    pub trouble: Option<String>,
    /// The file is left out by a rule; the reason goes after "not kept: ".
    pub left_out: Option<&'static str>,
}

/// How long the closing window gives [`History::finish`] before it asks the person.
pub const CLOSING: Duration = Duration::from_secs(3);
/// Between two tries while the app closes.
const SOON: Duration = Duration::from_millis(200);

/// What a closing app would lose.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Left {
    pub files: Vec<FileLeft>,
    /// The old and the new name. Without this, the history stays with the old one.
    pub renames: Vec<(FileKey, FileKey)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileLeft {
    pub file: FileKey,
    /// Versions that can still be kept when the person waits.
    pub waiting: usize,
    /// Versions that could not be kept, and that no later version tells of. Waiting does not help them.
    pub missed: u32,
}

impl Left {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.renames.is_empty()
    }

    /// Whether waiting can make it less.
    pub fn can_wait(&self) -> bool {
        !self.renames.is_empty() || self.files.iter().any(|file| file.waiting > 0)
    }
}

enum Job {
    /// Without bytes, the content did not fit in the queue or could not be read.
    Keep { file: FileKey, bytes: Result<Vec<u8>, String>, hash: Option<Hash>, why: Why, now: i64 },
    Move { from: FileKey, to: FileKey },
}

#[derive(Default)]
struct Known {
    state: State,
    /// The content that was offered last, kept or not.
    last: Option<Hash>,
}

impl Known {
    /// `gap`: what is still missed and not said by a version.
    fn kept(&mut self, hash: Option<Hash>, gap: u32) {
        self.last = hash;
        let trouble = self.state.trouble.take().filter(|_| gap > 0);
        self.state = State { missed: gap, trouble, ..State::default() };
    }

    /// The gap before a version with this content. What was missed last can be there after all.
    fn gap_before(&self, hash: Option<Hash>) -> u32 {
        self.state.missed - u32::from(self.state.missed > 0 && hash.is_some() && hash == self.last)
    }

    fn missed(&mut self, hash: Option<Hash>, why: String) {
        // The same content before the next save is not a second gap.
        if hash.is_none() || hash != self.last {
            self.state.missed = self.state.missed.saturating_add(1);
        }
        self.last = hash;
        self.state.trouble = Some(why);
        self.state.left_out = None;
    }
}

impl Job {
    fn size(&self) -> usize {
        match self {
            Self::Keep { bytes: Ok(bytes), .. } => bytes.len(),
            _ => 0,
        }
    }
}

#[derive(Default)]
struct Queue {
    /// The first is being done. It stays here until it is done.
    jobs: VecDeque<Arc<Job>>,
    /// The first job is with the store now, so it keeps its place.
    is_running: bool,
    bytes: usize,
    files: HashMap<FileKey, Known>,
    /// How often the store was away, for those who wait for the queue.
    away: u64,
    /// Somebody wants the store to be asked now.
    asked: bool,
    closed: bool,
}

struct Shared {
    versions: Versions,
    queue: Mutex<Queue>,
    woken: Condvar,
    done: Condvar,
    changed: Box<dyn Fn() + Send + Sync>,
}

/// The history of all files. `now` is always in milliseconds since 1970, in UTC.
///
/// [`before_save`](Self::before_save), [`saved`](Self::saved), [`moved`](Self::moved) and [`state`](Self::state) never
/// wait for the store. Everything else does, so it is called away from the screen.
pub struct History(Arc<Shared>);

impl History {
    /// `changed` is called from another thread when a [`State`] or the versions of a file became different.
    pub fn new(store: Arc<dyn Store>, rules: Rules, changed: impl Fn() + Send + Sync + 'static) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            versions: Versions::new(store, rules),
            queue: Mutex::default(),
            woken: Condvar::new(),
            done: Condvar::new(),
            changed: Box::new(changed),
        });
        let worker = shared.clone();
        std::thread::Builder::new().name("file-history".to_owned()).spawn(move || worker.work())?;
        Ok(Self(shared))
    }

    /// Takes new settings. [`clean`](Self::clean) applies them to what is kept already.
    pub fn set_rules(&self, rules: Rules) {
        self.0.versions.set_rules(rules);
    }

    /// Takes the file as it is on disk, right before it is written, so that the first save and a change by another
    /// program can be taken back too.
    pub fn before_save(&self, file: &FileKey, path: &Path, now: i64) {
        // A file that is too large is not read.
        let size = std::fs::metadata(path).map_or(0, |meta| meta.len());
        if self.0.takes(file, size) {
            match on_disk(path) {
                Ok(Some(bytes)) => self.0.offer(file, Ok(bytes), Why::Before, now),
                Ok(None) => {}
                Err(error) => self.0.offer(file, Err(error), Why::Before, now),
            }
        }
    }

    /// Takes what was written to the file.
    pub fn saved(&self, file: &FileKey, bytes: &[u8], now: i64) {
        if self.0.takes(file, bytes.len() as u64) {
            self.0.offer(file, Ok(bytes.to_vec()), Why::Saved, now);
        }
    }

    /// A file or folder got another name or place. With an empty name that is the folder that the person opened.
    pub fn moved(&self, from: &FileKey, to: &FileKey) {
        self.0.push(&mut lock(&self.0.queue), Job::Move { from: from.clone(), to: to.clone() });
    }

    pub fn state(&self, file: &FileKey) -> State {
        let queue = lock(&self.0.queue);
        let mut state = queue.files.get(file).map(|known| known.state.clone()).unwrap_or_default();
        state.waiting = queue.jobs.iter().filter(|job| matches!(&***job, Job::Keep { file: own, .. } if own == file)).count();
        state
    }

    /// The versions of a file, the newest first.
    pub fn versions(&self, file: &FileKey) -> Result<Vec<Version>, String> {
        self.0.versions.of(file).map_err(|error| error.to_string())
    }

    /// The bytes of a version, when they are still what was kept.
    pub fn content(&self, version: &Version) -> Result<Vec<u8>, String> {
        self.0.versions.content(version).map_err(|error| error.to_string())
    }

    /// The text of a version, to compare it with another or with the file. `None` when it is not text. `other`
    /// is the encoding of text that is not Unicode.
    pub fn text(&self, version: &Version, other: Encoding) -> Result<Option<String>, String> {
        Ok(decode(&self.content(version)?, other).map(|(text, _)| text))
    }

    /// Makes a version the content of the file again. What is in the file now is kept first; when that cannot
    /// be, nothing is written. The host first asks about unsaved text in a tab, and reads the tab anew afterwards.
    pub fn put_back(&self, version: &Version, path: &Path, now: i64) -> Result<(), String> {
        self.settle("Nothing was put back.")?;
        let present = on_disk(path)?.as_deref().map(hash);
        let missed = lock(&self.0.queue).files.get(&version.file).map_or(0, |known| known.gap_before(present));
        self.0.versions.put_back(version, path, now, missed)?;
        lock(&self.0.queue).files.entry(version.file.clone()).or_default().kept(Some(version.hash), 0);
        (self.0.changed)();
        Ok(())
    }

    pub fn forget(&self, version: &Version) -> Result<(), String> {
        let ids = std::slice::from_ref(&version.id);
        self.0.versions.change(|store| store.forget(ids)).map_err(|error| error.to_string())
    }

    pub fn forget_file(&self, file: &FileKey) -> Result<(), String> {
        self.settle("Nothing was removed.")?;
        self.0.versions.change(|store| store.forget_file(file)).map_err(|error| error.to_string())?;
        lock(&self.0.queue).files.remove(file);
        Ok(())
    }

    /// Forgets what the rules do not allow any more: too old, too many, or left out by name. For the start of the
    /// app and after new settings.
    pub fn clean(&self, now: i64) -> Result<(), String> {
        self.0.versions.clean(now).map_err(|error| error.to_string())
    }

    /// Before the app closes: sends what waits, the renames first, and says after at most this long what is left. That
    /// is lost when the app closes now. The person may also wait: then it is called again.
    pub fn finish(&self, most: Duration) -> Left {
        let until = Instant::now() + most;
        lock(&self.0.queue).renames_first();
        loop {
            let queue = self.0.wait(Some(until));
            let now = Instant::now();
            if queue.jobs.is_empty() || now >= until {
                return queue.left();
            }
            drop(queue);
            std::thread::sleep(SOON.min(until - now));
        }
    }

    /// Everything that was saved before counts first.
    fn settle(&self, otherwise: &str) -> Result<(), String> {
        if self.0.wait(None).jobs.is_empty() {
            return Ok(());
        }
        Err(format!("The history cannot be reached now. {otherwise}"))
    }
}

impl Drop for History {
    fn drop(&mut self) {
        lock(&self.0.queue).closed = true;
        self.0.woken.notify_all();
    }
}

impl Shared {
    fn takes(&self, file: &FileKey, size: u64) -> bool {
        let rules = self.versions.rules();
        let why = rules.not_by_name(&file.name).or_else(|| rules.not_by_size(size));
        if why.is_some() {
            lock(&self.queue).files.entry(file.clone()).or_default().state.left_out = why;
        }
        why.is_none()
    }

    fn offer(&self, file: &FileKey, mut bytes: Result<Vec<u8>, String>, why: Why, now: i64) {
        let hash = bytes.as_deref().ok().map(hash);
        let mut queue = lock(&self.queue);
        if bytes.as_ref().is_ok_and(|bytes| queue.bytes + bytes.len() > MOST_WAITING) {
            bytes = Err("Too much waits for the history, which cannot be reached.".to_owned());
        }
        self.push(&mut queue, Job::Keep { file: file.clone(), bytes, hash, why, now });
    }

    fn push(&self, queue: &mut MutexGuard<'_, Queue>, job: Job) {
        queue.bytes += job.size();
        queue.jobs.push_back(Arc::new(job));
        queue.asked = true;
        self.woken.notify_all();
    }

    /// Waits until the queue is empty, the store turns out to be away, or the time is over.
    fn wait(&self, until: Option<Instant>) -> MutexGuard<'_, Queue> {
        let mut queue = lock(&self.queue);
        let away = queue.away;
        queue.asked = true;
        self.woken.notify_all();
        while !queue.jobs.is_empty() && queue.away == away {
            let most = until.map_or(AGAIN, |until| until.saturating_duration_since(Instant::now()));
            if most.is_zero() {
                break;
            }
            queue = self.done.wait_timeout(queue, most).unwrap_or_else(|error| error.into_inner()).0;
        }
        queue
    }

    fn work(&self) {
        let mut queue = lock(&self.queue);
        while !queue.closed {
            queue.asked = false;
            let Some(job) = queue.jobs.front().cloned() else {
                queue = self.woken.wait(queue).unwrap_or_else(|error| error.into_inner());
                continue;
            };
            let gap = match &*job {
                Job::Keep { file, hash, .. } => queue.files.get(file).map_or(0, |known| known.gap_before(*hash)),
                Job::Move { .. } => 0,
            };
            queue.is_running = true;
            drop(queue);
            let result = match &*job {
                Job::Keep { bytes: Err(error), .. } => Err(Fault::Refused(error.clone())),
                Job::Keep { file, bytes: Ok(bytes), why, now, .. } => self.versions.keep(file, bytes, *why, *now, gap),
                Job::Move { from, to } => self.versions.change(|store| store.moved(from, to)).map(|()| Kept::Same),
            };
            queue = lock(&self.queue);
            queue.is_running = false;
            let is_done = queue.note(&job, gap, result);
            // Let go under the lock: a job that waits can then get another name.
            drop(job);
            drop(queue);
            self.done.notify_all();
            (self.changed)();
            queue = lock(&self.queue);
            if !is_done && !queue.asked && !queue.closed {
                queue = self.woken.wait_timeout(queue, AGAIN).unwrap_or_else(|error| error.into_inner()).0;
            }
        }
    }
}

impl Queue {
    /// The renames go before the versions. A version that was saved before a rename then has the new name already.
    fn renames_first(&mut self) {
        let first = usize::from(self.is_running);
        let (mut renames, mut keeps) = (Vec::new(), Vec::new());
        // Nobody else holds a job that is not running, so each can change.
        for job in self.jobs.split_off(first.min(self.jobs.len())) {
            if let Job::Move { from, to } = &*job {
                for keep in &mut keeps {
                    if let Some(Job::Keep { file, .. }) = Arc::get_mut(keep) {
                        *file = renamed(file, from, to).unwrap_or_else(|| file.clone());
                    }
                }
                renames.push(job);
            } else {
                keeps.push(job);
            }
        }
        self.jobs.extend(renames);
        self.jobs.extend(keeps);
    }

    fn left(&self) -> Left {
        let mut files: BTreeMap<&FileKey, (usize, u32)> = BTreeMap::new();
        let mut renames = Vec::new();
        for (file, known) in self.files.iter().filter(|(_, known)| known.state.missed > 0) {
            files.entry(file).or_default().1 = known.state.missed;
        }
        for job in &self.jobs {
            match &**job {
                Job::Keep { file, .. } => files.entry(file).or_default().0 += 1,
                Job::Move { from, to } => renames.push((from.clone(), to.clone())),
            }
        }
        let left = |(file, (waiting, missed)): (&FileKey, _)| FileLeft { file: file.clone(), waiting, missed };
        Left { files: files.into_iter().map(left).collect(), renames }
    }

    /// Whether the job is done, also when it came to nothing.
    fn note(&mut self, job: &Job, gap: u32, result: Result<Kept, Fault>) -> bool {
        let file = match job {
            Job::Keep { file, .. } => file,
            Job::Move { to, .. } => to,
        };
        if let Err(Fault::NotReached(why)) = result {
            self.away += 1;
            self.files.entry(file.clone()).or_default().state.trouble = Some(why);
            return false;
        }
        self.jobs.pop_front();
        self.bytes -= job.size();
        match (job, result) {
            (Job::Move { from, to }, Ok(_)) => self.moved(from, to),
            (Job::Move { .. }, Err(why)) => {
                self.files.entry(file.clone()).or_default().state.trouble = Some(why.to_string());
            }
            (Job::Keep { hash, .. }, result) => {
                let known = self.files.entry(file.clone()).or_default();
                match result {
                    Ok(Kept::Yes) => known.kept(*hash, 0),
                    Ok(Kept::Same) => known.kept(*hash, gap),
                    Ok(Kept::No(why)) => known.state.left_out = Some(why),
                    Err(why) => known.missed(*hash, why.to_string()),
                }
            }
        }
        true
    }

    fn moved(&mut self, from: &FileKey, to: &FileKey) {
        let known = std::mem::take(&mut self.files);
        self.files = known.into_iter().map(|(file, known)| (renamed(&file, from, to).unwrap_or(file), known)).collect();
    }
}

/// The new name of a file that is `from`, or lies in it.
fn renamed(file: &FileKey, from: &FileKey, to: &FileKey) -> Option<FileKey> {
    let rest = file.name.strip_prefix(&from.name).filter(|_| file.project == from.project)?;
    let is_in = from.name.is_empty() || rest.is_empty() || rest.starts_with('/');
    let rest = rest.trim_start_matches('/');
    let between = if to.name.is_empty() || rest.is_empty() { "" } else { "/" };
    is_in.then(|| FileKey { project: to.project.clone(), name: format!("{}{between}{rest}", to.name) })
}
