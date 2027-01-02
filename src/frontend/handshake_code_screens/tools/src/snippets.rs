//! The list of snippets to insert.

use std::rc::Rc;

use handshake_code_editor_quick_open::best;
use handshake_code_editor_snippets::Snippet;
use handshake_page_view::{Act, Actor, Block, Field, List, Look, Page, Row, Wish, Words};
use handshake_shell_part::shortcuts::Command;
use serde_json::Value;

pub const PART: &str = "insert-snippet";
const NAME: &str = "insert-snippet.name";
const SNIPPETS: &str = "insert-snippet.snippets";
const MOST: usize = 200;

/// The code editor that has the cursor.
pub trait Target {
    /// The snippets for the language at the cursor.
    fn snippets(&self) -> Vec<Snippet>;
    /// Inserts it at every cursor and selects its first stop.
    fn insert(&mut self, snippet: &Snippet, by: Actor) -> Result<(), String>;
}

pub struct InsertSnippet {
    target: Box<dyn Target>,
    typed: String,
    selected: usize,
    wishes: Vec<Wish>,
}

fn snippet_row(snippet: &Snippet) -> Row {
    let about = if snippet.description.is_empty() { &snippet.body } else { &snippet.description };
    let words = vec![
        Words::new(snippet.prefixes.first().cloned().unwrap_or_default(), Look::Code),
        Words::new(format!("  {}", snippet.name), Look::Normal),
        Words::new(format!("  {}", about.lines().next().unwrap_or_default()), Look::Quiet),
    ];
    Row { words, ..Row::default() }
}

impl InsertSnippet {
    pub fn new(target: Box<dyn Target>) -> Self {
        Self { target, typed: String::new(), selected: 0, wishes: Vec::new() }
    }

    fn fitting(&self) -> Vec<Snippet> {
        let all = self.target.snippets();
        let text = |snippet: &Snippet| {
            format!("{} {} {}", snippet.prefixes.join(" "), snippet.name, snippet.description)
        };
        let texts: Vec<String> = all.iter().map(text).collect();
        let first = |text: &str| 0..text.find(' ').unwrap_or(text.len());
        best(&texts, first, &self.typed, MOST).into_iter().map(|found| all[found.index].clone()).collect()
    }
}

impl Page for InsertSnippet {
    fn blocks(&self) -> Vec<Block> {
        let fitting = self.fitting();
        let count = fitting.len();
        vec![
            Block::Field(Field {
                id: NAME.to_owned(),
                name: "Snippet".to_owned(),
                value: self.typed.clone(),
                hint: "Part of its name".to_owned(),
                error: (count == 0).then(|| "No snippet fits here.".to_owned()),
            }),
            Block::List(List {
                id: SNIPPETS.to_owned(),
                name: "Snippets".to_owned(),
                rows: count,
                selected: count.checked_sub(1).map(|last| self.selected.min(last)),
                shown: 0,
                field: Some(NAME.to_owned()),
                row: Rc::new(move |row| fitting.get(row).map_or_else(Row::default, snippet_row)),
            }),
        ]
    }

    fn person_left(&mut self) {
        (self.typed, self.selected) = (String::new(), 0);
        self.wishes.clear();
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        match act {
            Act::Type(id, text) if id == NAME => {
                self.typed = text;
                self.selected = 0;
            }
            Act::Move(id, row) if id == SNIPPETS => self.selected = row,
            Act::Pick(id, row) if id == SNIPPETS => {
                if let Some(snippet) = self.fitting().get(row) {
                    self.target.insert(snippet, by)?;
                    self.typed.clear();
                    self.selected = 0;
                    self.wishes.push(Wish::Hide);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn runs(&self) -> &[&'static str] {
        &["insert_snippet"]
    }

    fn run(&mut self, command: &'static Command, _args: Option<&Value>, _by: Actor) -> bool {
        let is_own = command.name == "insert_snippet";
        if is_own {
            self.typed.clear();
            self.selected = 0;
            self.wishes.extend([Wish::Show(PART), Wish::Focus(NAME.to_owned())]);
        }
        is_own
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }
}
