//! Code intelligence of the editor as data: what was asked, what came back and what is shown.
//!
//! The host supplies the language server, the code index and the notes through [`LanguageServer`],
//! [`CodeNavigation`] and [`NoteSearch`], runs the `resolve` functions on its own runtime and draws the result.

pub mod completion;
pub mod diagnostics;
pub mod hover;
pub mod locations;
pub mod notes;
mod ports;
mod request;
pub mod signature;
pub mod symbols;

pub use handshake_code_editor_panels_model::CodeIntelligenceRequestIdentity as RequestIdentity;
pub use ports::{CodeNavigation, LanguageServer, NoteSearch};
pub use request::{Delivery, Requests, Sender};
