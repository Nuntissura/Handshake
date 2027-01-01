/// MT-006 go-to-line palette state. Present only while
/// the palette is open (Ctrl+G). The modal pre-populates `input` with the current cursor line; on Enter
/// the panel parses it, clamps to the buffer, and scrolls. `parsed` caches the last successful parse so
/// the modal can show validity feedback without re-parsing every frame.
#[derive(Clone, Debug, Default)]
pub struct GotoLineState {
    /// The text typed into the go-to-line input (a 1-based line number, as the user sees line numbers).
    pub input: String,
    /// The last successfully-parsed 0-based buffer line from `input`, or `None` when `input` is empty
    /// or not a valid line number (AC-002: non-numeric input parses to `None` -> no navigation, no
    /// crash). Recomputed by [`GotoLineState::reparse`] whenever `input` changes.
    pub parsed: Option<usize>,
}

impl GotoLineState {
    /// Build a state pre-populated with the 1-based form of `cursor_line` (0-based), the VS Code
    /// behavior of seeding the input with the current line.
    pub fn for_cursor_line(cursor_line: usize) -> Self {
        let one_based = cursor_line.saturating_add(1);
        let mut s = Self {
            input: one_based.to_string(),
            parsed: None,
        };
        s.reparse(usize::MAX); // clamp computed against the live buffer at submit; seed parsed now.
        s
    }

    /// Re-parse `input` into a 0-based buffer line, clamping to `0..len_lines` (RISK-003 / MC-003 —
    /// `0`, negative, and past-the-end inputs clamp without panic; non-numeric inputs yield `None`).
    /// `len_lines` is the live buffer line count (pass `usize::MAX` to defer the clamp to submit time).
    /// Sets + returns `self.parsed`.
    pub fn reparse(&mut self, len_lines: usize) -> Option<usize> {
        // Parse as i64 so a leading '-' or '0' is handled deterministically (RISK-003). 1-based input.
        let trimmed = self.input.trim();
        self.parsed = match trimmed.parse::<i64>() {
            Ok(n) => {
                // Clamp the 1-based number to 1..=len_lines, then convert to 0-based. n<=0 clamps to
                // line 1 (0-based 0); n>len clamps to the last line.
                let max_one_based = len_lines.min(i64::MAX as usize) as i64;
                let clamped = n.clamp(1, max_one_based.max(1));
                Some((clamped - 1).max(0) as usize)
            }
            Err(_) => None, // non-numeric -> no navigation (AC-002)
        };
        self.parsed
    }
}
