//! The source with its breakpoints, and the line at which the program stands still.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use handshake_code_programs::debug::{same_file, LineBreakpoint, Mark, Session, Source};
use handshake_code_programs::{open_text, OpenFiles};
use handshake_page_view::{Act, Actor, Block, List, Look, Page, Row, Words};
use handshake_shell_part::PartWaker;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::state::State;
use crate::steer::{button, disabled};
use crate::values::cut;

const LINES: &str = "debug.source.lines";
const RUN_TO: &str = "debug.source.run-to";
const TOGGLE: &str = "debug.source.toggle";
const LOOK_EVERY: Duration = Duration::from_millis(250);

enum From {
    File(PathBuf),
    Debugger(Source),
}

/// A source on the screen. It is read in the background, and again when the file changes.
pub(crate) struct Shown {
    from: From,
    lines: Arc<Mutex<Result<Arc<Vec<String>>, String>>>,
    reading: JoinHandle<()>,
}

fn split(text: &str) -> Arc<Vec<String>> {
    Arc::new(text.lines().map(|line| cut(&line.replace('\t', "    "))).collect())
}

impl Shown {
    fn new(from: From, runtime: &Handle, read: impl FnOnce(Lines) -> Reading) -> Self {
        let lines: Lines = Arc::new(Mutex::new(Ok(Arc::default())));
        let reading = runtime.spawn(read(lines.clone()));
        Self { from, lines, reading }
    }

    /// As it is in the editor, when it is open there.
    pub fn of_file(file: PathBuf, files: OpenFiles, runtime: &Handle, waker: PartWaker) -> Self {
        let path = file.clone();
        Self::new(From::File(file), runtime, move |lines| {
            Box::pin(async move {
                let mut known = None;
                let mut in_editor = None;
                loop {
                    if let Some(document) = open_text(&files, &path) {
                        known = None;
                        if in_editor != Some(document.revision()) {
                            let (text, revision) = document.text();
                            in_editor = Some(revision);
                            put(&lines, Ok(split(&text.to_string())));
                            waker.wake();
                        }
                        tokio::time::sleep(LOOK_EVERY).await;
                        continue;
                    }
                    in_editor = None;
                    let changed = tokio::fs::metadata(&path).await.and_then(|about| about.modified()).ok();
                    if known != Some(changed) {
                        known = Some(changed);
                        let read = tokio::fs::read(&path).await;
                        let read = read.map(|bytes| split(&String::from_utf8_lossy(&bytes)));
                        put(&lines, read.map_err(|error| format!("This file cannot be read: {error}")));
                        waker.wake();
                    }
                    tokio::time::sleep(LOOK_EVERY).await;
                }
            })
        })
    }

    pub fn of_debugger(source: Source, session: Arc<Session>, runtime: &Handle, waker: PartWaker) -> Self {
        let wanted = source.clone();
        Self::new(From::Debugger(source), runtime, move |lines| {
            Box::pin(async move {
                let read = session.source_text(&wanted).await;
                put(&lines, read.map(|text| split(&text)).map_err(|why| format!("The debugger has no text: {why}")));
                waker.wake();
            })
        })
    }

    pub fn file(&self) -> Option<&Path> {
        match &self.from {
            From::File(file) => Some(file),
            From::Debugger(_) => None,
        }
    }

    /// Whether this is the source of a place in the call stack.
    pub fn is(&self, source: &Source) -> bool {
        match &self.from {
            From::File(file) => source.path.as_ref().is_some_and(|path| same_file(Path::new(path), file)),
            From::Debugger(shown) => shown.source_reference == source.source_reference,
        }
    }

    fn name(&self) -> String {
        match &self.from {
            From::File(file) => file.display().to_string(),
            From::Debugger(source) => source_name(source),
        }
    }

    fn lines(&self) -> Result<Arc<Vec<String>>, String> {
        self.lines.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

/// Not every debugger gives a name beside the path.
pub(crate) fn source_name(source: &Source) -> String {
    let of_path = || Some(Path::new(source.path.as_ref()?).file_name()?.to_string_lossy().into_owned());
    source.name.clone().or_else(of_path).unwrap_or_else(|| "A source of the debugger".to_owned())
}

type Lines = Arc<Mutex<Result<Arc<Vec<String>>, String>>>;
type Reading = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

fn put(lines: &Lines, read: Result<Arc<Vec<String>>, String>) {
    *lines.lock().unwrap_or_else(PoisonError::into_inner) = read;
}

impl Drop for Shown {
    fn drop(&mut self) {
        self.reading.abort();
    }
}

/// What a breakpoint does besides stopping, and why it does not work.
pub(crate) fn about(point: &LineBreakpoint, mark: &Mark) -> (String, Look) {
    let mut parts = Vec::new();
    let rule = &point.rule;
    parts.extend(rule.condition.as_ref().map(|condition| format!("when {condition}")));
    parts.extend(rule.hit_count.as_ref().map(|count| format!("hit count {count}")));
    parts.extend(rule.log_message.as_ref().map(|message| format!("writes \"{message}\"")));
    let look = match mark {
        Mark::Ready => Look::Good,
        Mark::Off => Look::Quiet,
        Mark::Waiting => Look::Busy,
        Mark::NotBound(_) => Look::Bad,
    };
    match mark {
        Mark::Ready => {}
        Mark::Off => parts.push("off".to_owned()),
        Mark::Waiting => parts.push("waits for another breakpoint".to_owned()),
        Mark::NotBound(why) => parts.push(why.clone().unwrap_or_else(|| "the debugger does not have it".to_owned())),
    }
    (parts.join(", "), look)
}

pub(crate) struct SourcePage(pub Rc<RefCell<State>>);

impl Page for SourcePage {
    fn update(&mut self) {
        self.0.borrow_mut().follow();
    }

    fn blocks(&self) -> Vec<Block> {
        let state = self.0.borrow();
        let Some(shown) = &state.shown else {
            return vec![Block::Text(Words::new("Open a file to set breakpoints in it.", Look::Quiet))];
        };
        let name = Block::Line(vec![Words::new(shown.name(), Look::Strong)], None);
        let lines = match shown.lines() {
            Ok(lines) => lines,
            Err(why) => return vec![name, Block::Text(Words::new(why, Look::Bad))],
        };
        let mut marks: BTreeMap<usize, (bool, String, Look)> = BTreeMap::new();
        if let (Some(programs), Some(file)) = (&state.programs, shown.file()) {
            programs.debugger().breakpoints(|points| {
                for point in points.in_file(file) {
                    let (words, look) = about(point, &points.mark(point));
                    marks.insert(points.shown_line(point), (point.enabled, words, look));
                }
            });
        }
        let (stopped, on_disk) = (state.stopped_at(), shown.file().is_some());
        let digits = lines.len().to_string().len();
        let rows = lines.len();
        let row = move |at: usize| {
            let Some(line) = lines.get(at) else { return Row::default() };
            let here = stopped == Some(at);
            let arrow = if here { "\u{25B6}" } else { " " };
            let mut words = vec![
                Words::new(format!("{arrow} {:>digits$}  ", at + 1), if here { Look::Busy } else { Look::Code }),
                Words::new(line.clone(), Look::Code),
            ];
            let mark = marks.get(&at);
            if let Some((_, about, look)) = mark.filter(|(_, about, _)| !about.is_empty()) {
                words.push(Words::new(format!("    {about}"), *look));
            }
            Row { words, tick: on_disk.then_some(mark.is_some()), ..Row::default() }
        };
        let stands = stopped_reason(&state);
        let mut blocks = vec![name];
        if on_disk {
            blocks.push(Block::Buttons(vec![
                button(TOGGLE, "Breakpoint on this line (F9)"),
                disabled(button(RUN_TO, "Run to this line"), stands),
            ]));
        }
        blocks.push(Block::List(List {
            id: LINES.to_owned(),
            name: "Source. The box of a line is its breakpoint".to_owned(),
            rows,
            selected: (rows > 0).then(|| state.line.min(rows - 1)),
            shown: 0,
            field: None,
            row: Rc::new(row),
        }));
        blocks
    }

    fn act(&mut self, act: Act, _by: Actor) -> Result<(), String> {
        let mut state = self.0.borrow_mut();
        match act {
            Act::Pick(_, line) | Act::Move(_, line) => state.line = line,
            Act::Tick(_, line, _) => {
                state.line = line;
                state.toggle_breakpoint(line)?;
            }
            Act::Press(id) if id == TOGGLE => {
                let line = state.line;
                state.toggle_breakpoint(line)?;
            }
            Act::Press(id) if id == RUN_TO => state.run_to_line()?,
            _ => {}
        }
        Ok(())
    }
}

/// Why a button for a program that stands still does not work now.
pub(crate) fn stopped_reason(state: &State) -> Option<&'static str> {
    match state.session() {
        Ok(session) if session.read(|state| state.is_stopped()) => None,
        Ok(session) if !session.has_ended() => Some("The program is not standing still."),
        _ => Some("No program is being debugged."),
    }
}

