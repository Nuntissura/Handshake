//! How a note looks, line by line, in its three views. It says which bytes are hidden or shown as something else and
//! what the rest looks like; a screen draws that. The text is never changed, and nothing here is stored.

mod callouts;
mod code;
mod folds;
mod look;
mod options;
mod page;
mod row;

pub use callouts::{CalloutType, CalloutTypes, Rgb};
pub use code::CodeColours;
pub use folds::Folds;
pub use handshake_code_editor_highlight::HighlightScope;
pub use options::NoteOptions;
pub use look::{Ground, Look, Tone};
pub use page::{Page, Place};
pub use row::{Check, CodeRow, Embed, FrameLook, Instead, Row, Swatch};

/// How the note is shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum View {
    /// With layout while writing: signs show only at the cursor.
    #[default]
    Layout,
    /// The exact text, with every sign.
    Source,
    /// For reading: no signs, no comments, footnotes at the end.
    Reading,
}
