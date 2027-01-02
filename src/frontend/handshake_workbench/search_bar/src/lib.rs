//! What the one search bar of Handshake does. It needs no window; `handshake_search_card` draws it.
//!
//! Search goes first. When nothing is found, or the text gets long, the bar turns into a quick note that begins with what
//! was typed. Closing a quick note pins it. Handpick decides when that happens, keeps late answers of an earlier search
//! out, and holds the results, the choice and the pins. A `handshake_search_source::Source` gives the results in its own
//! order, because Handpick has no ranking. What Handpick does not have either, the first letters of VS Code except `>`,
//! comes from `handshake_code_editor_quick_open`.

mod bar;
mod results;
mod writing;

pub use bar::{Done, SearchBar, State, Turn, BESIDE};
pub use writing::Note;
