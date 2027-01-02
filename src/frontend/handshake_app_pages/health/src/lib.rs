//! How Handshake is doing, the debug file, and the message about missing programs, without drawing code.

mod health;
mod missing;

use std::collections::BTreeMap;
use std::path::PathBuf;

use handshake_app_state_debug_export::{App, DebugFile, Setting};
use handshake_app_state_health::Page as Health;

pub use health::HealthPage;
pub use missing::MissingPrograms;

/// What the app does for these pages. No call waits: answers are taken with the methods that give an `Option`.
pub trait Host {
    /// Look at everything again.
    fn look(&mut self);

    /// What was found since the last call.
    fn found(&mut self) -> Option<Health>;

    fn app(&self) -> App;

    fn settings(&self) -> BTreeMap<&'static str, Setting>;

    /// Let the person choose a place, and write the file there.
    fn save(&mut self, file: DebugFile);

    /// How the saving ended: the file, or nothing when the person chose no place.
    fn saved(&mut self) -> Option<Result<Option<PathBuf>, String>>;
}
