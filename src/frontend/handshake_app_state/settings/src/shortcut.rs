//! A shortcut as the settings write it ("Mod-Shift-p"), read for both hosts.

use crate::model::{normalize_chord_input, WorkspaceSettingsState, APP_KEYBINDING_ACTIONS};

pub const QUICK_SWITCHER: &str = "app.quick_switcher.open";
pub const COMMAND_PALETTE: &str = "app.command_palette.open";

/// "Mod" is Ctrl, and Command on macOS. The key has the name of the settings, a letter as a capital.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortcut {
    pub command: bool,
    pub alt: bool,
    pub shift: bool,
    pub key: String,
}

impl Shortcut {
    /// `None` without a key, and for a letter alone: that would take it from every text field.
    pub fn parse(chord: &str) -> Option<Self> {
        let chord = normalize_chord_input(chord);
        let mut parts: Vec<&str> = chord.split('-').collect();
        let key = parts.pop().filter(|key| !matches!(*key, "" | "Mod" | "Alt" | "Shift"))?;
        let has = |name| parts.contains(&name);
        let (command, alt) = (has("Mod"), has("Alt"));
        let function_key = key.len() > 1 && key[1..].bytes().all(|b| b.is_ascii_digit()) && key.starts_with(['F', 'f']);
        (command || alt || function_key).then(|| Self {
            command,
            alt,
            shift: has("Shift"),
            key: if key.len() == 1 || function_key { key.to_uppercase() } else { key.to_owned() },
        })
    }

    pub fn label(&self) -> String {
        let modifier = if cfg!(target_os = "macos") { "Cmd" } else { "Ctrl" };
        [(self.command, modifier), (self.alt, "Alt"), (self.shift, "Shift"), (true, self.key.as_str())]
            .into_iter()
            .filter_map(|(held, name)| held.then_some(name))
            .collect::<Vec<_>>()
            .join("+")
    }
}

impl WorkspaceSettingsState {
    /// The shortcut of an app action: the chosen one, or the standard one while that cannot be read.
    pub fn shortcut(&self, action_id: &str) -> Option<Shortcut> {
        self.chord_for(action_id).and_then(Shortcut::parse).or_else(|| {
            let action = APP_KEYBINDING_ACTIONS.iter().find(|action| action.id == action_id)?;
            Shortcut::parse(action.default_chord)
        })
    }
}
