//! What a person chose in the settings, and the value that counts.
//!
//! Each place where a choice can be made holds the text of a `settings.json` as VS Code has it, with comments. So the
//! screen, the JSON editor and a file taken over from VS Code all work on the same text. From weak to strong: the start
//! value, the profile of the person, the workspace, the folder on disk; then the same three for the language. Tables
//! are added to, other values replaced.
//!
//! [`Settings`] answers and changes. [`Account`] is what is kept with the account; `handshake_settings_saving` keeps
//! it. [`marks`] and [`complete`] serve the JSON editor, [`export`] and [`import`] pass a profile on.

mod account;
mod complete;
mod layer;
mod marks;
mod proposal;
mod search;
mod settings;
mod transfer;

pub use account::{Account, Change, Profile, Target, FIRST_PROFILE, IN_ALL_PROFILES};
pub use complete::{complete, Completion};
pub use marks::{marks, Mark, Weight};
pub use proposal::{Proposal, Wanted};
pub use search::{names, Hit};
pub use settings::{Folder, Found, Ignored, Settings};
pub use transfer::{export, import, Exported, Imported, LeftOut};
