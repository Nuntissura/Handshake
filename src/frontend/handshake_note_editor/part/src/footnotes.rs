//! The footnotes of the note in front, as a list in which they can be changed.

use handshake_note_pane::{Actor, Footnote};
use handshake_page_view::{Act, Area, Block, Look, Page, Wish, Words};

use crate::shown::{button, Note, Press, Shared};

/// The lines of a footnote after the first begin with this.
const INDENT: &str = "    ";

/// The footnotes of a text, each with its own text apart from its label.
pub(crate) fn notes(text: &str, footnotes: &[Footnote]) -> Vec<Note> {
    let note = |one: &Footnote| {
        let place = one.text.clone().and_then(|range| {
            let whole = text.get(range.clone())?;
            let is_named = !one.label.is_empty();
            let inner = if is_named { whole.split_once("]:")?.1.trim_start_matches([' ', '\t']) } else { whole };
            let start = range.end - inner.len();
            let inner = inner.trim_end_matches(['\n', '\r']);
            let lines = inner.split('\n').enumerate().map(|(at, line)| match at {
                0 => line,
                _ => line.strip_prefix(INDENT).or_else(|| line.strip_prefix('\t')).unwrap_or(line),
            });
            Some((start..start + inner.len(), inner.to_owned(), lines.collect::<Vec<_>>().join("\n")))
        });
        let named = one.named.first().or(one.text.as_ref()).map_or(0, |range| range.start);
        Note { number: one.number, label: one.label.clone(), named, text: place }
    };
    footnotes.iter().map(note).collect()
}

/// The text of a footnote as it stands in the note.
pub(crate) fn written(note: &Note, edited: &str) -> String {
    let lines = edited.split('\n').enumerate().map(|(at, line)| match (note.label.is_empty(), at) {
        (_, 0) => line.to_owned(),
        // One in the sentence has one line.
        (true, _) => format!(" {line}"),
        (false, _) if line.trim().is_empty() => format!("\n{line}"),
        (false, _) => format!("\n{INDENT}{line}"),
    });
    lines.collect()
}

pub(crate) struct Footnotes {
    shown: Shared,
    wishes: Vec<Wish>,
}

impl Footnotes {
    pub fn new(shown: Shared) -> Self {
        Self { shown, wishes: Vec::new() }
    }
}

const GO: &str = "notes.footnotes.go-";
const TEXT: &str = "notes.footnotes.text-";

impl Page for Footnotes {
    fn blocks(&self) -> Vec<Block> {
        let shown = self.shown.borrow();
        let mut blocks = vec![Block::Heading(Words::new("Footnotes", Look::Strong))];
        if shown.footnotes.is_empty() {
            blocks.push(Block::Text(Words::new("This note has no footnotes.", Look::Quiet)));
        }
        let mut buttons = vec![button("notes.footnotes.new", "New footnote", None)];
        if !shown.footnotes.is_empty() {
            buttons.push(button("notes.footnotes.renumber", "Number them again", None));
        }
        blocks.push(Block::Buttons(buttons));
        for note in &shown.footnotes {
            let number = note.number;
            let label = match note.label.as_str() {
                "" => format!("{number}, in the sentence"),
                label if label == number.to_string() => number.to_string(),
                label => format!("{number}, named {label}"),
            };
            blocks.push(Block::Buttons(vec![button(&format!("{GO}{number}"), &label, None)]));
            match &note.text {
                Some((_, _, edited)) => blocks.push(Block::Area(Area {
                    id: format!("{TEXT}{number}"),
                    name: format!("Text of footnote {number}"),
                    value: edited.clone(),
                    shown: edited.split('\n').count().clamp(2, 8),
                    ..Area::default()
                })),
                None => blocks.push(Block::Text(Words::new("There is no text for it.", Look::Bad))),
            }
        }
        blocks
    }

    fn act(&mut self, act: Act, by: Actor) -> Result<(), String> {
        let number = |id: &str, kind: &str| id.strip_prefix(kind).and_then(|number| number.parse().ok());
        let press = match act {
            Act::Press(id) if id == "notes.footnotes.new" => return Ok(self.wishes.push(Wish::Run("insert_footnote"))),
            Act::Press(id) if id == "notes.footnotes.renumber" => {
                return Ok(self.wishes.push(Wish::Run("renumber_footnotes")));
            }
            Act::Press(id) => number(&id, GO).map(Press::GoTo),
            Act::Type(id, text) => number(&id, TEXT).map(|number| Press::Write(number, text)),
            _ => None,
        };
        if let Some(press) = press {
            self.shown.borrow_mut().pressed.push((press, by));
        }
        Ok(())
    }

    fn wishes(&mut self) -> Vec<Wish> {
        std::mem::take(&mut self.wishes)
    }
}
