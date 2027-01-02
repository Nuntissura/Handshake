//! Keeping, showing and putting back of versions, one after the other and waiting for the store.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use handshake_code_editor_files::{atomic_save, Hash};
use sha2::{Digest, Sha256};

use crate::rules::Rules;
use crate::store::{Fault, FileKey, Store, Version, Why};

/// What became of a content that was offered.
pub(crate) enum Kept {
    Yes,
    /// The newest version already has this content.
    Same,
    /// Left out by a rule.
    No(&'static str),
}

pub(crate) struct Versions {
    pub store: Arc<dyn Store>,
    rules: Mutex<Rules>,
    /// One change of the store at a time.
    changing: Mutex<()>,
}

pub(crate) fn hash(bytes: &[u8]) -> Hash {
    Sha256::digest(bytes).into()
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// The content of a file on disk; `None` when there is none.
pub(crate) fn on_disk(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

impl Versions {
    pub fn new(store: Arc<dyn Store>, rules: Rules) -> Self {
        Self { store, rules: Mutex::new(rules), changing: Mutex::new(()) }
    }

    pub fn rules(&self) -> Rules {
        lock(&self.rules).clone()
    }

    pub fn set_rules(&self, rules: Rules) {
        *lock(&self.rules) = rules;
    }

    /// `missed`: so many contents before this one could not be kept.
    pub fn keep(&self, file: &FileKey, bytes: &[u8], why: Why, now: i64, missed: u32) -> Result<Kept, Fault> {
        let rules = self.rules();
        if let Some(why) = rules.not_by_name(&file.name).or_else(|| rules.not_by_content(bytes)) {
            return Ok(Kept::No(why));
        }
        let _changing = lock(&self.changing);
        let versions = self.of(file)?;
        let last = versions.first();
        let hash = hash(bytes);
        if last.is_some_and(|last| last.hash == hash) {
            return Ok(Kept::Same);
        }
        // Counted from the first of them, so that saving again and again still leaves a version now and then.
        let window = i64::from(rules.limits.together_seconds) * 1000;
        let joined = last
            .filter(|last| why == Why::Saved && last.why == Why::Saved && (0..window).contains(&(now - last.since)));
        let version = Version {
            id: uuid::Uuid::new_v4().to_string(),
            file: file.clone(),
            // The newest stays the newest when the clock was set back.
            at: last.map_or(now, |last| now.max(last.at + 1)),
            since: joined.map_or(now, |joined| joined.since),
            why,
            size: bytes.len() as u64,
            hash,
            missed: missed + joined.map_or(0, |joined| joined.missed),
        };
        self.store.keep(&version, bytes, joined.map(|joined| joined.id.as_str()), &rules.limits)?;
        Ok(Kept::Yes)
    }

    /// The versions of a file, the newest first.
    pub fn of(&self, file: &FileKey) -> Result<Vec<Version>, Fault> {
        let mut versions = self.store.versions(file)?;
        versions.sort_by_key(|version| std::cmp::Reverse(version.at));
        Ok(versions)
    }

    /// The bytes of a version, when they are still what was kept.
    pub fn content(&self, version: &Version) -> Result<Vec<u8>, Fault> {
        let bytes = self.store.content(&version.id)?;
        if hash(&bytes) != version.hash {
            return Err(Fault::Refused("This version is damaged in the history, so it is not used.".to_owned()));
        }
        Ok(bytes)
    }

    pub fn put_back(&self, version: &Version, path: &Path, now: i64, missed: u32) -> Result<(), String> {
        let content = self.content(version).map_err(|error| error.to_string())?;
        let present = on_disk(path)?;
        let mut missed = missed;
        if let Some(present) = &present {
            let kept = self.keep(&version.file, present, Why::Before, now, missed);
            match kept.map_err(|error| format!("{error} Nothing was put back."))? {
                Kept::Yes => missed = 0,
                Kept::Same => {}
                Kept::No(why) => {
                    let refused = "The present content of the file cannot be kept, because";
                    return Err(format!("{refused} {why}. Nothing was put back."));
                }
            }
        }
        atomic_save(path, &content, Some(present.as_deref().map(hash)))?;
        self.keep(&version.file, &content, Why::PutBack, now, missed)
            .map(drop)
            .map_err(|error| format!("The version was put back, but the history does not show that: {error}"))
    }

    pub fn change(&self, change: impl FnOnce(&dyn Store) -> Result<(), Fault>) -> Result<(), Fault> {
        let _changing = lock(&self.changing);
        change(self.store.as_ref())
    }

    /// Forgets what the rules do not allow any more.
    pub fn clean(&self, now: i64) -> Result<(), Fault> {
        let rules = self.rules();
        for file in self.store.files()?.iter().filter(|file| rules.not_by_name(&file.name).is_some()) {
            self.change(|store| store.forget_file(file))?;
        }
        self.change(|store| store.clean(&rules.limits, now))
    }
}
