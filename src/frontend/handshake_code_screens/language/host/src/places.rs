//! Places in a text, as the servers count them: lines from 0, and columns in the units of UTF-16.

use std::ops::Range;

use handshake_text_view_session::TextBuffer;
use lsp_types::Position;

pub fn position(text: &TextBuffer, at: usize) -> Position {
    let (line, before) = before(text, at);
    Position::new(line as u32, before.encode_utf16().count() as u32)
}

/// The number of the line of `at`, from 0, and what stands before it there.
pub(crate) fn before(text: &TextBuffer, at: usize) -> (usize, String) {
    let at = at.min(text.len_bytes());
    let line = text.byte_to_line(at).unwrap_or_default();
    let start = text.line_to_byte(line).unwrap_or_default();
    (line, text.byte_slice_to_string(start..at))
}

fn byte(text: &TextBuffer, position: Position) -> usize {
    let line = position.line as usize;
    let start = text.line_to_byte(line).unwrap_or(text.len_bytes());
    let end = text.line_to_byte(line + 1).unwrap_or(text.len_bytes());
    let letters = text.byte_slice_to_string(start..end);
    let mut units = 0;
    let before = letters.trim_end_matches(['\n', '\r']).chars().take_while(|letter| {
        units += letter.len_utf16() as u32;
        units <= position.character
    });
    start + before.map(char::len_utf8).sum::<usize>()
}

/// In bytes. A place beyond the text becomes the nearest one.
pub fn range(text: &TextBuffer, range: lsp_types::Range) -> Range<usize> {
    let start = byte(text, range.start);
    start..byte(text, range.end).max(start)
}
