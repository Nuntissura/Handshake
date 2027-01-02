//! What the pages have in common.

use handshake_app_state_settings_host::{By, SettingsHost};
use handshake_page_view::{Actor, Ask, Block, Button, Look, Words};
use handshake_settings_values::LeftOut;

pub fn by(actor: Actor) -> By {
    match actor {
        Actor::Person => By::Person,
        Actor::Model => By::Model,
    }
}

pub fn button(id: String, label: &str, name: String, ask: Option<Ask>) -> Button {
    Button { id, label: label.to_owned(), name, ask, disabled: None, on: None }
}

pub fn text(words: impl Into<String>, look: Look) -> Block {
    Block::Text(Words::new(words, look))
}

/// While the settings of the person are not there, this stands instead of the page. `again` is the id of the button
/// that tries once more.
pub fn not_loaded(host: &SettingsHost, message: &str, again: &str) -> Option<Vec<Block>> {
    if host.is_loaded() {
        return None;
    }
    let words = match host.problem() {
        Some(problem) => Words::new(format!("Your settings are not there: {problem}"), Look::Bad),
        None => Words::new("Your settings are there after you sign in.", Look::Quiet),
    };
    let mut blocks = vec![Block::Message { id: message.to_owned(), words }];
    if host.problem().is_some() {
        blocks.push(Block::Buttons(vec![button(again.to_owned(), "Try again", "Load the settings again".to_owned(), None)]));
    }
    Some(blocks)
}

/// One line for each.
pub fn left_out(list: &[LeftOut]) -> impl Iterator<Item = Block> + '_ {
    list.iter().map(|left| text(format!("{}: {}", left.what, left.why), Look::Small))
}
