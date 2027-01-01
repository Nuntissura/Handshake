//! What typing and the editing commands do to the text and the cursors. Every cursor is treated in one change, so
//! one undo takes it back. A change that does not fit the text is refused as a whole.
//!
//! The host calls [`Typing::type_text`], [`Typing::paste`] and [`Typing::run`] inside its edit of the document,
//! and records [`Applied::kind`] in the undo queue.

mod apply;
mod case;
mod clipboard;
mod code;
mod command;
mod comment;
mod enter;
mod lines;
mod pairs;

pub use clipboard::copy_text;
pub use command::Command;

use document_state::EditKind;
use handshake_code_editor_highlight::Language;
use handshake_code_editor_selection::Selections;
use handshake_text_mechanics::buffer::TextBuffer;
use tree_sitter::Tree;

/// How this document is indented.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Indent {
    /// The width of a tab, at least 1.
    pub width: usize,
    /// Spaces instead of tabs.
    pub spaces: bool,
}

impl Indent {
    fn unit(self) -> String {
        if self.spaces {
            " ".repeat(self.width.max(1))
        } else {
            "\t".to_owned()
        }
    }
}

/// The document that is typed in.
pub struct Place<'a> {
    pub buffer: &'a mut TextBuffer,
    pub selections: &'a mut Selections,
    pub language: &'a Language,
    pub indent: Indent,
    /// The syntax tree of exactly this text, if there is one. Only growing a selection reads it.
    pub tree: Option<&'a Tree>,
}

/// What a command did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Applied {
    /// How many places of the text changed. With 0 the text is the same; the cursors may have moved.
    pub places: usize,
    pub kind: EditKind,
}

/// The typing state of one document view.
#[derive(Debug, Default)]
pub struct Typing {
    /// Typed text replaces what stands behind the caret (the Insert key).
    pub overtype: bool,
    /// Where closing marks stand that were added by themselves. Only those are stepped over.
    closers: Vec<usize>,
    /// The length of the text after the last change made here. Another length means that something else changed it.
    length: usize,
}

impl Typing {
    /// Forgets the closing marks that were added. For a text that was replaced by undo, a file or a model.
    pub fn forget(&mut self) {
        self.closers.clear();
    }

    /// Text from the keyboard or from composition.
    pub fn type_text(&mut self, text: &str, place: &mut Place) -> Applied {
        self.check(place);
        let mut characters = text.chars();
        let (places, kind) = match (characters.next(), characters.next()) {
            (None, _) => (0, EditKind::Typing),
            (Some('\n' | '\r'), None) => (self.new_line(place), EditKind::Other),
            (Some(typed), None) => {
                let kind = if typed == ' ' {
                    EditKind::Space
                } else {
                    EditKind::Typing
                };
                (self.type_character(typed, place), kind)
            }
            _ => (self.insert(text, place), EditKind::Typing),
        };
        Applied { places, kind }
    }

    pub fn paste(&mut self, text: &str, place: &mut Place) -> Applied {
        self.check(place);
        Applied {
            places: self.paste_text(text, place),
            kind: EditKind::Other,
        }
    }

    /// The selected text was dragged to byte `to`. `copy` leaves it where it was too.
    pub fn drop_selection(&mut self, to: usize, copy: bool, place: &mut Place) -> Applied {
        self.check(place);
        Applied {
            places: self.move_selection(to, copy, place),
            kind: EditKind::Other,
        }
    }

    pub fn run(&mut self, command: Command, place: &mut Place) -> Applied {
        self.check(place);
        let places = self.dispatch(command, place);
        let kind = match command {
            Command::DeleteLeft | Command::DeleteWordLeft => EditKind::DeleteLeft,
            Command::DeleteRight | Command::DeleteWordRight => EditKind::DeleteRight,
            _ => EditKind::Other,
        };
        Applied { places, kind }
    }

    fn check(&mut self, place: &Place) {
        if place.buffer.len_bytes() != self.length {
            self.forget();
            self.length = place.buffer.len_bytes();
        }
    }
}
