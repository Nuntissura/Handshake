//! Unsaved code survives: which documents need a recovery copy now, which copies come back after a crash, and what the
//! person is asked when Handshake closes. The host reads and writes the files.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const KEEP_EVERY: Duration = Duration::from_secs(1);
/// A version no buffer has: the record of this document has to be written again.
const NOT_ON_DISK: u64 = u64::MAX;
const RECOVERED: &str = "recovered:";

/// One state of one document. A file that is opened again is a new document, whose versions start anew.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    pub document: u64,
    pub version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Open {
    pub key: String,
    pub mark: Mark,
    pub is_unsaved: bool,
}

/// What happens to the record of an open document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Keep {
    Remove { workspace: String },
    Write { workspace: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quit {
    Asks,
    Saves,
}

/// A restored document that still has unsaved text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoredTab {
    pub content_id: String,
    pub label: String,
    pub workspace: String,
}

#[derive(Debug, Default)]
pub struct UnsavedCode {
    /// Key to the version that is on disk, and the workspace whose record holds it.
    kept: HashMap<String, (u64, String)>,
    /// States whose tab the person closed without saving.
    closed: HashMap<String, Mark>,
    /// States the person chose not to save while closing Handshake.
    given_up: HashMap<String, Mark>,
    last_keep: Option<Instant>,
    /// Workspaces whose records were read.
    asked: HashSet<String>,
    reading: bool,
    /// Record files this run wrote or removed since the running read began; the read may hold them.
    touched: HashSet<PathBuf>,
    pub tabs: Vec<RestoredTab>,
    quitting: Option<Quit>,
    /// The close that Handshake sends itself after the question.
    close_confirmed: bool,
}

impl UnsavedCode {
    /// The person closed the tab of exactly this text.
    pub fn is_closed(&self, key: &str, mark: Mark) -> bool {
        self.closed.get(key) == Some(&mark)
    }

    /// The person already chose to discard exactly this text. It stays discarded, also when the close was given up
    /// afterwards, until it is changed.
    pub fn is_discarded(&self, key: &str, mark: Mark) -> bool {
        self.given_up.get(key) == Some(&mark)
    }

    /// None while there is nothing to keep. Otherwise whether to keep now: once a second, unless `at_once`.
    pub fn is_due(&mut self, now: Instant, at_once: bool, any_unsaved: impl FnOnce() -> bool) -> Option<bool> {
        if self.kept.is_empty() && !any_unsaved() {
            return None;
        }
        let kept_lately = self.last_keep.is_some_and(|last| now.saturating_duration_since(last) < KEEP_EVERY);
        if kept_lately && !at_once {
            return Some(false);
        }
        self.last_keep = Some(now);
        Some(true)
    }

    /// What to do for one open document. A document keeps the record it has: a change of workspace does not leave a
    /// second copy.
    pub fn keep(&mut self, open: &Open, workspace: &str) -> Option<Keep> {
        if !open.is_unsaved {
            return self.kept.remove(&open.key).map(|(_, workspace)| Keep::Remove { workspace });
        }
        let kept = self.kept.get(&open.key);
        if kept.is_some_and(|(on_disk, _)| *on_disk == open.mark.version)
            || self.is_closed(&open.key, open.mark)
            || self.is_discarded(&open.key, open.mark)
        {
            return None;
        }
        let workspace = kept.map_or(workspace, |(_, workspace)| workspace).to_owned();
        self.kept.insert(open.key.clone(), (open.mark.version, workspace.clone()));
        Some(Keep::Write { workspace })
    }

    /// The documents stay known, so that a save or a discard still removes their older records.
    pub fn writing_failed(&mut self) {
        for (version, _) in self.kept.values_mut() {
            *version = NOT_ON_DISK;
        }
    }

    /// This run writes or removes this record file.
    pub fn touch(&mut self, file: PathBuf) {
        self.touched.insert(file);
    }

    /// The tab was closed, and what was not saved is given up. The workspace whose record goes.
    pub fn close(&mut self, key: &str, unsaved: Option<Mark>) -> Option<String> {
        if let Some(mark) = unsaved {
            self.closed.insert(key.to_owned(), mark);
        }
        self.tabs.retain(|tab| tab.content_id != key);
        self.kept.remove(key).map(|(_, workspace)| workspace)
    }

    /// The workspace whose record this run wrote or put back. A copy of another workspace is not ours to remove.
    pub fn kept_in(&self, key: &str) -> Option<&str> {
        self.kept.get(key).map(|(_, workspace)| workspace.as_str())
    }

    /// The records of a workspace are read once.
    pub fn wants_records(&self, workspace: &str) -> bool {
        !self.reading && !self.asked.contains(workspace)
    }

    pub fn reads_records(&mut self, workspace: &str) {
        self.asked.insert(workspace.to_owned());
        self.reading = true;
        self.touched.clear();
    }

    pub fn records_read(&mut self) {
        self.reading = false;
    }

    /// Whether a record that was read is older than what this run has: written or removed while the read ran, or the
    /// very record (`own_file`) that this run wrote for a document it still holds.
    pub fn is_outdated(&self, key: &str, workspace: &str, file: &Path, own_file: &Path) -> bool {
        self.touched.contains(file) || (file == own_file && self.kept_in(key) == Some(workspace))
    }

    /// The text of a record stands in this document now. The workspace that kept the same text before: one copy stays.
    pub fn put_back(&mut self, content_id: &str, version: u64, tab: RestoredTab) -> Option<String> {
        let workspace = tab.workspace.clone();
        self.tabs.push(tab);
        let before = self.kept.insert(content_id.to_owned(), (version, workspace.clone()));
        before.map(|(_, before)| before).filter(|before| *before != workspace)
    }

    /// Handshake is asked to close. Whether that waits, because the person has to be asked first.
    pub fn hold_close(&mut self, any_unsaved: bool) -> bool {
        if std::mem::take(&mut self.close_confirmed) || !any_unsaved {
            return false;
        }
        self.quitting.get_or_insert(Quit::Asks);
        true
    }

    pub fn quitting(&self) -> Option<Quit> {
        self.quitting
    }

    pub fn save_first(&mut self) {
        self.quitting = Some(Quit::Saves);
    }

    pub fn discard(&mut self, unsaved: impl IntoIterator<Item = (String, Mark)>) {
        self.given_up.extend(unsaved);
    }

    pub fn stay(&mut self) {
        self.quitting = None;
    }

    /// The host closes the window now, and that close is not asked about again.
    pub fn close_now(&mut self) {
        self.quitting = None;
        self.close_confirmed = true;
    }
}

/// Where the text of a record goes: its own document and path. Text typed since the crash is not overwritten: then the
/// record gets a document of its own, without a path. `short` is the short name of the key.
pub fn place_for(key: &str, path: &str, short: &str, has_other_text: impl Fn(&str) -> bool) -> (String, String) {
    let mut path = path.to_owned();
    let mut content_id = match path.is_empty() && !key.starts_with(RECOVERED) {
        true => format!("{RECOVERED}{short}"),
        false => key.to_owned(),
    };
    let mut number = 1;
    while has_other_text(&content_id) {
        number += 1;
        path.clear();
        content_id = format!("{RECOVERED}{short}-{number}");
    }
    (content_id, path)
}

/// The question before Handshake closes, with the names of the files. An empty name is text without a file.
pub fn question(names: impl IntoIterator<Item = String>) -> String {
    let name = |name: String| if name.is_empty() { "text without a file".to_owned() } else { name };
    let mut names: Vec<String> = names.into_iter().map(name).collect();
    if names.len() > 5 {
        names.truncate(5);
        names.push("more".to_owned());
    }
    format!(
        "Unsaved code: {}. Save it before Handshake closes? Text without a file is kept and comes back at the next \
         start. Discard loses the unsaved text.",
        names.join(", ")
    )
}
