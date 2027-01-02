//! Keeping, showing and putting back of versions.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use handshake_code_editor_files::{atomic_save, Hash};
use handshake_code_editor_text_encoding::{decode, Encoding};
use sha2::{Digest, Sha256};

use crate::rules::Rules;
use crate::store::{FileKey, Store, Version, Why};

const DAY: i64 = 24 * 60 * 60 * 1000;

/// What became of a content that was offered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kept {
    Yes(Version),
    /// The newest version already has this content.
    Same,
    /// Left out by a rule; the reason goes after "not kept: ".
    No(&'static str),
}

/// The history of all files. `now` is always in milliseconds since 1970, in UTC.
pub struct History {
    store: Arc<dyn Store>,
    rules: Mutex<Rules>,
    /// One change of the store at a time.
    changing: Mutex<()>,
}

fn hash(bytes: &[u8]) -> Hash {
    Sha256::digest(bytes).into()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// The content of a file on disk; `None` when there is none.
fn on_disk(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

impl History {
    pub fn new(store: Arc<dyn Store>, rules: Rules) -> Self {
        Self { store, rules: Mutex::new(rules), changing: Mutex::new(()) }
    }

    /// Takes new settings. [`clean`](Self::clean) applies them to what is kept already.
    pub fn set_rules(&self, rules: Rules) {
        *lock(&self.rules) = rules;
    }

    /// Keeps the file as it is on disk, right before it is written, so that the first save and a change by
    /// another program can be taken back too.
    pub fn before_save(&self, file: &FileKey, path: &Path, now: i64) -> Result<Kept, String> {
        let rules = lock(&self.rules).clone();
        if let Some(why) = rules.not_by_name(&file.name) {
            return Ok(Kept::No(why));
        }
        // A file that is too large is not read.
        if std::fs::metadata(path).is_ok_and(|meta| meta.len() > rules.limits.file_bytes) {
            return Ok(Kept::No("the file is larger than your limit"));
        }
        match on_disk(path)? {
            Some(bytes) => self.keep(&rules, file, &bytes, Why::Before, now),
            None => Ok(Kept::No("there is no file yet")),
        }
    }

    /// Keeps what was written to the file.
    pub fn saved(&self, file: &FileKey, bytes: &[u8], now: i64) -> Result<Kept, String> {
        let rules = lock(&self.rules).clone();
        self.keep(&rules, file, bytes, Why::Saved, now)
    }

    fn keep(&self, rules: &Rules, file: &FileKey, bytes: &[u8], why: Why, now: i64) -> Result<Kept, String> {
        if let Some(why) = rules.not_by_name(&file.name).or_else(|| rules.not_by_content(bytes)) {
            return Ok(Kept::No(why));
        }
        let _changing = lock(&self.changing);
        let mut versions = self.versions(file)?;
        let last = versions.first();
        let hash = hash(bytes);
        if last.is_some_and(|last| last.hash == hash) {
            return Ok(Kept::Same);
        }
        // Counted from the first of them, so that saving again and again still leaves a version now and then.
        let window = i64::from(rules.limits.together_seconds) * 1000;
        let joined = last
            .filter(|last| why == Why::Saved && last.why == Why::Saved && (0..window).contains(&(now - last.since)))
            .cloned();
        let version = Version {
            id: uuid::Uuid::new_v4().to_string(),
            file: file.clone(),
            // The newest stays the newest when the clock was set back.
            at: last.map_or(now, |last| now.max(last.at + 1)),
            since: joined.as_ref().map_or(now, |joined| joined.since),
            why,
            size: bytes.len() as u64,
            hash,
        };
        // The new one is safe before an old one goes.
        self.store.keep(&version, bytes)?;
        if let Some(joined) = joined {
            self.store.forget(&[joined.id])?;
            versions.remove(0);
        }
        versions.insert(0, version.clone());
        let old = too_old(&versions, rules, now);
        if !old.is_empty() {
            self.store.forget(&old)?;
        }
        self.make_room(rules, &version.id)?;
        Ok(Kept::Yes(version))
    }

    /// Forgets the oldest versions of all files until the rest fits. `newest` stays.
    fn make_room(&self, rules: &Rules, newest: &str) -> Result<(), String> {
        let mut size = self.store.size()?;
        if size <= rules.limits.all_bytes {
            return Ok(());
        }
        let mut all = self.store.all()?;
        all.sort_by_key(|version| version.at);
        let mut gone = Vec::new();
        for version in all.into_iter().filter(|version| version.id != newest) {
            if size <= rules.limits.all_bytes {
                break;
            }
            size = size.saturating_sub(version.size);
            gone.push(version.id);
        }
        self.store.forget(&gone)
    }

    /// Forgets what the rules do not allow any more: too old, too many, or left out by name. For the start of the
    /// app and after new settings.
    pub fn clean(&self, now: i64) -> Result<(), String> {
        let rules = lock(&self.rules).clone();
        let _changing = lock(&self.changing);
        let mut files: BTreeMap<FileKey, Vec<Version>> = BTreeMap::new();
        for version in self.store.all()? {
            files.entry(version.file.clone()).or_default().push(version);
        }
        let mut gone = Vec::new();
        for (file, mut versions) in files {
            if rules.not_by_name(&file.name).is_some() {
                gone.extend(versions.into_iter().map(|version| version.id));
            } else {
                versions.sort_by_key(|version| std::cmp::Reverse(version.at));
                gone.extend(too_old(&versions, &rules, now));
            }
        }
        if !gone.is_empty() {
            self.store.forget(&gone)?;
        }
        self.make_room(&rules, "")
    }

    /// The versions of a file, the newest first.
    pub fn versions(&self, file: &FileKey) -> Result<Vec<Version>, String> {
        let mut versions = self.store.versions(file)?;
        versions.sort_by_key(|version| std::cmp::Reverse(version.at));
        Ok(versions)
    }

    /// The bytes of a version, when they are still what was kept.
    pub fn content(&self, version: &Version) -> Result<Vec<u8>, String> {
        let bytes = self.store.content(&version.id)?;
        if hash(&bytes) != version.hash {
            return Err("This version is damaged in the history, so it is not used.".to_owned());
        }
        Ok(bytes)
    }

    /// The text of a version, to compare it with another or with the file. `None` when it is not text. `other`
    /// is the encoding of text that is not Unicode.
    pub fn text(&self, version: &Version, other: Encoding) -> Result<Option<String>, String> {
        Ok(decode(&self.content(version)?, other).map(|(text, _)| text))
    }

    /// Makes a version the content of the file again. What is in the file now is kept first; when that cannot
    /// be, nothing is written. The host first asks about unsaved text in a tab, and reads the tab anew afterwards.
    pub fn put_back(&self, version: &Version, path: &Path, now: i64) -> Result<(), String> {
        let content = self.content(version)?;
        let present = on_disk(path)?;
        if let Some(present) = &present {
            let rules = lock(&self.rules).clone();
            if let Kept::No(why) = self.keep(&rules, &version.file, present, Why::Before, now)? {
                return Err(format!("The present content of the file cannot be kept, because {why}. Nothing was put back."));
            }
        }
        atomic_save(path, &content, Some(present.as_deref().map(hash)))?;
        let rules = lock(&self.rules).clone();
        self.keep(&rules, &version.file, &content, Why::PutBack, now)
            .map(drop)
            .map_err(|error| format!("The version was put back, but the history does not show that: {error}"))
    }

    pub fn forget(&self, version: &Version) -> Result<(), String> {
        let _changing = lock(&self.changing);
        self.store.forget(std::slice::from_ref(&version.id))
    }

    pub fn forget_file(&self, file: &FileKey) -> Result<(), String> {
        let _changing = lock(&self.changing);
        let ids: Vec<_> = self.store.versions(file)?.into_iter().map(|version| version.id).collect();
        self.store.forget(&ids)
    }

    /// The file got another name or folder in its project.
    pub fn moved(&self, from: &FileKey, to: &FileKey) -> Result<(), String> {
        let _changing = lock(&self.changing);
        self.store.moved(from, to)
    }
}

/// The versions of one file, the newest first, that are over its number or its age.
fn too_old(versions: &[Version], rules: &Rules, now: i64) -> Vec<String> {
    let oldest = rules.limits.days.map_or(i64::MIN, |days| now.saturating_sub(i64::from(days) * DAY));
    versions
        .iter()
        .enumerate()
        .filter(|(index, version)| *index >= rules.limits.per_file.max(1) || version.at < oldest)
        .map(|(_, version)| version.id.clone())
        .collect()
}
