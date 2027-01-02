//! Wiki pages: text that the backend makes from blocks, and the notes that a person adds to it.
//!
//! Nobody edits the text itself, because the next rebuild writes it anew. A note counts as saved when the page was read
//! again and holds it. Until then the typed text stays, and a note that is written is never written a second time.

use std::collections::HashMap;

use handshake_app_state_newest::Newest;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub id: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Content {
    pub title: String,
    /// Pages with a type are rebuilt by the project wiki and not one by one.
    pub page_type: Option<String>,
    pub rebuild_status: String,
    pub sources: usize,
    /// Markdown.
    pub text: String,
    pub is_stale: bool,
    pub notes: Vec<Note>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Saving {
    #[default]
    Idle,
    /// Nothing was written.
    Failed(String),
    Writing(String),
    /// Written. The page is read again.
    Reading(Note),
    /// Written, but the page was not read or does not hold it.
    Unread(Note, String),
}

impl Saving {
    /// A note may be written or given up.
    pub fn is_open(&self) -> bool {
        matches!(self, Self::Idle | Self::Failed(_))
    }
}

#[derive(Debug, Default)]
pub struct Page {
    pub content: Option<Content>,
    pub loading: bool,
    /// Why there is no content.
    pub error: Option<String>,
    /// The content is still there.
    pub rebuild_error: Option<String>,
    pub saving: Saving,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    /// A pane shows this page.
    Show(String),
    Reload(String),
    Rebuild(String),
    Save { page: String, text: String },
    /// Only reads, after a note was written and the page could not be read.
    ReadAgain(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
    Read(String),
    Rebuild(String),
    Save { page: String, text: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub number: u64,
    pub workspace: String,
    pub question: Question,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    Content(Content),
    Note(Note),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub number: u64,
    pub result: Result<Found, String>,
}

#[derive(Debug, Clone, Copy)]
pub struct Inputs<'a> {
    pub workspace: &'a str,
    /// The pages that some tab holds. Another page is forgotten, so it is read afresh when it opens again.
    pub open: &'a [String],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum News {
    Saved { page: String, note: Note },
    /// `written` is the note when only the reading failed.
    NotSaved { page: String, written: Option<Note>, error: String },
}

/// Nothing here waits for time. The next update is due when there is an act, an answer or another input.
#[derive(Debug, Default)]
pub struct Update {
    pub asks: Vec<Ask>,
    pub news: Vec<News>,
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Place {
    Content(String),
    Note(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
    Show,
    Rebuild,
    CheckNote,
    Write,
}

#[derive(Debug, Default)]
pub struct Wiki {
    workspace: String,
    pages: HashMap<String, Page>,
    asked: Newest<Place, Reason>,
}

impl Wiki {
    pub fn workspace(&self) -> &str {
        &self.workspace
    }

    pub fn page(&self, id: &str) -> Option<&Page> {
        self.pages.get(id)
    }

    pub fn update(&mut self, inputs: Inputs, acts: Vec<Act>, answers: Vec<Answer>) -> Update {
        let mut update = Update::default();
        if inputs.workspace != self.workspace {
            self.workspace = inputs.workspace.to_owned();
            self.pages.clear();
            self.asked.clear();
            update.changed = true;
        }
        for answer in answers {
            self.take(answer, &mut update);
        }
        for act in acts {
            update.changed = true;
            self.act(act, &mut update);
        }
        self.pages.retain(|id, page| !page.saving.is_open() || inputs.open.contains(id));
        update
    }

    fn act(&mut self, act: Act, update: &mut Update) {
        match act {
            Act::Show(id) if self.pages.contains_key(&id) => {}
            Act::Show(id) | Act::Reload(id) => {
                let page = self.pages.entry(id.clone()).or_default();
                if page.saving.is_open() {
                    page.loading = true;
                    page.error = None;
                    self.ask(Place::Content(id.clone()), Reason::Show, Question::Read(id), update);
                }
            }
            Act::Rebuild(id) => {
                let Some(page) = self.pages.get_mut(&id).filter(|page| page.saving.is_open()) else { return };
                page.loading = true;
                page.rebuild_error = None;
                self.ask(Place::Content(id.clone()), Reason::Rebuild, Question::Rebuild(id), update);
            }
            Act::Save { page: id, text } => {
                let Some(page) = self.pages.get_mut(&id) else { return };
                if page.content.is_some() && page.saving.is_open() && !text.trim().is_empty() {
                    page.saving = Saving::Writing(text.clone());
                    self.ask(Place::Note(id.clone()), Reason::Write, Question::Save { page: id, text }, update);
                }
            }
            Act::ReadAgain(id) => {
                let Some(page) = self.pages.get_mut(&id) else { return };
                if let Saving::Unread(note, _) = &page.saving {
                    page.saving = Saving::Reading(note.clone());
                    self.ask(Place::Content(id.clone()), Reason::CheckNote, Question::Read(id), update);
                }
            }
        }
    }

    fn ask(&mut self, place: Place, reason: Reason, question: Question, update: &mut Update) {
        let number = self.asked.ask(place, reason);
        update.asks.push(Ask { number, workspace: self.workspace.clone(), question });
    }

    fn take(&mut self, answer: Answer, update: &mut Update) {
        let Some((Place::Content(id) | Place::Note(id), reason)) = self.asked.answered(answer.number) else { return };
        let Some(page) = self.pages.get_mut(&id) else { return };
        update.changed = true;
        match (reason, answer.result) {
            (Reason::Write, result) => {
                let Saving::Writing(text) = &page.saving else { return };
                let result = match result {
                    Ok(Found::Note(note)) if note.text == *text => Ok(note),
                    Ok(_) => Err("the backend answered with another note".to_owned()),
                    Err(error) => Err(error),
                };
                match result {
                    Ok(note) => {
                        page.saving = Saving::Reading(note);
                        self.ask(Place::Content(id.clone()), Reason::CheckNote, Question::Read(id), update);
                    }
                    Err(error) => {
                        page.saving = Saving::Failed(error.clone());
                        update.news.push(News::NotSaved { page: id, written: None, error });
                    }
                }
            }
            (Reason::CheckNote, result) => {
                let Saving::Reading(note) = std::mem::take(&mut page.saving) else { return };
                let result = match result {
                    Ok(Found::Content(content)) if content.notes.contains(&note) => Ok(content),
                    Ok(_) => Err("the page does not hold the saved note".to_owned()),
                    Err(error) => Err(error),
                };
                match result {
                    Ok(content) => {
                        page.content = Some(content);
                        update.news.push(News::Saved { page: id, note });
                    }
                    Err(error) => {
                        page.saving = Saving::Unread(note.clone(), error.clone());
                        update.news.push(News::NotSaved { page: id, written: Some(note), error });
                    }
                }
            }
            (_, Ok(Found::Content(content))) => {
                *page = Page { content: Some(content), saving: std::mem::take(&mut page.saving), ..Page::default() };
            }
            (Reason::Rebuild, Err(error)) => {
                page.loading = false;
                page.rebuild_error = Some(error);
            }
            (_, Err(error)) => {
                page.loading = false;
                page.content = None;
                page.error = Some(error);
            }
            (_, Ok(Found::Note(_))) => {}
        }
    }
}
