//! When a typed daily note is saved by itself, its counts and its save line.

use std::time::{Duration, Instant};

use crate::journal_store::{JournalError, SaveStatus};

/// How long after the last edit an auto-save fires.
pub const AUTO_SAVE_IDLE: Duration = Duration::from_secs(3);
/// How long an edit waits at most for its save while the person goes on typing.
pub const AUTO_SAVE_AT_LATEST: Duration = Duration::from_secs(10);
/// The auto-save timer. It is pure (no egui, no own clock): the caller hands in the current time.
#[derive(Debug, Clone, Default)]
pub struct AutoSaveTimer {
    /// Whether the document has unsaved edits since the last save.
    pub dirty: bool,
    /// When the save of these edits is due by the last edit, and by the first one.
    idle_until: Option<Instant>,
    latest: Option<Instant>,
}

impl AutoSaveTimer {
    /// Record an edit: each one puts the save off again, but never beyond [`AUTO_SAVE_AT_LATEST`].
    pub fn on_edit(&mut self, now: Instant) {
        if !self.dirty {
            self.latest = Some(now + AUTO_SAVE_AT_LATEST);
        }
        self.dirty = true;
        self.idle_until = Some(now + AUTO_SAVE_IDLE);
    }

    /// When the unsaved edits are to be saved; `None` without any.
    pub fn due_at(&self) -> Option<Instant> {
        self.idle_until.min(self.latest).filter(|_| self.dirty)
    }

    /// Whether an auto-save is due. Does NOT clear `dirty` (the caller clears it after dispatching the
    /// save).
    pub fn save_due(&self, now: Instant) -> bool {
        self.due_at().is_some_and(|due| now >= due)
    }

    /// Clear the dirty flag after a save has been dispatched (so the timer does not re-fire until the
    /// next edit).
    pub fn mark_saved(&mut self) {
        self.dirty = false;
    }
}

/// Walk a backend `content_json` ProseMirror/Tiptap value and collect its plain text (every `text`
/// field, separated by single spaces between text nodes). Used for the footer word/char counts. A
/// `None`/non-object body yields an empty string (a never-saved journal has no text → 0/0).
pub fn content_plain_text(content_json: Option<&serde_json::Value>) -> String {
    let mut out = String::new();
    if let Some(v) = content_json {
        collect_text(v, &mut out);
    }
    out
}

/// Recursively append every `text` leaf in a ProseMirror doc value to `out`, separating text nodes
/// with a single space so adjacent text nodes do not merge into one "word".
fn collect_text(node: &serde_json::Value, out: &mut String) {
    if let Some(text) = node.get("text").and_then(|t| t.as_str()) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(text);
    }
    if let Some(content) = node.get("content").and_then(|c| c.as_array()) {
        for child in content {
            collect_text(child, out);
        }
    }
}

/// The word count of `text` (MT-077: Unicode-correct, NOT whitespace tokens). Delegates to the shared
/// `text_intl::word_count`, which uses UAX#29 word boundaries so a spaceless CJK sentence counts
/// sensibly (per-ideograph) instead of collapsing to a single whitespace token. For ordinary ASCII
/// prose this equals the old whitespace count (AC5/AC7). DOCUMENTED rule: a "word" is a UAX#29 word.
pub fn word_count(text: &str) -> usize {
    handshake_text_mechanics::text_intl::word_count(text)
}

/// The character count of `text` (MT-077: GRAPHEME CLUSTERS, NOT scalars). Delegates to the shared
/// `text_intl::char_count`, so a family ZWJ emoji counts as 1 user-perceived character (not 7
/// codepoints), a combining-accent sequence as 1, a flag as 1, a Hangul syllable as 1 (AC6). DOCUMENTED
/// choice: grapheme clusters are what a human counts as "one character" (rationale in text_intl::counts).
pub fn char_count(text: &str) -> usize {
    handshake_text_mechanics::text_intl::char_count(text)
}

/// Render a footer "Saved" relative-time string from a [`SaveStatus`]. Kept simple + non-animating
/// (the no-spinner discipline): InFlight shows "Saving…", Saved shows "Saved", Failed shows the typed
/// reason, Idle shows nothing.
pub fn save_status_text(save: &SaveStatus) -> String {
    match save {
        SaveStatus::Idle => String::new(),
        SaveStatus::InFlight => "Saving…".to_owned(),
        SaveStatus::Saved => "Saved".to_owned(),
        SaveStatus::Failed(JournalError::SaveRefused(_)) => {
            "Not saved: the server refused it. Your text is still here; Ctrl+S tries again.".to_owned()
        }
        SaveStatus::Failed(e) => format!("Save failed ({})", e.kind_str()),
    }
}
