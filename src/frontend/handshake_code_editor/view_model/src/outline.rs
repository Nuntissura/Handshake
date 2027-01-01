//! The symbols of the document and whether the panel with them is shown.

use handshake_code_structure::outline::OutlineItem;

#[derive(Default)]
pub struct OutlineState {
    items: Vec<OutlineItem>,
    revision: u64,
    shown: bool,
    /// Nobody chose yet: the panel opens when the first symbols are found.
    opens_by_itself: bool,
    hidden_by_host: bool,
}

impl OutlineState {
    pub fn new(opens_by_itself: bool) -> Self {
        Self {
            opens_by_itself,
            ..Self::default()
        }
    }

    pub fn is_current(&self, revision: u64) -> bool {
        self.revision == revision
    }

    pub fn set_items(&mut self, revision: u64, items: Vec<OutlineItem>) {
        if std::mem::take(&mut self.opens_by_itself) && !items.is_empty() {
            self.shown = true;
        }
        self.items = items;
        self.revision = revision;
    }

    pub fn items(&self) -> &[OutlineItem] {
        &self.items
    }

    pub fn is_shown(&self) -> bool {
        self.shown
    }

    pub fn set_shown(&mut self, shown: bool) {
        self.shown = shown;
    }

    /// A choice stands: the first symbols do not open the panel over it.
    pub fn choose(&mut self, shown: bool) {
        self.opens_by_itself = false;
        self.shown = shown;
    }

    /// The panel belongs to another view; the person's choice does not open it.
    pub fn hide_for_host(&mut self) {
        self.hidden_by_host = true;
        self.choose(false);
    }

    /// Whether a choice here is the person's choice for every pane.
    pub fn follows_person(&self) -> bool {
        !self.hidden_by_host
    }

    /// Takes over the choice the person made in another pane, unless the host hides the panel here.
    pub fn follow_person(&mut self, shown: bool) {
        if self.follows_person() {
            self.choose(shown);
        }
    }
}
