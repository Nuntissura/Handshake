//! The slash menu and the code reference dialog; menu state and commands are in the slash_commands crate.

pub mod code_symbol_search;
pub mod menu;

use egui::accesskit;

pub use handshake_rich_editor_slash_commands::*;

/// The AccessKit role for the slash-menu popup container. The MT scope names `Role::Menu`;
/// it exists in accesskit 0.21.x and is used verbatim (no fallback needed — the ACCESSKIT
/// VARIANT impl note's `List` fallback is unnecessary because `Menu` is present).
pub const SLASH_MENU_ROLE: accesskit::Role = accesskit::Role::Menu;

/// The AccessKit role for each slash-menu item row (the MT scope's `Role::MenuItem`).
pub const SLASH_ITEM_ROLE: accesskit::Role = accesskit::Role::MenuItem;

/// The AccessKit role for the code-symbol search dialog container (the contract's `Role::Dialog`).
pub const CODE_SYMBOL_SEARCH_ROLE: accesskit::Role = accesskit::Role::Dialog;

/// The AccessKit role for the code-symbol search input (the contract's `Role::TextField` — the
/// field-correct accesskit 0.21.1 variant is `TextInput`; both the contract `TextField` name and the
/// real role are reconciled to `TextInput` here, the same documented-deviation pattern MT-003 used).
pub const CODE_SYMBOL_SEARCH_INPUT_ROLE: accesskit::Role = accesskit::Role::TextInput;

/// The result collection is a selectable list, not the slash-command menu that launched it.
pub const CODE_SYMBOL_RESULT_ROLE: accesskit::Role = accesskit::Role::ListItem;

/// The outcome of rendering the `/code-ref` code-symbol search dialog one frame (MT-034).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeSymbolSearchOutcome {
    /// Nothing happened (the dialog stays open).
    None,
    /// The operator picked a result: insert a `code` hsLink atom with this `(symbol_entity_id,
    /// display_name)` and close the dialog.
    Selected {
        symbol_entity_id: String,
        display_name: String,
    },
    /// The operator cancelled (Escape / close button); close the dialog without inserting.
    Cancelled,
}

/// Render the `/code-ref` code-symbol search dialog (MT-034). Draws a floating [`egui::Window`] with a
/// search input + a results list, emits the `code-symbol-search` (Dialog), `code-symbol-search-input`
/// (TextField), and `code-symbol-result-{id}` (ListItem) AccessKit nodes, and returns the
/// [`CodeSymbolSearchOutcome`]. Re-runs the off-thread lookup when the query text changes (the caller
/// already drained the delivery cell into `state.results`). The actual atom insert + close is the
/// caller's job, driven by the returned outcome.
pub fn render_code_symbol_search_dialog(
    ctx: &egui::Context,
    state: &mut code_symbol_search::CodeSymbolSearchState,
    palette: &crate::theme::HsPalette,
) -> CodeSymbolSearchOutcome {
    let mut outcome = CodeSymbolSearchOutcome::None;
    let mut open = true;
    let prev_query = state.query.clone();

    crate::app::centred(ctx, egui::Window::new("Insert code reference"))
        .id(egui::Id::new(CODE_SYMBOL_SEARCH_AUTHOR_ID))
        .collapsible(false)
        .resizable(false)
        .open(&mut open)
        .show(ctx, |ui| {
            // The search input.
            let mut input = ui.add(
                egui::TextEdit::singleline(&mut state.query)
                    .hint_text("Search code symbols (function, struct, …)")
                    .desired_width(280.0),
            );
            crate::mcp::accesskit_text_field(ui, &mut input, &mut state.query);
            ctx.accesskit_node_builder(input.id, |node| {
                node.set_role(CODE_SYMBOL_SEARCH_INPUT_ROLE);
                node.set_author_id(crate::rich_editor::scoped_author_id(
                    CODE_SYMBOL_SEARCH_INPUT_AUTHOR_ID,
                ));
                node.set_label("Search code symbols".to_owned());
            });

            ui.separator();

            if state.loading {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new());
                    ui.colored_label(palette.text_subtle, "Searching symbols…");
                });
            } else if let Some(err) = &state.error {
                ui.colored_label(palette.error_text, format!("Symbol search failed: {err}"));
            } else if state.query.trim().is_empty() {
                ui.colored_label(palette.text_subtle, "Type to search code symbols.");
            } else if state.results.is_empty() {
                ui.colored_label(palette.text_subtle, "No matching symbols.");
            } else {
                for sym in state.results.clone() {
                    let label = ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!(
                                "{}  ({})",
                                sym.display_name, sym.symbol_kind
                            ))
                            .color(palette.accent),
                        )
                        .sense(egui::Sense::click()),
                    );
                    let author = code_symbol_result_author_id(&sym.symbol_entity_id);
                    let name_for_node = sym.display_name.clone();
                    ctx.accesskit_node_builder(label.id, move |node| {
                        node.set_role(CODE_SYMBOL_RESULT_ROLE);
                        node.set_author_id(crate::rich_editor::scoped_author_id(author.clone()));
                        node.set_label(name_for_node.clone());
                        node.add_action(accesskit::Action::Click);
                    });
                    if label.clicked() {
                        outcome = CodeSymbolSearchOutcome::Selected {
                            symbol_entity_id: sym.symbol_entity_id.clone(),
                            display_name: sym.display_name.clone(),
                        };
                    }
                }
            }
        });

    // Emit the dialog container node (Role::Dialog) — attach to a stable id for the window area.
    let dialog_id = egui::Id::new(CODE_SYMBOL_SEARCH_AUTHOR_ID).with("dialog-node");
    ctx.accesskit_node_builder(dialog_id, |node| {
        node.set_role(CODE_SYMBOL_SEARCH_ROLE);
        node.set_author_id(crate::rich_editor::scoped_author_id(
            CODE_SYMBOL_SEARCH_AUTHOR_ID,
        ));
        node.set_label("Insert code reference".to_owned());
    });

    // Escape closes the dialog (the same cancel affordance the slash menu uses).
    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        outcome = CodeSymbolSearchOutcome::Cancelled;
    }
    if !open && matches!(outcome, CodeSymbolSearchOutcome::None) {
        outcome = CodeSymbolSearchOutcome::Cancelled;
    }

    // Re-run the lookup when the query text changed this frame (the caller drained the cell first).
    if state.query != prev_query {
        state.spawn_lookup();
    }

    outcome
}
