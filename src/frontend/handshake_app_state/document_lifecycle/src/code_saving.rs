//! Saving the text of code documents to their files: one write at a time per document, and the newest text last.
//!
//! Nothing here waits for a time: the host calls in when a save is asked for and when a write ended.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// Which text of which opening of a document. A document that was closed and opened again counts its versions anew.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    pub version: u64,
    pub opening: u64,
}

/// The text to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub key: String,
    pub path: PathBuf,
    pub mark: Mark,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// Another program wrote the file meanwhile. The person decides.
    ChangedOutside(String),
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ended {
    pub key: String,
    pub path: PathBuf,
    pub mark: Mark,
    pub result: Result<(), Failure>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Write(Snapshot),
    /// The open document holds this version in its file now.
    Saved { key: String, version: u64 },
    /// The person asked to close after this save.
    Close { key: String },
    AskAboutFile { key: String, path: PathBuf },
    Tell(String),
}

#[derive(Debug, Default)]
pub struct CodeSaving {
    writing: HashSet<String>,
    waiting: HashMap<String, Snapshot>,
    closing: HashMap<String, Mark>,
}

impl CodeSaving {
    /// While a write is on its way the newest text waits behind it, so an older one never ends up last.
    pub fn save(&mut self, snapshot: Snapshot) -> Effect {
        if self.writing.contains(&snapshot.key) {
            self.waiting.insert(snapshot.key.clone(), snapshot);
            return Effect::Tell("Save queued for latest buffer version".to_owned());
        }
        self.writing.insert(snapshot.key.clone());
        Effect::Write(snapshot)
    }

    /// `open` is the text the document has now, if it is still open.
    pub fn ended(&mut self, ended: Ended, open: Option<Mark>) -> Vec<Effect> {
        let Ended { key, path, mark, result } = ended;
        self.writing.remove(&key);
        let same_opening = open.is_some_and(|open| open.opening == mark.opening);
        let closes = self.take_close(&key, mark);
        let mut effects = Vec::new();
        match result {
            Ok(()) => {
                if same_opening {
                    effects.push(Effect::Saved { key: key.clone(), version: mark.version });
                }
                effects.push(Effect::Tell(format!("Saved {}", path.display())));
                if closes && open == Some(mark) {
                    effects.push(Effect::Close { key: key.clone() });
                } else if closes && same_opening {
                    effects.push(Effect::Tell(format!(
                        "Saved {}, but kept it open because the buffer changed during save",
                        path.display()
                    )));
                }
            }
            Err(failure) => {
                let (Failure::ChangedOutside(why) | Failure::Other(why)) = &failure;
                effects.push(Effect::Tell(format!("Code save failed for {}: {why}", path.display())));
                if matches!(failure, Failure::ChangedOutside(_)) {
                    // A waiting save would fail the same way: the person decides first.
                    self.waiting.remove(&key);
                    effects.push(Effect::AskAboutFile { key: key.clone(), path });
                }
            }
        }
        if let Some(next) = self.waiting.remove(&key) {
            effects.push(self.save(next));
        }
        effects
    }

    /// Close the document when exactly this text is stored.
    pub fn close_after(&mut self, key: String, mark: Mark) {
        self.closing.insert(key, mark);
    }

    /// Whether the document closes now that this text is stored. Asked once.
    pub fn take_close(&mut self, key: &str, stored: Mark) -> bool {
        let closes = self.closing.get(key) == Some(&stored);
        if closes {
            self.closing.remove(key);
        }
        closes
    }

    /// A save of this opening failed: it stays open.
    pub fn keep_open(&mut self, key: &str, opening: u64) {
        if self.closing.get(key).is_some_and(|mark| mark.opening == opening) {
            self.closing.remove(key);
        }
    }

    /// The person gave the text up with the tab. A write on its way still ends.
    pub fn forget(&mut self, key: &str) {
        self.waiting.remove(key);
    }

    pub fn is_writing(&self, key: &str) -> bool {
        self.writing.contains(key)
    }

    pub fn is_idle(&self) -> bool {
        self.writing.is_empty() && self.waiting.is_empty()
    }
}
