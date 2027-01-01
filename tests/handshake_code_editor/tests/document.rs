use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

use document_state::{Actor, DocumentState, StaleEdit, UndoQueue};
use handshake_code_editor_selection::Selections;
use handshake_code_editor_text_input::{Composition, Preedit};
use handshake_code_editor_view_model::visual_rows::{RowInputs, VisualRowIndex};
use handshake_code_structure::folding::{FoldRegion, FoldSet};
use handshake_text_mechanics::buffer::TextBuffer;
use handshake_text_mechanics::cursor::{byte_to_line_col, line_col_to_byte, Cursor};
use handshake_text_mechanics::word_wrap::WrapConfig;

fn type_text(document: &DocumentState<String>, actor: Actor, text: &str) {
    document.edit_now(actor, |buffer| {
        buffer.push_str(text);
        1
    });
}

/// PROT-049
#[test]
fn an_error_while_the_document_is_held_keeps_the_typed_text() {
    let document = DocumentState::new(String::new());
    type_text(&document, Actor::Person, "typed");
    let failed = catch_unwind(AssertUnwindSafe(|| {
        let _held = document.lock_buffer();
        panic!("another part of the editor fails");
    }));
    assert!(failed.is_err());
    assert_eq!(document.snapshot(), "typed");
}

/// PROT-065
#[test]
fn text_typed_during_a_save_is_still_unsaved() {
    let document = DocumentState::new(String::new());
    type_text(&document, Actor::Person, "a");
    let being_saved = document.revision();
    type_text(&document, Actor::Person, "b");
    document.mark_revision_saved(being_saved);
    assert_ne!(document.saved_revision(), document.revision());

    document.mark_revision_saved(document.revision());
    assert_eq!(document.saved_revision(), document.revision());
}

/// AC216-5
#[test]
fn an_edit_for_an_older_text_is_refused_and_the_applied_one_names_its_maker() {
    let document = DocumentState::new("text".to_owned());
    let prepared = document.begin_edit(Actor::Model);
    type_text(&document, Actor::Person, " more");
    let refused = document.apply(&prepared, |buffer| {
        buffer.clear();
        (true, ())
    });
    assert_eq!(refused, Err(StaleEdit));
    assert_eq!(document.snapshot(), "text more");
    assert_eq!(
        document.last_edit().map(|edit| edit.actor),
        Some(Actor::Person)
    );

    let prepared = document.begin_edit(Actor::Model);
    let before = document.revision();
    assert_eq!(document.apply(&prepared, |_| (false, ())), Ok(()));
    assert_eq!(
        document.revision(),
        before,
        "a change of nothing makes no revision"
    );
    assert_eq!(
        document.apply(&prepared, |buffer| (true, buffer.clear())),
        Ok(())
    );
    assert_eq!(document.last_edit(), Some(prepared));
    assert!(document.revision() > before);
}

/// AC216-5
#[test]
fn edits_of_several_threads_are_all_kept() {
    let document = DocumentState::new(String::new());
    std::thread::scope(|scope| {
        for (actor, text) in [(Actor::Person, "p"), (Actor::Model, "m")] {
            let document = &document;
            scope.spawn(move || (0..500).for_each(|_| type_text(document, actor, text)));
        }
    });
    let text = document.snapshot();
    assert_eq!(
        (text.matches('p').count(), text.matches('m').count()),
        (500, 500)
    );
    assert_eq!(document.revision(), 1001);
}

/// AC216-5
#[test]
fn typing_at_several_cursors_changes_each_place_and_quick_typing_is_one_undo_step() {
    let mut buffer = TextBuffer::new("a\nb\n");
    let mut selections = Selections::new();
    selections
        .cursors
        .set_cursors(vec![Cursor::caret(0), Cursor::caret(2)], &buffer);
    let start = buffer.clone();
    let start_time = Instant::now();
    let mut undo = UndoQueue::default();
    for (at, text) in [(0, "x"), (100, "y")] {
        let before = buffer.clone();
        assert_eq!(selections.cursors.insert_at_all(text, &mut buffer), 2);
        undo.record(
            before,
            buffer.clone(),
            "Typing",
            start_time + Duration::from_millis(at),
        );
    }
    assert_eq!(buffer.to_string(), "xya\nxyb\n");
    let step = undo.take_next().expect("a step");
    assert_eq!(
        (step.before.to_string(), step.after.to_string()),
        (start.to_string(), buffer.to_string())
    );
    assert!(undo.is_empty());

    undo.record(
        buffer.clone(),
        start.clone(),
        "Typing",
        start_time + Duration::from_secs(5),
    );
    assert!(
        !undo.take_next().expect("a step").replace_tail,
        "a pause starts a new step"
    );
}

/// AC216-4
#[test]
fn composed_text_is_shown_and_only_a_commit_inserts_it_once() {
    let shown = |text: &str| Composition::Preedit {
        text: text.to_owned(),
        cursor: None,
    };
    let mut preedit = Preedit::default();
    assert_eq!(preedit.apply(Composition::Enabled), None);
    assert_eq!(preedit.apply(shown("に")), None);
    assert_eq!(preedit.apply(shown("にほ")), None);
    assert_eq!(preedit.text(), "にほ");
    assert_eq!(
        preedit.apply(Composition::Commit("日本".to_owned())),
        Some("日本".to_owned())
    );
    assert_eq!(preedit.text(), "");
    assert_eq!(preedit.apply(Composition::Disabled), None);

    for end in [
        Composition::Cancel,
        Composition::Disabled,
        Composition::Commit(String::new()),
    ] {
        preedit.apply(shown("x"));
        assert_eq!(preedit.apply(end), None);
        assert_eq!(preedit.text(), "");
    }
}

/// AC216-6
#[test]
fn a_document_of_100_000_lines_answers_within_one_frame() {
    const LINES: usize = 100_000;
    let buffer = TextBuffer::new(&"let value = compute(first, second);\n".repeat(LINES));
    let folds = FoldSet::new();
    let wrap = WrapConfig {
        enabled: true,
        wrap_column: Some(20),
        viewport_width_px: 400.0,
    };
    let inputs = RowInputs {
        buffer_revision: 1,
        wrap,
        glyph_width: 8.0,
    };
    let built = Instant::now();
    let index = VisualRowIndex::build(inputs, &buffer, &folds);
    let built = built.elapsed();

    let asked = Instant::now();
    let middle = index.total_rows() / 2;
    let window = index.window(middle..middle + 60, &buffer);
    let hit = line_col_to_byte(window.rows[30].logical_line, 4, &buffer);
    let (line, column) = byte_to_line_col(hit, &buffer);
    let mut selections = Selections::new();
    selections.cursors.set_primary(hit, &buffer);
    let selected = selections.select_next_occurrence(&buffer);
    let asked = asked.elapsed();

    println!("100,000 lines: row index {built:?}, visible rows + hit + selection {asked:?}");
    assert_eq!(window.rows.len(), 60);
    assert!(window.lines_laid_out <= 60);
    assert_eq!((line, column), (window.rows[30].logical_line, 4));
    assert!(selected);
    assert!(asked < Duration::from_millis(16), "took {asked:?}");
}

/// AC216-6: an edit lays out the lines it touched, folding lays out none, and the rows are those of a new index.
#[test]
fn an_edit_lays_out_only_the_lines_it_touches() {
    let line = "one two three four five six seven\n";
    let text = line.repeat(10_000);
    let mut buffer = TextBuffer::new(&text);
    let mut folds = FoldSet::from_regions(vec![FoldRegion {
        start_line: 100,
        end_line: 200,
        folded: false,
        label: String::new(),
    }]);
    let mut inputs = RowInputs {
        buffer_revision: 1,
        wrap: WrapConfig {
            enabled: true,
            wrap_column: Some(20),
            viewport_width_px: 400.0,
        },
        glyph_width: 8.0,
    };
    let mut index = VisualRowIndex::build(inputs, &buffer, &folds);
    let mut laid_out = Vec::new();

    buffer.insert(line.len() * 5_000, "a longer start of this one line ").unwrap();
    inputs.buffer_revision += 1;
    laid_out.push(index.update(inputs, &buffer, &folds));
    buffer.insert(line.len() * 50 + 4, "\n").unwrap();
    inputs.buffer_revision += 1;
    laid_out.push(index.update(inputs, &buffer, &folds));
    folds.toggle(100);
    index.folds_changed();
    laid_out.push(index.update(inputs, &buffer, &folds));
    assert_eq!(laid_out, [1, 2, 0]);

    let fresh = VisualRowIndex::build(inputs, &buffer, &folds);
    assert_eq!(index.total_rows(), fresh.total_rows());
    for start in [90, fresh.total_rows() / 2] {
        let rows = |index: &VisualRowIndex| {
            let window = index.window(start..start + 40, &buffer);
            window.rows.iter().map(|row| row.logical_line).collect::<Vec<_>>()
        };
        assert_eq!(rows(&index), rows(&fresh));
    }
}
