//! The thread that colours one document.
//!
//! Every document has its own, so a text or a pattern that takes long holds up no other document. Nobody waits for
//! the thread: when its document closes it ends after the step that it is in, and it does not keep the app open.

use std::any::Any;
use std::ops::Range;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use tree_sitter::Tree;

use crate::highlighter::Highlighter;
use crate::moving::Edit;
use crate::scan::scan;
use crate::textmate::TextMate;
use crate::{HighlightSpan, InitialHighlightFailure, Language};

type Make = Box<dyn FnOnce() -> Vec<u8> + Send>;
/// A text that is read from the document when it is needed first, which is usually here on the thread.
pub(crate) type Text = Arc<LazyLock<Vec<u8>, Make>>;

#[derive(Default)]
struct State {
    /// The text to colour next, with its revision.
    asked: Option<(u64, Text)>,
    /// What is on the screen. It gets its colours first.
    seen: Range<usize>,
    closed: bool,
    failure: Option<InitialHighlightFailure>,
    tree: Option<(u64, Tree)>,
    /// The colours of a stretch of the text.
    near: Option<(u64, Range<usize>, Vec<HighlightSpan>)>,
    all: Option<(u64, Vec<HighlightSpan>)>,
    /// Freeing much memory takes time too, so the thread does it.
    rubbish: Vec<Box<dyn Any + Send>>,
}

#[derive(Default)]
struct Desk {
    state: Mutex<State>,
    news: Condvar,
}

impl Desk {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        let state = self.news.wait(state);
        state.unwrap_or_else(|error| error.into_inner())
    }
}

/// The side of the document. Nothing here waits for the thread, except [`Self::tree`] and [`Self::wait_for_all`].
pub(crate) struct Worker {
    desk: Arc<Desk>,
}

/// What [`Worker::take`] found.
#[derive(Default)]
pub(crate) struct Found {
    pub near: Option<(Range<usize>, Vec<HighlightSpan>)>,
    pub all: Option<Vec<HighlightSpan>>,
    pub failure: Option<InitialHighlightFailure>,
}

impl Worker {
    /// `None` when the system gives no thread.
    pub fn start(language: &'static Language) -> Option<Self> {
        let desk = Arc::new(Desk::default());
        let held = Arc::clone(&desk);
        let thread = std::thread::Builder::new().name("code-colours".to_owned());
        thread.spawn(move || work(language, &held)).ok()?;
        Some(Self { desk })
    }

    /// Asks for the colours of `text`. What was still to do for an older text is dropped.
    pub fn ask(&self, revision: u64, text: Text) {
        self.desk.lock().asked = Some((revision, text));
        self.desk.news.notify_all();
    }

    pub fn see(&self, range: Range<usize>) {
        self.desk.lock().seen = range;
    }

    pub fn take(&self, revision: u64) -> Found {
        let mut state = self.desk.lock();
        let near = state.near.take_if(|(held, ..)| *held == revision);
        let all = state.all.take_if(|(held, _)| *held == revision);
        Found {
            near: near.map(|(_, range, spans)| (range, spans)),
            all: all.map(|(_, spans)| spans),
            failure: state.failure,
        }
    }

    pub fn tree_at(&self, revision: u64) -> Option<Tree> {
        let state = self.desk.lock();
        let tree = state.tree.as_ref().filter(|(held, _)| *held == revision);
        tree.map(|(_, tree)| tree.clone())
    }

    /// The tree of `revision` or a later one. Waits until it is there.
    pub fn tree(&self, revision: u64) -> Option<Tree> {
        let mut state = self.desk.lock();
        while state.failure.is_none() && !state.tree.as_ref().is_some_and(|held| held.0 >= revision)
        {
            state = self.desk.wait(state);
        }
        state.tree.as_ref().map(|(_, tree)| tree.clone())
    }

    /// Whether [`Self::tree`] has its answer for `revision`, after at most `limit`.
    pub fn is_parsed(&self, revision: u64, limit: Duration) -> bool {
        let waits = |state: &mut State| {
            state.failure.is_none() && !state.tree.as_ref().is_some_and(|held| held.0 >= revision)
        };
        let waited = self
            .desk
            .news
            .wait_timeout_while(self.desk.lock(), limit, waits);
        !waited
            .unwrap_or_else(|error| error.into_inner())
            .1
            .timed_out()
    }

    /// Waits until all colours of `revision` are there, but not longer than `limit`.
    pub fn wait_for_all(&self, revision: u64, limit: Duration) {
        let waits = |state: &mut State| {
            let there = state.all.as_ref().is_some_and(|held| held.0 == revision);
            !there && state.failure.is_none()
        };
        let state = self.desk.lock();
        drop(self.desk.news.wait_timeout_while(state, limit, waits));
    }

    /// Lets the thread free `rubbish`.
    pub fn free(&self, rubbish: impl Any + Send) {
        self.desk.lock().rubbish.push(Box::new(rubbish));
        self.desk.news.notify_all();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let mut state = self.desk.lock();
        state.closed = true;
        state.asked = None;
        drop(state);
        self.desk.news.notify_all();
    }
}

/// What the thread gives its engine: where results go, and when to stop.
pub(crate) struct Job<'a> {
    desk: &'a Desk,
    revision: u64,
    seen: Range<usize>,
}

impl Job<'_> {
    /// What is on the screen, never more than a few screens.
    pub fn seen(&self) -> Range<usize> {
        self.seen.clone()
    }

    /// The text changed again, or its document closed.
    pub fn is_over(&self) -> bool {
        let state = self.desk.lock();
        state.closed || state.asked.is_some()
    }

    pub fn give_tree(&self, tree: Tree) {
        let old = self.desk.lock().tree.replace((self.revision, tree));
        self.desk.news.notify_all();
        drop(old);
    }

    pub fn give_near(&self, range: Range<usize>, spans: Vec<HighlightSpan>) {
        self.desk.lock().near = Some((self.revision, range, spans));
    }

    fn give_all(&self, spans: Vec<HighlightSpan>) {
        let old = self.desk.lock().all.replace((self.revision, spans));
        self.desk.news.notify_all();
        drop(old);
    }
}

/// A large window on a long line would cost as much as the whole text.
const MOST_SEEN: usize = 64 * 1024;

enum Engine {
    Tree(Highlighter),
    TextMate(TextMate),
}

fn work(language: &'static Language, desk: &Desk) {
    let mut engine = match language.textmate {
        Some(scope) => Some(Engine::TextMate(TextMate::new(scope))),
        None => Highlighter::for_language(language).map(Engine::Tree),
    };
    let mut old: Option<Text> = None;
    loop {
        let (job, text) = {
            let mut state = desk.lock();
            loop {
                if state.closed {
                    return;
                }
                let rubbish = std::mem::take(&mut state.rubbish);
                if !rubbish.is_empty() {
                    drop(state);
                    drop(rubbish);
                    state = desk.lock();
                } else if let Some((revision, text)) = state.asked.take() {
                    let seen = state.seen.clone();
                    let seen = seen.start..seen.end.min(seen.start + MOST_SEEN);
                    break (
                        Job {
                            desk,
                            revision,
                            seen,
                        },
                        text,
                    );
                } else {
                    state = desk.wait(state);
                }
            }
        };
        let colour = || match &mut engine {
            Some(Engine::Tree(highlighter)) => {
                let edit = |old: &'_ Text| Edit::between(old, &text);
                let held = old.as_ref().map(|old| (old.as_slice(), edit(old)));
                let parsed = highlighter.parse(&text, held, &mut || job.is_over());
                if parsed {
                    old = Some(Arc::clone(&text));
                }
                parsed.then(|| highlighter.give(&text, &job)).flatten()
            }
            Some(Engine::TextMate(textmate)) => {
                let text = String::from_utf8_lossy(&text);
                match textmate.colour(&text, &job) {
                    Ok(spans) => spans,
                    Err(reason) => {
                        tracing::warn!(language = language.id, reason, "the grammar is given up");
                        engine = None;
                        Some(scan(language, &text))
                    }
                }
            }
            None => Some(scan(language, &String::from_utf8_lossy(&text))),
        };
        match catch_unwind(AssertUnwindSafe(colour)) {
            Ok(Some(spans)) => job.give_all(spans),
            // Another text or the end comes next.
            Ok(None) => {}
            Err(_) => {
                desk.lock().failure = Some(InitialHighlightFailure::WorkerPanicked);
                desk.news.notify_all();
                return;
            }
        }
    }
}
