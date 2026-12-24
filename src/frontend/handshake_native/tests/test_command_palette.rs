//! WP-KERNEL-011 MT-016 — Command Palette overlay, end-to-end through the REAL `HandshakeApp`.
//!
//! These tests drive the actual shell (not only the `command_palette` / `command_registry` module unit
//! tests) to prove the MT-016 contract behavior with real kittest input — the same out-of-process path a
//! swarm agent uses, not synthetic state pokes:
//!
//! - AC1/AC10: opening via the flag (the GO-menu / chord seam) renders a centred always-on-top overlay
//!   with a Dialog root, a SearchBox/TextInput, and a ListBox in the live AccessKit tree (AC11);
//! - AC2: the search input receives focus automatically on open;
//! - AC3: typing "manual" filters the list to the two UserManual rows;
//! - AC4: Enter on the (default) selection runs the command and closes the palette — proven by the
//!   active pane gaining the UserManual tab AND the open flag clearing;
//! - AC5: Escape closes the palette without running a command;
//! - AC6: the Close button closes the palette;
//! - AC8: running `usermanual.open` navigates the active pane to the user-manual tab.
//!
//! ## No live backend needed
//!
//! The shell is built with `HandshakeApp::with_health(...)` (no runtime spawn, no network).

use egui_kittest::kittest::{NodeT, Queryable};
#[path = "native_gui_support/canonical_argus_driver.rs"]
mod canonical_argus_driver;
#[path = "native_gui_support/screenshot_harness.rs"]
mod screenshot_harness;
use handshake_native::app::{HandshakeApp, HealthDisplayState};
use handshake_native::backend_client::HealthInfo;
use handshake_native::command_palette::{
    PALETTE_DIALOG_AUTHOR_ID, PALETTE_LIST_AUTHOR_ID, PALETTE_SEARCH_AUTHOR_ID,
};
use handshake_native::pane_registry::PaneType;
use screenshot_harness::ScreenshotHarness as Harness;

fn ok_app() -> HandshakeApp {
    HandshakeApp::with_health(HealthDisplayState::Ok(HealthInfo {
        status: "ok".to_string(),
        db_status: "ok".to_string(),
        migration_version: Some(1),
    }))
}

fn shell_harness() -> Harness<'static, HandshakeApp> {
    Harness::builder().build_state(|ctx, a: &mut HandshakeApp| a.ui(ctx), ok_app())
}

/// The palette's search box, disambiguated from the always-visible bottom search rail and the mounted
/// code editor, which are also `Role::TextInput` nodes in the default shell.
fn palette_search<'h>(harness: &'h Harness<'_, HandshakeApp>) -> egui_kittest::Node<'h> {
    harness
        .query_all_by_role(egui::accesskit::Role::TextInput)
        .find(|n| n.accesskit_node().author_id() == Some(PALETTE_SEARCH_AUTHOR_ID))
        .expect("the palette search TextInput (the non-rail one)")
}

/// Collect every live AccessKit node carrying an author_id: (author_id, role, label).
fn live_author_nodes(harness: &Harness<'_, HandshakeApp>) -> Vec<(String, String, Option<String>)> {
    let mut found = Vec::new();
    for node in harness.root().children_recursive() {
        let ak = node.accesskit_node();
        if let Some(author_id) = ak.author_id() {
            found.push((author_id.to_owned(), format!("{:?}", ak.role()), ak.label()));
        }
    }
    found
}

/// True if any pane's tab bar currently has a UserManual tab open (the result of `usermanual.open`).
fn any_pane_has_usermanual_tab(app: &HandshakeApp) -> bool {
    app.tab_bar_states()
        .values()
        .any(|bar| bar.tabs.iter().any(|t| t.pane_type == PaneType::UserManual))
}

#[test]
fn mt108_command_palette_canonical_argus_action() {
    use canonical_argus_driver::{json_has_author_id, CanonicalArgusDriver};

    let matrix_selected = std::env::var("HANDSHAKE_ARGUS_MATRIX_RUN_ID").is_ok();
    let mut harness = shell_harness();
    harness.run_steps(2);
    harness.state_mut().open_command_palette();
    harness.run_steps(2);
    let target = "command-palette.option.hs-usermanual-palette-open";
    if matrix_selected {
        let _ = harness.render_proof_frame(
            "MT-108 Command Palette matrix requires a material pre-action frame",
        );
    }
    let mut argus = CanonicalArgusDriver::bind(harness.state(), "mt108-command-palette");
    let before = argus.inspect(&mut harness);
    assert!(json_has_author_id(&before, PALETTE_DIALOG_AUTHOR_ID));
    assert!(json_has_author_id(&before, target));
    let observation = argus.click_from_snapshot_and_reinspect(&mut harness, target, before);
    assert!(matches!(
        observation.receipt_status.as_str(),
        "applied" | "indeterminate"
    ));
    // Bind the product-state assertions to the AUTHORITATIVE TERMINAL snapshot rather than to the
    // click-time `observation.after`. `finish()` requires every canonical action to be rebound that
    // way (canonical_argus_driver.rs:1057-1060) and only the predicate family calls
    // `reinspect_latest_terminal`, which is what sets `terminal_refreshed` — so asserting from the
    // provisional snapshot left the action unbound and failed the driver contract.
    //
    // This STRENGTHENS the test: the same two conditions are now checked against a freshly
    // re-inspected tree and recorded as a named predicate on the trace row, instead of against a
    // snapshot captured mid-action.
    argus.assert_latest_terminal_predicate_with_app_evidence(
        &mut harness,
        "mt108.command-palette.usermanual-opened-and-dialog-dismissed",
        serde_json::json!({
            "clicked_target": target,
            "dialog_author_id": PALETTE_DIALOG_AUTHOR_ID,
        }),
        |after, app| {
            !json_has_author_id(after, PALETTE_DIALOG_AUTHOR_ID) && any_pane_has_usermanual_tab(app)
        },
    );
    if matrix_selected {
        let _ = harness.render_proof_frame(
            "MT-108 Command Palette matrix requires a material post-action frame",
        );
    }
    argus.finish();
}

/// A model's click on Launch Model Session is confirmed only when the launch dialog opened. Without a
/// workspace folder the folder dialog opens instead.
#[test]
fn launch_model_session_click_is_applied_only_when_its_dialog_opens() {
    use canonical_argus_driver::CanonicalArgusDriver;

    for folder_bound in [true, false] {
        let mut harness = shell_harness();
        if folder_bound {
            harness
                .state_mut()
                .bind_active_workspace_root(std::path::Path::new(env!("CARGO_MANIFEST_DIR")))
                .expect("bind a workspace folder");
        }
        harness.run_steps(2);
        let mut argus = CanonicalArgusDriver::bind(harness.state(), "launch-model-session-click");
        argus.click_expect_applied_and_reinspect(&mut harness, "menu-operator");
        let click = argus.click_and_reinspect(&mut harness, "menu.operator.model-session-launch");

        assert_eq!(click.receipt_status == "applied", folder_bound, "{}", click.receipt_status);
        assert_eq!(harness.state().model_session_launch_dialog_open_for_test(), folder_bound);
        assert_eq!(harness.state().workspace_root_dialog_open_for_test(), !folder_bound);
    }
}

// ── AC1 / AC10 / AC11: opening via the flag renders the Dialog/SearchBox/ListBox in the live tree ─────

#[test]
fn opening_palette_renders_dialog_searchbox_listbox() {
    let mut harness = shell_harness();
    harness.run();
    // Closed initially: none of the palette container nodes are in the live tree.
    let before = live_author_nodes(&harness);
    assert!(
        !before.iter().any(|(a, _, _)| a == PALETTE_DIALOG_AUTHOR_ID),
        "palette dialog absent while closed: {before:?}"
    );

    // Open via the public seam (the same call the GO menu + the Ctrl+Shift+P chord route through).
    harness.state_mut().open_command_palette();
    harness.run();
    // The Window's text edit requests focus on the first open frame; run once more so it settles.
    harness.run();

    let nodes = live_author_nodes(&harness);
    let dialog = nodes
        .iter()
        .find(|(a, _, _)| a == PALETTE_DIALOG_AUTHOR_ID)
        .unwrap_or_else(|| panic!("palette dialog missing from live tree: {nodes:?}"));
    assert_eq!(dialog.1, "Dialog", "palette root role is Dialog");

    let search = nodes
        .iter()
        .find(|(a, _, _)| a == PALETTE_SEARCH_AUTHOR_ID)
        .unwrap_or_else(|| panic!("palette search box missing: {nodes:?}"));
    assert_eq!(search.1, "TextInput", "palette search role is TextInput");

    let list = nodes
        .iter()
        .find(|(a, _, _)| a == PALETTE_LIST_AUTHOR_ID)
        .unwrap_or_else(|| panic!("palette list missing: {nodes:?}"));
    assert_eq!(list.1, "ListBox", "palette list role is ListBox");

    // The full app command set renders as ListBoxOption rows (AC: list real commands). UserManual: Open
    // is present and addressable.
    assert!(
        nodes.iter().any(
            |(a, r, _)| a == "command-palette.option.hs-usermanual-palette-open"
                && r == "ListBoxOption"
        ),
        "UserManual: Open row present as ListBoxOption: {nodes:?}"
    );
}

// ── AC2: the search input is focused automatically on open ───────────────────────────────────────────

#[test]
fn search_input_is_focused_on_open() {
    let mut harness = shell_harness();
    harness.run();
    harness.state_mut().open_command_palette();
    harness.run();
    harness.run();

    let search = palette_search(&harness);
    // The palette's search box is the only TextInput on screen and it requested focus on open.
    assert!(
        search.is_focused(),
        "the search input has keyboard focus on open"
    );
}

// ── AC3: typing "manual" filters the list to the UserManual commands ─────────────────────────────────

#[test]
fn typing_manual_filters_to_usermanual_rows() {
    let mut harness = shell_harness();
    harness.run();
    harness.state_mut().open_command_palette();
    harness.run();
    harness.run();

    // Type into the focused search box (the genuine keyboard path).
    palette_search(&harness).type_text("manual");
    harness.run();
    harness.run();

    let nodes = live_author_nodes(&harness);
    let rows: Vec<&str> = nodes
        .iter()
        .filter(|(a, _, _)| a.starts_with("command-palette.option."))
        .map(|(_, _, label)| label.as_deref().unwrap_or(""))
        .collect();

    assert!(
        rows.contains(&"UserManual: Open"),
        "UserManual: Open shown for 'manual': {rows:?}"
    );
    assert!(
        rows.contains(&"UserManual: Search"),
        "UserManual: Search shown for 'manual': {rows:?}"
    );
    // A non-matching command is filtered out.
    assert!(
        !rows.contains(&"View: Toggle Theme"),
        "View: Toggle Theme filtered out for 'manual': {rows:?}"
    );
}

// ── AC4 / AC8: Enter runs the selected command (usermanual.open) and closes the palette ───────────────

#[test]
fn enter_runs_selected_command_and_closes() {
    let mut harness = shell_harness();
    harness.run();
    assert!(
        !any_pane_has_usermanual_tab(harness.state()),
        "no UserManual tab before"
    );

    harness.state_mut().open_command_palette();
    harness.run();
    harness.run();

    // Type "manual" so the first filtered row is UserManual: Open (selected_index defaults to 0).
    palette_search(&harness).type_text("manual");
    harness.run();
    harness.run();

    // Press Enter — runs the selected enabled command and closes the palette (AC4).
    harness.key_press(egui::Key::Enter);
    harness.run();
    harness.run();

    assert!(
        !harness.state().command_palette_open(),
        "Enter on a command closed the palette"
    );
    // AC8: usermanual.open navigated the active pane to the user-manual tab.
    assert!(
        any_pane_has_usermanual_tab(harness.state()),
        "Enter ran usermanual.open -> a UserManual tab is now open"
    );
}

// ── AC5: Escape closes the palette without running a command ──────────────────────────────────────────

#[test]
fn escape_closes_without_running() {
    let mut harness = shell_harness();
    harness.run();
    harness.state_mut().open_command_palette();
    harness.run();
    harness.run();
    assert!(
        harness.state().command_palette_open(),
        "palette open before Escape"
    );

    harness.key_press(egui::Key::Escape);
    harness.run();
    harness.run();

    assert!(
        !harness.state().command_palette_open(),
        "Escape closed the palette"
    );
    // Nothing ran: no UserManual tab was opened.
    assert!(
        !any_pane_has_usermanual_tab(harness.state()),
        "Escape ran no command"
    );
    // The palette container nodes are gone from the live tree.
    let nodes = live_author_nodes(&harness);
    assert!(
        !nodes.iter().any(|(a, _, _)| a == PALETTE_DIALOG_AUTHOR_ID),
        "palette dialog gone after Escape: {nodes:?}"
    );
}

// ── AC6: the Close button closes the palette ─────────────────────────────────────────────────────────

#[test]
fn close_button_closes_palette() {
    let mut harness = shell_harness();
    harness.run();
    harness.state_mut().open_command_palette();
    harness.run();
    harness.run();

    harness.get_by_label("Close").click();
    harness.run();
    harness.run();

    assert!(
        !harness.state().command_palette_open(),
        "Close button closed the palette"
    );
}

// ── Re-open resets the query (red-team R1/MC1) ───────────────────────────────────────────────────────

#[test]
fn reopen_resets_query() {
    let mut harness = shell_harness();
    harness.run();

    // Open, type "manual", then close.
    harness.state_mut().open_command_palette();
    harness.run();
    harness.run();
    palette_search(&harness).type_text("manual");
    harness.run();
    let first_open_count = harness.state().command_palette_open_count();
    harness.key_press(egui::Key::Escape);
    harness.run();
    harness.run();

    // Re-open: the open generation bumps and the query is cleared, so ALL commands show again (a
    // non-UserManual command like View: Toggle Theme is back in the list).
    harness.state_mut().open_command_palette();
    harness.run();
    harness.run();
    assert!(
        harness.state().command_palette_open_count() > first_open_count,
        "re-open bumped the open generation"
    );

    let nodes = live_author_nodes(&harness);
    let rows: Vec<&str> = nodes
        .iter()
        .filter(|(a, _, _)| a.starts_with("command-palette.option."))
        .map(|(_, _, label)| label.as_deref().unwrap_or(""))
        .collect();
    assert!(
        rows.contains(&"View: Toggle Theme"),
        "re-open cleared the stale 'manual' query (all commands visible again): {rows:?}"
    );
}

// ── Disabled (editor) rows cannot be run via Enter (AC7) ──────────────────────────────────────────────

#[test]
fn disabled_editor_row_cannot_run() {
    let mut harness = shell_harness();
    harness.run();
    harness.state_mut().open_command_palette();
    harness.run();
    harness.run();

    // Filter to an editor command ("Bold"), which is disabled (no native editor surface yet).
    palette_search(&harness).type_text("bold");
    harness.run();
    harness.run();

    // Address the palette option by its stable row id. The mounted rich editor also exposes a live
    // "Bold" checkbox, so a label-only query no longer identifies the command-palette consumer.
    let bold = harness
        .root()
        .children_recursive()
        .find(|node| {
            node.accesskit_node().author_id()
                == Some("command-palette.option.hs-editor-command-format-bold")
        })
        .expect("the disabled Bold command-palette option");
    assert_eq!(
        bold.accesskit_node().role(),
        egui::accesskit::Role::ListBoxOption
    );
    assert!(
        bold.accesskit_node().is_disabled(),
        "editor Bold row is disabled"
    );

    // Pressing Enter on the disabled selection does NOT run it: the palette stays open (no Run outcome).
    harness.key_press(egui::Key::Enter);
    harness.run();
    harness.run();
    assert!(
        harness.state().command_palette_open(),
        "Enter on a disabled row did not run/close the palette"
    );
}
