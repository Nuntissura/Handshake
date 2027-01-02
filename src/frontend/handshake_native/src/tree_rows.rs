//! What every tree of the egui host does with a drawn row: the keyboard, and a click with Ctrl or Shift.

use cabinet_host::State;

pub(crate) fn selection(ui: &egui::Ui) -> cabinet::SelectionModifiers {
    let modifiers = ui.input(|input| input.modifiers);
    cabinet::SelectionModifiers { toggle: modifiers.command, range: modifiers.shift }
}

/// The arrow, Home or End key that was pressed while this row has the keyboard.
pub(crate) fn pressed(ui: &egui::Ui, row: &egui::Response) -> Option<cabinet::Navigation> {
    if !row.has_focus() {
        return None;
    }
    let keys = [
        (egui::Key::ArrowUp, cabinet::Navigation::Up),
        (egui::Key::ArrowDown, cabinet::Navigation::Down),
        (egui::Key::ArrowLeft, cabinet::Navigation::Left),
        (egui::Key::ArrowRight, cabinet::Navigation::Right),
        (egui::Key::Home, cabinet::Navigation::Home),
        (egui::Key::End, cabinet::Navigation::End),
    ];
    ui.input_mut(|input| {
        let modifiers = input.modifiers;
        keys.into_iter().find(|(key, _)| input.consume_key(modifiers, *key)).map(|(_, to)| to)
    })
}

pub(crate) fn show_selected(ui: &egui::Ui, row: &egui::Response, selected: bool) {
    ui.ctx().accesskit_node_builder(row.id, |node| node.set_selected(selected));
}

pub(crate) fn row_navigation(tree: &mut State, ui: &egui::Ui, row: &egui::Response, id: &str) {
    if let Some(model) = tree.model() {
        show_selected(ui, row, model.is_selected(id));
    }
    if tree.take_scroll_target(id) {
        row.scroll_to_me(None);
    }
    if tree.take_focus_target(id) {
        row.request_focus();
        row.scroll_to_me(None);
    }
    if tree.edit().is_some() || !tree.navigation_available() {
        return;
    }
    if let Some(to) = pressed(ui, row) {
        tree.navigate(id, to, selection(ui));
        ui.ctx().request_repaint();
    }
}

/// `false` when the click only changes what is selected.
pub(crate) fn select_for_open(tree: &mut State, ui: &egui::Ui, row: &egui::Response, id: &str) -> bool {
    let how = selection(ui);
    if tree.select(id, how).is_err() {
        return false;
    }
    show_selected(ui, row, tree.model().is_some_and(|model| model.is_selected(id)));
    !how.toggle && !how.range
}
