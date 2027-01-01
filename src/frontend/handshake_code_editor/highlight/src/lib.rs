//! Syntax highlighting and language choice of the code editor, without a screen toolkit.

mod highlighter;
mod highlighting;
pub mod language_mode;
mod span_window;

pub use highlighter::{
    language_id_for_extension, HighlightScope, HighlightSpan, Highlighter, LanguageRegistry,
    SafeLanguage,
};
pub use highlighting::{Highlighting, InitialHighlightFailure, InitialHighlightStatus, Poll};
pub use span_window::SpanWindow;
