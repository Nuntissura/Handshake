//! What was searched for or put in before, for the arrow keys in the find bar.

const KEPT: usize = 100;

/// The oldest first. The host can keep [`Self::entries`] and start from them again.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct History {
    entries: Vec<String>,
    /// The entry that is shown. `None` while the person types something new, which `draft` holds.
    at: Option<usize>,
    draft: String,
}

impl History {
    pub fn from_entries(mut entries: Vec<String>) -> Self {
        entries.drain(..entries.len().saturating_sub(KEPT));
        Self {
            entries,
            ..Self::default()
        }
    }

    pub fn entries(&self) -> &[String] {
        &self.entries
    }

    /// Puts `text` last. Used text is in the history once.
    pub fn remember(&mut self, text: &str) {
        self.at = None;
        if text.is_empty() || self.entries.last().is_some_and(|last| last == text) {
            return;
        }
        self.entries.retain(|held| held != text);
        self.entries.push(text.to_owned());
        let spare = self.entries.len().saturating_sub(KEPT);
        self.entries.drain(..spare);
    }

    /// The entry before the shown one. `shown` is the text in the field now.
    pub fn older(&mut self, shown: &str) -> Option<&str> {
        let at = self.shown_entry(shown).unwrap_or_else(|| {
            shown.clone_into(&mut self.draft);
            self.entries.len()
        });
        self.at = Some(at.checked_sub(1)?);
        self.entries.get(at - 1).map(String::as_str)
    }

    /// The entry behind the shown one, and behind the last one what was typed.
    pub fn newer(&mut self, shown: &str) -> Option<&str> {
        let next = self.shown_entry(shown)? + 1;
        if next < self.entries.len() {
            self.at = Some(next);
            return Some(&self.entries[next]);
        }
        self.at = None;
        Some(&self.draft)
    }

    fn shown_entry(&self, shown: &str) -> Option<usize> {
        self.at
            .filter(|at| self.entries.get(*at).is_some_and(|held| held == shown))
            .or_else(|| {
                let last = self.entries.len().checked_sub(1)?;
                (self.entries[last] == shown).then_some(last)
            })
    }
}
