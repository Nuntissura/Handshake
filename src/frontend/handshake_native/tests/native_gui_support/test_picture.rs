//! Pictures of screens with test data, for people who judge how they look. A picture is made only with
//! `HANDSHAKE_GPU_SCREENSHOT=1` and `HANDSHAKE_PROOF_ARTIFACT_DIR`. Without them nothing here changes a test,
//! and no graphics card is used.

use std::path::PathBuf;

use egui_kittest::{kittest::NodeT, Harness};
use handshake_native::{app::HandshakeApp, theme};

/// The folder for the pictures, when they are wanted.
pub(crate) fn folder() -> Option<PathBuf> {
    let wanted = std::env::var("HANDSHAKE_GPU_SCREENSHOT").is_ok_and(|value| value.trim() == "1");
    std::env::var_os("HANDSHAKE_PROOF_ARTIFACT_DIR").filter(|folder| wanted && !folder.is_empty()).map(PathBuf::from)
}

/// Brings `author_id` into view and saves `test-data-<place>.png`, with the fonts and colours of the app. It can
/// move the screen, so read positions only afterwards. Returns whether a picture was made.
pub(crate) fn picture<State>(harness: &mut Harness<'_, State>, place: &str, author_id: &str) -> bool {
    let Some(folder) = folder() else { return false };
    HandshakeApp::install_fonts(&harness.ctx);
    theme::apply_to_ctx(&theme::HsTheme::Dark.palette(), &harness.ctx);
    harness.set_size(egui::vec2(1280.0, 720.0));
    harness.run_steps(3);
    harness.root().children_recursive()
        .find(|node| node.accesskit_node().author_id() == Some(author_id))
        .unwrap_or_else(|| panic!("{author_id} is not on the screen"))
        .scroll_to_me();
    harness.run_steps(5);
    std::fs::create_dir_all(&folder).expect("the folder for the pictures");
    let image = harness.render().expect("the picture");
    image.save(folder.join(format!("test-data-{place}.png"))).expect("save the picture");
    true
}
