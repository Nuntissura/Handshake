//! The list of providers, and storing or removing an API key. The list is read again after each change of a key.

use std::collections::HashMap;

use zeroize::Zeroizing;

use crate::{takes_key, KEY_PROVIDERS};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRow {
    pub provider: String,
    pub label: String,
    pub configured: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginStatus {
    LoggedIn,
    LoggedOut,
    Expired,
    Unavailable,
}

impl LoginStatus {
    pub fn from_wire(value: &str) -> Self {
        match value {
            "logged_in" => Self::LoggedIn,
            "logged_out" => Self::LoggedOut,
            "expired" => Self::Expired,
            _ => Self::Unavailable,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::LoggedIn => "Logged in",
            Self::LoggedOut => "Logged out",
            Self::Expired => "Session expired",
            Self::Unavailable => "Status unavailable",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginRow {
    pub provider: String,
    pub label: String,
    pub status: LoginStatus,
    pub hint: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct List {
    pub keys: Vec<KeyRow>,
    pub logins: Vec<LoginRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    /// Read the list again.
    Refresh,
    Save { provider: String },
    Remove { provider: String },
}

/// Has no `Debug`, because it may hold a key.
pub enum Ask {
    List { change: u64 },
    Store { provider: String, change: u64, key: Zeroizing<String> },
    Remove { provider: String, change: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    List { change: u64, list: Option<List> },
    Stored { provider: String, change: u64, done: bool },
    Removed { provider: String, change: u64, done: bool },
}

#[derive(Debug, Clone, Copy)]
pub struct Inputs {
    pub shown: bool,
    pub signed_in: bool,
}

#[derive(Default)]
pub struct Update {
    pub asks: Vec<Ask>,
    /// Whether each act was taken up, in their order.
    pub accepted: Vec<bool>,
    pub changed: bool,
}

#[derive(Default)]
pub struct Providers {
    list: List,
    typed: HashMap<String, Zeroizing<String>>,
    notes: HashMap<String, String>,
    /// Counts the changes of keys. A list from before the last one is out of date.
    change: u64,
    /// The last change of each provider; an earlier answer about the same one says nothing any more.
    changes: HashMap<String, u64>,
    wanted: bool,
    reading: bool,
}

impl Providers {
    pub fn update(&mut self, acts: Vec<Act>, answers: Vec<Answer>, inputs: Inputs) -> Update {
        let mut update = Update { changed: !(acts.is_empty() && answers.is_empty()), ..Update::default() };
        for answer in answers {
            self.take(answer);
        }
        for act in acts {
            let ask = match act {
                Act::Refresh => {
                    self.wanted = true;
                    update.accepted.push(true);
                    continue;
                }
                Act::Save { provider } => self.change_key(provider, true, inputs.signed_in),
                Act::Remove { provider } => self.change_key(provider, false, inputs.signed_in),
            };
            update.accepted.push(ask.is_some());
            update.asks.extend(ask);
        }
        if self.wanted && !self.reading && inputs.shown && inputs.signed_in {
            (self.wanted, self.reading) = (false, true);
            update.asks.push(Ask::List { change: self.change });
        }
        update
    }

    fn change_key(&mut self, provider: String, save: bool, signed_in: bool) -> Option<Ask> {
        if !takes_key(&provider) {
            return None;
        }
        let key = self.typed.remove(&provider).unwrap_or_default();
        let refusal = if save && key.trim().is_empty() {
            Some("Enter an API key first.")
        } else if !signed_in {
            Some("Account login required — no key changed.")
        } else {
            None
        };
        if let Some(refusal) = refusal {
            self.notes.insert(provider, refusal.to_owned());
            return None;
        }
        self.change += 1;
        let change = self.change;
        self.changes.insert(provider.clone(), change);
        self.notes.insert(provider.clone(), if save { "Saving…" } else { "Removing…" }.to_owned());
        Some(match save {
            true => Ask::Store { provider, change, key },
            false => Ask::Remove { provider, change },
        })
    }

    fn take(&mut self, answer: Answer) {
        let (provider, change, note) = match answer {
            Answer::List { change, list } => {
                self.reading = false;
                if change != self.change {
                    self.wanted = true;
                } else if let Some(list) = list {
                    self.list = list;
                } else {
                    self.list.keys.clear();
                    for row in &mut self.list.logins {
                        row.status = LoginStatus::Unavailable;
                    }
                }
                return;
            }
            Answer::Stored { provider, change, done: true } => {
                (provider, change, "Saved — key stored in the OS keychain.")
            }
            Answer::Stored { provider, change, done: false } => {
                (provider, change, "Save failed — backend unavailable or request rejected.")
            }
            Answer::Removed { provider, change, done: true } => (provider, change, "Removed."),
            Answer::Removed { provider, change, done: false } => {
                (provider, change, "Remove failed — backend unavailable or request rejected.")
            }
        };
        // Also after a failure: the backend may have done it while its answer was lost.
        self.wanted = true;
        if self.changes.get(&provider) == Some(&change) {
            self.notes.insert(provider, note.to_owned());
        }
    }

    /// The providers of the backend, or without its answer the fixed ones, so that a key can always be entered.
    pub fn key_rows(&self) -> Vec<KeyRow> {
        if !self.list.keys.is_empty() {
            return self.list.keys.clone();
        }
        let row = |(id, label): &(&str, &str)| KeyRow { provider: (*id).into(), label: (*label).into(), configured: false };
        KEY_PROVIDERS.iter().map(row).collect()
    }

    /// Whether the backend said which keys exist.
    pub fn keys_known(&self) -> bool {
        !self.list.keys.is_empty()
    }

    pub fn logins(&self) -> &[LoginRow] {
        &self.list.logins
    }

    pub fn note(&self, provider: &str) -> Option<&str> {
        self.notes.get(provider).map(String::as_str)
    }

    /// What is being typed for this provider.
    pub fn key_mut(&mut self, provider: &str) -> &mut Zeroizing<String> {
        self.typed.entry(provider.to_owned()).or_default()
    }

    pub fn clear_keys(&mut self) {
        self.typed.clear();
    }

    pub(crate) fn without_keys(&self) -> Self {
        Self { list: self.list.clone(), notes: self.notes.clone(), ..Self::default() }
    }
}
