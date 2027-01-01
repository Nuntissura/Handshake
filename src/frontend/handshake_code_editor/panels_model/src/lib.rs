//! Popup selection and asynchronous request identity for the Handshake code editor.

pub mod code_actions;
pub mod formatting;
mod goto_line;
mod lsp_uri;
pub mod navigation;
pub mod rename;

pub use goto_line::GotoLineState;
pub use lsp_uri::{normalized_path_key, path_from_lsp_uri, same_lsp_document_uri};

/// The completion-popup transient state, owned by the panel (the same ownership split the command
/// palette uses). Present only while a completion is showing.
#[derive(Debug, Clone)]
pub struct CompletionState<Item, Anchor> {
    /// The completion items to show (the popup renders these in order).
    pub items: Vec<Item>,
    /// The selected row index (clamped to `items` before use each frame). Arrow keys move it.
    pub selected_index: usize,
    /// The cursor pixel position the popup anchors below (top-left of the popup), captured when the
    /// completion was triggered so the popup floats at the cursor (MT positioning note).
    pub anchor: Anchor,
}

impl<Item, Anchor: Default> Default for CompletionState<Item, Anchor> {
    fn default() -> Self {
        Self::new(Vec::new(), Anchor::default())
    }
}

impl<Item, Anchor> CompletionState<Item, Anchor> {
    /// Build a state for `items` anchored at `anchor`, with the first item selected.
    pub fn new(items: Vec<Item>, anchor: Anchor) -> Self {
        Self {
            items,
            selected_index: 0,
            anchor,
        }
    }

    /// Move the selection down one row, wrapping (the ArrowDown binding). No-op on an empty list.
    pub fn select_next(&mut self) {
        if self.items.is_empty() {
            return;
        }
        self.selected_index = (self.selected_index + 1) % self.items.len();
    }

    /// Move the selection up one row, wrapping (the ArrowUp binding). No-op on an empty list.
    pub fn select_prev(&mut self) {
        if self.items.is_empty() {
            return;
        }
        let n = self.items.len();
        self.selected_index = (self.selected_index + n - 1) % n;
    }

    /// The currently-selected item (the one Enter accepts), or `None` on an empty list.
    pub fn selected(&self) -> Option<&Item> {
        self.items
            .get(self.selected_index.min(self.items.len().saturating_sub(1)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeIntelligenceRequestIdentity {
    pub generation: u64,
    pub buffer_version: u64,
    pub cursor_byte: usize,
    pub document_uri: Option<String>,
    pub workspace_id: String,
    pub query: String,
}

impl CodeIntelligenceRequestIdentity {
    /// Read live panel state only until the first mismatch. The query travels with the result.
    pub fn is_current(
        &self,
        generation: u64,
        revision: impl FnOnce() -> u64,
        cursor_byte: impl FnOnce() -> usize,
        document_uri: impl FnOnce() -> Option<String>,
        workspace_id: impl FnOnce() -> String,
    ) -> bool {
        self.generation == generation
            && self.buffer_version == revision()
            && self.cursor_byte == cursor_byte()
            && self.document_uri == document_uri()
            && self.workspace_id == workspace_id()
    }

    /// The incoming delivery can replace a pending result from the same or an older generation.
    pub fn can_replace(&self, pending: &Self) -> bool {
        pending.generation <= self.generation
    }
}

/// Select the last eligible notification for one document in delivery order.
/// An unversioned notification replaces the batch candidate, leaving the live and prior floors intact.
pub fn select_diagnostics<T>(
    latest: &mut Option<T>,
    published: T,
    live_buffer_version: i64,
    prior_version: Option<i64>,
    version_of: impl Fn(&T) -> Option<i64>,
) {
    if let Some(version) = version_of(&published) {
        let newest_known = latest
            .as_ref()
            .and_then(version_of)
            .into_iter()
            .chain(prior_version)
            .fold(live_buffer_version, i64::max);
        if version < newest_known {
            return;
        }
    }
    *latest = Some(published);
}

/// MT-047: find the byte offset of the open-paren of the call whose argument list `prefix` ends inside
/// (i.e. the cursor sits just after `prefix`), or `None` when `prefix` does not end inside an unclosed
/// `(`. Scan forward, pushing the byte offset of each `(` and popping it on `)`. The last unmatched
/// `(` is the active call's open-paren. Parentheses inside string and char
/// literals are respected (a `(` inside a string is not a call). Used to anchor + dismiss the popup.
pub fn find_enclosing_open_paren(prefix: &str) -> Option<usize> {
    // Walk forward tracking literal state + an explicit stack of open-paren byte offsets; a `)` pops.
    // The TOP of the stack at the end is the enclosing call's open-paren (the cursor is inside it).
    let mut stack: Vec<usize> = Vec::new();
    let mut in_string = false;
    let mut in_char = false;
    let mut escaped = false;
    for (i, c) in prefix.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        if in_char {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '\'' {
                in_char = false;
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '\'' => in_char = true,
            '(' => stack.push(i),
            ')' => {
                stack.pop();
            }
            _ => {}
        }
    }
    stack.pop()
}

/// MT-047: the identifier token immediately preceding the end of `prefix` (e.g. the `add` in
/// `... = add` when `prefix` is the text up to a call's `(`), or an empty string when the last
/// non-whitespace run is not an identifier. Trailing whitespace before the identifier is skipped so
/// `add (` still resolves `add`.
pub fn identifier_before(prefix: &str) -> String {
    let chars: Vec<char> = prefix.chars().collect();
    let mut end = chars.len();
    // Skip trailing whitespace.
    while end > 0 && chars[end - 1].is_whitespace() {
        end -= 1;
    }
    let mut start = end;
    while start > 0 {
        let c = chars[start - 1];
        if c.is_alphanumeric() || c == '_' {
            start -= 1;
        } else {
            break;
        }
    }
    chars[start..end].iter().collect()
}
