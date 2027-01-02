use std::collections::{BTreeMap, VecDeque};

use crate::breakpoints::from_wire;
use crate::inspect::Disassembly;
use crate::protocol::{Capabilities, ExceptionInfo, Module, Source, WireFrame};
use crate::values::{NodeId, Values};

const CONSOLE_ENTRIES: usize = 10_000;
const CONSOLE_BYTES: usize = 8 * 1024 * 1024;
/// Output without line ends is cut into entries of about this size.
const ENTRY_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Starting,
    /// The program runs, or stands still at a stop: see [`SessionState::is_stopped`].
    Active,
    Ending,
    Ended,
}

/// Everything a screen shows of one session.
#[derive(Debug, Default)]
pub struct SessionState {
    pub phase: Phase,
    /// Why it did not start, or why it ended when nobody asked for that.
    pub failure: Option<String>,
    pub can: Capabilities,
    pub process: Option<Process>,
    pub exit_code: Option<i64>,
    pub threads: Vec<Thread>,
    /// The frame whose values are shown.
    pub focus: Option<Focus>,
    /// The ids of the scopes of that frame in `values`. They stay while the program runs to the next stop; show them
    /// as old as long as `is_stopped` says no.
    pub scopes: Vec<NodeId>,
    pub values: Values,
    /// Set when the program stands still because of an exception.
    pub exception: Option<ExceptionInfo>,
    pub console: Console,
    /// The scripts the program loaded, when the debugger reports them.
    pub sources: Vec<Source>,
    /// What the program loaded. Complete after [`Session::load_modules`](crate::Session::load_modules).
    pub modules: Vec<Module>,
    /// The machine code on the screen, while it is open.
    pub disassembly: Option<Disassembly>,
    /// Goes up when memory may have changed: read again what is on the screen.
    pub memory_version: u64,
    /// Work of the debugger that takes long, such as reading symbols.
    pub progress: BTreeMap<String, Progress>,
    /// Goes up at every stop and every start, so that an answer about an earlier stop is not shown.
    pub(crate) stops: u64,
    /// The value of `stops` at which the program was last told to go on, and with which command. A second command before
    /// the first has had its effect would reach a running program.
    pub(crate) told: Option<(u64, &'static str)>,
    /// The same for the shown frame.
    pub(crate) view: u64,
    /// The function whose values were shown last.
    pub(crate) shown_function: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Process {
    pub name: String,
    pub id: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Focus {
    pub thread: i64,
    /// The place in the call stack; 0 is the innermost call.
    pub depth: usize,
}

#[derive(Debug, Clone, Default)]
pub struct Thread {
    /// Stays the same as long as the thread lives.
    pub id: i64,
    pub name: String,
    /// `None` while it runs.
    pub stop: Option<Stop>,
    /// The call stack of the last stop, innermost first.
    pub frames: Vec<Frame>,
    /// There are more frames than these.
    pub more_frames: bool,
    /// Why the call stack is missing.
    pub failure: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stop {
    /// `step`, `breakpoint`, `exception`, `pause`, `entry` or a word of the debugger.
    pub reason: String,
    pub description: Option<String>,
    pub text: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Frame {
    pub name: String,
    pub source: Option<Source>,
    /// Lines and columns start at 0. `None` when it has no place in a source.
    pub line: Option<usize>,
    pub column: Option<usize>,
    pub end_line: Option<usize>,
    pub end_column: Option<usize>,
    pub can_restart: bool,
    /// Not of interest to most people: a label or the inside of a library.
    pub subtle: bool,
    /// The machine instruction it is at, for [`Session::show_disassembly`](crate::Session::show_disassembly).
    pub instruction: Option<String>,
    pub(crate) id: i64,
}

impl From<WireFrame> for Frame {
    fn from(frame: WireFrame) -> Self {
        Self {
            name: frame.name,
            line: frame.source.as_ref().and_then(|_| from_wire(frame.line)),
            column: frame.source.as_ref().and_then(|_| from_wire(frame.column)),
            end_line: frame.end_line.and_then(from_wire),
            end_column: frame.end_column.and_then(from_wire),
            can_restart: frame.can_restart.unwrap_or(true),
            subtle: matches!(frame.presentation_hint.as_deref(), Some("label" | "subtle"))
                || frame.source.as_ref().is_some_and(|source| source.presentation_hint.as_deref() == Some("deemphasize")),
            instruction: frame.instruction_pointer_reference,
            source: frame.source,
            id: frame.id,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Progress {
    pub title: String,
    pub message: Option<String>,
    pub percent: Option<f64>,
}

impl SessionState {
    pub fn is_stopped(&self) -> bool {
        self.threads.iter().any(|thread| thread.stop.is_some())
    }

    pub fn thread(&self, id: i64) -> Option<&Thread> {
        self.threads.iter().find(|thread| thread.id == id)
    }

    /// The shown thread when it stands still, or else another one that does.
    pub(crate) fn stopped_thread(&self) -> Option<i64> {
        let focused = self.focus.and_then(|focus| self.thread(focus.thread));
        focused.into_iter().chain(&self.threads).find(|thread| thread.stop.is_some()).map(|thread| thread.id)
    }

    pub fn focused_frame(&self) -> Option<&Frame> {
        let focus = self.focus?;
        self.thread(focus.thread)?.frames.get(focus.depth)
    }

    pub(crate) fn thread_mut(&mut self, id: i64) -> &mut Thread {
        let index = self.threads.iter().position(|thread| thread.id == id).unwrap_or_else(|| {
            self.threads.push(Thread { id, name: format!("{id}"), ..Thread::default() });
            self.threads.len() - 1
        });
        &mut self.threads[index]
    }

    /// Takes over the list of threads and keeps what is known about each.
    pub(crate) fn name_threads(&mut self, names: impl Iterator<Item = (i64, String)>) {
        let mut old = std::mem::take(&mut self.threads);
        self.threads = names
            .map(|(id, name)| {
                let known = old.iter().position(|thread| thread.id == id).map(|index| old.swap_remove(index));
                Thread { id, name, ..known.unwrap_or_default() }
            })
            .collect();
    }

    /// `thread: None` is all of them.
    pub(crate) fn runs(&mut self, thread: Option<i64>) {
        self.stops += 1;
        for known in self.threads.iter_mut().filter(|known| thread.is_none_or(|id| known.id == id)) {
            known.stop = None;
        }
        self.exception = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    /// What the person typed.
    Input,
    Result,
    Error,
    /// A word of the debugger itself.
    Debugger,
    /// Worth a notification.
    Important,
    Stdout,
    Stderr,
}

#[derive(Debug, Clone)]
pub struct Entry {
    /// Stays the same; later entries have higher numbers.
    pub id: u64,
    pub kind: EntryKind,
    /// May hold several lines and colour codes of a terminal.
    pub text: String,
    /// Which line of the program wrote it.
    pub source: Option<(Source, usize)>,
    /// A value that can be opened, in [`SessionState::values`].
    pub value: Option<NodeId>,
    /// How many groups it stands in.
    pub depth: usize,
}

/// The debug console. Old entries go when there are too many.
#[derive(Debug, Default)]
pub struct Console {
    entries: VecDeque<Entry>,
    last_id: u64,
    bytes: usize,
    depth: usize,
}

impl Console {
    pub fn entries(&self) -> impl DoubleEndedIterator<Item = &Entry> + ExactSizeIterator {
        self.entries.iter()
    }

    /// The entries that fit what the person typed in the filter, as in VS Code: `error, !lib` shows what has `error` and
    /// not `lib`. Large and small letters are the same. An empty filter shows everything.
    pub fn filtered<'a>(&'a self, filter: &str) -> impl DoubleEndedIterator<Item = &'a Entry> {
        let words = filter.split(',').map(|word| word.trim().to_lowercase()).filter(|word| !word.trim_start_matches('!').is_empty());
        let (without, with): (Vec<_>, Vec<_>) = words.partition(|word| word.starts_with('!'));
        self.entries.iter().filter(move |entry| {
            if with.is_empty() && without.is_empty() {
                return true;
            }
            let text = entry.text.to_lowercase();
            let has = |word: &String| text.contains(word.trim_start_matches('!'));
            (with.is_empty() || with.iter().any(has)) && !without.iter().any(has)
        })
    }

    pub(crate) fn group(&mut self, start: bool) {
        self.depth = if start { self.depth + 1 } else { self.depth.saturating_sub(1) };
    }

    /// Returns the values of entries that had to go.
    pub(crate) fn add(
        &mut self,
        kind: EntryKind,
        text: &str,
        source: Option<(Source, usize)>,
        value: Option<NodeId>,
    ) -> Vec<NodeId> {
        self.bytes += text.len();
        let depth = self.depth;
        // A program may write one line in many pieces.
        let goes_on = self.entries.back_mut().filter(|last| {
            matches!(kind, EntryKind::Stdout | EntryKind::Stderr | EntryKind::Debugger)
                && (last.kind, last.depth, &last.source) == (kind, depth, &source)
                && last.value.is_none()
                && value.is_none()
                && !last.text.ends_with('\n')
                && last.text.len() < ENTRY_BYTES
        });
        if let Some(last) = goes_on {
            last.text.push_str(text);
        } else {
            self.last_id += 1;
            self.entries.push_back(Entry { id: self.last_id, kind, text: text.to_owned(), source, value, depth });
        }
        let mut gone = Vec::new();
        while self.entries.len() > CONSOLE_ENTRIES || (self.bytes > CONSOLE_BYTES && self.entries.len() > 1) {
            if let Some(entry) = self.entries.pop_front() {
                self.bytes -= entry.text.len();
                gone.extend(entry.value);
            }
        }
        gone
    }

    pub(crate) fn clear(&mut self) -> Vec<NodeId> {
        (self.bytes, self.depth) = (0, 0);
        self.entries.drain(..).filter_map(|entry| entry.value).collect()
    }
}
