//! What was asked, what was found, and the small editor that shows it.

use std::cell::RefCell;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use handshake_code_documents::FileId;
use handshake_code_editor_language_server::{Calls, Family, LspClient, PlaceKind, RelatedItem};
use handshake_code_editor_selection::lines::word_around;
use handshake_code_language::{position, range, Languages, Served};
use handshake_text_view_session::{Peek, TextDocument};
use lsp_types::Location;

use crate::ask::Ask;
use crate::found::{Target, Texts};
use crate::outline::{follow, Entry, Outlines};
use crate::tree::{Opened, Tree, Way};

/// How long a question waits for a server that is still starting.
const PATIENCE: Duration = Duration::from_secs(20);
/// How many earlier lists can be looked at again.
const KEPT: usize = 10;
/// The height of the small editor.
const PEEK_ROWS: usize = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    Definition,
    Declaration,
    TypeDefinition,
    Implementation,
    References,
}

impl What {
    fn words(self) -> &'static str {
        match self {
            Self::Definition => "definition",
            Self::Declaration => "declaration",
            Self::TypeDefinition => "type definition",
            Self::Implementation => "implementation",
            Self::References => "reference",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    /// Goes there. Several places are shown in the small editor.
    Go,
    /// Shows it in the small editor between the lines.
    Peek,
    /// In the list of references.
    List,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Question {
    Places(What, How),
    Tree(Way),
}

struct Asked {
    question: Question,
    document: Arc<TextDocument>,
    revision: u64,
    at: usize,
    word: String,
}

enum Answer {
    Places(Vec<Target>),
    Tree(Arc<LspClient>, Vec<RelatedItem>),
}

pub(crate) enum Content {
    Places(Rc<Vec<Target>>),
    Tree(Tree, Arc<LspClient>),
}

/// One list, for the page of references.
pub(crate) struct Found {
    pub title: String,
    pub content: Content,
    pub selected: usize,
}

struct Peeking {
    document: Arc<TextDocument>,
    revision: u64,
    at: Range<usize>,
    targets: Rc<Vec<Target>>,
    now: usize,
    file: FileId,
    what: What,
}

#[derive(Default)]
pub(crate) struct State {
    /// A question that no server could be asked yet.
    waiting: Option<(Asked, Instant)>,
    asked: Option<Asked>,
    ask: Ask<Answer>,
    /// The newest first.
    pub found: Vec<Found>,
    pub shown: usize,
    branch: Ask<(u64, Result<Vec<RelatedItem>, String>)>,
    /// The list has to come into view.
    pub show_list: bool,
    peeking: Option<Peeking>,
    pub outlines: Outlines,
}

struct Own {
    languages: Languages,
    state: RefCell<State>,
}

/// Jumps and lists of places, one for the window. A clone is the same one. It stays on the window's thread.
#[derive(Clone)]
pub struct Places(Rc<Own>);

async fn answer(question: Question, served: Served, at: lsp_types::Position, texts: Texts) -> Answer {
    let Served { client, uri } = served;
    let places = match question {
        Question::Places(what, _) => match what {
            What::Definition => client.places(&uri, at, PlaceKind::Definition).await,
            What::Declaration => client.places(&uri, at, PlaceKind::Declaration).await,
            What::TypeDefinition => client.places(&uri, at, PlaceKind::TypeDefinition).await,
            What::Implementation => client.places(&uri, at, PlaceKind::Implementation).await,
            What::References => client.references(&uri, at).await,
        },
        Question::Tree(Way::Calls(_)) => {
            let roots = client.call_roots(&uri, at).await;
            return Answer::Tree(client, roots);
        }
        Question::Tree(Way::Types(_)) => {
            let roots = client.type_roots(&uri, at).await;
            return Answer::Tree(client, roots);
        }
    };
    targets(texts, places).await
}

async fn targets(texts: Texts, places: Vec<Location>) -> Answer {
    let read = tokio::task::spawn_blocking(move || texts.targets(places)).await;
    Answer::Places(read.unwrap_or_default())
}

impl Places {
    pub fn new(languages: Languages) -> Self {
        Self(Rc::new(Own { languages, state: RefCell::default() }))
    }

    pub fn languages(&self) -> &Languages {
        &self.0.languages
    }

    pub(crate) fn with<T>(&self, work: impl FnOnce(&mut State) -> T) -> T {
        work(&mut self.0.state.borrow_mut())
    }

    /// The file that the person works in, and the main cursor there.
    pub(crate) fn here(&self) -> Option<(Arc<TextDocument>, usize)> {
        let files = self.languages().files();
        let front = files.front()?;
        Some((files.text(front)?, files.cursors(front).first().copied().unwrap_or_default()))
    }

    /// Looks for what the name at byte `at` means.
    pub fn go(&self, what: What, how: How, document: &Arc<TextDocument>, at: usize) {
        self.question(Question::Places(what, how), document, at);
    }

    /// Who calls the function at byte `at`, as a tree.
    pub fn calls(&self, document: &Arc<TextDocument>, at: usize) {
        self.question(Question::Tree(Way::Calls(Calls::Incoming)), document, at);
    }

    /// What is made of the type at byte `at`, as a tree.
    pub fn types(&self, document: &Arc<TextDocument>, at: usize) {
        self.question(Question::Tree(Way::Types(Family::Below)), document, at);
    }

    fn question(&self, question: Question, document: &Arc<TextDocument>, at: usize) {
        let (text, revision) = document.text();
        let word = text.byte_slice_to_string(word_around(at, &text));
        let asked = Asked { question, document: Arc::clone(document), revision, at, word };
        self.with(|state| {
            state.ask.stop();
            state.asked = None;
            state.waiting = Some((asked, Instant::now() + PATIENCE));
        });
        self.frame();
    }

    /// Shows places that are known already, such as those that a use count counted.
    pub fn show(&self, what: What, document: &Arc<TextDocument>, at: usize, places: Vec<Location>) {
        let (text, revision) = document.text();
        let word = text.byte_slice_to_string(word_around(at, &text));
        let question = Question::Places(what, How::Peek);
        let asked = Asked { question, document: Arc::clone(document), revision, at, word };
        let texts = Texts::of(self.languages().files());
        self.with(|state| {
            (state.waiting, state.asked) = (None, Some(asked));
            state.ask.begin(self.languages(), targets(texts, places));
        });
    }

    /// Before each frame of a view or page: asks what waits, and takes what came.
    pub fn frame(&self) {
        self.begin();
        let came = self.with(|state| Some((state.ask.take()?, state.asked.take()?)));
        if let Some((answer, asked)) = came {
            self.take(answer, asked);
        }
        let failed = self.with(|state| {
            let (id, items) = state.branch.take()?;
            let shown = state.shown;
            let Some(Found { content: Content::Tree(tree, _), .. }) = state.found.get_mut(shown) else { return None };
            let failed = items.as_ref().err().cloned();
            tree.fill(id, items.unwrap_or_default());
            failed
        });
        if let Some(why) = failed {
            self.languages().tell(why);
        }
    }

    fn begin(&self) {
        let Some((asked, until)) = self.with(|state| state.waiting.take()) else { return };
        if asked.document.revision() != asked.revision {
            return;
        }
        let Some(served) = self.languages().place(&asked.document) else {
            if Instant::now() < until && asked.document.path().is_some() {
                return self.with(|state| state.waiting = Some((asked, until)));
            }
            let why = self.languages().why_not(&asked.document);
            return self.languages().tell(why.unwrap_or_else(|| "The help for this language does not answer.".to_owned()));
        };
        let at = position(&asked.document.text().0, asked.at);
        let work = answer(asked.question, served, at, Texts::of(self.languages().files()));
        self.with(|state| {
            state.ask.begin(self.languages(), work);
            state.asked = Some(asked);
        });
    }

    fn take(&self, answer: Answer, asked: Asked) {
        let about = if asked.word.is_empty() { "here".to_owned() } else { format!("for \"{}\"", asked.word) };
        match (answer, asked.question) {
            (Answer::Tree(_, roots), Question::Tree(way)) if roots.is_empty() => {
                let what = if matches!(way, Way::Calls(_)) { "calls" } else { "types" };
                self.languages().tell(format!("No {what} are known {about}."));
            }
            (Answer::Tree(client, roots), Question::Tree(way)) => {
                let title = format!("{} {}", way.words(), asked.word);
                self.keep(Found { title, content: Content::Tree(Tree::new(way, roots), client), selected: 0 });
                self.with(|state| state.show_list = true);
                // The first level is what the person asked for.
                self.open_branch(0);
            }
            (Answer::Places(targets), Question::Places(what, how)) => self.found(targets, what, how, &asked, &about),
            _ => {}
        }
    }

    fn found(&self, targets: Vec<Target>, what: What, how: How, asked: &Asked, about: &str) {
        if targets.is_empty() {
            return self.languages().tell(format!("No {} is known {about}.", what.words()));
        }
        let (text, _) = asked.document.text();
        let path = asked.document.path();
        let is_here = |target: &Target| {
            let own = range(&text, target.range);
            path.as_ref() == Some(&target.path) && own.start <= asked.at && asked.at <= own.end
        };
        // At the definition itself the person wants to know where it is used.
        if let ([only], What::Definition, How::Go) = (&targets[..], what, how) {
            if is_here(only) {
                return self.go(What::References, How::Go, &asked.document, asked.at);
            }
        }
        if let ([only], How::Go) = (&targets[..], how) {
            self.languages().files().open(&only.path, Some(only.line), Some(only.column));
            return;
        }
        let targets = Rc::new(targets);
        if targets.len() > 1 || how == How::List {
            let title = format!("{}s of {}", what.words(), asked.word);
            let title = title[..1].to_uppercase() + &title[1..];
            let content = Content::Places(Rc::clone(&targets));
            self.keep(Found { title, content, selected: 0 });
        }
        if how == How::List {
            return self.with(|state| state.show_list = true);
        }
        let now = targets.iter().position(is_here).filter(|_| what == What::References).unwrap_or_default();
        let file = self.languages().files().read_in(&targets[now].path);
        let (document, revision) = (Arc::clone(&asked.document), asked.revision);
        let peeking = Peeking { document, revision, at: asked.at..asked.at, targets, now, file, what };
        self.with(|state| state.peeking = Some(peeking));
    }

    fn keep(&self, found: Found) {
        self.with(|state| {
            state.found.retain(|other| other.title != found.title);
            state.found.insert(0, found);
            state.found.truncate(KEPT);
            state.shown = 0;
            // It may belong to a row of another list.
            state.branch.stop();
        });
    }

    // The list.

    /// Opens or closes a row of the tree that is shown.
    pub(crate) fn open_branch(&self, at: usize) {
        self.with(|state| {
            let shown = state.shown;
            let Some(Found { content: Content::Tree(tree, client), .. }) = state.found.get_mut(shown) else { return };
            match tree.nodes.get(at).map(|node| node.opened) {
                Some(Opened::Open | Opened::Empty | Opened::Reading) => tree.close(at),
                Some(Opened::Closed) => {
                    // One is read at a time; the one before is closed again.
                    tree.nodes.iter_mut().filter(|node| node.opened == Opened::Reading).for_each(|node| {
                        node.opened = Opened::Closed;
                    });
                    let node = &mut tree.nodes[at];
                    node.opened = Opened::Reading;
                    let (id, item, way, client) = (node.id, node.item.clone(), tree.way, Arc::clone(client));
                    state.branch.begin(self.languages(), async move {
                        (id, way.below(&client, &item).await.map_err(|error| error.to_string()))
                    });
                }
                None => {}
            }
        });
    }

    /// The other direction of the tree that is shown.
    pub(crate) fn turn(&self) {
        let turned = self.with(|state| {
            let Found { title, content: Content::Tree(tree, client), .. } = state.found.get(state.shown)? else {
                return None;
            };
            let way = tree.way.other();
            let roots = tree.nodes.iter().filter(|node| node.level == 0).map(|node| node.item.clone()).collect();
            let name = title.strip_prefix(tree.way.words()).unwrap_or_default();
            let content = Content::Tree(Tree::new(way, roots), Arc::clone(client));
            Some(Found { title: format!("{}{name}", way.words()), content, selected: 0 })
        });
        if let Some(found) = turned {
            self.keep(found);
            self.open_branch(0);
        }
    }

    /// Whether there is a list to walk through.
    pub fn has_results(&self) -> bool {
        self.with(|state| !state.found.is_empty())
    }

    /// Goes to the next place of the small editor, or else of the list; after the last one to the first.
    pub fn next(&self, back: bool) -> bool {
        let step = |now: usize, count: usize| if back { (now + count - 1) % count } else { (now + 1) % count };
        let files = self.languages().files();
        let to_open = self.with(|state| {
            if let Some(peeking) = &mut state.peeking {
                peeking.now = step(peeking.now, peeking.targets.len());
                peeking.file = files.read_in(&peeking.targets[peeking.now].path);
                return Some(None);
            }
            let found = state.found.get_mut(state.shown)?;
            let Content::Places(targets) = &found.content else { return None };
            found.selected = step(found.selected, targets.len());
            Some(Some(targets[found.selected].clone()))
        });
        match to_open {
            Some(Some(target)) => drop(files.open(&target.path, Some(target.line), Some(target.column))),
            Some(None) => {}
            None => return false,
        }
        true
    }

    // The small editor.

    /// The small editor in a view of `document`, when it is there.
    pub fn peek(&self, document: &Arc<TextDocument>) -> Option<Peek> {
        let files = self.languages().files();
        self.with(|state| {
            let peeking = state.peeking.as_mut().filter(|peeking| Arc::ptr_eq(&peeking.document, document))?;
            let at = &mut peeking.at;
            if !follow(document, &mut peeking.revision, |edit| *at = edit.moved(at)) {
                state.peeking = None;
                return None;
            }
            let target = &peeking.targets[peeking.now];
            // Not read yet: a later frame has it.
            let shown = files.text(peeking.file)?;
            let name = target.path.file_name().unwrap_or_default().to_string_lossy();
            let what = peeking.what.words();
            let title = format!("{name}:{}   {what} {} of {}", target.line, peeking.now + 1, peeking.targets.len());
            Some(Peek {
                line: document.text().0.byte_to_line(peeking.at.start).unwrap_or_default(),
                rows: PEEK_ROWS,
                title,
                at: range(&shown.text().0, target.range),
                document: shown,
            })
        })
    }

    pub fn close_peek(&self) -> bool {
        self.with(|state| state.peeking.take().is_some())
    }

    // The outline.

    pub(crate) fn outline(&self, document: &Arc<TextDocument>) -> Rc<Vec<Entry>> {
        self.with(|state| state.outlines.of(self.languages(), document))
    }

    /// Goes to a byte of an open file, such as the name of a symbol.
    pub(crate) fn open_symbol(&self, document: &TextDocument, at: usize) {
        let (text, _) = document.text();
        let line = text.byte_to_line(at).unwrap_or_default();
        let start = text.line_to_byte(line).unwrap_or_default();
        let column = text.byte_slice_to_string(start..at.max(start)).chars().count();
        if let Some(path) = document.path() {
            self.languages().files().open(&path, Some(line as u32 + 1), Some(column as u32 + 1));
        }
    }

    /// Everything that answers for an open file, each once.
    pub(crate) fn clients(&self) -> Vec<Arc<LspClient>> {
        let files = self.languages().files();
        let mut all: Vec<Arc<LspClient>> = Vec::new();
        for file in files.files() {
            let served = files.text(file.id).and_then(|text| self.languages().place(&text));
            if let Some(served) = served.filter(|served| !all.iter().any(|one| Arc::ptr_eq(one, &served.client))) {
                all.push(served.client);
            }
        }
        all
    }

    pub(crate) fn folders(&self) -> Vec<PathBuf> {
        self.languages().files().folders()
    }
}
