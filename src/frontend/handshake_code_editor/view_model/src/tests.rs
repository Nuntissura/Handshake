use handshake_code_structure::folding::{FoldRegion, FoldSet};
use handshake_find_replace::{FindEngine, REPLACE_ALL_CAP};
use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::word_wrap::{layout_visual_rows, WrapConfig};

use crate::find::FindState;
use crate::visual_rows::{RowInputs, VisualRowIndex};

fn found(text: &str, pattern: &str) -> (TextBuffer, FindState) {
    let buffer = TextBuffer::new(text);
    let mut find = FindState::default();
    find.set_pattern(pattern.into());
    find.search(&buffer, 1);
    (buffer, find)
}

#[test]
fn steps_go_around_both_ends() {
    let (_, mut find) = found("a b a b a", "a");
    assert_eq!(find.counter_label(), "1 of 3");
    let mut column = |forward| find.step(forward).unwrap().col;
    assert_eq!([column(false), column(true), column(true)], [8, 0, 4]);

    let (_, mut none) = found("text", "missing");
    assert!(none.step(true).is_none());
    assert_eq!(none.counter_label(), "0 of 0");
}

#[test]
fn search_keeps_the_current_match_in_range_and_reports_a_bad_pattern() {
    let (_, mut find) = found("a a a", "a");
    find.step(false);
    assert!(find.is_stale(2));
    find.search(&TextBuffer::new("a"), 2);
    assert!(!find.is_stale(2));
    assert_eq!(find.current_match, 0);

    find.set_toggles(false, false, true);
    find.set_pattern("(".into());
    find.search(&TextBuffer::new("a"), 2);
    assert!(find.matches.is_empty() && !find.error.is_empty());
}

#[test]
fn only_a_single_line_selection_becomes_the_pattern() {
    let mut find = FindState::default();
    find.open(false, Some("word"));
    find.open(true, Some("two\nlines"));
    find.open(true, Some(""));
    find.open(true, None);
    assert_eq!(
        (find.query.pattern.as_str(), find.show_replace),
        ("word", true)
    );
}

/// Replaces everything in batches, as the host does, and returns the batch sizes.
fn replace_everything(buffer: &mut TextBuffer, find: &mut FindState) -> Vec<usize> {
    let mut sizes = Vec::new();
    let mut revision = 1;
    while let Some(batch) = find.next_replace_batch(revision) {
        let applied = FindEngine::replace_all(buffer, &batch.matches, &batch.replacement);
        revision += 1;
        find.search(buffer, revision);
        find.finish_replace_batch(&batch, applied, revision);
        sizes.push(applied);
        if find.replace_all_remaining == 0 {
            break;
        }
    }
    sizes
}

#[test]
fn capped_replace_all_reaches_each_original_match_once() {
    let count = REPLACE_ALL_CAP + 25;
    let (mut buffer, mut find) = found(&"x ".repeat(count), "x");
    find.set_replacement("xx".into());
    assert_eq!(
        replace_everything(&mut buffer, &mut find),
        [REPLACE_ALL_CAP, 25]
    );
    assert_eq!(buffer.to_string(), "xx ".repeat(count));
}

#[test]
fn replace_all_starts_over_after_a_change_and_gives_up_on_a_wrong_range() {
    let (_, mut find) = found(&"x ".repeat(REPLACE_ALL_CAP + 1), "x");
    let first = find.next_replace_batch(1).unwrap();
    find.finish_replace_batch(&first, first.matches.len(), 2);
    assert_eq!(find.replace_all_remaining, 1);
    assert_eq!(find.next_replace_batch(2).unwrap().matches.len(), 1);
    assert_eq!(
        find.next_replace_batch(3).unwrap().matches.len(),
        REPLACE_ALL_CAP,
        "another revision starts over"
    );
    find.set_replacement("y".into());
    assert_eq!(find.replace_all_remaining, 0);

    let batch = find.next_replace_batch(3).unwrap();
    find.finish_replace_batch(&batch, batch.matches.len() - 1, 4);
    assert_eq!(find.replace_all_remaining, 0);
    assert_eq!(
        find.next_replace_batch(4).unwrap().matches.len(),
        REPLACE_ALL_CAP
    );
}

fn inputs(visible_lines: usize) -> RowInputs {
    RowInputs {
        buffer_revision: 1,
        fold_revision: 1,
        visible_lines,
        wrap: WrapConfig {
            enabled: true,
            wrap_column: Some(10),
            viewport_width_px: 0.0,
        },
        glyph_width: 8.0,
    }
}

#[test]
fn every_window_equals_the_same_slice_of_the_full_layout() {
    let text =
        "short\n".to_owned() + &"words that wrap ".repeat(4) + "\n\nlast line that wraps too";
    let buffer = TextBuffer::new(&text);
    let lines = buffer.len_lines();
    let mut folds = FoldSet::new();
    folds.rebuild_visible_map_for(lines);
    let full = layout_visual_rows(&buffer, 0..lines, &inputs(lines).wrap, 8.0);
    let index = VisualRowIndex::build(inputs(lines), &buffer, &mut folds);
    assert_eq!(index.total_rows(), full.len());
    assert!(full.len() > lines, "the document wraps");
    for start in 0..=full.len() {
        for end in start..=full.len() + 1 {
            let window = index.window(start..end, &buffer, &mut folds);
            let end = end.min(full.len());
            assert_eq!(window.rows, full[start..end], "{start}..{end}");
            assert_eq!(window.first_row, start);
        }
    }
    assert_eq!(index.window(0..1, &buffer, &mut folds).lines_laid_out, 1);
}

#[test]
fn folded_region_is_one_row_that_does_not_wrap() {
    let long = "a folded first line that would wrap\n";
    let buffer = TextBuffer::new(&format!("{long}hidden\nhidden\nend"));
    let mut folds = FoldSet::from_regions(vec![FoldRegion {
        start_line: 0,
        end_line: 2,
        folded: true,
        label: String::new(),
    }]);
    let visible = folds.rebuild_visible_map_for(buffer.len_lines());
    let index = VisualRowIndex::build(inputs(visible), &buffer, &mut folds);
    let window = index.window(0..9, &buffer, &mut folds);
    let rows: Vec<_> = window
        .rows
        .iter()
        .map(|row| (row.logical_line, row.byte_start, row.byte_end))
        .collect();
    let end = buffer.line_to_byte(3).unwrap();
    assert_eq!(rows, [(0, 0, long.len()), (3, end, end + 3)]);
}

#[test]
fn any_changed_input_makes_the_index_stale() {
    let buffer = TextBuffer::new("a\nb");
    let index = VisualRowIndex::build(inputs(2), &buffer, &mut FoldSet::new());
    assert!(index.is_current(&inputs(2)));
    let changes: [fn(&mut RowInputs); 7] = [
        |inputs| inputs.buffer_revision = 2,
        |inputs| inputs.fold_revision = 2,
        |inputs| inputs.visible_lines = 1,
        |inputs| inputs.wrap.enabled = false,
        |inputs| inputs.wrap.wrap_column = None,
        |inputs| inputs.wrap.viewport_width_px = 1.0,
        |inputs| inputs.glyph_width = 9.0,
    ];
    for (number, change) in changes.into_iter().enumerate() {
        let mut changed = inputs(2);
        change(&mut changed);
        assert!(!index.is_current(&changed), "change {number}");
    }
}

/// AC216-6: the crate reports its own measurement.
#[test]
fn large_document_answers_a_window_without_laying_out_the_rest() {
    let buffer = TextBuffer::new(&"a line that is long enough to wrap\n".repeat(100_000));
    let lines = buffer.len_lines();
    let mut folds = FoldSet::new();
    folds.rebuild_visible_map_for(lines);
    let started = std::time::Instant::now();
    let index = VisualRowIndex::build(inputs(lines), &buffer, &mut folds);
    let built = started.elapsed();
    let middle = index.total_rows() / 2;
    let started = std::time::Instant::now();
    let window = index.window(middle..middle + 60, &buffer, &mut folds);
    println!(
        "VISUAL_ROWS lines={lines} rows={} build={built:?} window={:?} lines_laid_out={}",
        index.total_rows(),
        started.elapsed(),
        window.lines_laid_out
    );
    assert_eq!(window.rows.len(), 60);
    assert!(window.lines_laid_out <= 60);
}
