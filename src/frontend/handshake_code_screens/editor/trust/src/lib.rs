//! Which folders the person who is signed in trusts: one list for the language helpers, tasks, the terminal, and running
//! and debugging.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

pub use handshake_app_state_language_host::TrustedFolders;
use handshake_code_documents::OpenFiles;

/// Beside the other lists of the account; the window before this one has the same file.
const FILE: &str = "trusted-folders.json";

/// A clone is the same one; every part that starts programs for a folder has one.
#[derive(Clone)]
pub struct AccountTrust {
    files: OpenFiles,
    /// The folder of the account, and its list.
    list: Arc<Mutex<Option<(PathBuf, Arc<TrustedFolders>)>>>,
}

impl AccountTrust {
    /// Of the account that `files` belongs to.
    pub fn new(files: OpenFiles) -> Self {
        Self { files, list: Arc::default() }
    }

    /// The same list for every part, as long as the same account is signed in; `None` while nobody is. Only an answer of
    /// the person goes into it. `OpenFiles::on_change` tells when the account changed.
    pub fn now(&self) -> Option<Arc<TrustedFolders>> {
        let dir = self.files.account_dir();
        let mut list = self.list.lock().unwrap_or_else(PoisonError::into_inner);
        if list.as_ref().map(|(of, _)| of) != dir.as_ref() {
            *list = dir.map(|dir| {
                let trusted = Arc::new(TrustedFolders::open(dir.join(FILE)));
                (dir, trusted)
            });
        }
        list.as_ref().map(|(_, trusted)| trusted.clone())
    }
}
