use handshake_page_view::{Block, Button, Card, Field, Look, Words};
use handshake_shortcuts::{Row, NAMES};

use crate::state::{by_person, same, Open, State};
use crate::ID;

pub const SEARCH: &str = "settings.shortcuts.search";
pub const PRESS_TO_SEARCH: &str = "settings.shortcuts.press-to-search";
pub const WHEN: &str = "settings.shortcuts.open.when";
pub const TAKE_WHEN: &str = "settings.shortcuts.open.take-when";
pub const CHANGE: &str = "settings.shortcuts.open.change";
pub const ADD: &str = "settings.shortcuts.open.add";
pub const REMOVE: &str = "settings.shortcuts.open.remove";
pub const RESET: &str = "settings.shortcuts.open.reset";
pub const CLOSE: &str = "settings.shortcuts.open.close";
pub const TAKE: &str = "settings.shortcuts.pressing.take";
pub const STOP: &str = "settings.shortcuts.pressing.stop";

/// The id of each line: its command, and a number when the command has more lines.
pub fn ids(rows: &[Row]) -> impl Iterator<Item = String> + '_ {
    let mut number = 0;
    rows.iter().enumerate().map(move |(index, row)| {
        number = if index > 0 && rows[index - 1].command == row.command { number + 1 } else { 1 };
        format!("{ID}.row.{}.{number}", row.command.name.replace('_', "-").to_lowercase())
    })
}

/// The id of the button that opens a line.
pub fn opens(row: &str) -> String {
    format!("{row}.open")
}

pub fn blocks(state: &State) -> Vec<Block> {
    let mut blocks = vec![
        Block::Heading(Words::new("Shortcuts", Look::Strong)),
        Block::Field(Field {
            id: SEARCH.to_owned(),
            name: "Search shortcuts".to_owned(),
            value: state.search.clone(),
            hint: "A command, keys or a place, or \"Ctrl+K\" between quotes for exactly these keys".to_owned(),
            error: None,
        }),
        Block::Buttons(vec![button(PRESS_TO_SEARCH, "Search by pressing keys")]),
    ];
    if state.open.is_none() {
        pressing(state, &mut blocks);
    }
    blocks.extend(
        state.problems().into_iter().map(|problem| Block::Text(Words::new(problem, Look::Bad))),
    );
    let double = state.double_uses();
    let count = match state.rows.len() {
        0 => "No shortcut found.".to_owned(),
        1 => "1 shortcut".to_owned(),
        count => format!("{count} shortcuts"),
    };
    blocks.push(Block::Message { id: format!("{ID}.count"), words: Words::new(count, Look::Quiet) });
    for (row, id) in state.rows.iter().zip(ids(&state.rows)) {
        let others = double.iter().filter_map(|(one, other)| {
            if same(one, row) {
                Some(other)
            } else {
                same(other, row).then_some(one)
            }
        });
        blocks.push(line(state, row, id, others));
    }
    blocks
}

fn line<'a>(state: &State, row: &Row, id: String, others: impl Iterator<Item = &'a Row>) -> Block {
    let keys = row.keys.as_ref().map_or_else(|| "No keys".to_owned(), ToString::to_string);
    let title = vec![Words::new(row.command.title, Look::Normal)];
    let mut blocks = vec![Block::Line(title, Some(Words::new(keys.clone(), Look::Code)))];
    let when = row.when.to_string();
    let mut value = keys;
    let mut small = Vec::new();
    if !when.is_empty() {
        value.push_str(&format!(", only when {when}"));
        small.push(Words::new(format!("Only when {when}"), Look::Small));
    }
    if by_person(row) {
        value.push_str(", set by you");
        small.push(Words::new("Set by you", Look::Small));
    }
    if let Some(keys) = state.start_keys(row) {
        value.push_str(&format!(", at the start {keys}"));
        small.push(Words::new(format!("At the start: {keys}"), Look::Small));
    }
    if !small.is_empty() {
        blocks.push(Block::Line(small, None));
    }
    for other in others {
        let text = also(other);
        value.push_str(&format!(". {text}"));
        blocks.push(Block::Text(Words::new(text, Look::Bad)));
    }
    match &state.open {
        Some(open) if same(&open.row, row) => opened(state, open, &mut blocks),
        _ => blocks.push(Block::Buttons(vec![Button {
            name: format!("Change the shortcut of {}", row.command.title),
            ..button(&opens(&id), "Change")
        }])),
    }
    Block::Card(Card { id, name: row.command.title.to_owned(), value, blocks })
}

fn also(other: &Row) -> String {
    let when = other.when.to_string();
    let place = if when.is_empty() { String::new() } else { format!(" when {when}") };
    format!("The same keys are used by {}{place}.", other.command.title)
}

fn opened(state: &State, open: &Open, blocks: &mut Vec<Block>) {
    if state.pressing.is_some() {
        return pressing(state, blocks);
    }
    let mut buttons = vec![button(CHANGE, if open.row.keys.is_some() { "Press other keys" } else { "Press the keys" })];
    if open.row.keys.is_some() {
        buttons.push(button(ADD, "Add a second shortcut"));
        buttons.push(button(REMOVE, "Take the keys away"));
    }
    if state.changed(&open.row) {
        buttons.push(button(RESET, "Put back"));
    }
    buttons.push(button(CLOSE, "Close"));
    blocks.push(Block::Buttons(buttons));
    blocks.push(Block::Field(Field {
        id: WHEN.to_owned(),
        name: "Only when".to_owned(),
        value: open.when.clone(),
        hint: "Everywhere. For example: editorTextFocus && !editorReadonly".to_owned(),
        error: open.problem(),
    }));
    if open.when != open.row.when.to_string() && open.row.keys.is_some() {
        blocks.push(Block::Buttons(vec![button(TAKE_WHEN, "Use this condition")]));
    }
    let last = open.when.rsplit(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or_default().to_lowercase();
    for (name, meaning) in NAMES.iter().filter(|(name, _)| !last.is_empty() && name.to_lowercase().contains(&last)) {
        blocks.push(Block::Line(vec![Words::new(*name, Look::Code), Words::new(*meaning, Look::Small)], None));
    }
}

fn pressing(state: &State, blocks: &mut Vec<Block>) {
    let Some(pressing) = &state.pressing else { return };
    let text = match &pressing.keys {
        None => "Press the keys. Escape stops.".to_owned(),
        Some(keys) => format!("{keys}. Enter takes it, Escape stops, and one more key makes a shortcut of two."),
    };
    blocks.push(Block::Message { id: format!("{ID}.pressing"), words: Words::new(text, Look::Busy) });
    for other in state.in_the_way() {
        blocks.push(Block::Text(Words::new(also(&other), Look::Bad)));
    }
    let mut buttons = Vec::new();
    if pressing.keys.is_some() {
        buttons.push(button(TAKE, "Take these keys"));
    }
    buttons.push(button(STOP, "Stop"));
    blocks.push(Block::Buttons(buttons));
}

fn button(id: &str, label: &str) -> Button {
    Button { id: id.to_owned(), label: label.to_owned(), name: label.to_owned(), ask: None, disabled: None, on: None }
}
