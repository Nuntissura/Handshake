//! One view of a note in an area of a part: [`NotePane`] draws it in one of its three views, and takes typed and composed
//! text, the pointer, commands and what assistive tools ask. What a line looks like is worked out in
//! `handshake_note_presentation`, what a command does to the text in `handshake_note_editing`. The part that holds the
//! pane opens the note; the text and its history are those of the [`TextDocument`].

mod access;
mod choose;
mod commands;
mod draw;
mod embeds;
mod line;
mod links;
mod on;
mod pane;
mod rows;

pub use commands::COMMANDS;
pub use handshake_note_presentation::{CalloutType, NoteOptions, View};
pub use handshake_note_structure::Footnote;
pub use handshake_text_view_session::{Actor, TextDocument};
pub use handshake_rich_editor_embed_loading as embed_loading;
pub use links::{Followed, LinkKind};
pub use pane::NotePane;
