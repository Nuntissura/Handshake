//! What typing and the editing commands do to the text and the cursors. Every cursor is treated in one change, so
//! one undo takes it back. A change that does not fit the text is refused as a whole.
//!
//! The host calls [`Typing::type_text`], [`Typing::paste`] and [`Typing::run`] inside its edit of the document,
//! records [`Applied::kind`] in the undo queue and gives [`Applied::edits`] to the colours.

mod apply;
mod case;
mod clipboard;
mod code;
mod command;
mod comment;
mod enter;
mod lines;
mod pairs;
mod settings;
mod tags;

pub use clipboard::copy_text;
pub use command::Command;
pub use settings::{AutoClose, AutoIndent, AutoSurround, Chosen, Rules, TypingSettings};

use document_state::EditKind;
use handshake_code_editor_highlight::{Edit, Language};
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

    /// The white space up to `column`.
    fn to_column(self, column: usize) -> String {
        if self.spaces {
            return " ".repeat(column);
        }
        let width = self.width.max(1);
        "\t".repeat(column / width) + &" ".repeat(column % width)
    }
}

/// The document that is typed in.
pub struct Place<'a> {
    pub buffer: &'a mut TextBuffer,
    pub selections: &'a mut Selections,
    pub language: &'a Language,
    pub indent: Indent,
    /// What a new line starts with here: `\n` or `\r\n`.
    pub line_break: &'static str,
    /// The syntax tree of exactly this text, if there is one. It tells strings and comments from code better than
    /// the marks of the language do, and growing a selection follows it.
    pub tree: Option<&'a Tree>,
}

/// What a command did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Applied {
    /// How many places of the text changed. With 0 the text is the same; the cursors may have moved.
    pub places: usize,
    pub kind: EditKind,
    /// The changes, each made after the one before it, for the colours of the document.
    pub edits: Vec<Edit>,
}

/// The typing state of one document view.
#[derive(Debug, Default)]
pub struct Typing {
    /// Typed text replaces what stands behind the caret (the Insert key).
    pub overtype: bool,
    pub rules: Rules,
    /// Where closing marks stand that were added by themselves. Only those are stepped over.
    closers: Vec<usize>,
    /// The length of the text after the last change made here. Another length means that something else changed it.
    length: usize,
    /// The changes that the running call has made.
    made: Vec<Edit>,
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
        let typed = (characters.next(), characters.next());
        if let (Some('\n' | '\r'), None) = typed {
            let places = self.new_line(place);
            return self.applied(places, EditKind::Other);
        }
        let places = self.with_linked_names(place, |typing, place| match typed {
            (None, _) => 0,
            (Some(typed), None) => typing.type_character(typed, place),
            _ => typing.insert(text, place),
        });
        let kind = if text == " " {
            EditKind::Space
        } else {
            EditKind::Typing
        };
        self.applied(places, kind)
    }

    /// The chosen completion `text`, in place of the word that stands before the caret. Other cursors take it in
    /// place of the same letters; without them it is added there.
    pub fn complete(&mut self, text: &str, place: &mut Place) -> Applied {
        self.check(place);
        let places = self.insert_for_word(text, place);
        self.applied(places, EditKind::Other)
    }

    /// Text from a model, just as it is.
    pub fn insert_text(&mut self, text: &str, place: &mut Place) -> Applied {
        self.check(place);
        let places = self.insert(text, place);
        self.applied(places, EditKind::Other)
    }

    pub fn paste(&mut self, text: &str, place: &mut Place) -> Applied {
        self.check(place);
        let places = self.with_linked_names(place, |typing, place| typing.paste_text(text, place));
        self.applied(places, EditKind::Other)
    }

    /// The selected text was dragged to byte `to`. `copy` leaves it where it was too.
    pub fn drop_selection(&mut self, to: usize, copy: bool, place: &mut Place) -> Applied {
        self.check(place);
        let places = self.move_selection(to, copy, place);
        self.applied(places, EditKind::Other)
    }

    pub fn run(&mut self, command: Command, place: &mut Place) -> Applied {
        self.check(place);
        let deletes = matches!(
            command,
            Command::DeleteLeft
                | Command::DeleteRight
                | Command::DeleteWordLeft
                | Command::DeleteWordRight
                | Command::Cut
        );
        let places = if deletes {
            self.with_linked_names(place, |typing, place| typing.dispatch(command, place))
        } else {
            self.dispatch(command, place)
        };
        let kind = match command {
            Command::DeleteLeft | Command::DeleteWordLeft => EditKind::DeleteLeft,
            Command::DeleteRight | Command::DeleteWordRight => EditKind::DeleteRight,
            _ => EditKind::Other,
        };
        self.applied(places, kind)
    }

    /// Makes a change, and gives the tag at the other end the same name when it was one of the name of a tag.
    fn with_linked_names(
        &mut self,
        place: &mut Place,
        change: impl FnOnce(&mut Self, &mut Place) -> usize,
    ) -> usize {
        let linked = self.linked_names(place);
        let places = change(self, place);
        if let Some(linked) = linked.filter(|_| places > 0) {
            self.rename_partner(&linked, place);
        }
        places
    }

    fn applied(&mut self, places: usize, kind: EditKind) -> Applied {
        let edits = std::mem::take(&mut self.made);
        Applied {
            places,
            kind,
            edits,
        }
    }

    fn check(&mut self, place: &Place) {
        if place.buffer.len_bytes() != self.length {
            self.forget();
            self.length = place.buffer.len_bytes();
        }
    }
}
