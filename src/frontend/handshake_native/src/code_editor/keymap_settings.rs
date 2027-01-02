//! The person's own shortcuts, kept in `~/.handshake/keymap.json` as a list over the default table.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::keymap_table::{mod_is_ctrl, KeyChord};
use handshake_code_editor_text_input::Key;

/// The fixed sub-path under the user home for the editor keybinding overrides. Combined with
/// [`dirs::home_dir`] in [`keymap_settings_path`] — no hardcoded absolute path (AC-007 /
/// GLOBAL-PORTABILITY-004).
const KEYMAP_RELATIVE_PATH: &[&str] = &[".handshake", "keymap.json"];

/// One operator keybinding override: rebind `action` (a [`super::keymap_table::CodeEditorAction::name`]
/// snake_case id, e.g. `"open_find"`) to `chord` (a human-readable chord string parsed by
/// [`KeymapSettings::chord_from_str`], e.g. `"Ctrl+Shift+P"`). serde-derived so the file is plain JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeymapOverride {
    /// The action id to rebind (snake_case, see `CodeEditorAction::name`).
    pub action: String,
    /// The chord to bind it to (e.g. `"Ctrl+Shift+P"`, `"Mod+F"`, `"Alt+Up"`).
    pub chord: String,
}

/// The full keymap settings: just the override list. The default (no file / empty file) is no
/// overrides — the resolver then yields the pure VS Code defaults.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeymapSettings {
    /// Operator overrides, layered over the defaults in declaration order (later wins).
    #[serde(default)]
    pub overrides: Vec<KeymapOverride>,
}

/// Errors loading/saving/parsing keymap settings. Explicit variants so a caller can distinguish a
/// missing file (benign — use defaults) from a malformed one (surface to the operator).
#[derive(Debug)]
pub enum KeymapSettingsError {
    /// The home directory could not be resolved (no `$HOME` / `%USERPROFILE%`).
    NoHomeDir,
    /// An I/O error reading/writing the file.
    Io(std::io::Error),
    /// The file content was not valid JSON for [`KeymapSettings`].
    Parse(serde_json::Error),
    /// A chord string could not be parsed (unknown key, empty, or malformed).
    BadChord(String),
}

impl std::fmt::Display for KeymapSettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KeymapSettingsError::NoHomeDir => {
                write!(
                    f,
                    "could not resolve the user home directory for ~/.handshake/keymap.json"
                )
            }
            KeymapSettingsError::Io(e) => write!(f, "keymap.json I/O error: {e}"),
            KeymapSettingsError::Parse(e) => write!(f, "keymap.json parse error: {e}"),
            KeymapSettingsError::BadChord(s) => write!(f, "unparseable key chord: {s:?}"),
        }
    }
}

impl std::error::Error for KeymapSettingsError {}

/// The portable path to the keymap override file: `{home}/.handshake/keymap.json`, resolved via
/// [`dirs::home_dir`] (AC-007 — NEVER a hardcoded path string). `Err(NoHomeDir)` when the home directory
/// is not resolvable (a headless/sandboxed environment), so the caller falls back to defaults.
pub fn keymap_settings_path() -> Result<PathBuf, KeymapSettingsError> {
    let mut path = dirs::home_dir().ok_or(KeymapSettingsError::NoHomeDir)?;
    for segment in KEYMAP_RELATIVE_PATH {
        path.push(segment);
    }
    Ok(path)
}

impl KeymapSettings {
    /// Load settings from `path` (a JSON file). A MISSING file yields the default (empty) settings —
    /// not an error — so a fresh install with no overrides resolves to the pure VS Code defaults. A
    /// present-but-malformed file is a [`KeymapSettingsError::Parse`] (surface it; do not silently
    /// discard the operator's intent).
    pub fn load_from_file(path: &Path) -> Result<Self, KeymapSettingsError> {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).map_err(KeymapSettingsError::Parse),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(KeymapSettingsError::Io(e)),
        }
    }

    /// Load from the portable `~/.handshake/keymap.json` path. A missing file OR an unresolvable home
    /// directory both yield the default (empty) settings, so the editor always has a working keymap.
    pub fn load_default() -> Self {
        match keymap_settings_path() {
            Ok(path) => Self::load_from_file(&path).unwrap_or_else(|e| {
                tracing::warn!(error = %e, "keymap.json load failed; using VS Code defaults");
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    /// Write `settings` to `path` as pretty JSON, creating the parent directory if needed (so a first
    /// save of `~/.handshake/keymap.json` creates `~/.handshake/`). The shell's "Configure keybindings"
    /// action calls this to materialize an editable file the operator then edits.
    pub fn save_to_file(path: &Path, settings: &Self) -> Result<(), KeymapSettingsError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(KeymapSettingsError::Io)?;
        }
        let json = serde_json::to_string_pretty(settings).map_err(KeymapSettingsError::Parse)?;
        std::fs::write(path, json).map_err(KeymapSettingsError::Io)
    }

    /// Parse a human-readable chord string into a [`KeyChord`] (implementation note 4). Splits on `+`,
    /// maps each part to a modifier flag or a key via [`Key::from_name`]. `Mod` maps to Ctrl on
    /// Windows/Linux and Command on macOS. Modifiers may appear in any order; exactly one non-modifier
    /// token (the key) is required. Returns [`KeymapSettingsError::BadChord`] for an empty string, a
    /// missing key, multiple keys, or an unknown key name (RISK-003 — no silent wrong chord).
    ///
    /// Examples: `"Ctrl+Shift+P"`, `"Mod+F"`, `"Alt+Up"`, `"F12"`, `"Shift+F12"`, `"Escape"`.
    pub fn chord_from_str(s: &str) -> Result<KeyChord, KeymapSettingsError> {
        let bad = || KeymapSettingsError::BadChord(s.to_owned());
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(bad());
        }
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut mac_cmd = false;
        let mut key: Option<Key> = None;
        for raw in trimmed.split('+') {
            let part = raw.trim();
            if part.is_empty() {
                return Err(bad()); // a trailing/leading/double `+` is malformed.
            }
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => ctrl = true,
                "alt" | "option" => alt = true,
                "shift" => shift = true,
                "cmd" | "command" | "meta" | "super" | "win" => mac_cmd = true,
                "mod" => {
                    // Mod = Ctrl on Windows/Linux, Command on macOS (implementation note 4).
                    if mod_is_ctrl() {
                        ctrl = true;
                    } else {
                        mac_cmd = true;
                    }
                }
                _ => {
                    // A non-modifier token is the key. Exactly one is allowed.
                    if key.is_some() {
                        return Err(bad()); // two keys in one chord is malformed.
                    }
                    key = Some(Key::from_name(part).ok_or_else(bad)?);
                }
            }
        }
        let key = key.ok_or_else(bad)?; // a chord with only modifiers is malformed.
        Ok(KeyChord {
            key,
            ctrl,
            alt,
            shift,
            mac_cmd,
        })
    }

    /// Format a [`KeyChord`] back to the canonical `"Ctrl+Shift+P"` string form (for writing an
    /// override file or a UI hint). Mirrors [`chord_from_str`] so a round trip is stable.
    pub fn chord_to_str(chord: &KeyChord) -> String {
        let mut parts: Vec<&str> = Vec::new();
        if chord.ctrl {
            parts.push("Ctrl");
        }
        if chord.mac_cmd {
            parts.push("Cmd");
        }
        if chord.alt {
            parts.push("Alt");
        }
        if chord.shift {
            parts.push("Shift");
        }
        let key_name = chord.key.name();
        let mut out = parts.join("+");
        if out.is_empty() {
            key_name.to_owned()
        } else {
            out.push('+');
            out.push_str(key_name);
            out
        }
    }
}
