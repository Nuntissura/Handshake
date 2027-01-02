use crate::{Chord, Key, Keys};

/// Takes a new shortcut from the keys a person presses. While it runs, no key runs a command.
#[derive(Clone, Debug, Default)]
pub struct Recording {
    chords: Vec<Chord>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Recorded {
    /// What was pressed until now. Enter takes it, and one more key makes a shortcut of two.
    Keys(Keys),
    Taken(Keys),
    Cancelled,
    /// A key that no shortcut can have.
    Nothing,
}

impl Recording {
    /// Enter takes the keys and Escape stops; a shortcut with one of those alone is written in the file.
    pub fn press(&mut self, mut chord: Chord) -> Recorded {
        chord.key = chord.key.unshifted();
        match chord {
            chord if chord == Chord::plain(Key::Escape) => return Recorded::Cancelled,
            chord if chord.key == Key::Other => return Recorded::Nothing,
            chord if chord == Chord::plain(Key::Enter) => {
                return Keys::new(std::mem::take(&mut self.chords)).map_or(Recorded::Nothing, Recorded::Taken);
            }
            _ => {}
        }
        if self.chords.len() == 2 {
            self.chords.clear();
        }
        self.chords.push(chord);
        Keys::new(self.chords.clone()).map_or(Recorded::Nothing, Recorded::Keys)
    }
}
