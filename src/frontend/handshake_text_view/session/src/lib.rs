//! An open text and the views of it, without a screen.
//!
//! - [`TextDocument`]: the text with its undo, colours, marks and form. One for each open file or note, in an `Arc` that
//!   all its views share; every method may be called from any thread.
//! - [`TextView`]: the cursors of one pane, and which rows it shows.
//! - [`Assist`]: what snippets, completion, spelling and notes implement to take part in the typing.

mod assist;
mod brackets;
mod document;
mod folds;
mod history;
mod marks;
mod rows;
mod path_above;
mod several;
mod source;
mod view;

pub use assist::{
    Above, Assist, Behind, Between, Extra, Extras, Icon, LineSign, List, ListEntry, Peek, SignLook, Tip, Tone,
};
pub use brackets::Bracket;
pub use document::{Change, Refused, TextDocument};
pub use marks::{Mark, MarkKind};
pub use rows::Row;
pub use path_above::{PathAbove, Stand, Step, Steps};
pub use several::Several;
pub use source::{Replacement, Source};
pub use view::{TextView, Wrap};

pub use document_state::file_meta::Eol;
pub use document_state::Actor;
pub use handshake_code_editor_highlight::{Edit, HighlightScope, HighlightSpan, Language, Quiet};
pub use handshake_code_editor_text_input::Composition;
pub use handshake_code_editor_typing::{Indent, Rules};
pub use handshake_code_structure::folding::{FoldRegion, FoldSet};
pub use handshake_text_mechanics::buffer::TextBuffer;
pub use handshake_text_mechanics::cursor::{Cursor, CursorSet};
