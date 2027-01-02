//! What stands above the text when something has to be said or decided.

use std::cell::RefCell;
use std::rc::Rc;

use handshake_code_documents::{FileInfo, Outside, State};
use handshake_page_view::{Act, Actor, Block, Button, Look, Page, Words};

/// What a button of the bar asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Choice {
    KeepMine,
    TakeTheirs,
    Later,
    SaveAndClose,
    CloseAnyway,
    Stay,
}

impl Choice {
    const ALL: [Self; 6] =
        [Self::KeepMine, Self::TakeTheirs, Self::Later, Self::SaveAndClose, Self::CloseAnyway, Self::Stay];

    fn id(self) -> &'static str {
        match self {
            Self::KeepMine => "text.bar.keep-mine",
            Self::TakeTheirs => "text.bar.take-theirs",
            Self::Later => "text.bar.later",
            Self::SaveAndClose => "text.bar.save-and-close",
            Self::CloseAnyway => "text.bar.close-anyway",
            Self::Stay => "text.bar.stay",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::KeepMine => "Save my text",
            Self::TakeTheirs => "Take the file's text",
            Self::Later => "Decide later",
            Self::SaveAndClose => "Save and close",
            Self::CloseAnyway => "Close without saving",
            Self::Stay => "Stay here",
        }
    }
}

/// What the bar shows, and which button was pressed.
#[derive(Default)]
pub(crate) struct Shown {
    pub file: Option<FileInfo>,
    /// The names of the unsaved files that were asked to close, or that keep the window open.
    pub closing: Option<Vec<String>>,
    /// Why something that was asked did not happen.
    pub refused: Option<String>,
    pub pressed: Option<(Choice, Actor)>,
}

impl Shown {
    fn choices(&self) -> &'static [Choice] {
        if self.closing.is_some() {
            return &[Choice::SaveAndClose, Choice::CloseAnyway, Choice::Stay];
        }
        match self.file.as_ref().and_then(|file| file.outside) {
            Some(Outside::Changed) => &[Choice::KeepMine, Choice::TakeTheirs, Choice::Later],
            Some(Outside::Gone) => &[Choice::KeepMine, Choice::Later],
            None => &[],
        }
    }

    /// What the person is told, beside the name.
    fn messages(&self) -> Vec<String> {
        let mut messages = Vec::new();
        if let Some(names) = &self.closing {
            messages.push(format!("Not saved: {}. What is not saved is lost when it closes.", names.join(", ")));
        } else if let Some(file) = &self.file {
            match file.outside {
                Some(Outside::Changed) => {
                    messages.push("Another program changed this file, and your text here is not saved.".to_owned());
                }
                Some(Outside::Gone) => messages.push("This file is gone. Saving makes it again.".to_owned()),
                None => {}
            }
            if let State::NotRead(why) = &file.state {
                messages.push(format!("This file could not be read: {why}"));
            }
            messages.extend(file.problem.as_ref().map(|why| format!("Not saved: {why}")));
        }
        if self.file.is_none() && self.closing.is_none() {
            messages.push("No file is open.".to_owned());
        }
        messages.extend(self.refused.clone());
        messages
    }

    pub fn asks(&self) -> bool {
        !self.choices().is_empty()
    }
}

pub(crate) struct Bar(pub Rc<RefCell<Shown>>);

impl Page for Bar {
    fn blocks(&self) -> Vec<Block> {
        let shown = self.0.borrow();
        let mut blocks = Vec::new();
        for (at, message) in shown.messages().into_iter().enumerate() {
            let is_quiet = shown.closing.is_some() || (shown.file.is_none() && shown.refused.is_none());
            let words = Words::new(message, if is_quiet { Look::Normal } else { Look::Bad });
            blocks.push(Block::Message { id: format!("text.bar.message-{at}"), words });
        }
        let button = |choice: &Choice| Button {
            id: choice.id().to_owned(),
            label: choice.label().to_owned(),
            name: choice.label().to_owned(),
            ask: None,
            disabled: None,
            on: None,
        };
        if shown.asks() {
            blocks.push(Block::Buttons(shown.choices().iter().map(button).collect()));
        }
        blocks
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        if let Act::Press(id) = act {
            let choice = Choice::ALL.into_iter().find(|choice| choice.id() == id);
            self.0.borrow_mut().pressed = choice.map(|choice| (choice, by));
        }
        Ok(())
    }
}
