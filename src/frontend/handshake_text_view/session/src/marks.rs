use std::ops::Range;

use handshake_code_editor_highlight::Edit;

/// Who made the marks. Each kind is replaced as a whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MarkKind {
    Error,
    Warning,
    Information,
    Hint,
    Spelling,
}

/// A wavy line under a stretch of the text. It is never part of the text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    /// In bytes. It moves with the text.
    pub range: Range<usize>,
    pub kind: MarkKind,
    pub message: String,
}

/// Moves the marks along. A word that is changed loses its spelling mark until it is looked at again.
pub(crate) fn follow(marks: &mut Vec<Mark>, edits: &[Edit]) {
    for edit in edits {
        marks.retain_mut(|mark| {
            let touched = edit.start <= mark.range.end && edit.old_end >= mark.range.start;
            if touched && mark.kind == MarkKind::Spelling {
                return false;
            }
            mark.range = edit.moved(&mark.range);
            !mark.range.is_empty()
        });
    }
}
