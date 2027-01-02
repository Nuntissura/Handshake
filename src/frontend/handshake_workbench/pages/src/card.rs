//! One message on a page, and what its buttons do.

use std::time::SystemTime;

use handshake_messages::{Id, Message, Messages, Weight};
use handshake_page_view::{Ask, Bar, Block, Button, Card, Look, Words};

pub(crate) enum Pressed {
    Away(Id),
    Command(Id, &'static str),
}

/// What a button of a [`card`] is for.
pub(crate) fn pressed(messages: &Messages, start: &str, id: &str) -> Option<Pressed> {
    let (number, what) = id.strip_prefix(start)?.split_once('.')?;
    let id = Id(number.parse().ok()?);
    if what == "away" {
        return Some(Pressed::Away(id));
    }
    let button: usize = what.strip_prefix("do-")?.parse().ok()?;
    messages.get(id)?.buttons.get(button).map(|button| Pressed::Command(id, button.command))
}

fn ago(at: SystemTime) -> String {
    let minutes = at.elapsed().map_or(0, |time| time.as_secs() / 60);
    match (minutes, minutes / 60) {
        (0, _) => "just now".to_owned(),
        (1, _) => "a minute ago".to_owned(),
        (minutes, 0) => format!("{minutes} minutes ago"),
        (_, 1) => "an hour ago".to_owned(),
        (_, hours) => format!("{hours} hours ago"),
    }
}

pub(crate) fn button(id: String, label: &str, name: String, ask: Option<Ask>) -> Button {
    Button { id, label: label.to_owned(), name, ask, disabled: None, on: None }
}

/// One message with its buttons. `start` begins its ids, `away` is the word on the button that takes it away.
pub(crate) fn card(message: &Message, start: &str, away: &str) -> Block {
    let id = format!("{start}{}", message.id.0);
    let (look, weight) = match message.weight {
        Weight::Info => (Look::Strong, ""),
        Weight::Warning => (Look::Busy, "Warning. "),
        Weight::Error => (Look::Bad, "Error. "),
    };
    let times = if message.times > 1 { format!(", {} times", message.times) } else { String::new() };
    let when = format!("{}{times}", ago(message.at));
    let mut blocks = vec![
        Block::Line(vec![Words::new(&message.from, look)], Some(Words::new(when, Look::Small))),
        // Read aloud when it comes up.
        Block::Message { id: format!("{id}.text"), words: Words::new(format!("{weight}{}", message.text), Look::Normal) },
    ];
    if let Some(part) = message.part {
        let text = format!("{:.0} %", part * 100.0);
        blocks.push(Block::Bar(Bar { id: format!("{id}.part"), name: message.text.clone(), text, part }));
    }
    let numbered = message.buttons.iter().enumerate();
    let mut buttons: Vec<Button> =
        numbered.map(|(at, known)| button(format!("{id}.do-{at}"), &known.label, known.label.clone(), None)).collect();
    if message.part.is_none() {
        buttons.push(button(format!("{id}.away"), away, format!("{away}: {}", message.text), None));
    }
    blocks.push(Block::Buttons(buttons));
    let value = format!("{weight}{}", message.text);
    Block::Card(Card { id, name: message.from.clone(), value, blocks })
}
