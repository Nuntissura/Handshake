/// What a person can choose about a note on the screen and about typing in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoteOptions {
    /// Lines stay short enough to read well, also in a wide window.
    pub readable_lines: bool,
    /// Enter in a list or quote goes on with it.
    pub smart_lists: bool,
}

impl Default for NoteOptions {
    fn default() -> Self {
        Self { readable_lines: true, smart_lists: true }
    }
}
