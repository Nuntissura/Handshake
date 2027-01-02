//! What helps while typing in the code editor, without a screen.
//!
//! - [`Assist`] belongs to one view of a text: the list of snippets and file paths, and the stops of a snippet.
//!   The view implements [`Editor`], gives it the keys first and draws [`Assist::offered`] under the cursor.
//! - [`Spelling`] is one for the whole window. It checks texts on its own thread and says where the unknown words are;
//!   the text surface draws the marks, which are never part of the text.
//! - [`folder_snippets`] reads the snippets that an opened folder has for itself.

mod assist;
mod folder;
mod offer;
mod spelling;

use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

pub use assist::{Assist, Key, Offers};
pub use document_state::Actor;
pub use folder::folder_snippets;
pub use handshake_code_editor_snippets::{Library, Snippet};
pub use handshake_code_editor_spelling::{Language, OwnWords};
pub use offer::{Item, ItemKind, Offered};
pub use spelling::{Spelling, ToCheck, Unknown};

/// Asks for a drawing, from any thread.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// The view of a text that has the keyboard. All places are bytes in the text.
pub trait Editor {
    /// The file on disk; none for a new one.
    fn file(&self) -> Option<PathBuf>;
    /// The opened folder that the file is in.
    fn folder(&self) -> Option<PathBuf>;
    /// The name that VS Code has for the language at this place, such as `typescriptreact`.
    fn language(&self, at: usize) -> String;
    /// The place is in a comment or a string.
    fn is_quiet(&self, at: usize) -> bool;
    fn text(&self, range: Range<usize>) -> String;
    /// The number of the line from 0, and its bytes without the line break.
    fn line(&self, at: usize) -> (usize, Range<usize>);
    /// The selections from the start of the text to its end; an empty one is a cursor.
    fn selections(&self) -> Vec<Range<usize>>;
    fn select(&mut self, selections: Vec<Range<usize>>);
    /// Changes the text as one step to undo. The places are those before the change, in order, and do not overlap.
    /// [`Assist::edited`] is not called for it.
    fn edit(&mut self, edits: Vec<(Range<usize>, String)>, by: Actor) -> Result<(), String>;
    /// One step of indentation, and the line break.
    fn layout(&self) -> (String, String);
    /// What starts a comment on a line, and what stands around one.
    fn comment_signs(&self, at: usize) -> (String, Option<(String, String)>);
    fn clipboard(&self) -> Option<String>;
}
