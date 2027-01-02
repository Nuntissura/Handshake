//! The field for a new name, above the other parts.

use handshake_page_view::{Act, Actor, Block, Button, Command, Field, Look, Page, Wish, Words};
use serde_json::Value;

use crate::languages::Languages;
use crate::problems;

pub(crate) const PART: &str = "rename";
const NAME: &str = "rename.name";
const DO: &str = "rename.do";

pub(crate) struct RenamePage {
    languages: Languages,
    old: String,
    new: String,
    wishes: Vec<Wish>,
}

impl RenamePage {
    pub fn new(languages: Languages) -> Self {
        Self { languages, old: String::new(), new: String::new(), wishes: Vec::new() }
    }

    fn rename(&mut self) -> Result<(), String> {
        let new = self.new.trim();
        if new.is_empty() || new == self.old {
            return Err("Type another name.".to_owned());
        }
        self.languages.rename(new)?;
        // What changes comes there.
        self.wishes = vec![Wish::Hide, Wish::Show(problems::PART)];
        Ok(())
    }
}

impl Page for RenamePage {
    fn person_left(&mut self) {
        self.old.clear();
        self.new.clear();
        self.wishes.clear();
    }

    fn blocks(&self) -> Vec<Block> {
        if self.old.is_empty() {
            return vec![Block::Text(Words::new("Put the cursor in a name in the text first.", Look::Normal))];
        }
        vec![
            Block::Heading(Words::new(format!("Rename {}", self.old), Look::Strong)),
            Block::Field(Field {
                id: NAME.to_owned(),
                name: "New name".to_owned(),
                value: self.new.clone(),
                hint: self.old.clone(),
                error: None,
            }),
            Block::Buttons(vec![Button {
                id: DO.to_owned(),
                label: "Show the Changes".to_owned(),
                name: "Show what the new name changes".to_owned(),
                ask: None,
                disabled: None,
                on: None,
            }]),
        ]
    }

    fn act(&mut self, act: Act, _: Actor) -> Result<(), String> {
        match act {
            Act::Type(id, text) if id == NAME => self.new = text,
            Act::Enter(id) | Act::Press(id) if id == NAME || id == DO => return self.rename(),
            _ => {}
        }
        Ok(())
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }

    fn runs(&self) -> &[&'static str] {
        &["rename_symbol"]
    }

    fn run(&mut self, _: &'static Command, _: Option<&Value>, _: Actor) -> bool {
        let Some(old) = self.languages.begin_rename() else { return false };
        self.new.clone_from(&old);
        self.old = old;
        self.wishes = vec![Wish::Show(PART)];
        true
    }
}
