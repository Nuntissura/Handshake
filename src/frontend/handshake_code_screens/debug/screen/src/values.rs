//! Values of a program as rows of a list.

use std::hash::{DefaultHasher, Hash, Hasher};

use handshake_code_programs::debug::{Children, Node, SessionState};
use handshake_page_view::{Ask, Button, Look, Row, Words};

/// Longer texts are not laid out; they are cut with a sign.
const LONGEST: usize = 400;
/// Deeper than a person opens by hand.
const DEEPEST: u8 = 60;

/// One line of at most [`LONGEST`] characters.
pub(crate) fn cut(text: &str) -> String {
    match text.char_indices().nth(LONGEST) {
        Some((end, _)) => format!("{}\u{2026}", &text[..end]),
        None => text.to_owned(),
    }
}

fn one_line(text: &str) -> String {
    cut(&text.replace(['\r', '\n'], " "))
}

/// The same for the same value, so that a button never means another one.
pub(crate) fn number(node: &str) -> String {
    let mut hasher = DefaultHasher::new();
    node.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Rows with the value that each one shows.
#[derive(Default)]
pub(crate) struct ValueRows {
    pub rows: Vec<Row>,
    pub nodes: Vec<String>,
}

impl ValueRows {
    /// The value `id` and everything that is open below it. `change` is the start of the ids of the buttons that change a
    /// value, when that can be done now.
    pub fn add(&mut self, state: &SessionState, id: &str, level: u8, change: Option<&str>) {
        let Some(node) = state.values.get(id) else { return };
        self.nodes.push(id.to_owned());
        self.rows.push(row(node, id, level, change));
        let below = match &node.children {
            Children::Open(below) if level < DEEPEST => below,
            Children::Failed(why) => {
                self.nodes.push(id.to_owned());
                self.rows.push(Row { words: vec![Words::new(one_line(why), Look::Bad)], level: level + 1, ..Row::default() });
                return;
            }
            _ => return,
        };
        for child in below {
            self.add(state, child, level + 1, change);
        }
    }
}

fn row(node: &Node, id: &str, level: u8, change: Option<&str>) -> Row {
    let sign = match &node.children {
        Children::None if node.lazy => "\u{25B8} ",
        Children::None => "   ",
        Children::Closed | Children::Failed(_) => "\u{25B8} ",
        Children::Loading => "\u{2026} ",
        Children::Open(_) => "\u{25BE} ",
    };
    let mut words = vec![Words::new(format!("{sign}{}", one_line(&node.name)), Look::Normal)];
    if let Some(why) = &node.error {
        words.push(Words::new(format!("  {}", one_line(why)), Look::Bad));
    } else if !node.value.is_empty() {
        // A value that changed since the last stop stands out.
        words.push(Words::new(format!("  {}", one_line(&node.value)), if node.changed { Look::Busy } else { Look::Code }));
    }
    if let Some(kind) = &node.type_name {
        words.push(Words::new(format!("  {}", one_line(kind)), Look::Small));
    }
    let can = level > 0 && !node.read_only && node.error.is_none() && !node.value.is_empty();
    let button = change.filter(|_| can).map(|start| Button {
        id: format!("{start}{}", number(id)),
        label: "Change".to_owned(),
        name: format!("Change {}", node.name),
        ask: Some(Ask::Text { question: format!("The new value of {}", node.name), hint: one_line(&node.value) }),
        disabled: None,
        on: None,
    });
    Row { words, level, button, ..Row::default() }
}
