use std::ops::Range;

use document_state::Actor;
use handshake_code_editor_highlight::Edit;
use handshake_text_mechanics::buffer::TextBuffer;

/// One replacement: the bytes, and the text that they become.
pub type Replacement = (Range<usize>, String);

/// Keeps the text of a document elsewhere with its history, as a note is kept with what others write in it. The document
/// then has no undo of its own. It calls these functions while it is locked, so they do not wait and never call the
/// document.
pub trait Source: Send {
    /// The whole text as it is kept, with everything that [`Source::incoming`] gave.
    fn text(&self) -> String;

    /// The text was changed here. Each replacement is in the text that the one before it made. `joins`: it belongs to
    /// the undo step of the change before it.
    fn changed(&mut self, actor: Actor, what: &str, replacements: Vec<Replacement>, joins: bool);

    /// Takes back the last step of this person. What that does to the text comes through [`Source::incoming`].
    fn undo(&mut self, actor: Actor);

    fn redo(&mut self, actor: Actor);

    /// What came into the text from elsewhere since the last time, and whose it is, in order. Each replacement is in the
    /// text that the one before it made.
    fn incoming(&mut self) -> Vec<(Actor, Vec<Replacement>)>;
}

/// The edits with the text that they put in. `before` and `after` are the texts around all of them.
pub(crate) fn replacements(edits: &[Edit], before: &TextBuffer, after: &TextBuffer) -> Vec<Replacement> {
    let text_of = |at: usize| {
        let edit = &edits[at];
        let mut new = edit.start..edit.new_end;
        for later in &edits[at + 1..] {
            // A later edit in the new text: what this one put in is not in `after` any more.
            if later.start < new.end && later.old_end > new.start {
                return None;
            }
            if later.old_end <= new.start {
                new = new.start - later.old_end + later.new_end..new.end - later.old_end + later.new_end;
            }
        }
        Some((edit.start..edit.old_end, after.byte_slice_to_string(new)))
    };
    if let Some(all) = (0..edits.len()).map(text_of).collect() {
        return all;
    }
    let (before, after) = (before.to_string(), after.to_string());
    let edit = Edit::between(before.as_bytes(), after.as_bytes());
    edit.map(|edit| (edit.start..edit.old_end, after[edit.start..edit.new_end].to_owned())).into_iter().collect()
}
