use super::*;
use crate::mcp::{ActionError, UiAction};
use egui_kittest::{
    kittest::{NodeT, Queryable},
    Harness,
};

#[test]
fn companion_argus_projection_exposes_controls_without_model_approval() {
    let mut app = HandshakeApp::with_health(HealthDisplayState::Ok(HealthInfo {
        status: "ok".into(),
        db_status: "ok".into(),
        migration_version: Some(1),
    }));
    app.rich_doc_base_url = "http://127.0.0.1:0".into();
    app.local_account.context=Some(Arc::new(serde_json::from_value(serde_json::json!({
        "account_id":"Owner","access_space_id":"Space","principal_id":"Reader","session_id":"fixture","session_token":"fixture"
    })).unwrap()));
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1280., 760.))
        .build_state(|ctx, app: &mut HandshakeApp| app.ui(ctx), app);
    harness.run_steps(3);
    let initial = harness.state_mut().capture_mcp_snapshot_for_navigation();
    assert!(initial.find_unique_by_author_id("companion.open").is_some());
    let channel = harness.state().mcp_action_channel();
    channel
        .lock()
        .unwrap()
        .enqueue(&initial, "companion.open", UiAction::Click)
        .expect("Argus navigation");
    let mut raw = egui::RawInput::default();
    <HandshakeApp as eframe::App>::raw_input_hook(
        harness.state_mut(),
        &egui::Context::default(),
        &mut raw,
    );
    assert_eq!(raw.events.len(), 1);
    harness.input_mut().events.extend(raw.events);
    harness.run_steps(5);
    assert!(harness.query_by_label("Allow import and pair").is_some());
    let visible = harness.state_mut().capture_mcp_snapshot_for_navigation();
    assert!(visible.find_unique_by_author_id("companion.pair").is_some());
    assert!(matches!(
        channel
            .lock()
            .unwrap()
            .enqueue(&visible, "companion.pair", UiAction::Click),
        Err(ActionError::UnsupportedAction { .. })
    ));
    assert!(harness
        .root()
        .children_recursive()
        .any(|n| n.accesskit_node().author_id() == Some("companion.check")));
}
