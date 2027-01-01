use similar::{capture_diff_slices, Algorithm, DiffOp};

/// Where each line of a text is after a change.
pub(crate) struct LineMap(Vec<DiffOp>, Vec<Option<usize>>);

impl LineMap {
    pub(crate) fn new(before: &str, after: &str) -> Self {
        let before: Vec<&str> = before.split('\n').map(str::trim_end).collect();
        let after: Vec<&str> = after.split('\n').map(str::trim_end).collect();
        let changes = capture_diff_slices(Algorithm::Myers, &before, &after);
        // Within a replaced part, a line whose indentation alone changed is still the same line.
        let mut replaced = Vec::new();
        for change in &changes {
            if let DiffOp::Replace { old_index, old_len, new_index, new_len } = *change {
                let mut next = new_index;
                for (offset, line) in before[old_index..old_index + old_len].iter().enumerate() {
                    let same = (next..new_index + new_len)
                        .find(|&index| !line.trim().is_empty() && after[index].trim() == line.trim());
                    next = same.map_or(next, |index| index + 1);
                    replaced.push(Some(same.unwrap_or(new_index + offset.min(new_len - 1))));
                }
            }
        }
        Self(changes, replaced)
    }

    /// The new place of a line; `None` when it was deleted.
    pub(crate) fn line(&self, line: usize) -> Option<usize> {
        let mut replaced_before = 0;
        for change in &self.0 {
            let old = change.old_range();
            if old.contains(&line) {
                return match change {
                    DiffOp::Equal { .. } => Some(change.new_range().start + line - old.start),
                    DiffOp::Replace { .. } => self.1[replaced_before + line - old.start],
                    DiffOp::Delete { .. } | DiffOp::Insert { .. } => None,
                };
            }
            if matches!(change, DiffOp::Replace { .. }) {
                replaced_before += old.len();
            }
        }
        None
    }
}
