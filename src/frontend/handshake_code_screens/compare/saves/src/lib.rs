//! Every save of an open file goes to the history of the account that is signed in. Without one nothing is kept.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use handshake_app_state_session::AuthenticatedContext;
use handshake_backend_editor_store::VersionStore;
use handshake_code_documents::{OpenFiles, SaveWatch};
pub use handshake_code_editor_file_history::{FileKey, History, Left, Rules, State, Version, Why};

struct Kept {
    account: Arc<AuthenticatedContext>,
    history: Arc<History>,
}

#[derive(Default)]
struct Now {
    kept: Option<Kept>,
    /// `None`: the person keeps no versions.
    rules: Option<Rules>,
    /// Why there is no history although somebody is signed in.
    problem: Option<String>,
}

struct Shared {
    files: OpenFiles,
    runtime: tokio::runtime::Handle,
    computer: String,
    wake: Arc<dyn Fn() + Send + Sync>,
    now: Mutex<Now>,
}

/// The history of the saved files of the window. A clone is the same one.
#[derive(Clone)]
pub struct Saves(Arc<Shared>);

impl Saves {
    /// From now on it hears of every save of `files`. `computer` is the name of this computer, as its backend has it.
    /// `wake` is called from any thread when the versions of a file became different.
    pub fn new(
        files: &OpenFiles,
        computer: impl Into<String>,
        runtime: tokio::runtime::Handle,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let (files, computer, wake) = (files.clone(), computer.into(), Arc::new(wake));
        let shared = Arc::new(Shared { files, runtime, computer, wake, now: Mutex::default() });
        shared.files.set_watch(Some(Arc::clone(&shared) as Arc<dyn SaveWatch>));
        Self(shared)
    }

    /// Who is signed in. What still waits for an account that left is lost: call [`Self::finish`] before.
    pub fn set_account(&self, address: &str, account: Option<&Arc<AuthenticatedContext>>) {
        let mut now = self.0.lock();
        let is_same = match (&now.kept, account) {
            (Some(kept), Some(account)) => Arc::ptr_eq(&kept.account, account),
            (None, None) => true,
            // A history that could not be made is not tried at every call.
            (None, Some(_)) => now.problem.is_some(),
            (Some(_), None) => false,
        };
        if is_same {
            return;
        }
        (now.kept, now.problem) = (None, None);
        let Some(account) = account.cloned() else { return };
        let store = VersionStore::new(address, Some(Arc::clone(&account)), &*self.0.computer, self.0.runtime.clone());
        let wake = Arc::clone(&self.0.wake);
        match History::new(Arc::new(store), now.rules.clone().unwrap_or_default(), move || wake()) {
            Ok(history) => now.kept = Some(Kept { account, history: Arc::new(history) }),
            Err(why) => now.problem = Some(format!("The file history could not start: {why}")),
        }
    }

    /// What is kept, and for how long. `None`: nothing more, but what is there can still be seen. Until this is called
    /// nothing is kept.
    pub fn set_rules(&self, rules: Option<Rules>) {
        let mut now = self.0.lock();
        if let (Some(kept), Some(rules)) = (&now.kept, &rules) {
            kept.history.set_rules(rules.clone());
        }
        now.rules = rules;
    }

    /// Before the account leaves or the window closes: waits at most this long, and says what is not kept yet.
    pub fn finish(&self, most: Duration) -> Left {
        let history = self.0.lock().kept.as_ref().map(|kept| Arc::clone(&kept.history));
        history.map(|history| history.finish(most)).unwrap_or_default()
    }

    /// The history with the key of this file in it.
    ///
    /// # Errors
    ///
    /// What the person reads, for example that nobody is signed in.
    pub fn of(&self, path: &Path) -> Result<(Arc<History>, FileKey), String> {
        let now = self.0.lock();
        let history = now.kept.as_ref().map(|kept| Arc::clone(&kept.history));
        let history = history.ok_or_else(|| {
            now.problem.clone().unwrap_or_else(|| "Sign in to see what was saved here before.".to_owned())
        })?;
        drop(now);
        Ok((history, key(&self.0.files.folders(), path)))
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Now> {
        self.now.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn with(&self, path: &Path, act: impl FnOnce(&History, &FileKey, i64)) {
        let now = self.lock();
        let Some(history) = now.kept.as_ref().filter(|_| now.rules.is_some()).map(|kept| Arc::clone(&kept.history)) else {
            return;
        };
        drop(now);
        act(&history, &key(&self.files.folders(), path), milliseconds());
    }
}

impl SaveWatch for Shared {
    fn before_save(&self, path: &Path) {
        self.with(path, |history, file, now| history.before_save(file, path, now));
    }

    fn saved(&self, path: &Path, bytes: &[u8]) {
        self.with(path, |history, file, now| history.saved(file, bytes, now));
    }

    /// The versions go along with a new name. Those of a deleted file stay with the old one.
    fn moved(&self, moved: &[(PathBuf, Option<PathBuf>)]) {
        let Some(history) = self.lock().kept.as_ref().map(|kept| Arc::clone(&kept.history)) else { return };
        let folders = self.files.folders();
        for (from, to) in moved {
            if let Some(to) = to {
                history.moved(&key(&folders, from), &key(&folders, to));
            }
        }
    }
}

/// In milliseconds since 1970.
fn milliseconds() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis() as i64)
}

/// The innermost opened folder that the file is in, or else the folder that it stands in.
fn key(folders: &[PathBuf], path: &Path) -> FileKey {
    let holds = folders.iter().filter(|folder| path.starts_with(folder)).max_by_key(|folder| folder.components().count());
    let project = holds.map(PathBuf::as_path).or_else(|| path.parent()).unwrap_or(Path::new(""));
    let name = path.strip_prefix(project).unwrap_or(path).to_string_lossy().replace('\\', "/");
    FileKey { project: project.to_string_lossy().into_owned(), name }
}
