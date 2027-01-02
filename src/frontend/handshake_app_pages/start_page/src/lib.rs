//! The choice of the page that opens at the start.

use handshake_app_state_start_page::StartPage;
use handshake_page_view::{Act, Actor, Block, Choice, Look, Page, Words};

const ID: &str = "settings.tabs-and-windows.start-page";

/// Reads and stores the choice of the person. A model's choice comes with it, for the settings to refuse.
pub trait Kept {
    fn now(&self) -> StartPage;
    fn keep(&mut self, page: &StartPage, by: Actor) -> Result<(), String>;
}

pub struct StartPageChoice(Box<dyn Kept>);

impl StartPageChoice {
    pub fn new(kept: Box<dyn Kept>) -> Self {
        Self(kept)
    }

    /// A note that was chosen elsewhere stands in the list as well.
    fn pages(&self) -> (Vec<StartPage>, usize) {
        let now = self.0.now();
        let mut pages = StartPage::CHOICES.to_vec();
        let chosen = pages.iter().position(|page| *page == now).unwrap_or_else(|| {
            pages.push(now);
            pages.len() - 1
        });
        (pages, chosen)
    }
}

impl Page for StartPageChoice {
    fn blocks(&self) -> Vec<Block> {
        let (pages, chosen) = self.pages();
        vec![
            Block::Heading(Words::new("Page at the start", Look::Strong)),
            Block::Text(Words::new("What Handshake opens when it starts.", Look::Normal)),
            Block::Choice(Choice {
                id: ID.to_owned(),
                name: "Page at the start".to_owned(),
                options: pages.iter().map(|page| page.label().to_owned()).collect(),
                chosen,
            }),
        ]
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        let Act::Choose(id, number) = act else { return Ok(()) };
        match self.pages().0.get(number).filter(|_| id == ID) {
            Some(page) => self.0.keep(page, by),
            None => Ok(()),
        }
    }
}
