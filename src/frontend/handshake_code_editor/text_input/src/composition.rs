use std::ops::Range;

/// One step of an input method's composition for the focused editor. A composition that showed text ends in one
/// `Commit` or one `Cancel`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Composition {
    Enabled,
    /// The text so far, and the marked part of it in bytes if the input method says so.
    Preedit {
        text: String,
        cursor: Option<Range<usize>>,
    },
    Commit(String),
    Cancel,
    Disabled,
}

/// The composed text that an editor shows at its caret. It is never part of the document.
#[derive(Clone, Debug, Default)]
pub struct Preedit {
    text: String,
}

impl Preedit {
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Follows the composition. Returns the text to insert, only for a commit with text.
    pub fn apply(&mut self, step: Composition) -> Option<String> {
        self.text.clear();
        match step {
            Composition::Preedit { text, .. } => {
                self.text = text;
                None
            }
            Composition::Commit(text) => Some(text).filter(|text| !text.is_empty()),
            Composition::Enabled | Composition::Cancel | Composition::Disabled => None,
        }
    }
}
