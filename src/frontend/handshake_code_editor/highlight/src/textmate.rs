//! Colours by the grammars of Visual Studio Code, for languages without a good tree-sitter grammar.
//!
//! One thread for the whole process colours line by line and keeps what every line starts with, so after an edit it
//! reads only the lines that can have changed. Nothing here runs on the thread that draws: until a result is there,
//! the spans of the word scan, or the last result moved along with the edit, are shown.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

use ferriki_textmate::{parse_raw_grammar, Grammar, StateStack, SyncRegistry, Token};

use crate::{HighlightScope, HighlightSpan};

/// A longer text keeps the colours of the word scan.
const LARGEST: usize = 8 * 1024 * 1024;
/// A longer line stays plain, as in Visual Studio Code.
const LONGEST_LINE: usize = 20_000;
/// After this long a line gets no further colours.
const LINE_LIMIT: Duration = Duration::from_millis(100);
/// With more such lines the grammar does not suit the text, and the word scan stays.
const MOST_SLOW_LINES: usize = 20;
/// After this long the next document has its turn.
const TURN: Duration = Duration::from_millis(50);

macro_rules! files {
    ($($file:literal)*) => {
        /// The grammars. Those from `sassdoc` on are there because others contain
        /// them.
        const FILES: &[&str] = &[
            $(include_str!(concat!("../textmate/", $file, ".tmLanguage.json")),)*
        ];
    };
}

files! {
    "scss"
    "less"
    "perl"
    "perl6"
    "groovy"
    "dotenv"
    "ignore"
    "git-commit"
    "git-rebase"
    "log"
    "asp-vb-net"
    "cshtml"
    "Handlebars"
    "pug"
    "coffeescript"
    "LaTeX"
    "TeX"
    "Bibtex"
    "shaderlab"
    "sassdoc"
    "hlsl"
    "html"
    "html-derivative"
    "css"
    "JavaScript"
    "csharp"
    "diff"
}

struct Line {
    text: Box<str>,
    /// What the line starts in. `None` while the line was not read yet.
    start: Option<Arc<StateStack>>,
    /// What the next line starts in.
    end: Arc<StateStack>,
    /// Places count from the start of the line.
    spans: Box<[HighlightSpan]>,
    slow: bool,
}

/// The colours of one document.
pub(crate) struct TextMate {
    document: Arc<Document>,
}

struct Document {
    scope: &'static str,
    /// The text to colour next, with its revision.
    wanted: Mutex<Option<(u64, Arc<str>)>>,
    done: Mutex<Option<(u64, Vec<HighlightSpan>)>>,
    /// The thread has given up on this document.
    failed: AtomicBool,
    /// Only the thread uses these.
    lines: Mutex<Vec<Line>>,
}

/// What [`TextMate::take`] found.
pub(crate) enum Answer {
    Waiting,
    Ready(Vec<HighlightSpan>),
    /// Nothing will come: what is shown stays.
    None,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

impl TextMate {
    pub fn new(scope: &'static str) -> Self {
        Self {
            document: Arc::new(Document {
                scope,
                wanted: Mutex::default(),
                done: Mutex::default(),
                failed: AtomicBool::new(false),
                lines: Mutex::default(),
            }),
        }
    }

    /// Asks for the colours of `text`. An older question that has no answer yet is dropped.
    pub fn ask(&self, revision: u64, text: Arc<str>) {
        if self.document.failed.load(Ordering::Acquire) {
            return;
        }
        *lock(&self.document.done) = None;
        let sent = text.len() <= LARGEST && {
            *lock(&self.document.wanted) = Some((revision, text));
            let turn = Arc::downgrade(&self.document);
            thread().is_some_and(|thread| thread.send(turn).is_ok())
        };
        if !sent {
            self.document.failed.store(true, Ordering::Release);
        }
    }

    pub fn take(&self, revision: u64) -> Answer {
        let mut done = lock(&self.document.done);
        match done.take_if(|(held, _)| *held == revision) {
            Some((_, spans)) => Answer::Ready(spans),
            None if self.document.failed.load(Ordering::Acquire) => Answer::None,
            None => Answer::Waiting,
        }
    }
}

/// How one turn of a document ended.
enum Turn {
    Done(Vec<HighlightSpan>),
    /// Another turn goes on where this one stopped.
    Unfinished,
    Replaced,
    Failed,
}

fn thread() -> Option<&'static mpsc::Sender<Weak<Document>>> {
    static THREAD: OnceLock<Option<mpsc::Sender<Weak<Document>>>> = OnceLock::new();
    let start = || {
        let (sender, turns) = mpsc::channel::<Weak<Document>>();
        let again = sender.clone();
        let work = move || {
            let mut registry = None;
            for turn in turns {
                // A closed document is gone.
                let Some(document) = turn.upgrade() else {
                    continue;
                };
                let Some((revision, text)) = lock(&document.wanted).take() else {
                    continue;
                };
                let result =
                    catch_unwind(AssertUnwindSafe(|| colour(&mut registry, &document, &text)));
                match result.unwrap_or(Turn::Failed) {
                    Turn::Done(spans) => *lock(&document.done) = Some((revision, spans)),
                    Turn::Replaced => {}
                    Turn::Unfinished => {
                        lock(&document.wanted).get_or_insert((revision, text));
                        // This thread owns the other end, so it is there.
                        let _ = again.send(turn);
                    }
                    Turn::Failed => {
                        tracing::warn!(scope = document.scope, "the grammar failed on a document");
                        document.failed.store(true, Ordering::Release);
                        // The registry stays: what other documents hold belongs to it.
                        lock(&document.lines).clear();
                    }
                }
            }
        };
        let thread = std::thread::Builder::new().name("code-line-colours".to_owned());
        thread.spawn(work).ok().map(|_| sender)
    };
    THREAD.get_or_init(start).as_ref()
}

fn all_grammars() -> Option<SyncRegistry> {
    let mut registry = SyncRegistry::new(None, None).ok()?;
    for source in FILES {
        // In a set, Oniguruma reads `\p` without a brace as the letter; this engine refuses it. Log files have it.
        let source = source.replace(r"\\p]", "p]");
        // The name says that it is JSON.
        let grammar = parse_raw_grammar(&source, Some("grammar.json")).ok()?;
        registry.add_grammar(grammar, Vec::new());
    }
    Some(registry)
}

fn colour(registry: &mut Option<SyncRegistry>, document: &Document, text: &str) -> Turn {
    if registry.is_none() {
        *registry = all_grammars();
    }
    let grammar = registry
        .as_mut()
        .and_then(|held| {
            held.grammar_for_scope_name(document.scope, Default::default())
                .ok()
        })
        .flatten();
    let Some(grammar) = grammar else {
        return Turn::Failed;
    };
    let mut lines = lock(&document.lines);
    fit(&mut lines, text);
    let mut began = None;
    let mut state = StateStack::null();
    let mut slow = 0;
    for line in lines.iter_mut() {
        if !line
            .start
            .as_ref()
            .is_some_and(|start| start.equals(&state))
        {
            if lock(&document.wanted).is_some() {
                return Turn::Replaced;
            }
            // At least one line a turn, however long it takes to get there.
            if began.get_or_insert_with(Instant::now).elapsed() > TURN {
                return Turn::Unfinished;
            }
            if !read(&grammar, line, &state) {
                return Turn::Failed;
            }
        }
        slow += usize::from(line.slow);
        if slow > MOST_SLOW_LINES {
            return Turn::Failed;
        }
        state = Arc::clone(&line.end);
    }

    let mut spans = Vec::new();
    let mut at = 0;
    for line in lines.iter() {
        spans.extend(line.spans.iter().map(|span| HighlightSpan {
            byte_range: at + span.byte_range.start..at + span.byte_range.end,
            scope: span.scope,
        }));
        at += line.text.len();
    }
    Turn::Done(spans)
}

/// Makes `lines` those of `text`, and keeps the ones before and behind the change.
fn fit(lines: &mut Vec<Line>, text: &str) {
    let now: Vec<&str> = text.split_inclusive('\n').collect();
    let same = |(line, text): &(&Line, &&str)| *line.text == ***text;
    let before = lines.iter().zip(&now).take_while(same).count();
    let (old_rest, new_rest) = (&lines[before..], &now[before..]);
    let behind = old_rest.iter().rev().zip(new_rest.iter().rev());
    let behind = behind.take_while(same).count();
    let changed = now[before..now.len() - behind].iter().map(|text| Line {
        text: Box::from(*text),
        start: None,
        end: StateStack::null(),
        spans: Box::default(),
        slow: false,
    });
    let old = before..lines.len() - behind;
    lines.splice(old, changed);
}

/// Colours `line`, which starts in `state`. `false` when the grammar cannot be used.
fn read(grammar: &Grammar, line: &mut Line, state: &Arc<StateStack>) -> bool {
    line.start = Some(Arc::clone(state));
    line.end = Arc::clone(state);
    line.spans = Box::default();
    let text = line.text.trim_end_matches(['\n', '\r']);
    if text.len() > LONGEST_LINE {
        return true;
    }
    let limit = LINE_LIMIT.as_millis() as u64;
    // The first time a line can be slow because its patterns are prepared.
    for _ in 0..2 {
        let Ok(result) = grammar.tokenize_line(text, Some(Arc::clone(state)), limit) else {
            return false;
        };
        line.slow = result.stopped_early;
        line.spans = spans(text, &result.tokens).into();
        // The state within a line that was not read to its end says nothing about the next line.
        if !line.slow {
            line.end = result.rule_stack;
            break;
        }
    }
    true
}

/// The tokens count in UTF-16 units.
fn spans(text: &str, tokens: &[Token]) -> Vec<HighlightSpan> {
    let mut spans: Vec<HighlightSpan> = Vec::new();
    let mut characters = text.char_indices();
    let (mut units, mut at) = (0, 0);
    let mut byte_of = |unit: usize| {
        while units < unit {
            let Some((start, character)) = characters.next() else {
                break;
            };
            units += character.len_utf16();
            at = start + character.len_utf8();
        }
        at
    };
    for token in tokens {
        let byte_range = byte_of(token.start_index)..byte_of(token.end_index);
        let Some(scope) = scope_of(&token.scopes).filter(|_| !byte_range.is_empty()) else {
            continue;
        };
        match spans.last_mut() {
            Some(last) if last.scope == scope && last.byte_range.end == byte_range.start => {
                last.byte_range.end = byte_range.end;
            }
            _ => spans.push(HighlightSpan { byte_range, scope }),
        }
    }
    spans
}

/// The innermost scope that says something counts.
fn scope_of(scopes: &[String]) -> Option<HighlightScope> {
    use HighlightScope::*;
    // A longer name stands before the shorter one that it starts with.
    const NAMES: &[(&str, Option<HighlightScope>)] = &[
        ("log.error", Some(Keyword)),
        ("log.warning", Some(Number)),
        ("log.info", Some(Function)),
        ("log.debug", Some(Type)),
        ("comment", Some(Comment)),
        // Code inside a string, or a language inside another one.
        ("meta.embedded", None),
        ("meta.interpolation", None),
        ("meta.template.expression", None),
        ("source", None),
        ("string", Some(String)),
        ("constant.character", Some(String)),
        ("constant.numeric", Some(Number)),
        ("constant.other.color", Some(Number)),
        ("constant.regexp", Some(String)),
        ("constant", Some(Keyword)),
        ("keyword.operator", Some(Operator)),
        ("keyword.other.unit", Some(Number)),
        ("keyword", Some(Keyword)),
        ("storage", Some(Keyword)),
        ("entity.name.function", Some(Function)),
        ("entity.name.tag", Some(Keyword)),
        ("entity.name.section", Some(Keyword)),
        ("entity", Some(Type)),
        ("support.function", Some(Function)),
        ("support.constant", Some(Keyword)),
        ("support.variable", Some(Other)),
        ("support", Some(Type)),
        ("variable", Some(Other)),
        ("markup.heading", Some(Keyword)),
        ("markup.inserted", Some(String)),
        ("markup.deleted", Some(Keyword)),
        ("markup.changed", Some(Type)),
        ("markup.inline.raw", Some(String)),
        ("markup.underline.link", Some(Function)),
    ];
    for scope in scopes.iter().rev() {
        let fits = |name: &str| {
            scope
                .strip_prefix(name)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        };
        if let Some((_, found)) = NAMES.iter().find(|(name, _)| fits(name)) {
            return *found;
        }
    }
    None
}

/// The spans of `old` for `new`, until the new ones are there: behind the change they move along, and a span that
/// was typed in grows.
pub(crate) fn moved(spans: &mut Vec<HighlightSpan>, old: &str, new: &str) {
    let same = |(a, b): &(&u8, &u8)| a == b;
    let before = old.as_bytes().iter().zip(new.as_bytes());
    let before = before.take_while(same).count();
    let (old_rest, new_rest) = (&old.as_bytes()[before..], &new.as_bytes()[before..]);
    let behind = old_rest.iter().rev().zip(new_rest.iter().rev());
    let behind = behind.take_while(same).count();
    let (old_end, new_end) = (old.len() - behind, new.len() - behind);
    for HighlightSpan { byte_range, .. } in spans.iter_mut() {
        if byte_range.start >= old_end {
            byte_range.start = byte_range.start - old_end + new_end;
        } else if byte_range.start > before {
            byte_range.start = new_end;
        }
        if byte_range.end >= old_end {
            byte_range.end = byte_range.end - old_end + new_end;
        } else if byte_range.end > before {
            byte_range.end = before;
        }
    }
    let on_characters = |span: &HighlightSpan| {
        let range = &span.byte_range;
        !range.is_empty() && new.is_char_boundary(range.start) && new.is_char_boundary(range.end)
    };
    spans.retain(on_characters);
}
