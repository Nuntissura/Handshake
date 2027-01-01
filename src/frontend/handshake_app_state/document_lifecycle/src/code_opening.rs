//! Opening a place in a code file from another document: which request still counts when its answer comes.
//!
//! Each origin, a document in a pane, has its own line of requests. A newer one there replaces the older; another pane
//! is not touched. Nothing here waits for a time: the host calls in on a request and on its answer.

use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Origin {
    pub pane: Option<Arc<str>>,
    /// Empty for the code pane without a file.
    pub document: String,
}

/// The newest request of each origin.
#[derive(Debug)]
pub struct Latest<T> {
    count: u64,
    waiting: HashMap<Origin, (u64, T)>,
}

impl<T> Default for Latest<T> {
    fn default() -> Self {
        Self { count: 0, waiting: HashMap::new() }
    }
}

impl<T> Latest<T> {
    /// Returns the number that belongs with the answer.
    pub fn ask(&mut self, origin: Origin, request: T) -> u64 {
        self.count += 1;
        self.waiting.insert(origin, (self.count, request));
        self.count
    }

    pub fn cancel(&mut self, origin: &Origin) {
        self.waiting.remove(origin);
    }

    /// The request that this answers, unless a newer one took its place.
    pub fn answered(&mut self, origin: &Origin, number: u64) -> Option<T> {
        if self.waiting.get(origin)?.0 != number {
            return None;
        }
        self.waiting.remove(origin).map(|(_, request)| request)
    }
}

/// Counts every change of the document in front. Someone who left and came back does not want the late answer.
#[derive(Debug, Default)]
pub struct Front {
    count: u64,
    shown: Option<Origin>,
}

impl Front {
    pub fn shows(&mut self, now: Origin) -> u64 {
        if self.shown.as_ref() != Some(&now) {
            self.count += 1;
            self.shown = Some(now);
        }
        self.count
    }

    pub fn count(&self) -> u64 {
        self.count
    }
}

/// The source that the index knows a file by, per workspace. The file path stays the identity in the editor.
#[derive(Debug, Default)]
pub struct Sources(HashMap<(String, String), String>);

impl Sources {
    pub fn set(&mut self, workspace: &str, document: &str, source: &str) {
        self.0.insert((workspace.to_owned(), document.to_owned()), source.to_owned());
    }

    pub fn get(&self, workspace: &str, document: &str) -> Option<&String> {
        self.0.get(&(workspace.to_owned(), document.to_owned()))
    }

    pub fn forget(&mut self, document: &str) {
        self.0.retain(|(_, known), _| known != document);
    }
}
