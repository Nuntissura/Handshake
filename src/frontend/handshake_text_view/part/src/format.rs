//! What the person chose for the texts, and formatting when a file is saved and when text is pasted or typed.

use std::ops::Range;
use std::sync::Arc;

use handshake_code_documents::{Actor, TextDocument};
use handshake_text_pane::TextPane;
use handshake_text_view_session::Language;

/// What the person chose for a language.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FormatChoice {
    pub on_save: bool,
    pub on_paste: bool,
    pub on_type: bool,
    /// The kinds of code actions that run when a file is saved, such as `source.organizeImports`, in this order.
    pub actions_on_save: Vec<String>,
}

/// The settings for texts. An error is a mistake in the code of Handshake, and is shown.
pub trait Choices {
    /// Another number than before: something was chosen.
    fn revision(&self) -> u64;

    /// How this text looks and how typing in it behaves, by its language and its path.
    fn dress(&self, pane: &mut TextPane) -> Result<(), String>;

    fn formatting(&self, language: &'static Language) -> Result<FormatChoice, String>;
}

/// Who formats. Nothing here waits: what it changes comes into the document later. It says nothing when a language has
/// nobody who formats it.
pub trait Format {
    /// Carries out these code actions, then formats the whole text if `format`, and then calls `then` on the thread of
    /// the window: always once, also when nothing could be done or it takes too long.
    fn before_save(&self, document: &Arc<TextDocument>, format: bool, actions: Vec<String>, by: Actor, then: Box<dyn FnOnce()>);

    /// This part of the text was pasted.
    fn pasted(&self, document: &Arc<TextDocument>, range: Range<usize>, by: Actor);

    /// This character was typed and stands right before the byte `at`.
    fn typed(&self, document: &Arc<TextDocument>, at: usize, typed: char, by: Actor);
}
