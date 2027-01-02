//! The older versions of one file: what was saved here, and the commits that changed it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{Local, TimeZone};
use handshake_code_editor_text_encoding::Encoding;
use handshake_code_editor_view_model::late::Late;
use handshake_git::TextState;
use handshake_kept_saves::{History, Saves, Version, Why};
use handshake_source_control_screen::{Margin, Older as Commit};

use crate::contents::name_of;

/// Where the older versions come from.
pub struct Sources {
    pub saves: Saves,
    /// Of the source control of the window.
    pub git: Margin,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum What {
    Save(Version),
    Commit(Commit),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    what: What,
    /// In milliseconds since 1970.
    at: i64,
}

impl Entry {
    pub fn is_commit(&self) -> bool {
        matches!(self.what, What::Commit(_))
    }

    pub fn when(&self) -> String {
        let time = Local.timestamp_millis_opt(self.at).single();
        time.map(|time| time.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
    }

    pub fn words(&self) -> String {
        match &self.what {
            What::Save(version) => {
                let what = match version.why {
                    Why::Before => "Before a save",
                    Why::Saved => "Saved",
                    Why::PutBack => "Put back",
                };
                // A gap is told where it is.
                match version.missed {
                    0 => what.to_owned(),
                    missed => format!("{what} ({missed} before this are missing)"),
                }
            }
            What::Commit(commit) => format!("{} \u{2013} {}", commit.subject, commit.author),
        }
    }

    /// What its text is called beside the text of now.
    fn name(&self, file: &Path) -> String {
        match &self.what {
            What::Save(_) => format!("{} ({})", name_of(file), self.when()),
            What::Commit(commit) => format!("{} ({})", name_of(file), commit.id.get(..7).unwrap_or(&commit.id)),
        }
    }
}

/// What the versions in the store depend on: the saves of the file, and how many still wait.
type Asked = (usize, u64, usize);
type Text = Result<Option<String>, String>;

pub(crate) struct Older {
    pub path: PathBuf,
    /// The newest first.
    pub entries: Vec<Entry>,
    saved: u64,
    saves: Vec<Version>,
    asked: Option<Asked>,
    reading: Late<Asked, Result<Vec<Version>, String>>,
    /// Why the saves, or the chosen version, could not be read.
    failed: Option<String>,
    unread: Option<String>,
    /// What the person is told.
    pub problems: Vec<String>,
    in_git: bool,
    chosen: Option<Entry>,
    /// The text of the chosen one, as soon as it was read.
    pub text: Option<String>,
    texts: Late<String, Text>,
    pub is_reading: bool,
}

impl Older {
    pub fn new(path: PathBuf, sources: &Sources) -> Self {
        let in_git = sources.git.read_history(&path);
        Self {
            path,
            entries: Vec::new(),
            saved: 0,
            saves: Vec::new(),
            asked: None,
            reading: Late::default(),
            failed: None,
            unread: None,
            problems: Vec::new(),
            in_git,
            chosen: None,
            text: None,
            texts: Late::default(),
            is_reading: true,
        }
    }

    pub fn chosen(&self) -> Option<usize> {
        self.entries.iter().position(|entry| Some(entry) == self.chosen.as_ref())
    }

    pub fn choose(&mut self, at: usize, sources: &Sources) {
        let Some(entry) = self.entries.get(at) else { return };
        (self.chosen, self.text, self.unread) = (Some(entry.clone()), None, None);
        if let What::Commit(commit) = &entry.what {
            sources.git.read_version(&self.path, commit);
        }
    }

    /// The name and the text of the version that was chosen.
    pub fn chosen_text(&self) -> Option<(String, String)> {
        Some((self.chosen.as_ref()?.name(&self.path), self.text.clone()?))
    }

    /// Takes in what was read. `saved` is the revision of the text when it is the same as on disk. True: the text of the chosen version came.
    pub fn update(&mut self, sources: &Sources, saved: Option<u64>, other: Encoding) -> bool {
        self.saved = saved.unwrap_or(self.saved);
        let saved = self.saved;
        self.problems.clear();
        let mut waits = false;
        let history = sources.saves.of(&self.path);
        match &history {
            Ok((history, file)) => {
                let state = history.state(file);
                let asked = (Arc::as_ptr(history) as usize, saved, state.waiting);
                if self.asked != Some(asked) {
                    let (from, file) = (Arc::clone(history), file.clone());
                    match self.reading.take_or_start(asked, move || from.versions(&file)) {
                        Some(read) => {
                            self.asked = Some(asked);
                            let read = read.unwrap_or_else(|_| Err("The history could not be read.".to_owned()));
                            (self.saves, self.failed) = match read {
                                Ok(versions) => (versions, None),
                                Err(why) => (Vec::new(), Some(why)),
                            };
                        }
                        None => waits = true,
                    }
                }
                self.problems.extend(state.trouble);
                self.problems.extend(state.left_out.map(|why| format!("Saves of this file are not kept: {why}.")));
            }
            Err(why) => {
                (self.saves, self.asked, self.failed) = (Vec::new(), None, None);
                self.problems.push(why.clone());
            }
        }
        self.problems.extend(self.failed.clone());
        let commits = if self.in_git { sources.git.history(&self.path) } else { Some(Vec::new()) };
        waits |= commits.is_none();
        let saves = self.saves.iter().map(|version| Entry { at: version.at, what: What::Save(version.clone()) });
        let commits = commits.into_iter().flatten().map(|commit| Entry { at: commit.time * 1000, what: What::Commit(commit) });
        self.entries = saves.chain(commits).collect();
        self.entries.sort_by_key(|entry| std::cmp::Reverse(entry.at));
        let came = self.read_text(sources, history.ok().map(|(history, _)| history), other);
        self.is_reading = waits || (self.chosen.is_some() && self.text.is_none() && self.unread.is_none());
        self.problems.extend(self.unread.clone());
        came
    }

    fn read_text(&mut self, sources: &Sources, history: Option<Arc<History>>, other: Encoding) -> bool {
        let Some(chosen) = self.chosen.as_ref().filter(|_| self.text.is_none() && self.unread.is_none()) else { return false };
        let read = match (&chosen.what, history) {
            (What::Save(version), Some(history)) => {
                let wanted = version.clone();
                let job = move || history.text(&wanted, other);
                let Some(read) = self.texts.take_or_start(version.id.clone(), job) else { return false };
                let read = read.unwrap_or_else(|_| Err("This version could not be read.".to_owned()));
                read.and_then(|text| text.ok_or_else(|| "This version is not text.".to_owned()))
            }
            (What::Save(_), None) => return false,
            (What::Commit(commit), _) => match sources.git.version(&self.path, commit) {
                None => return false,
                Some(Err(why)) => Err(why),
                Some(Ok(version)) => match version.state {
                    TextState::Text => Ok(version.text),
                    TextState::Absent => Err("This commit took the file away.".to_owned()),
                    TextState::Binary => Err("This version is not text.".to_owned()),
                    TextState::TooLarge => Err("This version is too large to compare.".to_owned()),
                    TextState::Filtered => Err("Git keeps this file in another form, so its text cannot be compared.".to_owned()),
                },
            },
        };
        match read {
            Ok(text) => self.text = Some(text),
            Err(why) => self.unread = Some(why),
        }
        self.text.is_some()
    }
}
