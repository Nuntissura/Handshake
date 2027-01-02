//! The words that the person added to the spelling check.

use std::collections::BTreeSet;
use std::sync::{Arc, PoisonError, RwLock};

use handshake_app_state_session::AuthenticatedContext;
use handshake_code_editor_spelling::OwnWords;
use serde::Deserialize;
use serde_json::json;
use unicode_normalization::UnicodeNormalization;

use crate::{read, Backend};

/// The words in memory, so that checking a text asks the backend nothing. Empty until [`load`](Self::load).
#[derive(Clone)]
pub struct Words {
    backend: Backend,
    loaded: Arc<RwLock<BTreeSet<String>>>,
}

#[derive(Deserialize)]
struct List {
    words: Vec<Word>,
}

#[derive(Deserialize)]
struct Word {
    word: String,
}

/// As the backend keeps it.
fn same(word: &str) -> String {
    word.trim().nfc().collect()
}

impl Words {
    pub fn new(address: impl Into<String>, account: Option<Arc<AuthenticatedContext>>) -> Self {
        Self { backend: Backend { address: address.into(), account }, loaded: Arc::default() }
    }

    fn change<T>(&self, change: impl FnOnce(&mut BTreeSet<String>) -> T) -> T {
        change(&mut self.loaded.write().unwrap_or_else(PoisonError::into_inner))
    }

    pub async fn load(&self) -> Result<(), String> {
        let body = self.backend.get("own-words").await.map_err(|error| error.to_string())?;
        let list: List = read(&body).map_err(|error| error.to_string())?;
        self.change(|words| *words = list.words.into_iter().map(|word| word.word).collect());
        Ok(())
    }

    /// All words, in the order of the alphabet.
    pub fn all(&self) -> Vec<String> {
        self.loaded.read().unwrap_or_else(PoisonError::into_inner).iter().cloned().collect()
    }

    pub async fn add(&self, word: &str) -> Result<(), String> {
        let word = same(word);
        let added = self.backend.post("own-words/add", json!({ "word": word })).await;
        added.map_err(|error| error.to_string())?;
        self.change(|words| words.insert(word));
        Ok(())
    }

    pub async fn remove(&self, word: &str) -> Result<(), String> {
        let word = same(word);
        let removed = self.backend.post("own-words/remove", json!({ "word": word })).await;
        removed.map_err(|error| error.to_string())?;
        self.change(|words| words.remove(&word));
        Ok(())
    }
}

impl OwnWords for Words {
    fn contains(&self, word: &str) -> bool {
        self.loaded.read().unwrap_or_else(PoisonError::into_inner).contains(&same(word))
    }
}
