//! The edits of a formatter: their checked ranges, and the text and outcome they give.

use std::ops::Range;

use handshake_text_mechanics::formatting as mechanics;
pub use mechanics::FormatApplyError;

use handshake_text_mechanics::buffer::TextBuffer;

/// The format options sent with a `textDocument/formatting` / `textDocument/rangeFormatting` request: the
/// editor's tab size + whether spaces are used for indentation (MT-001/MT-010 indent config; default 4 /
/// true, sourced via [`default_formatting_options`] — never hardcoded at the request site).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormattingOptions {
    /// Size of a tab in spaces.
    pub tab_size: u32,
    /// Prefer spaces over tabs.
    pub insert_spaces: bool,
}

impl FormattingOptions {
    /// Convert to the `lsp_types::FormattingOptions` the request params carry (the extra LSP fields
    /// default to empty/None — the editor only sends the two core fields).
    pub fn to_lsp(self) -> lsp_types::FormattingOptions {
        lsp_types::FormattingOptions {
            tab_size: self.tab_size,
            insert_spaces: self.insert_spaces,
            properties: std::collections::HashMap::new(),
            trim_trailing_whitespace: None,
            insert_final_newline: None,
            trim_final_newlines: None,
        }
    }
}

/// A 0-based LSP position: a line index + a UTF-16-code-unit character column (LSP's default position
/// encoding). Kept as its own type so the formatting applier converts byte offsets <-> UTF-16 columns
/// explicitly (AC-007) rather than assuming bytes == columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LspPosition {
    pub line: u32,
    /// UTF-16 code units into the line (NOT a byte offset, NOT a char index).
    pub character: u32,
}

impl LspPosition {
    pub fn from_lsp(p: lsp_types::Position) -> Self {
        Self {
            line: p.line,
            character: p.character,
        }
    }
    pub fn to_lsp(self) -> lsp_types::Position {
        lsp_types::Position {
            line: self.line,
            character: self.character,
        }
    }
}

/// A half-open LSP range (0-based line/UTF-16-character start..end) — the wire form a formatting
/// `TextEdit` carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LspRange {
    pub start: LspPosition,
    pub end: LspPosition,
}

impl LspRange {
    pub fn from_lsp(r: lsp_types::Range) -> Self {
        Self {
            start: LspPosition::from_lsp(r.start),
            end: LspPosition::from_lsp(r.end),
        }
    }
    pub fn to_lsp(self) -> lsp_types::Range {
        lsp_types::Range {
            start: self.start.to_lsp(),
            end: self.end.to_lsp(),
        }
    }
}

/// One LSP `TextEdit`: a UTF-16 line/character range plus the replacement text. A format request returns
/// an array of these, applied to the buffer as one undo step (descending-offset, UTF-16-correct) by
/// `formatting::apply_text_edits`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspTextEdit {
    pub range: LspRange,
    pub new_text: String,
}

impl LspTextEdit {
    pub fn from_lsp(te: lsp_types::TextEdit) -> Self {
        Self {
            range: LspRange::from_lsp(te.range),
            new_text: te.new_text,
        }
    }
}

/// The exact hover-tooltip text the disabled (no-formatter) menu / context-menu items render (AC-003).
/// A swarm agent reads this off the disabled node so it is never misled that a formatter was available.
pub const NO_FORMATTER_TOOLTIP: &str = "No formatter available for this language";

/// The typed result of a format action. Keeps the no-formatter + error paths VALUES (not panics) so the
/// caller renders them as a disabled control / a non-blocking toast (AC-006 / MC-006).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormatOutcome {
    /// The format applied `edit_count` TextEdits to the buffer as one undo step.
    Applied { edit_count: usize },
    /// The server returned no edits (the document is already formatted) — a successful no-op.
    NoChange,
    /// No formatter is available for the buffer's language (no LSP attached, or the server did not
    /// advertise the formatting capability) — the action is disabled; firing the keymap is a no-op.
    NoFormatter,
    /// The LSP request failed or returned an unparseable body — surfaced as a non-blocking toast, never
    /// a panic (AC-006). Carries a short human-readable reason.
    LspError(String),
}

impl FormatOutcome {
    /// True when text was actually changed (the `Applied` case with a non-zero edit count). Used by the
    /// caller to decide whether to push the single undo entry + re-highlight.
    pub fn changed(&self) -> bool {
        matches!(self, FormatOutcome::Applied { edit_count } if *edit_count > 0)
    }
}

/// The default [`FormattingOptions`] (`tab_size = 4`, `insert_spaces = true`) — the editor's indent
/// settings (MT-001/MT-010 use 4-space indents throughout). Sourced here rather than hardcoded at each
/// call site so a future per-language override has one place to feed (the MT note: do NOT hardcode at the
/// request site; read the editor's indent config).
pub fn default_formatting_options() -> FormattingOptions {
    FormattingOptions {
        tab_size: 4,
        insert_spaces: true,
    }
}

/// Apply `edits` (an LSP `TextEdit` array) to `buffer` IN PLACE, in DESCENDING start-offset order
/// (RISK-001 / MC-004 / AC-005), and return the number of edits applied. This is the CORE data-integrity
/// primitive, mirroring MT-048's `rename::apply_text_edits_to_buffer`:
///
/// 1. Every edit's UTF-16 line/character range is resolved to a BYTE range against the CURRENT (un-edited)
///    buffer ONCE, so all ranges share the same coordinate space.
/// 2. The resolved (range, text) pairs are sorted DESCENDING by start byte. Applying high offsets first
///    keeps the byte offsets of lower-offset edits valid (the descending-offset invariant).
/// 3. Each edit is applied as delete-then-insert at the (still-valid) start.
///
/// An edit whose UTF-16 range cannot be resolved to a valid byte range yields `Err(FormatApplyError)`
/// (a stale/garbled range never silently corrupts the buffer — the same safety MT-048 holds). On success
/// the buffer is the fully-formatted text; the caller wraps the whole call in ONE undo snapshot so a
/// single Ctrl+Z reverts the entire format (AC-001).
///
/// NOTE: this operates on `(buffer, edits)`. The MT contract sketched an `undo: &mut UndoStack` parameter,
/// but MT-010's undo authority is the snapshot-based host `UndoAction` ring (NO group API — verified in
/// `undo_stack.rs`), so the single-undo grouping is recorded by the PANEL via the existing
/// `interop_adapter::push_code_edit_undo` before/after-snapshot path (the same place every code edit
/// records undo). Keeping the applier undo-free makes it a pure, independently-testable transform and
/// avoids forking a second undo stack (the wrap-not-fork discipline).
pub fn apply_text_edits(
    buffer: &mut TextBuffer,
    edits: &[LspTextEdit],
) -> Result<usize, FormatApplyError> {
    let checked = checked_edits(buffer, edits, None)?;
    mechanics::apply_text_edits(buffer, &checked)
}

/// Apply formatter edits through the canonical text mechanics.
pub fn apply_text_edits_to_string(
    text: &str,
    edits: &[LspTextEdit],
) -> Result<String, FormatApplyError> {
    let checked = checked_edits(&TextBuffer::new(text), edits, None)?;
    mechanics::apply_text_edits_to_string(text, &checked)
}

/// Resolve a host LSP range against the canonical buffer.
pub fn lsp_range_to_byte_range(buffer: &TextBuffer, range: LspRange) -> Option<Range<usize>> {
    mechanics::lsp_range_to_byte_range(buffer, mechanics_range(range))
}

/// Convert a buffer byte offset to the host LSP position DTO.
pub fn byte_to_lsp_position(buffer: &TextBuffer, byte_offset: usize) -> Option<LspPosition> {
    mechanics::byte_to_lsp_position(buffer, byte_offset).map(host_position)
}

/// Resolve the formatter selection range, including the collapsed-current-line behavior.
pub fn selection_range_for(buffer: &TextBuffer, start: usize, end: usize) -> Option<LspRange> {
    mechanics::selection_range_for(buffer, start, end).map(|range| LspRange {
        start: host_position(range.start),
        end: host_position(range.end),
    })
}

fn mechanics_range(range: LspRange) -> mechanics::LspRange {
    mechanics::LspRange {
        start: mechanics::LspPosition {
            line: range.start.line,
            character: range.start.character,
        },
        end: mechanics::LspPosition {
            line: range.end.line,
            character: range.end.character,
        },
    }
}

fn host_position(position: mechanics::LspPosition) -> LspPosition {
    LspPosition {
        line: position.line,
        character: position.character,
    }
}

// The shared converter can clamp columns or round a split surrogate. Only exact
// positions are safe, and the byte between CR and LF is never an LSP position.
fn exact_range(buffer: &TextBuffer, range: LspRange) -> Result<Range<usize>, FormatApplyError> {
    let bytes = lsp_range_to_byte_range(buffer, range).ok_or(FormatApplyError)?;
    for (offset, position) in [(bytes.start, range.start), (bytes.end, range.end)] {
        if byte_to_lsp_position(buffer, offset) != Some(position)
            || (offset > 0
                && offset < buffer.len_bytes()
                && buffer.byte_slice_to_string(offset - 1..offset + 1) == "\r\n")
        {
            return Err(FormatApplyError);
        }
    }
    Ok(bytes)
}

fn checked_edits(
    buffer: &TextBuffer,
    edits: &[LspTextEdit],
    selection: Option<LspRange>,
) -> Result<Vec<mechanics::LspTextEdit>, FormatApplyError> {
    let allowed = match selection {
        Some(range) => exact_range(buffer, range)?,
        None => 0..buffer.len_bytes(),
    };
    let mut ordered = Vec::with_capacity(edits.len());
    for edit in edits {
        let bytes = exact_range(buffer, edit.range)?;
        if bytes.start < allowed.start || bytes.end > allowed.end {
            return Err(FormatApplyError);
        }
        ordered.push((bytes, edit));
    }

    // LSP 3.17 TextEdit[] permits inserts followed by at most one replacement at
    // the same start. Stable sorting preserves that ordering for the overlap check.
    ordered.sort_by_key(|(bytes, _)| bytes.start);
    let mut end = allowed.start;
    for (bytes, _) in &ordered {
        if bytes.start < end {
            return Err(FormatApplyError);
        }
        end = bytes.end;
    }

    // The pinned applier sorts longest first at equal starts, then inserts at
    // the same byte repeatedly. Reverse the ties so the first insert ends up first.
    Ok(ordered
        .into_iter()
        .rev()
        .map(|(_, edit)| mechanics::LspTextEdit {
            range: mechanics_range(edit.range),
            new_text: edit.new_text.clone(),
        })
        .collect())
}

/// Resolve a delivered format `edits` array against the pre-format `before` text into
/// `(formatted_text_if_changed, FormatOutcome)` — the SINGLE format-apply core the live panel pump funnels
/// through (`CodeEditorPanel::pump_formatting` -> spawned task -> this -> `drain_format_result`). It takes
/// only `(&str, &[LspTextEdit])` so the spawned off-thread task can call it without borrowing the panel
/// (no `&self` captured across `.await`), and so it is a pure, independently-testable transform:
///
/// - An empty edit list -> `(None, NoChange)` (no buffer touch, no undo entry).
/// - A successful apply that did NOT change the text -> `(None, NoChange)`.
/// - A successful apply that changed the text -> `(Some(after), Applied { edit_count })`. The UI-thread
///   drain installs `after` via `set_text` (which re-clamps the cursor to the new length — RISK-006) and
///   records ONE undo entry (before -> after) so a single Ctrl+Z reverts the WHOLE format (AC-001).
/// - A resolve/apply failure -> `(None, LspError)` (the buffer is left untouched; never a partial
///   corruption — RISK-001).
///
/// This is the ONE applier on the live path: there is no parallel synchronous applier. The descending-offset
/// + UTF-16-correct apply lives in [`apply_text_edits`] / [`apply_text_edits_to_string`], which this calls.
pub fn resolve_format_outcome(
    before: &str,
    edits: &[LspTextEdit],
) -> (Option<String>, FormatOutcome) {
    if edits.is_empty() {
        return (None, FormatOutcome::NoChange);
    }
    format_outcome(
        before,
        edits.len(),
        apply_text_edits_to_string(before, edits),
    )
}

pub fn resolve_selection_outcome(
    buffer: &TextBuffer,
    before: &str,
    selection: LspRange,
    edits: &[LspTextEdit],
) -> (Option<String>, FormatOutcome) {
    let result = checked_edits(buffer, edits, Some(selection))
        .and_then(|checked| mechanics::apply_text_edits_to_string(before, &checked));
    format_outcome(before, edits.len(), result)
}

fn format_outcome(
    before: &str,
    edit_count: usize,
    result: Result<String, FormatApplyError>,
) -> (Option<String>, FormatOutcome) {
    match result {
        Ok(after) if after == before => (None, FormatOutcome::NoChange),
        Ok(after) => (Some(after), FormatOutcome::Applied { edit_count }),
        Err(e) => (
            None,
            FormatOutcome::LspError(format!("Formatting failed: {e}")),
        ),
    }
}
