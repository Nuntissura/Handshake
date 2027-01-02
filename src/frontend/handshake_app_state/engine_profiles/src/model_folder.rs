//! A new profile from a model file in the person's folder: read the folder, choose a model, let the
//! backend read that model, and store the profile it makes.

use std::time::{Duration, Instant};

use crate::wire::{ModelFolderView, ModelPreparation, ProfileSnapshot};

/// The backend reads a model of many gigabytes; asking more often shows nothing new.
const AGAIN: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ModelEngine {
    #[default]
    Candle,
    LlamaCpp,
    GenieX,
}

impl ModelEngine {
    pub const ALL: [Self; 3] = [Self::Candle, Self::LlamaCpp, Self::GenieX];

    pub fn id(self) -> &'static str {
        match self {
            Self::Candle => "candle",
            Self::LlamaCpp => "llama_cpp",
            Self::GenieX => "genie_x",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Candle => "Candle",
            Self::LlamaCpp => "llama.cpp",
            Self::GenieX => "GenieX",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    LookAgain,
    Choose(String),
    /// Make a profile of this model and store it.
    Save { model: String, engine: ModelEngine },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
    Read,
    Choose(String),
    Prepare { model: String, engine: ModelEngine },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Found {
    Folder(ModelFolderView),
    Prepared(ModelPreparation),
}

#[derive(Debug, Clone, Default)]
pub struct ModelFolder {
    pub view: Option<ModelFolderView>,
    /// What the person types and chooses.
    pub typed: String,
    pub engine: ModelEngine,
    pub selected: Option<String>,
    /// Bytes read and bytes to read, while the backend reads the chosen model.
    pub progress: Option<(u64, u64)>,
    pub message: Option<String>,
    asked: bool,
    waiting: bool,
    next: Option<Question>,
    /// Asked again while the backend reads the model.
    preparing: Option<(String, ModelEngine)>,
    not_before: Option<Instant>,
    to_save: Option<ProfileSnapshot>,
    /// The name of the profile that is being stored.
    saving: Option<String>,
}

pub(crate) struct Update {
    pub ask: Option<Question>,
    pub wake: Option<Duration>,
}

impl ModelFolder {
    pub fn busy(&self) -> bool {
        self.progress.is_some() || self.to_save.is_some() || self.saving.is_some()
    }

    pub(crate) fn update(
        &mut self,
        now: Instant,
        acts: Vec<Act>,
        answers: Vec<Result<Found, String>>,
        shown: bool,
    ) -> Update {
        for answer in answers {
            self.waiting = false;
            self.take(now, answer);
        }
        for act in acts {
            self.next = Some(match act {
                Act::LookAgain => Question::Read,
                Act::Choose(folder) => Question::Choose(folder),
                Act::Save { model, engine } => {
                    self.preparing = Some((model.clone(), engine));
                    self.progress = Some((0, 0));
                    self.message = None;
                    Question::Prepare { model, engine }
                }
            });
            self.not_before = None;
        }
        if !self.asked && self.next.is_none() {
            self.next = Some(Question::Read);
        }
        let nothing = Update { ask: None, wake: None };
        if !shown || self.waiting || self.next.is_none() {
            return nothing;
        }
        if let Some(wait) = self.not_before.and_then(|at| at.checked_duration_since(now)).filter(|wait| !wait.is_zero()) {
            return Update { wake: Some(wait), ..nothing };
        }
        self.not_before = None;
        self.asked = true;
        self.waiting = true;
        Update { ask: self.next.take(), wake: None }
    }

    /// The profile to store, once.
    pub(crate) fn take_to_save(&mut self) -> Option<ProfileSnapshot> {
        let snapshot = self.to_save.take()?;
        self.saving = Some(snapshot.profile.preset.name.clone());
        Some(snapshot)
    }

    pub(crate) fn saving_ended(&mut self, saved: bool) {
        if let Some(name) = self.saving.take().filter(|_| saved) {
            self.message = Some(format!("The profile {name} is saved. Choose it in a chat."));
        }
    }

    fn take(&mut self, now: Instant, answer: Result<Found, String>) {
        match answer {
            Ok(Found::Folder(view)) => {
                if self.view.as_ref().and_then(|old| old.folder.as_ref()) != view.folder.as_ref() {
                    self.typed = view.folder.clone().unwrap_or_default();
                    self.selected = None;
                }
                self.view = Some(view);
            }
            Ok(Found::Prepared(ModelPreparation::Working { done_bytes, total_bytes })) => {
                self.progress = Some((done_bytes, total_bytes));
                self.next = self.preparing.clone().map(|(model, engine)| Question::Prepare { model, engine });
                self.not_before = Some(now + AGAIN);
            }
            Ok(Found::Prepared(ModelPreparation::Ready { snapshot, already_saved })) => {
                self.progress = None;
                if already_saved {
                    self.message = Some(format!(
                        "This model already has the profile {}. Choose it in a chat.",
                        snapshot.profile.preset.name,
                    ));
                } else {
                    self.to_save = Some(snapshot);
                }
            }
            Ok(Found::Prepared(ModelPreparation::Failed { reason })) | Err(reason) => {
                self.progress = None;
                self.message = Some(reason);
            }
        }
    }
}
