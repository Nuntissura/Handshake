//! What stands above the texts: what is compared, how much changed, and the buttons.

use std::cell::RefCell;
use std::rc::Rc;

use handshake_page_view::{Act, Actor, Block, Button, Look, Page, Words};

/// What a button runs. Each is a command of the shortcuts too.
const BUTTONS: [(&str, &str, &str); 5] = [
    ("previous_change", "Previous", "Go to the previous change"),
    ("next_change", "Next", "Go to the next change"),
    ("compare_inline", "One column", "Show the changes in one column"),
    ("compare_hide_unchanged", "Hide unchanged", "Hide the lines that did not change"),
    ("compare_blanks", "Blanks count", "Lines that differ only in blanks at their start or end are changed"),
];

#[derive(Default)]
pub(crate) struct Shown {
    pub title: String,
    /// Both names of a single pair.
    pub names: Option<(String, String)>,
    /// What is counted, or that it is still being read.
    pub state: String,
    pub added: usize,
    pub taken: usize,
    pub messages: Vec<String>,
    pub has_changes: bool,
    /// Which of the last three buttons are pressed in.
    pub on: [bool; 3],
    pub pressed: Option<&'static str>,
}

pub(crate) struct Top(pub Rc<RefCell<Shown>>);

fn id_of(command: &str) -> String {
    format!("compare.bar.{}", command.replace('_', "-"))
}

impl Page for Top {
    fn blocks(&self) -> Vec<Block> {
        let shown = self.0.borrow();
        if shown.title.is_empty() {
            let text = "Nothing is compared. Choose two files in the tree, or compare the open file with what is saved.";
            let mut blocks = vec![Block::Text(Words::new(text, Look::Quiet))];
            blocks.extend(messages(&shown.messages));
            return blocks;
        }
        let mut words = vec![Words::new(format!("{}  ", shown.title), Look::Strong)];
        if let Some((old, new)) = &shown.names {
            words.push(Words::new(format!("{old} \u{2192} {new}  "), Look::Quiet));
        }
        if shown.added + shown.taken > 0 {
            words.push(Words::new(format!("+{} ", shown.added), Look::Good));
            words.push(Words::new(format!("\u{2212}{}", shown.taken), Look::Bad));
        }
        let mut blocks = vec![Block::Line(words, Some(Words::new(shown.state.clone(), Look::Quiet)))];
        blocks.extend(messages(&shown.messages));
        let button = |(at, (command, label, name)): (usize, &(&str, &str, &str))| Button {
            id: id_of(command),
            label: (*label).to_owned(),
            name: (*name).to_owned(),
            ask: None,
            disabled: (at < 2 && !shown.has_changes).then(|| "Nothing is different.".to_owned()),
            on: at.checked_sub(2).map(|at| shown.on[at]),
        };
        blocks.push(Block::Buttons(BUTTONS.iter().enumerate().map(button).collect()));
        blocks
    }

    fn act(&mut self, act: Act, _: Actor) -> Result<(), String> {
        if let Act::Press(id) = act {
            let command = BUTTONS.iter().map(|(command, ..)| *command).find(|command| id_of(command) == id);
            self.0.borrow_mut().pressed = command;
        }
        Ok(())
    }
}

fn messages(messages: &[String]) -> impl Iterator<Item = Block> + '_ {
    let message = |(at, text): (usize, &String)| Block::Message {
        id: format!("compare.bar.message-{at}"),
        words: Words::new(text.clone(), Look::Bad),
    };
    messages.iter().enumerate().map(message)
}
