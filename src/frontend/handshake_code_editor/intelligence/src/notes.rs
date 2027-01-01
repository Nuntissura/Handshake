//! The notes that link to the symbol at the caret.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::symbols::{
    preferred_symbol_for_identifier_in_file, symbol_file_path, CodeSymbolNavProjection,
    SYMBOL_LOOKUP_LIMIT,
};
use crate::{CodeNavigation, NoteSearch};

const SYMBOL_LOOKUP_TIMEOUT: Duration = Duration::from_millis(1500);

/// Why there is no symbol to search notes for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LookupFailure {
    Backend(String),
    NotFound(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum NoteRefsState<Note, Error> {
    /// No symbol yet.
    #[default]
    Idle,
    Loading,
    /// May be empty: no note links to the symbol.
    Loaded(Vec<Note>),
    Failed(Error),
}

impl<Note, Error> NoteRefsState<Note, Error> {
    pub fn count(&self) -> usize {
        match self {
            Self::Loaded(notes) => notes.len(),
            _ => 0,
        }
    }
}

/// Where the caret is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub workspace_id: String,
    pub file_path: String,
    pub cursor: usize,
}

/// One search. Only the newest one may change what is shown.
#[derive(Clone, Debug)]
pub struct NoteRequest {
    place: Place,
    word: String,
    generation: u64,
}

struct Answer<Note, Error> {
    generation: u64,
    symbol_key: Option<String>,
    state: NoteRefsState<Note, Error>,
}

/// The side of the running search.
pub struct Answers<Note, Error>(Arc<Mutex<Vec<Answer<Note, Error>>>>);

impl<Note, Error> Answers<Note, Error> {
    fn lock(&self) -> MutexGuard<'_, Vec<Answer<Note, Error>>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }
}

/// What the panel with note references shows, and for which symbol.
pub struct NoteReferences<Note, Error> {
    state: NoteRefsState<Note, Error>,
    symbol: Option<String>,
    place: Option<Place>,
    generation: u64,
    answers: Answers<Note, Error>,
}

impl<Note, Error> Default for NoteReferences<Note, Error> {
    fn default() -> Self {
        Self {
            state: NoteRefsState::Idle,
            symbol: None,
            place: None,
            generation: 0,
            answers: Answers(Arc::default()),
        }
    }
}

impl<Note, Error> NoteReferences<Note, Error> {
    pub fn state(&self) -> &NoteRefsState<Note, Error> {
        &self.state
    }

    pub fn symbol(&self) -> Option<&str> {
        self.symbol.as_deref()
    }

    /// Shows nothing and drops every running search.
    pub fn reset(&mut self) {
        self.place = None;
        self.forget();
    }

    fn forget(&mut self) {
        self.generation += 1;
        self.answers.lock().clear();
        self.state = NoteRefsState::Idle;
        self.symbol = None;
    }

    /// Whether the caret came to another place. Then what was shown no longer belongs to it.
    pub fn moved_to(&mut self, place: Place) -> bool {
        if self.place.as_ref() == Some(&place) {
            return false;
        }
        self.place = Some(place);
        self.forget();
        true
    }

    /// Starts a search for the word at the caret.
    pub fn begin(&mut self, word: String) -> Option<(NoteRequest, Answers<Note, Error>)> {
        let place = self.place.clone()?;
        self.generation += 1;
        self.state = NoteRefsState::Loading;
        self.symbol = Some(word.clone());
        let request = NoteRequest {
            place,
            word,
            generation: self.generation,
        };
        Some((request, Answers(Arc::clone(&self.answers.0))))
    }

    /// Takes over the answer to the newest search, if it arrived.
    pub fn take_answer(&mut self) {
        let arrived = std::mem::take(&mut *self.answers.lock());
        let newest = arrived
            .into_iter()
            .rev()
            .find(|answer| answer.generation == self.generation);
        if let Some(answer) = newest {
            self.state = answer.state;
            if answer.symbol_key.is_some() {
                self.symbol = answer.symbol_key;
            }
        }
    }
}

/// Finds the symbol that the word means in its file, then the notes that link to exactly that symbol.
pub async fn resolve<Search: NoteSearch>(
    index: &impl CodeNavigation,
    notes: &Search,
    request: NoteRequest,
    answers: Answers<Search::Note, Search::Error>,
) {
    let (symbol_key, state) = match find_symbol(index, &request).await {
        Ok(symbol) => {
            let found = notes.notes_for(&symbol, &request.place.workspace_id).await;
            let state = found.map_or_else(NoteRefsState::Failed, NoteRefsState::Loaded);
            (Some(symbol.symbol_key), state)
        }
        Err(failure) => (None, NoteRefsState::Failed(failure.into())),
    };
    answers.lock().push(Answer {
        generation: request.generation,
        symbol_key,
        state,
    });
}

async fn find_symbol(
    index: &impl CodeNavigation,
    request: &NoteRequest,
) -> Result<CodeSymbolNavProjection, LookupFailure> {
    let word = &request.word;
    let Place {
        workspace_id,
        file_path,
        ..
    } = &request.place;
    let lookup = index.lookup_symbols(workspace_id, word, SYMBOL_LOOKUP_LIMIT);
    let symbols = tokio::time::timeout(SYMBOL_LOOKUP_TIMEOUT, lookup)
        .await
        .map_err(|_| LookupFailure::Backend("symbol lookup timed out".to_owned()))?
        .map_err(|error| LookupFailure::Backend(error.to_string()))?;
    let candidates = symbols
        .iter()
        .map(|symbol| format!("{} [{}]", symbol.display_name, symbol.symbol_key))
        .collect::<Vec<_>>()
        .join(", ");
    preferred_symbol_for_identifier_in_file(symbols, word, file_path)
        .filter(|symbol| !symbol.symbol_entity_id.trim().is_empty())
        .filter(|symbol| is_in_file(symbol, file_path))
        .ok_or_else(|| {
            LookupFailure::NotFound(format!(
                "no exact symbol projection for '{word}' in '{file_path}'; candidates=[{candidates}]"
            ))
        })
}

/// The key of a symbol holds a path inside the repository, the editor a full one.
fn is_in_file(symbol: &CodeSymbolNavProjection, file_path: &str) -> bool {
    let normal = |path: &str| {
        let path = path.replace('\\', "/");
        if cfg!(windows) {
            path.to_ascii_lowercase()
        } else {
            path
        }
    };
    let current = normal(file_path);
    symbol_file_path(&symbol.symbol_key).is_some_and(|path| {
        let path = normal(&path);
        current == path || current.ends_with(&format!("/{path}"))
    })
}
