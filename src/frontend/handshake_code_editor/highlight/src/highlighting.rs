//! The spans of one document, kept per document revision.
//!
//! A large document gets a full parse and the spans of its first lines at once. One worker thread for the whole
//! process then projects the rest, and the result replaces the first spans if the document did not change.
//!
//! For a language with a TextMate grammar the spans come from another thread after every change.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, OnceLock};

use tree_sitter::Tree;

use crate::scan::scan;
use crate::textmate::{moved, Answer, TextMate};
use crate::{HighlightSpan, Highlighter, Language, SpanWindow};

const LARGE_DOCUMENT_LINES: usize = 5_000;
const FIRST_WINDOW_LINES: usize = 256;
const QUEUE_CAPACITY: usize = 8;
const MAX_ATTEMPTS: u8 = 2;
/// A new document has this revision.
const FIRST_REVISION: u64 = 1;

/// How far the spans of a newly opened document are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitialHighlightStatus {
    Pending,
    Complete,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitialHighlightFailure {
    WorkerUnavailable,
    WorkerPanicked,
    QueueSaturated,
    HighlighterUnavailable,
    EmptyProjection,
    Cancelled,
    SourceTooLarge,
    StaleDelivery,
}

/// What [`Highlighting::poll`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Poll {
    /// The worker is still busy: ask again soon.
    Pending,
    /// The spans of the whole document arrived with this call.
    Installed,
    Idle,
}

pub struct Highlighting {
    language: &'static Language,
    first_span_count: usize,
    inner: Mutex<Inner>,
}

struct Inner {
    highlighter: Option<Highlighter>,
    textmate: Option<Lines>,
    spans: SpanWindow,
    spans_revision: u64,
    pending: Option<Pending>,
    status: InitialHighlightStatus,
    failure: Option<InitialHighlightFailure>,
}

/// The colours by a TextMate grammar.
struct Lines {
    colours: TextMate,
    /// The text that the spans belong to.
    text: Arc<str>,
    waiting: bool,
}

struct Pending {
    source: Arc<[u8]>,
    /// Not sent to the worker yet.
    job: Option<Job>,
    result: mpsc::Receiver<Projection>,
    cancel: Arc<AtomicBool>,
    attempt: u8,
}

type Projection = Result<SpanWindow, InitialHighlightFailure>;

struct Job {
    source: Arc<[u8]>,
    tree: Tree,
    language: &'static Language,
    had_first_spans: bool,
    cancel: Arc<AtomicBool>,
    result: mpsc::Sender<Projection>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

impl Highlighting {
    /// `worker_limit` is the largest text in bytes that the worker takes.
    pub fn new(text: &str, extension: &str, worker_limit: usize) -> Self {
        let language = Language::by_extension(extension).unwrap_or(Language::plain());
        Self::for_language(text, language, worker_limit)
    }

    /// For a language that the file name, the text or the person decided.
    pub fn for_language(text: &str, language: &'static Language, worker_limit: usize) -> Self {
        let lines = text.bytes().filter(|byte| *byte == b'\n').count() + 1;
        let large = lines >= LARGE_DOCUMENT_LINES;
        let mut highlighter = Highlighter::for_language(language);
        let (mut pending, mut failure) = (None, None);
        let spans = match highlighter.as_mut() {
            None => scan(language, text),
            Some(highlighter) if !large => highlighter.highlight(text.as_bytes()),
            Some(highlighter) => {
                let window_end = text
                    .bytes()
                    .enumerate()
                    .filter(|(_, byte)| *byte == b'\n')
                    .nth(FIRST_WINDOW_LINES - 1)
                    .map_or(text.len(), |(at, _)| at + 1);
                let first = highlighter.highlight_range(text.as_bytes(), 0..window_end);
                match highlighter.tree() {
                    _ if text.len() > worker_limit => {
                        failure = Some(InitialHighlightFailure::SourceTooLarge)
                    }
                    None => failure = Some(InitialHighlightFailure::HighlighterUnavailable),
                    Some(tree) => {
                        let source = Arc::from(text.as_bytes());
                        pending = Some(Pending::new(
                            source,
                            tree.clone(),
                            language,
                            !first.is_empty(),
                            1,
                        ));
                    }
                }
                first
            }
        };
        let textmate = language.textmate.map(|scope| {
            let text: Arc<str> = Arc::from(text);
            let colours = TextMate::new(scope);
            colours.ask(FIRST_REVISION, Arc::clone(&text));
            Lines {
                colours,
                text,
                waiting: true,
            }
        });
        let status = match (&pending, failure) {
            _ if textmate.is_some() => InitialHighlightStatus::Pending,
            (Some(_), _) => InitialHighlightStatus::Pending,
            (None, Some(_)) => InitialHighlightStatus::Failed,
            (None, None) => InitialHighlightStatus::Complete,
        };
        Self {
            language,
            first_span_count: spans.len(),
            inner: Mutex::new(Inner {
                highlighter,
                textmate,
                spans: SpanWindow::from_spans(spans),
                spans_revision: FIRST_REVISION,
                pending,
                status,
                failure,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// The language family of the document, empty for plain text.
    pub fn language_id(&self) -> &'static str {
        self.language.id
    }

    pub fn language(&self) -> &'static Language {
        self.language
    }

    /// How many spans were ready when the document opened.
    pub fn first_span_count(&self) -> usize {
        self.first_span_count
    }

    pub fn status(&self) -> InitialHighlightStatus {
        self.lock().status
    }

    pub fn failure(&self) -> Option<InitialHighlightFailure> {
        self.lock().failure
    }

    /// The syntax tree of the last parse.
    pub fn tree(&self) -> Option<Tree> {
        self.lock()
            .highlighter
            .as_ref()
            .and_then(|highlighter| highlighter.tree().cloned())
    }

    /// The syntax tree of exactly the text of `revision`, or nothing when the last parse was of another text.
    pub fn tree_at(&self, revision: u64) -> Option<Tree> {
        let inner = self.lock();
        let parsed = inner.highlighter.as_ref().and_then(Highlighter::tree);
        parsed.filter(|_| inner.spans_revision == revision).cloned()
    }

    pub fn spans(&self) -> Vec<HighlightSpan> {
        self.lock().spans.spans().to_vec()
    }

    pub fn span_count(&self) -> usize {
        self.lock().spans.spans().len()
    }

    /// The document changed: what the worker still does for the old text is dropped.
    pub fn invalidate(&self) {
        let mut inner = self.lock();
        inner.pending = None;
        inner.status = InitialHighlightStatus::Complete;
    }

    /// Starts again with a new parser, for a change of whole lines.
    pub fn reset(&self) {
        self.lock().highlighter = Highlighter::for_language(self.language);
    }

    /// Parses `source` unless the spans already belong to `revision`.
    pub fn ensure(&self, revision: u64, source: impl FnOnce() -> Vec<u8>) {
        if self.lock().spans_revision == revision {
            return;
        }
        // Read before the lock: the caller locks its document for it.
        let source = source();
        let mut inner = self.lock();
        let inner = &mut *inner;
        let spans = match (&mut inner.highlighter, &mut inner.textmate) {
            (Some(highlighter), _) => highlighter.highlight(&source),
            (None, Some(lines)) => {
                let text: Arc<str> = Arc::from(String::from_utf8_lossy(&source));
                let mut spans = inner.spans.spans().to_vec();
                moved(&mut spans, &lines.text, &text);
                lines.colours.ask(revision, Arc::clone(&text));
                lines.text = text;
                lines.waiting = true;
                spans
            }
            (None, None) => scan(self.language, &String::from_utf8_lossy(&source)),
        };
        inner.spans = SpanWindow::from_spans(spans);
        inner.spans_revision = revision;
    }

    /// Sends the waiting work to the worker and takes its result. Does not block.
    pub fn poll(&self, revision: u64) -> Poll {
        let mut inner = self.lock();
        let inner = &mut *inner;
        if let Some(lines) = inner.textmate.as_mut().filter(|lines| lines.waiting) {
            // The spans of another revision come after the next `ensure`.
            let answer = lines.colours.take(inner.spans_revision);
            lines.waiting = matches!(answer, Answer::Waiting);
            return match answer {
                Answer::Waiting => Poll::Pending,
                Answer::Ready(spans) => {
                    inner.spans = SpanWindow::from_spans(spans);
                    inner.status = InitialHighlightStatus::Complete;
                    Poll::Installed
                }
                Answer::None => {
                    inner.spans = SpanWindow::from_spans(scan(self.language, &lines.text));
                    inner.status = InitialHighlightStatus::Complete;
                    Poll::Installed
                }
            };
        }
        let Some(pending) = inner.pending.as_mut() else {
            return Poll::Idle;
        };
        if let Some(job) = pending.job.take() {
            let refused = match worker().map(|worker| worker.try_send(job)) {
                Some(Ok(())) => false,
                Some(Err(mpsc::TrySendError::Full(job))) => {
                    pending.job = Some(job);
                    inner.failure = Some(InitialHighlightFailure::QueueSaturated);
                    return Poll::Pending;
                }
                Some(Err(mpsc::TrySendError::Disconnected(_))) | None => true,
            };
            if refused {
                return self.failed(inner, InitialHighlightFailure::WorkerUnavailable, revision);
            }
        }
        match pending.result.try_recv() {
            Err(mpsc::TryRecvError::Empty) => Poll::Pending,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.failed(inner, InitialHighlightFailure::WorkerUnavailable, revision)
            }
            Ok(_) if revision != FIRST_REVISION => {
                self.failed(inner, InitialHighlightFailure::StaleDelivery, revision)
            }
            Ok(Err(failure)) => self.failed(inner, failure, revision),
            Ok(Ok(spans)) => {
                inner.spans = spans;
                inner.spans_revision = revision;
                inner.status = InitialHighlightStatus::Complete;
                inner.pending = None;
                Poll::Installed
            }
        }
    }

    /// Tries once more where that can help. The first spans stay when it does not.
    fn failed(&self, inner: &mut Inner, failure: InitialHighlightFailure, revision: u64) -> Poll {
        inner.failure = Some(failure);
        let last = inner.pending.take();
        let tree = inner
            .highlighter
            .as_ref()
            .and_then(|highlighter| highlighter.tree().cloned());
        if let (Some(last), Some(tree)) = (last, tree) {
            let can_help =
                failure != InitialHighlightFailure::Cancelled && revision == FIRST_REVISION;
            if can_help && last.attempt < MAX_ATTEMPTS {
                let source = Arc::clone(&last.source);
                let had_first_spans = self.first_span_count > 0;
                let next = Pending::new(
                    source,
                    tree,
                    self.language,
                    had_first_spans,
                    last.attempt + 1,
                );
                inner.pending = Some(next);
                return Poll::Pending;
            }
        }
        inner.status = InitialHighlightStatus::Failed;
        Poll::Idle
    }

    /// The spans that reach into `start..end`. While the worker is busy they come from the finished tree.
    pub fn window(&self, revision: u64, start: usize, end: usize) -> SpanWindow {
        if end <= start {
            return SpanWindow::default();
        }
        let inner = self.lock();
        let busy = inner
            .pending
            .as_ref()
            .filter(|_| revision == FIRST_REVISION);
        let spans = match (busy, &inner.highlighter) {
            (Some(pending), Some(highlighter)) => {
                let source = &pending.source;
                highlighter.captures_for_current_range(
                    source,
                    start.min(source.len())..end.min(source.len()),
                )
            }
            _ => inner.spans.overlapping(start, end).cloned().collect(),
        };
        SpanWindow::from_spans(spans)
    }
}

impl Pending {
    fn new(
        source: Arc<[u8]>,
        tree: Tree,
        language: &'static Language,
        had_first_spans: bool,
        attempt: u8,
    ) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let (sender, result) = mpsc::channel();
        let job = Job {
            source: Arc::clone(&source),
            tree,
            language,
            had_first_spans,
            cancel: Arc::clone(&cancel),
            result: sender,
        };
        Self {
            source,
            job: Some(job),
            result,
            cancel,
            attempt,
        }
    }
}

impl Job {
    fn project(&self) -> Projection {
        let highlighter = Highlighter::for_language(self.language)
            .ok_or(InitialHighlightFailure::HighlighterUnavailable)?;
        let cancelled = || self.cancel.load(Ordering::Acquire);
        let spans = highlighter
            .captures_for_tree_cancellable(
                &self.tree,
                &self.source,
                0..self.source.len(),
                cancelled,
            )
            .ok_or(InitialHighlightFailure::Cancelled)?;
        if spans.is_empty() && self.had_first_spans {
            return Err(InitialHighlightFailure::EmptyProjection);
        }
        Ok(SpanWindow::from_spans(spans))
    }
}

fn worker() -> Option<&'static mpsc::SyncSender<Job>> {
    static WORKER: OnceLock<Option<mpsc::SyncSender<Job>>> = OnceLock::new();
    let start = || {
        let (sender, jobs) = mpsc::sync_channel::<Job>(QUEUE_CAPACITY);
        let work = move || {
            while let Ok(job) = jobs.recv() {
                let projected =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.project()));
                let _ = job
                    .result
                    .send(projected.unwrap_or(Err(InitialHighlightFailure::WorkerPanicked)));
            }
        };
        let thread = std::thread::Builder::new().name("code-highlight-worker".to_owned());
        thread.spawn(work).ok().map(|_| sender)
    };
    WORKER.get_or_init(start).as_ref()
}
