//! The words that are right although no language has them.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use handshake_backend_editor_store::Words;
use handshake_code_assist::OwnWords;
use handshake_settings_catalogue::spelling;

/// Those of the account, and those in the settings. The thread of the check reads them.
#[derive(Clone, Default)]
pub struct Right(Arc<Mutex<Known>>);

#[derive(Default)]
struct Known {
    account: Option<Words>,
    settings: Option<spelling::Words>,
}

impl Right {
    fn known(&self) -> MutexGuard<'_, Known> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn account(&self) -> Option<Words> {
        self.known().account.clone()
    }

    pub fn set_account(&self, words: Option<Words>) {
        self.known().account = words;
    }

    pub fn set_settings(&self, words: spelling::Words) {
        self.known().settings = Some(words);
    }
}

impl OwnWords for Right {
    fn contains(&self, word: &str) -> bool {
        let known = self.known();
        known.settings.as_ref().is_some_and(|words| words.contains(word))
            || known.account.as_ref().is_some_and(|words| words.contains(word))
    }
}
