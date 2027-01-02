//! The editors in the order in which the person used them, for Ctrl+Tab and for the files opened lately.

/// How many closed files are remembered.
const MOST: usize = 200;

/// Keys of files, the one used last first. A closed file stays in the list, and is offered as opened lately.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recent {
    keys: Vec<String>,
    /// Where Ctrl+Tab stands while Ctrl is held.
    walking: Option<usize>,
}

impl Recent {
    /// From what was kept of an earlier run.
    pub fn from_keys(keys: Vec<String>) -> Self {
        Self { keys, walking: None }
    }

    pub fn keys(&self) -> &[String] {
        &self.keys
    }

    /// This one is in front now. While the person walks with Ctrl+Tab the order stays as it is.
    pub fn used(&mut self, key: &str) {
        if self.walking.is_some() {
            return;
        }
        self.keys.retain(|known| known != key);
        self.keys.insert(0, key.to_owned());
        self.keys.truncate(MOST);
    }

    pub fn renamed(&mut self, from: &str, to: &str) {
        self.keys.retain(|known| known != to);
        for known in self.keys.iter_mut().filter(|known| *known == from) {
            *known = to.to_owned();
        }
    }

    pub fn forget(&mut self, key: &str) {
        self.keys.retain(|known| known != key);
    }

    /// Ctrl+Tab, or Ctrl+Shift+Tab with `back`: the next of the open editors in this order. Gives its key.
    pub fn walk(&mut self, back: bool, is_open: impl Fn(&str) -> bool) -> Option<&str> {
        let open: Vec<&String> = self.keys.iter().filter(|key| is_open(key)).collect();
        if open.is_empty() {
            return None;
        }
        let at = self.walking.unwrap_or(0).min(open.len() - 1);
        let next = if back { (at + open.len() - 1) % open.len() } else { (at + 1) % open.len() };
        self.walking = Some(next);
        Some(open[next])
    }

    /// Ctrl was let go: the editor that was reached is the one used last.
    pub fn walked(&mut self, reached: &str) {
        if self.walking.take().is_some() {
            self.used(reached);
        }
    }
}
