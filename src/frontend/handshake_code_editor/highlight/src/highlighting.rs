//! The colours of one document, kept per document revision.
//!
//! Another thread parses and colours; what the calling thread does costs the same in a small and a large text, apart
//! from reading the text. Until new colours are there, the old ones are shown where the edits moved them.

use std::ops::Range;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use tree_sitter::Tree;

use crate::languages::Colours;
use crate::moving::{Edit, Moving};
use crate::scan::scan;
use crate::worker::{Text, Worker};
use crate::{HighlightSpan, Language, SpanWindow};

/// A new document has this revision.
const FIRST_REVISION: u64 = 1;
/// A longer text gets no colours by a TextMate grammar.
const LARGEST_BY_LINES: usize = 8 * 1024 * 1024;
/// A new document up to this size waits this long for its first colours, so that it does not show without them.
/// With a TextMate grammar the word scan already gave some.
const SMALL: usize = 64 * 1024;
const PATIENCE: Duration = Duration::from_millis(10);
/// How much of a new document is seen before the host says more.
const FIRST_SEEN: usize = 16 * 1024;

/// How far the colours of a newly opened document are.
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
    SourceTooLarge,
}

/// What [`Highlighting::poll`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Poll {
    /// Not all colours are there yet: ask again soon.
    Pending,
    /// The colours of the whole document arrived with this call.
    Installed,
    Idle,
}

pub struct Highlighting {
    language: &'static Language,
    first_span_count: usize,
    /// The largest text in bytes that gets colours.
    largest: usize,
    /// `None` for a language without colours.
    worker: Option<Worker>,
    inner: Mutex<Inner>,
}

struct Inner {
    /// Reading it can take long in a large document.
    text: Text,
    length: usize,
    revision: u64,
    all: Moving,
    /// The newer colours of what is on the screen, until all are there.
    near: Option<(Range<usize>, Moving)>,
    waiting: bool,
    status: InitialHighlightStatus,
    failure: Option<InitialHighlightFailure>,
}

impl Highlighting {
    /// `largest` is the size in bytes up to which a text gets colours.
    pub fn new(text: &str, extension: &str, largest: usize) -> Self {
        let language = Language::by_extension(extension).unwrap_or(Language::plain());
        Self::for_language(text, language, largest)
    }

    /// For a language that the file name, the text or the person decided.
    pub fn for_language(text: &str, language: &'static Language, largest: usize) -> Self {
        let largest = match language.textmate {
            Some(_) => largest.min(LARGEST_BY_LINES),
            None => largest,
        };
        let coloured = language.textmate.is_some() || language.grammar().is_some();
        let worker = coloured.then(|| Worker::start(language)).flatten();
        let failure =
            (coloured && worker.is_none()).then_some(InitialHighlightFailure::WorkerUnavailable);
        let first = match language.colours {
            Colours::Words(_) => scan(language, &text[..text.floor_char_boundary(FIRST_SEEN)]),
            _ => Vec::new(),
        };
        let mut inner = Inner {
            text: made(text.as_bytes().to_vec()),
            length: text.len(),
            revision: FIRST_REVISION,
            all: Moving::new(first),
            near: None,
            waiting: false,
            status: match failure {
                Some(_) => InitialHighlightStatus::Failed,
                None => InitialHighlightStatus::Complete,
            },
            failure,
        };
        if let Some(worker) = &worker {
            worker.see(0..FIRST_SEEN);
            inner.status = InitialHighlightStatus::Pending;
            inner.ask(worker, largest);
            if inner.waiting && text.len() <= SMALL && language.textmate.is_none() {
                worker.wait_for_all(FIRST_REVISION, PATIENCE);
                inner.take(worker);
            }
        }
        Self {
            language,
            first_span_count: inner.all.len(),
            largest,
            worker,
            inner: Mutex::new(inner),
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

    /// The syntax tree of the text of the last [`Self::ensure`]. Waits for the parse, so it is not for the thread that
    /// draws; that one takes [`Self::tree_at`].
    pub fn tree(&self) -> Option<Tree> {
        let worker = self.worker.as_ref()?;
        self.language.grammar()?;
        let (revision, waiting) = {
            let inner = self.lock();
            (inner.revision, inner.waiting)
        };
        if waiting {
            worker.tree(revision)
        } else {
            worker.tree_at(revision)
        }
    }

    /// Whether [`Self::tree`] answers at once. A small text is given the moment that it takes.
    pub fn is_parsed(&self) -> bool {
        let (Some(worker), Some(_)) = (&self.worker, self.language.grammar()) else {
            return true;
        };
        let inner = self.lock();
        let (revision, waiting, small) = (inner.revision, inner.waiting, inner.length <= SMALL);
        drop(inner);
        !waiting || worker.is_parsed(revision, if small { PATIENCE } else { Duration::ZERO })
    }

    /// The syntax tree of exactly the text of `revision`, or nothing while that text is still being parsed.
    pub fn tree_at(&self, revision: u64) -> Option<Tree> {
        self.worker.as_ref()?.tree_at(revision)
    }

    pub fn spans(&self) -> Vec<HighlightSpan> {
        self.lock().all.all()
    }

    pub fn span_count(&self) -> usize {
        self.lock().all.len()
    }

    /// Asks for the colours of the text of `revision`, which came from that of `before` by `edits`, each made after the
    /// one before it. This is for typing: `source` runs on the other thread, so the call is as quick in a large document.
    pub fn typed(
        &self,
        before: u64,
        revision: u64,
        edits: &[Edit],
        source: impl FnOnce() -> Vec<u8> + Send + 'static,
    ) {
        let mut inner = self.lock();
        if inner.revision != before {
            drop(inner);
            return self.ensure(revision, source);
        }
        for edit in edits {
            inner.edit(*edit);
        }
        let length = edits.iter().fold(inner.length, |length, edit| {
            (length + edit.new_end).saturating_sub(edit.old_end)
        });
        let text: Text = Arc::new(LazyLock::new(Box::new(source)));
        self.change(&mut inner, revision, text, length);
    }

    /// Asks for the colours of `source` unless that was done for `revision`. This is for a change of any kind: it finds
    /// out itself what is different, which takes time in a large document.
    pub fn ensure(&self, revision: u64, source: impl FnOnce() -> Vec<u8>) {
        if self.lock().revision == revision {
            return;
        }
        // Read before the lock: the caller locks its document for it.
        let source = source();
        let mut inner = self.lock();
        if let Some(edit) = Edit::between(&inner.text, &source) {
            inner.edit(edit);
        }
        let length = source.len();
        self.change(&mut inner, revision, made(source), length);
    }

    fn change(&self, inner: &mut Inner, revision: u64, text: Text, length: usize) {
        let old = std::mem::replace(&mut inner.text, text);
        inner.length = length;
        inner.revision = revision;
        if let Some(worker) = &self.worker {
            worker.free(old);
            inner.ask(worker, self.largest);
        }
    }

    /// Takes the colours that are there. Does not wait.
    pub fn poll(&self) -> Poll {
        match &self.worker {
            Some(worker) => self.lock().take(worker),
            None => Poll::Idle,
        }
    }

    /// The spans that reach into `start..end`, which is what the host shows. That stretch gets its colours first.
    pub fn window(&self, start: usize, end: usize) -> SpanWindow {
        if end <= start {
            return SpanWindow::default();
        }
        if let Some(worker) = &self.worker {
            worker.see(start..end);
        }
        let inner = self.lock();
        match &inner.near {
            Some((held, near)) if held.start <= start && end.min(inner.length) <= held.end => {
                near.window(start..end)
            }
            _ => inner.all.window(start..end),
        }
    }
}

/// A text that is there already.
fn made(text: Vec<u8>) -> Text {
    let text: Text = Arc::new(LazyLock::new(Box::new(move || text)));
    LazyLock::force(&text);
    text
}

impl Inner {
    fn ask(&mut self, worker: &Worker, largest: usize) {
        self.waiting = self.length <= largest;
        if self.waiting {
            worker.ask(self.revision, Arc::clone(&self.text));
            return;
        }
        self.failure = Some(InitialHighlightFailure::SourceTooLarge);
        if self.status == InitialHighlightStatus::Pending {
            self.status = InitialHighlightStatus::Failed;
        }
    }

    fn edit(&mut self, edit: Edit) {
        self.all.edit(edit);
        if let Some((range, near)) = &mut self.near {
            *range = edit.moved(range);
            near.edit(edit);
        }
    }

    fn take(&mut self, worker: &Worker) -> Poll {
        if !self.waiting {
            return Poll::Idle;
        }
        let found = worker.take(self.revision);
        if let Some(spans) = found.all {
            let old = std::mem::replace(&mut self.all, Moving::new(spans));
            worker.free(old);
            self.near = None;
            self.waiting = false;
            self.status = InitialHighlightStatus::Complete;
            return Poll::Installed;
        }
        if let Some((range, spans)) = found.near {
            self.near = Some((range, Moving::new(spans)));
        }
        if found.failure.is_some() {
            self.failure = found.failure;
            self.waiting = false;
            self.status = InitialHighlightStatus::Failed;
            return Poll::Idle;
        }
        Poll::Pending
    }
}

impl Drop for Highlighting {
    fn drop(&mut self) {
        if let Some(worker) = &self.worker {
            let inner = self.inner.get_mut();
            let inner = inner.unwrap_or_else(|error| error.into_inner());
            worker.free(std::mem::take(&mut inner.all));
        }
    }
}
