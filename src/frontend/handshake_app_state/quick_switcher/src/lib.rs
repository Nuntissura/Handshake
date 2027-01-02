//! The quick switcher: a search while typing, and what the person opened before on top.

use std::time::{Duration, Instant};

pub use handshake_app_state_search_hits::{Hit, Target};

/// A search starts when the typing stops for this long.
const PAUSE: Duration = Duration::from_millis(150);
const RECENT_LIMIT: usize = 20;

#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    Open,
    Close,
    Type(String),
    /// The button Search: at once, and also when the words are the same.
    Submit,
    /// So many rows down, or up when negative.
    Move(isize),
    Point(usize),
    Choose,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Ask {
    Recent { workspace: String },
    Search { workspace: String, number: u64, words: String },
    Opened { workspace: String, hit: Hit },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub hits: Vec<Hit>,
    /// So many entries are damaged and not in the hits.
    pub unreadable: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    Recent { workspace: String, keys: Result<Vec<String>, String> },
    Search { number: u64, found: Result<Found, String> },
    Opened { workspace: String, key: Result<String, String> },
}

#[derive(Debug, Default)]
pub struct Update {
    pub asks: Vec<Ask>,
    /// The person chose this. The switcher is closed.
    pub chosen: Option<Hit>,
    /// Call again at this moment.
    pub wake: Option<Instant>,
}

#[derive(Debug, Default)]
pub struct QuickSwitcher {
    open: bool,
    openings: u64,
    workspace: String,
    words: String,
    selected: usize,
    typed_at: Option<Instant>,
    sent: Option<String>,
    searching: bool,
    number: u64,
    finished: Option<u64>,
    found: Option<Result<Found, String>>,
    submitted: Option<(String, u64)>,
    recent: Vec<String>,
    recent_error: Option<String>,
}

impl QuickSwitcher {
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// How often it was opened. Another number is another use of it.
    pub fn openings(&self) -> u64 {
        self.openings
    }

    pub fn words(&self) -> &str {
        &self.words
    }

    pub fn has_workspace(&self) -> bool {
        !self.workspace.is_empty()
    }

    pub fn rows(&self) -> &[Hit] {
        match &self.found {
            Some(Ok(found)) => &found.hits,
            _ => &[],
        }
    }

    pub fn selected(&self) -> usize {
        self.selected.min(self.rows().len().saturating_sub(1))
    }

    /// The number of the last search that was answered.
    pub fn finished_search(&self) -> Option<u64> {
        self.finished
    }

    pub fn search_error(&self) -> Option<&str> {
        self.found.as_ref().filter(|_| !self.searching)?.as_ref().err().map(String::as_str)
    }

    /// The last search with the button, once.
    pub fn take_submitted(&mut self) -> Option<(String, u64)> {
        self.submitted.take()
    }

    /// The line above the rows.
    pub fn status(&self) -> String {
        if self.words.trim().is_empty() {
            return "Type to search the project graph".to_owned();
        }
        if !self.has_workspace() {
            return "No workspace selected".to_owned();
        }
        let found = match self.found.as_ref().filter(|_| !self.searching) {
            None => return "Searching graph...".to_owned(),
            Some(Err(error)) => return error.clone(),
            Some(Ok(found)) => found,
        };
        let mut line = match found.hits.len() {
            1 => "1 result".to_owned(),
            count => format!("{count} results"),
        };
        match found.unreadable {
            0 => {}
            1 => line.push_str(". 1 entry could not be read and is not in the results."),
            count => line.push_str(&format!(". {count} entries could not be read and are not in the results.")),
        }
        if let Some(error) = &self.recent_error {
            line.push_str(&format!(". {error}"));
        }
        line
    }

    /// Another person is signed in. Only the words stay.
    pub fn forget(&mut self) {
        self.workspace.clear();
    }

    pub fn update(&mut self, now: Instant, workspace: &str, acts: Vec<Act>, answers: Vec<Answer>) -> Update {
        let mut update = Update::default();
        if self.workspace != workspace {
            let (open, openings) = (self.open, self.openings);
            let words = std::mem::take(&mut self.words);
            // The number goes on, so that an answer for the workspace before does not fit.
            let number = self.number;
            *self = Self { workspace: workspace.to_owned(), open, openings, words, number, ..Self::default() };
            if open {
                self.ask_recent(&mut update);
            }
        }
        for answer in answers {
            self.take(answer);
        }
        for act in acts {
            self.act(now, act, &mut update);
        }
        if self.open {
            self.search_after_pause(now, &mut update);
        }
        update
    }

    fn act(&mut self, now: Instant, act: Act, update: &mut Update) {
        match act {
            Act::Open if !self.open => {
                self.open = true;
                self.openings = self.openings.wrapping_add(1);
                self.recent_error = None;
                self.set_words(now, String::new());
                self.ask_recent(update);
            }
            _ if !self.open => {}
            Act::Open => {}
            Act::Close => self.close(),
            Act::Type(words) => self.set_words(now, words),
            Act::Submit => {
                let words = self.words.trim().to_owned();
                if !words.is_empty() && self.has_workspace() {
                    self.search(words.clone(), update);
                    self.submitted = Some((words, self.number));
                }
            }
            Act::Move(rows) => {
                let last = self.rows().len().saturating_sub(1);
                self.selected = self.selected().saturating_add_signed(rows).min(last);
            }
            Act::Point(row) => self.selected = row,
            Act::Choose => {
                let Some(hit) = self.rows().get(self.selected()).filter(|hit| hit.target().enabled()).cloned() else {
                    return;
                };
                self.close();
                self.on_top(hit.key());
                update.asks.push(Ask::Opened { workspace: self.workspace.clone(), hit: hit.clone() });
                update.chosen = Some(hit);
            }
        }
    }

    fn close(&mut self) {
        self.open = false;
        self.submitted = None;
    }

    fn set_words(&mut self, now: Instant, words: String) {
        let is_same = words.trim() == self.words.trim() && !words.trim().is_empty();
        self.words = words;
        if is_same {
            return;
        }
        self.selected = 0;
        self.typed_at = Some(now);
        if self.words.trim().is_empty() {
            (self.sent, self.found, self.searching) = (None, None, false);
            self.number = self.number.wrapping_add(1);
        }
    }

    fn ask_recent(&mut self, update: &mut Update) {
        if self.has_workspace() {
            update.asks.push(Ask::Recent { workspace: self.workspace.clone() });
        }
    }

    fn search_after_pause(&mut self, now: Instant, update: &mut Update) {
        let words = self.words.trim();
        if words.is_empty() || !self.has_workspace() || self.sent.as_deref() == Some(words) {
            return;
        }
        let due = *self.typed_at.get_or_insert(now) + PAUSE;
        if now < due {
            update.wake = Some(due);
        } else {
            self.search(words.to_owned(), update);
        }
    }

    fn search(&mut self, words: String, update: &mut Update) {
        self.number = self.number.wrapping_add(1);
        self.searching = true;
        self.sent = Some(words.clone());
        update.asks.push(Ask::Search { workspace: self.workspace.clone(), number: self.number, words });
    }

    fn take(&mut self, answer: Answer) {
        match answer {
            Answer::Search { number, found } if number == self.number => {
                self.finished = Some(number);
                self.searching = false;
                self.found = Some(found.map(|found| {
                    let all = &found.hits;
                    let hits = all.iter().filter(|hit| !hit.is_doubled_note(all)).cloned().collect();
                    Found { hits, unreadable: found.unreadable }
                }));
                self.sort();
            }
            Answer::Recent { workspace, keys } if workspace == self.workspace => match keys {
                Ok(keys) => {
                    (self.recent, self.recent_error) = (keys, None);
                    self.sort();
                }
                Err(error) => self.recent_error = Some(error),
            },
            Answer::Opened { workspace, key } if workspace == self.workspace => match key {
                Ok(key) => {
                    self.recent_error = None;
                    self.on_top(key);
                }
                Err(error) => self.recent_error = Some(error),
            },
            Answer::Search { .. } | Answer::Recent { .. } | Answer::Opened { .. } => {}
        }
    }

    fn on_top(&mut self, key: String) {
        self.recent.retain(|other| *other != key);
        self.recent.insert(0, key);
        self.recent.truncate(RECENT_LIMIT);
        self.sort();
    }

    fn sort(&mut self) {
        if let Some(Ok(found)) = &mut self.found {
            handshake_app_state_search_hits::recent_first(&mut found.hits, &self.recent);
        }
    }
}
