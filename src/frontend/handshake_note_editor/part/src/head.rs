//! What stands above the text: the name, whether it is saved, and the views.

use handshake_note_pane::{Actor, View};
use handshake_page_view::{Act, Block, Choice, Look, Page, Wish, Words};

use crate::shown::{button, Press, Shared};

const VIEWS: [(&str, &str, View); 3] = [
    ("notes.head.layout", "Layout", View::Layout),
    ("notes.head.source", "Source", View::Source),
    ("notes.head.reading", "Reading", View::Reading),
];

pub(crate) struct Head {
    shown: Shared,
    wishes: Vec<Wish>,
}

impl Head {
    pub fn new(shown: Shared) -> Self {
        Self { shown, wishes: Vec::new() }
    }
}

impl Page for Head {
    fn blocks(&self) -> Vec<Block> {
        let shown = self.shown.borrow();
        let mut blocks = Vec::new();
        for (at, message) in shown.messages.iter().enumerate() {
            let words = Words::new(message.clone(), Look::Bad);
            blocks.push(Block::Message { id: format!("notes.head.message-{at}"), words });
        }
        if let Some(names) = &shown.closing {
            let words = Words::new(format!("Not saved yet: {}.", names.join(", ")), Look::Strong);
            blocks.push(Block::Message { id: "notes.head.closing".to_owned(), words });
            blocks.push(Block::Buttons(vec![
                button("notes.head.stay", "Stay here", None),
                button("notes.head.copy-unsaved", "Copy the text", None),
                button("notes.head.close-window", "Close without saving", None),
            ]));
        }
        let Some(front) = &shown.front else {
            let words = match (shown.opening, shown.signed_in) {
                (true, _) => "Opening the note.",
                (false, false) => "Notes are kept with your account. Sign in and open a workspace to see them.",
                (false, true) => "No note is open.",
            };
            blocks.push(Block::Text(Words::new(words, Look::Normal)));
            if shown.signed_in && !shown.opening {
                blocks.push(Block::Buttons(vec![
                    button("notes.head.list", "Show the notes", None),
                    button("notes.head.new", "New note", None),
                ]));
            }
            return blocks;
        };
        if shown.notes.len() > 1 {
            blocks.push(Block::Choice(Choice {
                id: "notes.head.notes".to_owned(),
                name: "Open notes".to_owned(),
                options: shown.notes.clone(),
                chosen: shown.at,
            }));
        }
        let saved = Words::new(front.saved.clone(), if front.is_bad { Look::Bad } else { Look::Quiet });
        blocks.push(Block::Line(vec![Words::new(front.title.clone(), Look::Strong)], Some(saved)));
        let mut buttons: Vec<_> =
            VIEWS.iter().map(|(id, label, view)| button(id, label, Some(*view == front.view))).collect();
        buttons.push(button("notes.head.beside", "Reading view beside", Some(front.beside)));
        buttons.push(button("notes.head.footnotes", "Footnotes", Some(front.footnotes)));
        buttons.push(button("notes.head.close", "Close", None));
        blocks.push(Block::Buttons(buttons));
        blocks
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        let press = match act {
            Act::Press(id) => match id.as_str() {
                "notes.head.list" => return Ok(self.wishes.push(Wish::Show(crate::part::LIST))),
                "notes.head.new" => return Ok(self.wishes.push(Wish::Run("new_note"))),
                "notes.head.beside" => Press::Beside,
                "notes.head.footnotes" => Press::Footnotes,
                "notes.head.close" => Press::Close,
                "notes.head.stay" => Press::Stay,
                "notes.head.copy-unsaved" => Press::CopyUnsaved,
                "notes.head.close-window" if by == Actor::Model => {
                    return Err("Only the person at this computer gives up what is not saved.".to_owned());
                }
                "notes.head.close-window" => Press::CloseWindow,
                id => match VIEWS.iter().find(|(button, ..)| *button == id) {
                    Some((_, _, view)) => Press::View(*view),
                    None => return Ok(()),
                },
            },
            Act::Choose(_, note) => Press::Note(note),
            _ => return Ok(()),
        };
        self.shown.borrow_mut().pressed.push((press, by));
        Ok(())
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }
}
