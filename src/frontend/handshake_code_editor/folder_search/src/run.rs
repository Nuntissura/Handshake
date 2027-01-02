//! The search of one panel. The work runs on a thread of its own; `poll` takes in what it has so far.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};

use handshake_code_editor_text_encoding::Encoding;
use ignore::WalkState;

use crate::change::{FileChange, LeftAlone, WayBack};
use crate::pattern::{Pattern, Query};
use crate::replacement::Replacement;
use crate::read::search_file;
use crate::results_text::{ResultsText, Rows};
use crate::scope::{Files, Scope};
use crate::search::{FileFound, Place, MAX_PLACES};

/// Says whether a file has unsaved text in a tab. Asked right before the file is written.
pub type Unsaved = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

const UNSAVED: &str = "unsaved text in a tab";

enum News {
    Found(FileFound),
    Left(LeftAlone),
    /// The results of one file as text.
    Rows(Rows),
    Planned(FileChange),
    Written(WayBack, usize),
    /// The results of a file in which one place was replaced.
    Again(FileFound),
    PutBack(PathBuf),
    /// Not put back, and no later try can do it.
    NoWayBack(LeftAlone),
    End { unfinished: bool },
}

/// The worker's side: every message also wakes the screen.
#[derive(Clone)]
struct Report {
    news: mpsc::Sender<News>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Report {
    fn send(&self, news: News) {
        // Without a listener the work was ended or its panel closed.
        let _ = self.news.send(news);
        (self.wake)();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Work {
    Search,
    Text,
    Plan,
    Replace,
    Undo,
}

struct Job {
    work: Work,
    stop: Arc<AtomicBool>,
    news: mpsc::Receiver<News>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeKind {
    Replaced,
    PutBack,
}

/// What a replacement or its undoing did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub kind: OutcomeKind,
    /// The written files. Their open tabs take the new content.
    pub files: Vec<PathBuf>,
    pub places: usize,
    pub left: Vec<LeftAlone>,
    /// Stopped before all files were done.
    pub unfinished: bool,
}

pub struct FolderSearch {
    wake: Arc<dyn Fn() + Send + Sync>,
    job: Option<Job>,
    looked: Arc<AtomicUsize>,
    searched: Option<(Scope, Query, Pattern)>,
    found: Vec<FileFound>,
    passed_by: Vec<LeftAlone>,
    unfinished: bool,
    text: Option<ResultsText>,
    changes: Vec<FileChange>,
    planned: bool,
    unchanged: Vec<LeftAlone>,
    way_back: Vec<Arc<WayBack>>,
    outcome: Option<Outcome>,
    error: Option<String>,
}

/// What a walk through the files looks for, and where it ends.
struct Wanted {
    pattern: Pattern,
    other: Encoding,
    most: usize,
}

fn search(scope: &Files, wanted: &Wanted, stop: &AtomicBool, looked: &AtomicUsize, report: &Report) {
    let Wanted { pattern, other, most } = wanted;
    let room = AtomicUsize::new(*most);
    let full = AtomicBool::new(false);
    let go_on = || {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let taken = room.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |room| room.checked_sub(1)).is_ok();
        if !taken {
            full.store(true, Ordering::Relaxed);
        }
        taken
    };
    scope.walk().run(|| {
        let (report, go_on, full) = (report.clone(), &go_on, &full);
        Box::new(move |entry| {
            let stopped = || stop.load(Ordering::Relaxed) || full.load(Ordering::Relaxed);
            if stopped() {
                return WalkState::Quit;
            }
            let left = |path: &Path, why: String| {
                News::Left(LeftAlone { path: path.to_owned(), name: scope.name(path), why })
            };
            let entry = match entry {
                Ok(entry) if scope.wanted(&entry) => entry,
                Ok(_) => return WalkState::Continue,
                Err(error) => {
                    report.send(left(Path::new(""), error.to_string()));
                    return WalkState::Continue;
                }
            };
            looked.fetch_add(1, Ordering::Relaxed);
            let path = entry.path();
            match search_file(path, pattern, *other, go_on, &stopped) {
                Ok(Some(found)) if !found.places.is_empty() => {
                    let changed = entry.metadata().ok().and_then(|data| data.modified().ok());
                    let (path, name) = (path.to_owned(), scope.name(path));
                    let (hash, kind, places) = (found.hash, found.kind, found.places);
                    report.send(News::Found(FileFound { path, name, hash, kind, changed, places }));
                }
                Ok(_) => {}
                Err(why) => report.send(left(path, why)),
            }
            WalkState::Continue
        })
    });
    let unfinished = stop.load(Ordering::Relaxed) || full.load(Ordering::Relaxed);
    report.send(News::End { unfinished });
}

/// The ticks of the places around the one at byte `at`, which was replaced. What the new text itself matches is not
/// ticked: it was not among what the person saw.
fn keep_ticks(old: &[Place], at: usize, new: &mut [Place]) {
    let before = old.partition_point(|place| place.range.start < at);
    let after = old.len().saturating_sub(before + 1);
    let end = new.len().saturating_sub(after);
    for (index, place) in new.iter_mut().enumerate() {
        let same = match index {
            _ if index < before => old.get(index),
            _ if index >= end => old.get(before + 1 + index - end),
            _ => None,
        };
        place.ticked = same.is_some_and(|same| same.ticked);
    }
}

/// Does `one` for each file and ends early when asked to.
fn each<T>(files: impl IntoIterator<Item = T>, stop: &AtomicBool, report: &Report, one: impl Fn(T) -> Option<News>) {
    for file in files {
        if stop.load(Ordering::Relaxed) {
            report.send(News::End { unfinished: true });
            return;
        }
        if let Some(done) = one(file) {
            report.send(done);
        }
    }
    report.send(News::End { unfinished: false });
}

impl FolderSearch {
    /// `wake` is called from another thread when there is something to [`poll`](Self::poll).
    pub fn new(wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            wake,
            job: None,
            looked: Arc::default(),
            searched: None,
            found: Vec::new(),
            passed_by: Vec::new(),
            unfinished: false,
            text: None,
            changes: Vec::new(),
            planned: false,
            unchanged: Vec::new(),
            way_back: Vec::new(),
            outcome: None,
            error: None,
        }
    }

    fn run(&mut self, work: Work, job: impl FnOnce(&AtomicBool, &Report) + Send + 'static) {
        let stop = Arc::new(AtomicBool::new(false));
        let (send, news) = mpsc::channel();
        let asked_to_stop = Arc::clone(&stop);
        let report = Report { news: send, wake: Arc::clone(&self.wake) };
        let started = std::thread::Builder::new()
            .name("folder-search".to_owned())
            .spawn(move || job(&asked_to_stop, &report));
        match started {
            Ok(_) => self.job = Some(Job { work, stop, news }),
            Err(error) => self.error = Some(format!("The folder could not be searched: {error}")),
        }
    }

    fn writing(&self) -> bool {
        self.job.as_ref().is_some_and(|job| matches!(job.work, Work::Replace | Work::Undo))
    }

    pub fn busy(&self) -> bool {
        self.job.is_some()
    }

    /// Ends the running work. What it did or found so far stays.
    pub fn stop(&self) {
        if let Some(job) = &self.job {
            job.stop.store(true, Ordering::Relaxed);
        }
    }

    /// Forgets the results. The last replacement can still be put back.
    pub fn clear(&mut self) {
        if !self.writing() {
            self.stop();
            self.job = None;
        }
        self.searched = None;
        self.found.clear();
        self.passed_by.clear();
        self.unfinished = false;
        self.text = None;
        self.error = None;
        self.forget_changes();
    }

    fn forget_changes(&mut self) {
        self.changes.clear();
        self.unchanged.clear();
        self.planned = false;
    }

    /// Starts a search and ends the one that runs. An error is a sentence for the person.
    pub fn search(&mut self, scope: &Scope, query: &Query) -> Result<(), String> {
        if self.writing() {
            return Err("Files are being written. Search again when that is done.".to_owned());
        }
        self.clear();
        let pattern = Pattern::new(query)?;
        let files = Files::of(scope)?;
        let (other, most) = (scope.other_encoding, scope.most.unwrap_or(MAX_PLACES));
        let wanted = Wanted { pattern: pattern.clone(), other, most };
        self.searched = Some((scope.clone(), query.clone(), pattern.clone()));
        self.looked = Arc::default();
        let looked = Arc::clone(&self.looked);
        self.run(Work::Search, move |stop, report| {
            search(&files, &wanted, stop, &looked, report);
        });
        Ok(())
    }

    /// Takes in the news. True when something changed.
    pub fn poll(&mut self) -> bool {
        let Some(job) = self.job.take() else { return false };
        let mut changed = false;
        loop {
            match job.news.try_recv() {
                Ok(News::End { unfinished }) => {
                    self.end(job.work, unfinished);
                    return true;
                }
                Ok(news) => self.take_in(job.work, news),
                Err(mpsc::TryRecvError::Empty) => {
                    self.job = Some(job);
                    return changed;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.error = Some("The work in the folder ended by a fault. Its results are not complete.".to_owned());
                    self.end(job.work, true);
                    return true;
                }
            }
            changed = true;
        }
    }

    fn take_in(&mut self, work: Work, news: News) {
        match news {
            News::Found(file) => {
                let at = self.found.partition_point(|other| other.name < file.name);
                self.found.insert(at, file);
            }
            News::Rows(rows) => {
                if let Some(text) = &mut self.text {
                    text.add(rows);
                }
            }
            News::Planned(change) => self.changes.push(change),
            News::Left(left) => match (work, &mut self.outcome) {
                (Work::Text, _) => {
                    if let Some(text) = &mut self.text {
                        text.left.push(left);
                    }
                }
                (Work::Search, _) => self.passed_by.push(left),
                (Work::Plan, _) => self.unchanged.push(left),
                (_, Some(outcome)) => outcome.left.push(left),
                (_, None) => {}
            },
            News::Written(way_back, places) => {
                let Some(outcome) = &mut self.outcome else { return };
                // The first written file ends the way back of the replacement before this one.
                if outcome.files.is_empty() {
                    self.way_back.clear();
                }
                outcome.files.push(way_back.path.clone());
                outcome.places += places;
                self.way_back.push(Arc::new(way_back));
            }
            News::Again(file) => {
                if let Some(at) = self.found.iter().position(|other| other.path == file.path) {
                    if file.places.is_empty() {
                        self.found.remove(at);
                    } else {
                        self.found[at] = file;
                    }
                }
            }
            News::PutBack(path) => {
                self.way_back.retain(|file| file.path != path);
                if let Some(outcome) = &mut self.outcome {
                    outcome.files.push(path);
                }
            }
            News::NoWayBack(left) => {
                self.way_back.retain(|file| file.path != left.path);
                if let Some(outcome) = &mut self.outcome {
                    outcome.left.push(left);
                }
            }
            News::End { .. } => {}
        }
    }

    fn end(&mut self, work: Work, unfinished: bool) {
        match work {
            Work::Search => self.unfinished = unfinished,
            Work::Text if unfinished => self.text = None,
            Work::Text => {}
            Work::Plan => self.planned = !unfinished,
            Work::Replace | Work::Undo => {
                if let Some(outcome) = &mut self.outcome {
                    outcome.unfinished = unfinished;
                }
            }
        }
    }

    /// The files with a match, in the order of their names. Grows while the search runs.
    pub fn found(&self) -> &[FileFound] {
        &self.found
    }

    /// Text files that were not searched, and why.
    pub fn passed_by(&self) -> &[LeftAlone] {
        &self.passed_by
    }

    /// The search was stopped or reached its largest number of places, so there may be more.
    pub fn unfinished(&self) -> bool {
        self.unfinished
    }

    /// The number of files looked at so far.
    pub fn looked(&self) -> usize {
        self.looked.load(Ordering::Relaxed)
    }

    /// Takes the sentence about work that failed.
    pub fn take_error(&mut self) -> Option<String> {
        self.error.take()
    }

    /// Ticks or unticks a file, or one place in it. A plan made before does not count any more.
    pub fn tick(&mut self, file: usize, place: Option<usize>, ticked: bool) {
        if self.busy() {
            return;
        }
        self.forget_changes();
        let Some(file) = self.found.get_mut(file) else { return };
        let places = match place {
            Some(place) => file.places.get_mut(place..=place).unwrap_or_default(),
            None => &mut file.places[..],
        };
        for place in places {
            place.ticked = ticked;
        }
    }

    /// Works out what the ticked places become. Nothing is written. [`changes`](Self::changes) has the result.
    pub fn plan(&mut self, replacement: Replacement) {
        if self.job.as_ref().is_some_and(|job| job.work != Work::Plan) {
            return;
        }
        let Some((_, _, pattern)) = self.searched.clone() else { return };
        self.stop();
        self.forget_changes();
        let files: Vec<_> =
            self.found.iter().filter(|file| file.places.iter().any(|place| place.ticked)).cloned().collect();
        self.run(Work::Plan, move |stop, report| {
            each(files, stop, report, |file| match FileChange::of(&file, &pattern, &replacement) {
                Ok(change) => change.map(News::Planned),
                Err(why) => Some(News::Left(LeftAlone { path: file.path, name: file.name, why })),
            });
        });
    }

    /// Writes the results as one text, with `context` lines around each match. False while other work runs.
    /// [`take_text`](Self::take_text) has it when that is done.
    pub fn write_text(&mut self, context: usize) -> bool {
        if self.busy() {
            return false;
        }
        let Some((scope, query, _)) = &self.searched else { return false };
        self.text = Some(ResultsText::new(scope, query, context, &self.found));
        let files = self.found.clone();
        self.run(Work::Text, move |stop, report| {
            each(files, stop, report, |file| {
                Some(match Rows::of(&file, context) {
                    Ok(rows) => News::Rows(rows),
                    Err(why) => News::Left(LeftAlone { path: file.path, name: file.name, why }),
                })
            });
        });
        true
    }

    pub fn take_text(&mut self) -> Option<ResultsText> {
        if self.job.as_ref().is_some_and(|job| job.work == Work::Text) {
            return None;
        }
        self.text.take()
    }

    /// Takes the lines that the person changed in the text of the results as the plan for
    /// [`replace`](Self::replace). The errors are sentences about rows that fit no line of a file; then there is
    /// no plan.
    pub fn plan_text(&mut self, results: &ResultsText, edited: &str) -> Result<(), Vec<String>> {
        if self.busy() {
            return Err(vec!["Other work in this folder still runs. Try again when it is done.".to_owned()]);
        }
        self.forget_changes();
        self.changes = results.changes(edited)?;
        self.planned = true;
        Ok(())
    }

    /// What [`replace`](Self::replace) writes; `None` until the plan is complete.
    pub fn changes(&self) -> Option<&[FileChange]> {
        self.planned.then_some(&self.changes[..])
    }

    /// Files that the plan leaves as they are, and why.
    pub fn unchanged(&self) -> &[LeftAlone] {
        &self.unchanged
    }

    fn start_outcome(&mut self, kind: OutcomeKind) {
        self.outcome = Some(Outcome { kind, files: Vec::new(), places: 0, left: Vec::new(), unfinished: false });
    }

    /// Writes the plan, all of it or the one file at this index of [`changes`](Self::changes). False when there
    /// is no complete plan. The results of the written files are gone afterwards, and so is the plan.
    pub fn replace(&mut self, only: Option<usize>, unsaved: Unsaved) -> bool {
        if !self.planned || self.busy() {
            return false;
        }
        let mut changes = std::mem::take(&mut self.changes);
        self.forget_changes();
        if let Some(only) = only {
            changes = changes.into_iter().skip(only).take(1).collect();
            self.found.retain(|file| changes.iter().all(|change| change.path != file.path));
        } else {
            self.found.clear();
        }
        self.start_outcome(OutcomeKind::Replaced);
        self.run(Work::Replace, move |stop, report| {
            each(changes, stop, report, |change| {
                let written = if unsaved(&change.path) { Err(UNSAVED.to_owned()) } else { change.write() };
                Some(match written {
                    Ok(way_back) => News::Written(way_back, change.edits.len()),
                    Err(why) => News::Left(LeftAlone { path: change.path, name: change.name, why }),
                })
            });
        });
        true
    }

    /// Writes one place of the plan: the edit at `edit` of the file at `file` in [`changes`](Self::changes). The
    /// other results stay; those of this file are looked up again, because they moved. False when there is no complete
    /// plan.
    pub fn replace_place(&mut self, file: usize, edit: usize, unsaved: Unsaved) -> bool {
        if !self.planned || self.busy() || self.changes.get(file).is_none_or(|change| edit >= change.edits.len()) {
            return false;
        }
        let Some((scope, _, pattern)) = self.searched.clone() else { return false };
        let mut change = std::mem::take(&mut self.changes).swap_remove(file);
        change.edits = vec![change.edits.swap_remove(edit)];
        self.forget_changes();
        let at = change.edits[0].place.range.start;
        let Some(old) = self.found.iter().find(|found| found.path == change.path).cloned() else { return false };
        self.start_outcome(OutcomeKind::Replaced);
        self.run(Work::Replace, move |stop, report| {
            each([change], stop, report, |change| {
                let left = |why: String| News::Left(LeftAlone { path: old.path.clone(), name: old.name.clone(), why });
                if unsaved(&change.path) {
                    return Some(left(UNSAVED.to_owned()));
                }
                match change.write() {
                    Ok(way_back) => report.send(News::Written(way_back, 1)),
                    Err(why) => return Some(left(why)),
                }
                let found = search_file(&old.path, &pattern, scope.other_encoding, &|| true, &|| false);
                let (hash, kind, mut places) = match found {
                    Ok(Some(found)) => (found.hash, found.kind, found.places),
                    Ok(None) => (old.hash, old.kind, Vec::new()),
                    Err(why) => return Some(left(why)),
                };
                keep_ticks(&old.places, at, &mut places);
                Some(News::Again(FileFound { hash, kind, places, ..old.clone() }))
            });
        });
        true
    }

    pub fn can_undo(&self) -> bool {
        !self.busy() && !self.way_back.is_empty()
    }

    /// Puts all files of the last replacement back. A file that was edited since stays as it is; one with
    /// unsaved text or that cannot be written now stays for a later try.
    pub fn undo(&mut self, unsaved: Unsaved) -> bool {
        if !self.can_undo() {
            return false;
        }
        self.clear();
        self.start_outcome(OutcomeKind::PutBack);
        let files = self.way_back.clone();
        self.run(Work::Undo, move |stop, report| {
            each(files, stop, report, |file| {
                let left = |why: String| LeftAlone { path: file.path.clone(), name: file.name.clone(), why };
                if unsaved(&file.path) {
                    return Some(News::Left(left(UNSAVED.to_owned())));
                }
                Some(match file.put_back() {
                    Ok(()) => News::PutBack(file.path.clone()),
                    Err(failed) if failed.later => News::Left(left(failed.why)),
                    Err(failed) => News::NoWayBack(left(failed.why)),
                })
            });
        });
        true
    }

    /// Takes what the last replacement or undoing did, once it is done.
    pub fn take_outcome(&mut self) -> Option<Outcome> {
        if self.writing() {
            return None;
        }
        self.outcome.take()
    }
}

impl Drop for FolderSearch {
    fn drop(&mut self) {
        // Files that are being written are written to the end.
        if !self.writing() {
            self.stop();
        }
    }
}
