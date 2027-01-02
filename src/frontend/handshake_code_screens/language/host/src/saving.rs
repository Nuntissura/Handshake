//! What is done to a text before it is saved, and after something was pasted or typed. It says nothing when a language has
//! nobody who does it: the person asked for a save, or only typed.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use handshake_app_state_language_host::Health;
use handshake_code_documents::{Actor, TextDocument};
use handshake_code_editor_language_server::{FormattingOptions, LspClient, LspRange, LspTextEdit};
use handshake_code_editor_panels_model::same_lsp_document_uri;
use handshake_text_view_session::TextBuffer;
use lsp_types::{
    CodeActionContext, CodeActionKind, CodeActionOrCommand, CodeActionTriggerKind, DocumentChangeOperation,
    DocumentChanges, OneOf, TextEdit, WorkspaceEdit,
};

use crate::languages::{Home, Languages, Served};
use crate::places::position;
use crate::state::{put_edits, State};
use crate::tabs::Tabs;

/// A save waits no longer than this for the programs of a language.
const PATIENCE: Duration = Duration::from_millis(1500);

enum Step {
    /// The code actions of this kind, such as `source.organizeImports`.
    Actions(String),
    Format,
}

struct Saving {
    number: u64,
    document: Arc<TextDocument>,
    steps: VecDeque<Step>,
    /// The first step is at work.
    is_asked: bool,
    until: Instant,
    by: Actor,
    then: Box<dyn FnOnce()>,
}

#[derive(Clone)]
enum What {
    Pasted(Range<usize>),
    Typed(usize, char),
}

struct Added {
    document: Arc<TextDocument>,
    revision: u64,
    what: What,
    by: Actor,
}

struct Answer {
    /// The save that waits for it.
    saving: Option<u64>,
    document: Arc<TextDocument>,
    by: Actor,
    text: TextBuffer,
    revision: u64,
    edits: Vec<LspTextEdit>,
}

pub(crate) struct Background {
    savings: Vec<Saving>,
    added: Vec<Added>,
    next: u64,
    sender: mpsc::Sender<Answer>,
    answers: mpsc::Receiver<Answer>,
}

impl Default for Background {
    fn default() -> Self {
        let (sender, answers) = mpsc::channel();
        Self { savings: Vec::new(), added: Vec::new(), next: 0, sender, answers }
    }
}

/// What can be asked about a text now.
enum Ready {
    Now(Served),
    Later,
    Never,
}

fn ready(state: &State, tabs: &Tabs, document: &Arc<TextDocument>) -> Ready {
    let (Some(tab), Some(host)) = (tabs.of_document(document), state.host()) else { return Ready::Never };
    if matches!(host.health(tab.language()), Health::Nothing(_) | Health::NotTrusted { .. } | Health::Down { .. }) {
        return Ready::Never;
    }
    state.place(tab).filter(|served| !served.client.is_initializing()).map_or(Ready::Later, Ready::Now)
}

/// The edits of this one file. `None` when other files would change too: that is never done without asking.
fn own_edits(edit: WorkspaceEdit, uri: &str) -> Option<Vec<TextEdit>> {
    let is_own = |other: &lsp_types::Url| same_lsp_document_uri(other.as_str(), uri);
    let mut all = Vec::new();
    let documents = match edit.document_changes {
        Some(DocumentChanges::Edits(edits)) => edits,
        Some(DocumentChanges::Operations(operations)) => {
            let edit = |operation| match operation {
                DocumentChangeOperation::Edit(edit) => Some(edit),
                DocumentChangeOperation::Op(_) => None,
            };
            operations.into_iter().map(edit).collect::<Option<_>>()?
        }
        None => {
            for (other, edits) in edit.changes.unwrap_or_default() {
                if !is_own(&other) {
                    return None;
                }
                all.extend(edits);
            }
            return Some(all);
        }
    };
    for document in documents {
        if !is_own(&document.text_document.uri) {
            return None;
        }
        all.extend(document.edits.into_iter().map(|edit| match edit {
            OneOf::Left(edit) => edit,
            OneOf::Right(edit) => edit.text_edit,
        }));
    }
    Some(all)
}

/// The edits of the actions of this kind. An action that only runs a command, or that would change other files, is left
/// to the person.
async fn actions(client: &LspClient, uri: &str, text: &TextBuffer, kind: String) -> Vec<LspTextEdit> {
    let whole = lsp_types::Range::new(position(text, 0), position(text, text.len_bytes()));
    let is_wanted = |own: &CodeActionKind| {
        own.as_str().strip_prefix(kind.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    };
    let context = CodeActionContext {
        diagnostics: Vec::new(),
        only: Some(vec![CodeActionKind::from(kind.clone())]),
        trigger_kind: Some(CodeActionTriggerKind::AUTOMATIC),
    };
    for action in client.code_action(uri, whole, context).await {
        let CodeActionOrCommand::CodeAction(action) = action else { continue };
        if !action.kind.as_ref().is_some_and(is_wanted) {
            continue;
        }
        let Ok(action) = client.resolve_action(action).await else { continue };
        // The edits of a second one would not fit any more after the first.
        if let Some(edits) = action.edit.and_then(|edit| own_edits(edit, uri)).filter(|edits| !edits.is_empty()) {
            return edits.into_iter().map(LspTextEdit::from_lsp).collect();
        }
    }
    Vec::new()
}

fn options(document: &TextDocument) -> FormattingOptions {
    let indent = document.indent();
    FormattingOptions { tab_size: indent.width as u32, insert_spaces: indent.spaces }
}

impl Background {
    /// Gives the saves that may go on now. Call those without holding the state.
    pub fn update(&mut self, home: &Home, tabs: &Tabs, state: &State) -> Vec<Box<dyn FnOnce()>> {
        self.take_answers(home);
        self.ask_about_added(home, tabs, state);
        let (mut done, now) = (Vec::new(), Instant::now());
        for mut saving in std::mem::take(&mut self.savings) {
            let place = ready(state, tabs, &saving.document);
            if saving.steps.is_empty() || now >= saving.until || matches!(place, Ready::Never) {
                done.push(saving.then);
                continue;
            }
            if let (Ready::Now(Served { client, uri }), false) = (place, saving.is_asked) {
                saving.is_asked = true;
                let kind = match saving.steps.front() {
                    Some(Step::Actions(kind)) => Some(kind.clone()),
                    _ => None,
                };
                let (text, revision) = saving.document.text();
                let (document, by, options) = (Arc::clone(&saving.document), saving.by, options(&saving.document));
                let (sender, wake, saving) = (self.sender.clone(), Arc::clone(&home.wake), Some(saving.number));
                home.runtime.spawn(async move {
                    let edits = match kind {
                        Some(kind) => actions(&client, &uri, &text, kind).await,
                        None if !client.supports_document_formatting() => Vec::new(),
                        None => client.format_text(&uri, &text.to_string(), None, options).await.unwrap_or_default(),
                    };
                    // Nobody listens any more when the app ends.
                    let _ = sender.send(Answer { saving, document, by, text, revision, edits });
                    wake();
                });
            }
            self.savings.push(saving);
        }
        done
    }

    fn take_answers(&mut self, home: &Home) {
        while let Ok(Answer { saving, document, by, text, revision, edits }) = self.answers.try_recv() {
            let waits = saving.map(|number| self.savings.iter_mut().find(|saving| saving.number == number));
            let is_over = match waits {
                // It was saved already, because this took too long.
                Some(None) => continue,
                Some(Some(saving)) => {
                    saving.steps.pop_front();
                    saving.is_asked = false;
                    !put_edits(&document, by, "Format", &text, revision, edits)
                }
                None => {
                    // When somebody typed on, it stays as it is.
                    put_edits(&document, by, "Format", &text, revision, edits);
                    continue;
                }
            };
            if let Some(saving) = self.savings.iter_mut().find(|own| Some(own.number) == saving).filter(|_| is_over) {
                // Somebody types: the text is saved as it is.
                saving.steps.clear();
            }
            // The servers get the new text before the next step.
            (home.wake)();
        }
    }

    fn ask_about_added(&mut self, home: &Home, tabs: &Tabs, state: &State) {
        for added in std::mem::take(&mut self.added) {
            let (text, revision) = added.document.text();
            if revision != added.revision {
                continue;
            }
            let Served { client, uri } = match ready(state, tabs, &added.document) {
                Ready::Now(served) => served,
                Ready::Later => {
                    self.added.push(added);
                    continue;
                }
                Ready::Never => continue,
            };
            let can = match &added.what {
                What::Pasted(_) => client.supports_document_range_formatting(),
                What::Typed(_, typed) => client.formats_after(*typed),
            };
            if !can {
                continue;
            }
            let (sender, wake) = (self.sender.clone(), Arc::clone(&home.wake));
            let Added { document, what, by, .. } = added;
            let options = options(&document);
            home.runtime.spawn(async move {
                let content = text.to_string();
                let edits = match what {
                    What::Pasted(range) => {
                        let range = lsp_types::Range::new(position(&text, range.start), position(&text, range.end));
                        client.format_text(&uri, &content, Some(LspRange::from_lsp(range)), options).await
                    }
                    What::Typed(at, typed) => {
                        client.format_typed(&uri, &content, position(&text, at), typed, options).await
                    }
                };
                let edits = edits.unwrap_or_default();
                let _ = sender.send(Answer { saving: None, document, by, text, revision, edits });
                wake();
            });
        }
    }

    /// Nobody is signed in any more, so nothing formats.
    pub fn give_up(&mut self) -> Vec<Box<dyn FnOnce()>> {
        self.added.clear();
        std::mem::take(&mut self.savings).into_iter().map(|saving| saving.then).collect()
    }
}

impl Languages {
    /// Carries out the code actions of these kinds and then formats the text if `format`. After that it calls `then` on
    /// this thread, in any case once: also when nobody does these things for the language, and when it takes too long.
    pub fn before_save(
        &self,
        document: &Arc<TextDocument>,
        format: bool,
        actions: Vec<String>,
        by: Actor,
        then: Box<dyn FnOnce()>,
    ) {
        let steps = actions.into_iter().map(Step::Actions).chain(format.then_some(Step::Format)).collect();
        self.in_background(|background| {
            background.next += 1;
            background.savings.push(Saving {
                number: background.next,
                document: Arc::clone(document),
                steps,
                is_asked: false,
                until: Instant::now() + PATIENCE,
                by,
                then,
            });
        });
        let wake = self.wake();
        self.runtime().spawn(async move {
            tokio::time::sleep(PATIENCE).await;
            wake();
        });
    }

    /// Formats what was pasted, if something does that for the language.
    pub fn format_pasted(&self, document: &Arc<TextDocument>, range: Range<usize>, by: Actor) {
        self.added(document, What::Pasted(range), by);
    }

    /// Formats around the character `typed`, which stands right before the byte `at`, if the language wants that after it.
    pub fn format_typed(&self, document: &Arc<TextDocument>, at: usize, typed: char, by: Actor) {
        self.added(document, What::Typed(at, typed), by);
    }

    fn added(&self, document: &Arc<TextDocument>, what: What, by: Actor) {
        let added = Added { document: Arc::clone(document), revision: document.revision(), what, by };
        self.in_background(|background| background.added.push(added));
    }
}
