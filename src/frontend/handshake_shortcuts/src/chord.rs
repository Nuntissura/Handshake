use std::fmt;

use crate::Key;

/// One key with the modifiers that must be held, and no others.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Chord {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    /// The Windows key, or Command on macOS.
    pub meta: bool,
    pub key: Key,
}

impl Chord {
    pub const fn plain(key: Key) -> Self {
        Self { ctrl: false, shift: false, alt: false, meta: false, key }
    }

    /// Reads "ctrl+shift+p", and "Mod-Shift-p" as the settings wrote it before.
    pub fn parse(text: &str) -> Option<Self> {
        let mut chord = Self::plain(Key::Other);
        let mut rest = text.trim();
        // A modifier counts only with a key after it, so that "ctrl+-" and "-" name the minus key.
        while let Some(at) = rest.find(['+', '-']).filter(|at| *at > 0 && at + 1 < rest.len()) {
            match rest[..at].trim().to_ascii_lowercase().as_str() {
                "ctrl" | "control" => chord.ctrl = true,
                "shift" => chord.shift = true,
                "alt" | "option" => chord.alt = true,
                "meta" | "cmd" | "command" | "win" | "super" => chord.meta = true,
                "mod" if cfg!(target_os = "macos") => chord.meta = true,
                "mod" => chord.ctrl = true,
                _ => return None,
            }
            rest = rest[at + 1..].trim();
        }
        chord.key = Key::from_name(rest)?;
        Some(chord)
    }

    /// Whether these keys write a character instead of giving an order.
    pub fn writes(&self) -> bool {
        !(self.ctrl || self.alt || self.meta) && self.key.writes()
    }

    fn join(&self, names: [&str; 4], key: &str) -> String {
        let held = [self.ctrl, self.shift, self.alt, self.meta];
        let mut text = String::new();
        for name in names.iter().zip(held).filter_map(|(name, held)| held.then_some(name)) {
            text.push_str(name);
            text.push('+');
        }
        text + key
    }

    /// As `keybindings.json` writes it: "ctrl+shift+p".
    pub(crate) fn written(&self) -> String {
        self.join(["ctrl", "shift", "alt", "meta"], &self.key.name().to_ascii_lowercase())
    }
}

/// As a person reads it: "Ctrl+Shift+P".
impl fmt::Display for Chord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let meta = if cfg!(target_os = "macos") { "Cmd" } else { "Win" };
        f.write_str(&self.join(["Ctrl", "Shift", "Alt", meta], self.key.name()))
    }
}

/// The keys of a shortcut: one chord, or several pressed one after the other ("ctrl+k ctrl+s").
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Keys(Vec<Chord>);

impl Keys {
    /// `None` without a key.
    pub fn new(chords: Vec<Chord>) -> Option<Self> {
        (!chords.is_empty()).then_some(Self(chords))
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::new(text.split_whitespace().map(Chord::parse).collect::<Option<_>>()?)
    }

    pub fn chords(&self) -> &[Chord] {
        &self.0
    }

    pub(crate) fn starts_with(&self, pressed: &[Chord]) -> bool {
        self.0.starts_with(pressed)
    }

    pub(crate) fn written(&self) -> String {
        self.0.iter().map(Chord::written).collect::<Vec<_>>().join(" ")
    }
}

impl fmt::Display for Keys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, chord) in self.0.iter().enumerate() {
            write!(f, "{}{chord}", if index > 0 { " " } else { "" })?;
        }
        Ok(())
    }
}
