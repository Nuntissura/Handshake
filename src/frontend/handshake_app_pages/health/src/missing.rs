use std::cell::RefCell;
use std::rc::Rc;

use handshake_app_state_health::Program;
use handshake_page_view::{Act, Actor, Block, Look, Page, Wish};

use crate::health::{button, card, heading, show_program, words};

const LATER: &str = "missing-programs.later";
const PROGRAM: &str = "missing-programs.program.";

/// The message that programs are missing, which ones, and what to do. The app shows it only when there are any.
pub struct MissingPrograms {
    programs: Rc<RefCell<Vec<Program>>>,
    wishes: Vec<Wish>,
}

impl MissingPrograms {
    /// The app puts the programs here once it has looked.
    pub fn new(programs: Rc<RefCell<Vec<Program>>>) -> Self {
        Self { programs, wishes: Vec::new() }
    }
}

impl Page for MissingPrograms {
    fn blocks(&self) -> Vec<Block> {
        let programs = self.programs.borrow();
        let text = match programs.as_slice() {
            [program] => format!("Handshake needs {}, and it is not in order.", program.name),
            programs => format!("Handshake needs {} programs that are not in order.", programs.len()),
        };
        let mut blocks = vec![
            heading("Programs are missing"),
            Block::Message { id: "missing-programs.summary".to_owned(), words: words(&text, Look::Normal) },
        ];
        blocks.extend(programs.iter().map(|program| card(program, PROGRAM)));
        blocks.push(Block::Buttons(vec![button(LATER, "Later")]));
        blocks
    }

    fn act(&mut self, act: Act, _by: Actor) -> Result<(), String> {
        let Act::Press(id) = act else { return Ok(()) };
        if id == LATER {
            self.wishes.push(Wish::Hide);
        } else if let Some(program) = id.strip_prefix(PROGRAM) {
            self.wishes.extend([Wish::Hide, show_program(program.to_owned())]);
        }
        Ok(())
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }
}
