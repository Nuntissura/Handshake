//! What an app does around the language servers of the code editor, without a screen.
//!
//! - [`LanguageHost`] gives the open documents to the servers of their language, shows what these propose and does it
//!   after a yes. The app calls [`LanguageHost::update`] whenever it draws; `wake` asks for that when something came in.
//!   What it needs from the tabs is the port [`Editor`].
//! - [`TrustedFolders`] is what the person has decided about folders. Without trust no program starts for a folder.
//!   [`LanguageHost::question`] is the folder to ask about.
//! - [`Dependencies`] is the page with the programs that Handshake fetches.
//!
//! A model may read all of this. What only a person may do takes [`By`] and refuses a model.

mod dependencies;
mod edits;
mod health;
mod host;
mod servers;
mod trust;

pub use dependencies::{Change, Dependencies, Row, Work};
pub use edits::{Place, Shown, ShownStep};
pub use health::Health;
pub use host::{Editor, LanguageHost};
pub use servers::Document;
pub use trust::TrustedFolders;

/// Who asks for something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    Person,
    Model,
}

/// Asks the app to call `update` soon. It is called on any thread.
pub type Wake = std::sync::Arc<dyn Fn() + Send + Sync>;
