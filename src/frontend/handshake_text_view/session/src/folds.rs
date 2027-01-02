use std::ops::RangeInclusive;

use handshake_code_editor_highlight::Language;
use handshake_code_editor_view_model::folding::{FoldKind, Folds};
use handshake_code_editor_view_model::late::Late;
use handshake_code_structure::folding::{FoldRegion, FoldSet};
use handshake_text_mechanics::buffer::TextBuffer;
use tree_sitter::Tree;

/// The folds of a text above this size in bytes are made on another thread; until then the old ones stand.
const LARGE_TEXT: usize = 256 * 1024;

/// What can be folded in the text of one view, and what is.
#[derive(Default)]
pub(crate) struct ViewFolds {
    folds: Folds,
    late: Late<(u64, u64), Folds>,
    /// The text that they were made for.
    revision: Option<u64>,
    /// Counts what was folded and unfolded, so that folds made from an older state are not taken.
    choices: u64,
    /// The regions come from outside and are not looked for here.
    given: bool,
}

/// What a command did.
pub(crate) enum Did {
    Nothing,
    Folded,
    /// The cursor goes to this line.
    Goes(usize),
}

impl ViewFolds {
    pub fn set(&self) -> &FoldSet {
        &self.folds.set
    }

    /// Still being made, so that the next frame has to ask again.
    pub fn is_late(&self, revision: u64) -> bool {
        !self.given && self.revision != Some(revision)
    }

    pub fn give(&mut self, mut regions: Vec<FoldRegion>) {
        for region in &mut regions {
            region.folded |= self.set().region_starting_at(region.start_line).is_some_and(|old| old.folded);
        }
        self.given = true;
        self.folds.set = FoldSet::from_regions(regions);
    }

    /// Behind `line` there are `by` more lines now, or fewer.
    pub fn lines_moved(&mut self, line: usize, by: isize) {
        self.folds.lines_moved(line, by);
        // What another thread makes now starts from the old lines.
        self.choices += 1;
    }

    /// Looks for the regions of this text. `tree` is its syntax tree. Whether they are there now.
    pub fn find(&mut self, revision: u64, text: &TextBuffer, language: &'static Language, tree: Option<Tree>) -> bool {
        let mut folds = self.folds.clone();
        let source = text.clone();
        let make = move || {
            folds.update(&source.to_string(), language, tree.as_ref());
            folds
        };
        let made = if text.len_bytes() > LARGE_TEXT {
            let Some(made) = self.late.take_or_start((revision, self.choices), make) else { return false };
            made.ok()
        } else {
            Some(make())
        };
        if let Some(folds) = made {
            self.folds = folds;
        }
        self.revision = Some(revision);
        true
    }

    fn chosen(&mut self, changed: bool) -> bool {
        self.choices += u64::from(changed);
        changed
    }

    pub fn toggle(&mut self, line: usize) -> bool {
        let changed = self.folds.set.toggle(line);
        self.chosen(changed)
    }

    /// Unfolds what hides this line.
    pub fn reveal(&mut self, line: usize) -> bool {
        let hides = |region: &&FoldRegion| region.start_line < line && line <= region.end_line;
        let starts: Vec<usize> = self.set().folded_regions().filter(hides).map(|region| region.start_line).collect();
        let mut changed = false;
        for start in starts {
            changed |= self.folds.set.set_folded(start, false);
        }
        self.chosen(changed)
    }

    /// The line that is shown for this one: itself, or the first line of the outermost fold that hides it.
    pub fn shown_line(&self, line: usize) -> usize {
        let hides = |region: &&FoldRegion| region.start_line < line && line <= region.end_line;
        self.set().folded_regions().filter(hides).map(|region| region.start_line).min().unwrap_or(line)
    }

    /// Carries out a command. `line` is that of the primary cursor, `selected` the lines of its selection, and `lines`
    /// those of all cursors. `None` when it is none of these.
    pub fn run(&mut self, name: &str, line: usize, selected: RangeInclusive<usize>, lines: &[usize]) -> Option<Did> {
        let folds = &mut self.folds;
        let changed = match name {
            "fold_at_cursor" => folds.fold_at(line, true),
            "unfold_at_cursor" => folds.fold_at(line, false),
            "toggle_fold" => {
                let innermost = folds.set.regions.iter().rfind(|region| region.start_line <= line && line <= region.end_line);
                let start = innermost.map(|region| region.start_line);
                start.is_some_and(|start| folds.set.toggle(start))
            }
            "fold_recursively" => folds.fold_recursively(line, true),
            "unfold_recursively" => folds.fold_recursively(line, false),
            "fold_all" => folds.fold_all(true),
            "unfold_all" => folds.fold_all(false),
            "fold_all_except" => folds.fold_all_except(line, true),
            "unfold_all_except" => folds.fold_all_except(line, false),
            "fold_all_block_comments" => folds.fold_kind(FoldKind::Comment, true),
            "fold_all_marker_regions" => folds.fold_kind(FoldKind::Marker, true),
            "unfold_all_marker_regions" => folds.fold_kind(FoldKind::Marker, false),
            "fold_selection" => folds.make(selected),
            "remove_manual_folds" => {
                let removed = folds.remove_made(selected);
                if removed {
                    self.revision = None;
                }
                removed
            }
            "go_to_parent_fold" => return Some(goes(folds.parent_line(line))),
            "go_to_next_fold" => return Some(goes(folds.next_line(line, true))),
            "go_to_previous_fold" => return Some(goes(folds.next_line(line, false))),
            _ => {
                let level = name.strip_prefix("fold_level_")?.parse().ok()?;
                folds.fold_level(level, lines)
            }
        };
        if name == "fold_selection" && changed {
            // It takes its place among the others when they are looked for again.
            self.revision = None;
        }
        Some(if self.chosen(changed) { Did::Folded } else { Did::Nothing })
    }
}

fn goes(line: Option<usize>) -> Did {
    line.map_or(Did::Nothing, Did::Goes)
}

pub(crate) const COMMANDS: [&str; 24] = [
    "fold_at_cursor",
    "unfold_at_cursor",
    "toggle_fold",
    "fold_recursively",
    "unfold_recursively",
    "fold_all",
    "unfold_all",
    "fold_level_1",
    "fold_level_2",
    "fold_level_3",
    "fold_level_4",
    "fold_level_5",
    "fold_level_6",
    "fold_level_7",
    "fold_all_except",
    "unfold_all_except",
    "fold_all_block_comments",
    "fold_all_marker_regions",
    "unfold_all_marker_regions",
    "go_to_parent_fold",
    "go_to_next_fold",
    "go_to_previous_fold",
    "fold_selection",
    "remove_manual_folds",
];
