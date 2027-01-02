use std::borrow::Cow;
use std::collections::VecDeque;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use document_state::file_meta::{detect_indent, Eol, IndentKind};
use document_state::{Actor, DocumentState, EditKind};
use handshake_code_editor_highlight::{Edit, HighlightSpan, Highlighting, Language, Poll, Quiet};
use handshake_code_editor_selection::Selections;
use handshake_code_editor_typing::{Applied, Indent, Place, Typing};
use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::cursor::{Cursor, CursorSet};
use tree_sitter::Tree;

use crate::history::{History, Snapshot};
use crate::marks::{self, Mark, MarkKind};
use crate::source::{self, Source};

/// A larger text has no colours.
const LARGEST_COLOURED: usize = 20 * 1024 * 1024;
/// How many changes a view may be behind before it only learns that the text is another one.
const REMEMBERED: usize = 1024;

/// A change of the text.
#[derive(Clone, Debug)]
pub struct Change {
    /// The revision that it made.
    pub revision: u64,
    pub actor: Actor,
    /// Each was made after the one before it. `edit.moved(range)` says where a range is after one.
    pub edits: Arc<[Edit]>,
}

/// Why nothing was changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The text is not the one of that revision any more.
    Stale,
    /// The ranges overlap, are out of order, or do not begin and end on a character of the text.
    BadRange,
}

pub struct TextDocument {
    state: DocumentState<TextBuffer>,
    /// Taken after the buffer, never before it.
    inner: Mutex<Inner>,
}

struct Inner {
    path: Option<PathBuf>,
    language: &'static Language,
    colours: Arc<Highlighting>,
    indent: Indent,
    eol: Eol,
    history: History,
    /// Has the history, when it is not here.
    source: Option<Box<dyn Source>>,
    marks: Vec<Mark>,
    changes: VecDeque<Change>,
    /// The number of the text of now, the one on disk, and the last one given.
    version: u64,
    saved: u64,
    last_version: u64,
}

/// What was done to the text, for its history.
struct Made<'a> {
    actor: Actor,
    kind: EditKind,
    edits: &'a [Edit],
}

impl Inner {
    /// Everything that belongs to the text follows it.
    fn changed(&mut self, before: u64, actor: Actor, edits: &[Edit], text: &TextBuffer) {
        let source = text.clone();
        self.colours.typed(before, before + 1, edits, move || source.to_bytes());
        marks::follow(&mut self.marks, edits);
        if self.changes.len() == REMEMBERED {
            self.changes.pop_front();
        }
        self.changes.push_back(Change { revision: before + 1, actor, edits: edits.into() });
    }

    fn new_version(&mut self) -> u64 {
        self.last_version += 1;
        self.version = self.last_version;
        self.version
    }

    /// A change that was made here is a step to undo.
    fn record(&mut self, before: Snapshot, after: Snapshot, what: Cow<'static, str>, made: Made) {
        let Some(source) = &mut self.source else {
            self.history.record(before, after, what, made.kind, made.edits);
            return;
        };
        let replacements = source::replacements(made.edits, &before.text, &after.text);
        let words = what.clone();
        let joins = self.history.record(before, after, what, made.kind, made.edits);
        self.history.keep_last();
        source.changed(made.actor, &words, replacements, joins);
    }

    fn speak(&mut self, language: &'static Language, text: &TextBuffer, revision: u64) {
        if self.language.id != language.id {
            let colours = Highlighting::for_language(&text.to_string(), language, LARGEST_COLOURED);
            colours.ensure(revision, || text.to_bytes());
            self.colours = Arc::new(colours);
            self.language = language;
        }
    }
}

impl TextDocument {
    /// The text of a file, or of a note without a path. The path decides the language, the text the indent and line end.
    pub fn new(text: &str, path: Option<&Path>) -> Arc<Self> {
        Self::make(text, path, None)
    }

    /// A text that is kept elsewhere with its history, such as a note. Call [`Self::take_incoming`] before each frame.
    pub fn kept_by(source: Box<dyn Source>, text: &str, language: &'static Language) -> Arc<Self> {
        let document = Self::make(text, None, Some(source));
        document.set_language(language);
        document
    }

    fn make(text: &str, path: Option<&Path>, source: Option<Box<dyn Source>>) -> Arc<Self> {
        let language = language_of(path);
        let style = detect_indent(text);
        Arc::new(Self {
            state: DocumentState::new(TextBuffer::new(text)),
            inner: Mutex::new(Inner {
                path: path.map(Path::to_owned),
                language,
                colours: Arc::new(Highlighting::for_language(text, language, LARGEST_COLOURED)),
                indent: Indent { width: style.size, spaces: style.kind == IndentKind::Spaces },
                eol: Eol::detect(text),
                history: History::default(),
                source,
                marks: Vec::new(),
                changes: VecDeque::new(),
                version: 0,
                saved: 0,
                last_version: 0,
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// `None` for a note or a text without a file.
    pub fn path(&self) -> Option<PathBuf> {
        self.lock().path.clone()
    }

    /// The file has another name now, or the text got one. The language follows it.
    pub fn set_path(&self, path: &Path) {
        let text = self.state.lock_buffer();
        let mut inner = self.lock();
        inner.path = Some(path.to_owned());
        inner.speak(language_of(Some(path)), &text, self.state.revision());
    }

    pub fn language(&self) -> &'static Language {
        self.lock().language
    }

    pub fn set_language(&self, language: &'static Language) {
        let text = self.state.lock_buffer();
        self.lock().speak(language, &text, self.state.revision());
    }

    /// Counts the changes of the text.
    pub fn revision(&self) -> u64 {
        self.state.revision()
    }

    /// The text of now and its revision. A copy is quick: it shares its storage.
    pub fn text(&self) -> (TextBuffer, u64) {
        let buffer = self.state.lock_buffer();
        (buffer.clone(), self.state.revision())
    }

    /// The number of the text of now. Unlike the revision, undo and redo bring back the number of the text they bring
    /// back.
    pub fn version(&self) -> u64 {
        self.lock().version
    }

    /// What a save needs, all of the same moment: the text, its revision and its version.
    pub fn to_save(&self) -> (TextBuffer, u64, u64) {
        let buffer = self.state.lock_buffer();
        (buffer.clone(), self.state.revision(), self.lock().version)
    }

    pub fn is_unsaved(&self) -> bool {
        let inner = self.lock();
        inner.version != inner.saved
    }

    /// The text of this version is stored.
    pub fn mark_saved(&self, version: u64) {
        let mut inner = self.lock();
        inner.saved = version;
        inner.history.pause();
    }

    /// Another program wrote the file: takes its text in one undo step, as the change of the part that differs, so that
    /// the cursors keep their places. `revision` is the text that it replaces.
    pub fn reload(&self, actor: Actor, revision: u64, text: &str) -> Result<u64, Refused> {
        let (now, live) = self.text();
        if live != revision {
            return Err(Refused::Stale);
        }
        match Edit::between(now.to_string().as_bytes(), text.as_bytes()) {
            Some(edit) => {
                let new = text[edit.start..edit.new_end].to_owned();
                self.change(actor, "Reload", revision, &[(edit.start..edit.old_end, new)])
            }
            None => Ok(revision),
        }
    }

    pub fn indent(&self) -> Indent {
        self.lock().indent
    }

    /// For text that is typed from now on.
    pub fn set_indent(&self, indent: Indent) {
        self.lock().indent = Indent { width: indent.width.max(1), ..indent };
    }

    pub fn eol(&self) -> Eol {
        self.lock().eol
    }

    /// The line end of new lines. What saves the document writes all lines with it.
    pub fn set_eol(&self, eol: Eol) {
        self.lock().eol = eol;
    }

    /// Changes the text of `revision` in one undo step. The ranges are in order and do not overlap, and all are in that
    /// text. Gives the new revision.
    pub fn change(
        &self,
        actor: Actor,
        what: impl Into<Cow<'static, str>>,
        revision: u64,
        edits: &[(Range<usize>, String)],
    ) -> Result<u64, Refused> {
        let mut answer = Ok(revision);
        self.state.edit_now(actor, |buffer| {
            if self.state.revision() != revision {
                answer = Err(Refused::Stale);
                return 0;
            }
            if !fits(buffer, edits) {
                answer = Err(Refused::BadRange);
                return 0;
            }
            let before = buffer.clone();
            let mut made = Vec::with_capacity(edits.len());
            let mut text = buffer.clone();
            // From the end, so that the other ranges stay where they are.
            for (range, new) in edits.iter().rev().filter(|(range, new)| !(range.is_empty() && new.is_empty())) {
                if text.delete(range.clone()).and_then(|_| text.insert(range.start, new)).is_err() {
                    answer = Err(Refused::BadRange);
                    return 0;
                }
                made.push(Edit { start: range.start, old_end: range.end, new_end: range.start + new.len() });
            }
            if made.is_empty() {
                return 0;
            }
            *buffer = text;
            let mut inner = self.lock();
            let before = Snapshot { text: before, cursors: None, version: inner.version };
            let after = Snapshot { text: buffer.clone(), cursors: None, version: inner.new_version() };
            inner.record(before, after, what.into(), Made { actor, kind: EditKind::Other, edits: &made });
            inner.changed(revision, actor, &made, buffer);
            answer = Ok(revision + 1);
            1
        });
        answer
    }

    /// The changes after `revision`, or `None` when they are not all remembered any more.
    pub fn changes_since(&self, revision: u64) -> Option<Vec<Change>> {
        let inner = self.lock();
        let first = inner.changes.partition_point(|change| change.revision <= revision);
        let all = inner.changes.get(first).is_none_or(|change| change.revision == revision + 1);
        all.then(|| inner.changes.range(first..).cloned().collect())
    }

    /// Replaces all marks of one kind. `revision` is the text that they were made for.
    pub fn set_marks(&self, kind: MarkKind, revision: u64, marks: Vec<Mark>) -> Result<(), Refused> {
        let buffer = self.state.lock_buffer();
        if self.state.revision() != revision {
            return Err(Refused::Stale);
        }
        let length = buffer.len_bytes();
        let mut inner = self.lock();
        inner.marks.retain(|mark| mark.kind != kind);
        let usable = |mark: &Mark| mark.kind == kind && mark.range.start < mark.range.end && mark.range.end <= length;
        inner.marks.extend(marks.into_iter().filter(usable));
        inner.marks.sort_by_key(|mark| mark.range.start);
        Ok(())
    }

    /// The marks that touch `range`. An empty range is a place between two characters.
    pub fn marks(&self, range: Range<usize>) -> Vec<Mark> {
        let touches = |mark: &&Mark| mark.range.start <= range.end && mark.range.end >= range.start;
        self.lock().marks.iter().filter(touches).cloned().collect()
    }

    /// The colours of `range` that are there. The flag says that more come soon: ask again.
    pub fn colours(&self, range: Range<usize>) -> (Vec<HighlightSpan>, bool) {
        let colours = self.lock().colours.clone();
        let pending = colours.poll() == Poll::Pending;
        let window = colours.window(range.start, range.end);
        let spans = window.overlapping(range.start, range.end).cloned().collect();
        (spans, pending)
    }

    /// The comments and strings that reach into `range`, in order.
    pub fn quiet_parts(&self, range: Range<usize>) -> Vec<Quiet> {
        let (text, revision) = self.text();
        let (language, tree) = {
            let inner = self.lock();
            (inner.language, inner.colours.tree_at(revision))
        };
        let end = range.end.min(text.len_bytes());
        let start = range.start.min(end);
        language.quiet_parts(&text.byte_slice_to_string(start..end), start, tree.as_ref())
    }

    /// The language, and the syntax tree of the text of `revision`; `None` while that is being made.
    pub(crate) fn structure(&self, revision: u64) -> Option<(&'static Language, Option<Tree>)> {
        let inner = self.lock();
        inner.colours.is_parsed().then(|| (inner.language, inner.colours.tree_at(revision)))
    }

    /// What a view types or does. First its cursors follow what others changed after `seen`. Gives the number of places
    /// that changed.
    pub(crate) fn act(
        &self,
        actor: Actor,
        what: &'static str,
        seen: &mut u64,
        selections: &mut Selections,
        typing: &mut Typing,
        act: impl FnOnce(&mut Typing, &mut Place) -> Applied,
    ) -> usize {
        self.state.edit_now(actor, |buffer| {
            let revision = self.state.revision();
            self.follow(seen, selections, typing, buffer);
            let (language, indent, eol, tree) = {
                let inner = self.lock();
                (inner.language, inner.indent, inner.eol, inner.colours.tree_at(revision))
            };
            let (before, here) = (buffer.clone(), selections.cursors.clone());
            let mut place =
                Place { buffer, selections, language, indent, line_break: eol.as_str(), tree: tree.as_ref() };
            let applied = act(typing, &mut place);
            if applied.edits.is_empty() {
                return 0;
            }
            let text = place.buffer.clone();
            let now = place.selections.cursors.clone();
            let mut inner = self.lock();
            let before = Snapshot { text: before, cursors: Some(here), version: inner.version };
            let after = Snapshot { text: text.clone(), cursors: Some(now), version: inner.new_version() };
            inner.record(before, after, what.into(), Made { actor, kind: applied.kind, edits: &applied.edits });
            inner.changed(revision, actor, &applied.edits, &text);
            *seen = revision + 1;
            applied.places.max(1)
        })
    }

    /// Undo, or redo when `back` is false. The cursors go where they were. Whether there was a step.
    pub(crate) fn step(&self, actor: Actor, back: bool, seen: &mut u64, selections: &mut Selections) -> bool {
        let steps = self.state.edit_now(actor, |buffer| {
            let revision = self.state.revision();
            let mut inner = self.lock();
            if let Some(source) = &mut inner.source {
                if back {
                    source.undo(actor);
                } else {
                    source.redo(actor);
                }
                return 0;
            }
            let step = if back { inner.history.undo() } else { inner.history.redo() };
            let Some((to, edits)) = step else {
                return 0;
            };
            *buffer = to.text;
            inner.version = to.version;
            inner.changed(revision, actor, &edits, buffer);
            selections.cursors = match to.cursors {
                Some(cursors) => cursors,
                None => at_edits(&edits, &selections.cursors, buffer),
            };
            *seen = revision + 1;
            1
        });
        steps > 0
    }

    /// Takes over what came into a text that is kept elsewhere: what others wrote, and the results of undo and redo. It
    /// becomes one change, of a model when one of them wrote in it. Whether the text changed.
    pub fn take_incoming(&self) -> bool {
        // The source is asked with the text locked, so that nothing is typed between what it gives and its place here.
        let places = self.state.edit_now(Actor::Person, |buffer| {
            let mut inner = self.lock();
            let Some(source) = &mut inner.source else { return 0 };
            let incoming = source.incoming();
            let is_model = incoming.iter().any(|(actor, _)| *actor == Actor::Model);
            let replacements = incoming.into_iter().flat_map(|(_, replacements)| replacements);
            let before = buffer.clone();
            let mut made = Vec::new();
            for (range, new) in replacements {
                if buffer.delete(range.clone()).and_then(|_| buffer.insert(range.start, &new)).is_err() {
                    // The two texts are not the same any more: the kept one is right.
                    let kept = source.text();
                    *buffer = TextBuffer::new(&kept);
                    made = Edit::between(before.to_string().as_bytes(), kept.as_bytes()).into_iter().collect();
                    break;
                }
                made.push(Edit { start: range.start, old_end: range.end, new_end: range.start + new.len() });
            }
            if made.is_empty() {
                return 0;
            }
            inner.history.pause();
            inner.new_version();
            let actor = if is_model { Actor::Model } else { Actor::Person };
            inner.changed(self.state.revision(), actor, &made, buffer);
            made.len()
        });
        places > 0
    }

    /// The cursors go along with what others changed after `seen`.
    pub(crate) fn follow(
        &self,
        seen: &mut u64,
        selections: &mut Selections,
        typing: &mut Typing,
        buffer: &TextBuffer,
    ) {
        let revision = self.state.revision();
        if *seen == revision {
            return;
        }
        let changes = self.changes_since(*seen).unwrap_or_default();
        let edits: Vec<Edit> = changes.iter().flat_map(|change| change.edits.iter().copied()).collect();
        // A caret right where text is put in stays before it.
        let place = |at: usize| edits.iter().fold(at, follow_one).min(buffer.len_bytes());
        let cursors = selections.cursors.cursors();
        let moved = cursors.iter().map(|cursor| Cursor::selection(place(cursor.anchor), place(cursor.head)));
        let moved = moved.collect();
        selections.cursors.set_cursors(moved, buffer);
        typing.forget();
        *seen = revision;
    }

    pub(crate) fn buffer(&self) -> MutexGuard<'_, TextBuffer> {
        self.state.lock_buffer()
    }
}

/// Where a caret is after an edit. One in the edited text goes behind the new text.
fn follow_one(at: usize, edit: &Edit) -> usize {
    if at <= edit.start {
        at
    } else if at < edit.old_end {
        edit.new_end
    } else {
        at - edit.old_end + edit.new_end
    }
}

/// A caret behind the topmost change, for an undo of a change that no view made.
fn at_edits(edits: &[Edit], now: &CursorSet, buffer: &TextBuffer) -> CursorSet {
    let mut cursors = now.clone();
    if let Some(first) = edits.iter().min_by_key(|edit| edit.start) {
        cursors.set_primary(first.new_end.min(buffer.len_bytes()), buffer);
    }
    cursors
}

fn fits(buffer: &TextBuffer, edits: &[(Range<usize>, String)]) -> bool {
    let mut end = 0;
    edits.iter().all(|(range, _)| {
        let fits = range.start >= end
            && range.start <= range.end
            && buffer.byte_to_char(range.start).is_some()
            && buffer.byte_to_char(range.end).is_some();
        end = range.end;
        fits
    })
}

fn language_of(path: Option<&Path>) -> &'static Language {
    path.and_then(|path| Language::by_path(&path.to_string_lossy())).unwrap_or_else(Language::plain)
}
