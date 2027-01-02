//! The shortcuts in the settings. What a key means is decided by `handshake_shortcuts`.

use handshake_shortcuts::{Chord, Old, Shortcuts};

use crate::model::{normalize_chord_input, WorkspaceSettingsState, APP_KEYBINDING_ACTIONS};

pub const QUICK_SWITCHER: &str = "app.quick_switcher.open";
pub const COMMAND_PALETTE: &str = "app.command_palette.open";

/// The shortcut of an app action for the first window program. `command` is Ctrl, and Command on macOS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortcut {
    pub command: bool,
    pub alt: bool,
    pub shift: bool,
    pub key: String,
    chord: Chord,
}

impl Shortcut {
    /// `None` without a key, and for a key that a text needs.
    fn read(text: &str) -> Option<Self> {
        let chord = Chord::parse(text)?;
        let key = chord.key.name();
        let command = if cfg!(target_os = "macos") { chord.meta } else { chord.ctrl };
        let function_key = key.len() > 1 && key.starts_with('F') && key[1..].bytes().all(|byte| byte.is_ascii_digit());
        (command || chord.alt || function_key).then(|| Self {
            command,
            alt: chord.alt,
            shift: chord.shift,
            key: key.to_owned(),
            chord,
        })
    }

    pub fn label(&self) -> String {
        self.chord.to_string()
    }
}

impl WorkspaceSettingsState {
    /// The shortcut of an app action: the chosen one, or the standard one while that cannot be read.
    pub fn shortcut(&self, action_id: &str) -> Option<Shortcut> {
        self.chord_for(action_id).and_then(Shortcut::read).or_else(|| {
            let action = APP_KEYBINDING_ACTIONS.iter().find(|action| action.id == action_id)?;
            Shortcut::read(action.default_chord)
        })
    }

    /// The shortcuts of the whole app. `runs` names the commands the host carries out. After a change the host puts
    /// [`Shortcuts::text`] in `shortcuts` and stores the settings.
    pub fn all_shortcuts<'a>(&self, runs: impl IntoIterator<Item = &'a str>) -> Shortcuts {
        let mut shortcuts = Shortcuts::new(runs);
        if self.shortcuts.is_empty() {
            shortcuts.take_over(&self.choices_before_the_file());
        } else {
            shortcuts.read(&self.shortcuts);
        }
        shortcuts
    }

    fn choices_before_the_file(&self) -> Vec<(Old, &str, &str)> {
        let changed = |action: &str, chord: &str| {
            APP_KEYBINDING_ACTIONS.iter().any(|known| {
                known.id == action && normalize_chord_input(chord) != normalize_chord_input(known.default_chord)
            })
        };
        let app = self
            .keybindings
            .iter()
            .filter(|binding| changed(&binding.action_id, &binding.chord))
            .map(|binding| (Old::App, binding.action_id.as_str(), binding.chord.as_str()));
        let editors = self.editor_keybindings.iter().map(|binding| {
            let place = if binding.action_id.starts_with("rich.") { Old::Notes } else { Old::Code };
            (place, binding.action_id.as_str(), binding.chord.as_str())
        });
        app.chain(editors).collect()
    }
}
