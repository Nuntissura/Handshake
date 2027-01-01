use handshake_terminal_appearance::Appearance;
use handshake_terminal_input::PasteWarning;
use handshake_terminal_profiles::ProfileSettings;
use serde::{Deserialize, Serialize};

/// The person's settings of the terminal. The host stores them with its other settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub profiles: ProfileSettings,
    pub appearance: Appearance,
    /// Lines kept above the screen.
    pub scrollback: usize,
    pub copy_on_select: bool,
    pub paste_warning: PasteWarning,
    /// Programs may put text on the clipboard. They can never read it.
    pub programs_may_copy: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            profiles: ProfileSettings::default(),
            appearance: Appearance::default(),
            scrollback: 5_000,
            copy_on_select: false,
            paste_warning: PasteWarning::default(),
            programs_may_copy: true,
        }
    }
}
