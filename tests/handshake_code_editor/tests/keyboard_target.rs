//! Exactly one place gets the keys of a code pane.

#[path = "../../../src/frontend/handshake_native/src/code_editor/keyboard_target.rs"]
mod keyboard_target;

use keyboard_target::{hold_back, KeyboardState, KeyboardTarget as T};

#[test]
fn an_open_box_or_another_field_keeps_the_keys_from_the_code() {
    let none = KeyboardState::default();
    let cases = [
        ("nothing open", none, T::Code),
        ("go to line", KeyboardState { goto_line_open: true, ..none }, T::GoToLine),
        ("go to line over find", KeyboardState { goto_line_open: true, find_chosen: true, ..none }, T::GoToLine),
        ("its own focused field", KeyboardState { goto_line_open: true, other_field_focused: true, ..none }, T::GoToLine),
        ("symbols", KeyboardState { symbol_palette_open: true, other_field_focused: true, ..none }, T::SymbolPalette),
        ("rename", KeyboardState { rename_open: true, other_field_focused: true, ..none }, T::Rename),
        ("find", KeyboardState { find_chosen: true, ..none }, T::Find),
        ("a field outside, find open", KeyboardState { find_chosen: true, other_field_focused: true, ..none }, T::Elsewhere),
        ("another pane", KeyboardState { other_pane_chosen: true, goto_line_open: true, ..none }, T::Elsewhere),
    ];
    let wrong: Vec<_> = cases.iter().filter(|(_, state, want)| state.target() != *want).collect();
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// G opens Go to Line, E confirms, lower-case letters are text, `!` is a mouse press.
fn held(target: T, ready: bool, frame: &str) -> (String, String) {
    let mut events: Vec<char> = frame.chars().collect();
    let held = hold_back(&mut events, ready, |event| target.hands_over(*event == 'G', *event == 'E'), |event| *event != '!');
    (events.into_iter().collect(), held.into_iter().collect())
}

#[test]
fn what_follows_the_key_that_opens_or_closes_a_box_waits_for_its_new_target() {
    let cases = [
        ("no change", T::Code, true, "abE", "abE", ""),
        ("opens", T::Code, true, "aGb!E", "aG!", "bE"),
        ("confirms", T::GoToLine, true, "aEb", "aE", "b"),
        ("the box has no field yet", T::GoToLine, false, "ab!", "!", "ab"),
        ("not ours", T::Elsewhere, true, "GEa", "GEa", ""),
    ];
    let wrong: Vec<_> = cases
        .iter()
        .filter(|case| held(case.1, case.2, case.3) != (case.4.to_owned(), case.5.to_owned()))
        .collect();
    assert!(wrong.is_empty(), "{wrong:?}");
}
