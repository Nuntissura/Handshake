//! Syntax highlighting and language choice of the code editor, without a screen toolkit.

mod grammars;
mod highlighter;
mod highlighting;
pub mod language_mode;
mod languages;
mod moving;
mod quiet;
mod registry;
mod scan;
mod span_window;
mod textmate;
mod worker;

pub use highlighter::{HighlightScope, HighlightSpan, Highlighter};
pub use highlighting::{Highlighting, InitialHighlightFailure, InitialHighlightStatus, Poll};
pub use languages::{Comments, Deeper, Language, Tags};
pub use moving::Edit;
pub use quiet::{Quiet, QuietKind};
pub use registry::{language_id_for_extension, LanguageRegistry, SafeLanguage};
pub use span_window::SpanWindow;
