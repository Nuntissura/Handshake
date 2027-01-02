use handshake_note_structure::Replaced;

/// Which callouts the person opened or folded. It belongs to one view of a note and is never in the text, where `+` and
/// `-` only say how a callout begins.
#[derive(Clone, Debug, Default)]
pub struct Folds {
    /// The first byte of the title line, and whether it is open.
    chosen: Vec<(usize, bool)>,
}

impl Folds {
    /// Whether the callout at `at` is open. `open` is what the text says.
    pub fn is_open(&self, at: usize, open: Option<bool>) -> bool {
        let Some(open) = open else { return true };
        self.chosen.iter().find(|(place, _)| *place == at).map_or(open, |(_, chosen)| *chosen)
    }

    pub fn set(&mut self, at: usize, open: bool) {
        self.chosen.retain(|(place, _)| *place != at);
        self.chosen.push((at, open));
    }

    /// The text changed: the places move along.
    pub fn follow(&mut self, edit: Replaced) {
        self.chosen.retain(|(place, _)| *place < edit.at || *place >= edit.at + edit.removed);
        for (place, _) in &mut self.chosen {
            // Text put in right before the callout moves it.
            *place = if *place == edit.at { edit.at + edit.inserted } else { edit.moved(*place) };
        }
    }
}
