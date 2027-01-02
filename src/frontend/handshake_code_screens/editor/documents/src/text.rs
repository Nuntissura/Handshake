//! What saving needs of the text of a document. The text itself, with its undo and its colours, is not here.

use std::any::Any;
use std::ops::Range;

/// The text of one open file, shared by all views of it. Its functions are called from any thread, and never call
/// [`OpenFiles`](crate::OpenFiles) themselves.
pub trait Text: Any + Send + Sync {
    /// A number for the text as it is now. The same number means the same text: an undo back to the saved text gives the
    /// number of the saved text again.
    fn version(&self) -> u64;

    /// The text and its number, taken together.
    fn read(&self) -> (String, u64);

    /// Changes these places of the text with this number, as one step for undo. Gives the new number; `None` when the
    /// text is another one by now.
    fn change(&self, version: u64, what: &'static str, edits: Vec<(Range<usize>, String)>) -> Option<u64>;

    /// Another program wrote this into the file. Gives the new number; `None` when the text is another one by now.
    fn reload(&self, version: u64, text: &str) -> Option<u64>;

    /// Where the cursors are. A save that comes by itself leaves the spaces in their lines.
    fn cursors(&self) -> Vec<usize>;
}
