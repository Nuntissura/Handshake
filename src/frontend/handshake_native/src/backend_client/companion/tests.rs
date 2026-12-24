use super::*;
use egui_kittest::{
    kittest::{NodeT, Queryable},
    Harness,
};
use std::sync::Arc;

#[test]
fn companion_receipt_requires_unmodified_bytes_and_event() {
    let raw = json!({"id":"capture","kind":"selection","receiver":"desktop","text":"Café",
        "annotation":"Heading","origin":"https://sample.test","captured_at":"2026-12-15T12:00:00Z"})
    .to_string();
    let digest = hex::encode(Sha256::digest(raw.as_bytes()));
    let mut source = json!({"provenance":{"raw":raw,"capture":"capture","receipt":"r"},
        "stale":false,"source_id":"s","content_hash":digest,"last_index_receipt_event_id":"event"});
    let receipt = json!({"receipts":[{"receipt_id":"r","content_hash":digest,"source_id":"s","receipt_event_id":"event","status":"success"}]});
    let resource = verified_resource(&source, &receipt).unwrap();
    assert_eq!(resource.text, "Café");
    assert_eq!(resource.annotation, "Heading");
    source["last_index_receipt_event_id"] = json!("other");
    assert!(verified_resource(&source, &receipt).is_err());
    source["last_index_receipt_event_id"] = json!("event");
    source["provenance"]["raw"] = json!(format!("{raw} "));
    assert!(verified_resource(&source, &receipt).is_err());
}

#[test]
fn companion_controls_at_compact_and_wide_sizes() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for width in [360., 1200.] {
        let handle = runtime.handle().clone();
        let account=Arc::new(serde_json::from_value::<crate::local_account::AuthenticatedContext>(json!({
            "account_id":"c90eecf4-4c3a-41eb-9104-745564725a7f","access_space_id":"4ead05bf-81c0-4a14-875c-df35db7d110f","principal_id":"247f35cc-a559-44a7-a48a-ce87e0487475","session_id":"fixture","session_token":"fixture"
        })).unwrap());
        let project = ProjectItem::new("9db0fb4a-f17c-4c33-be98-f92aeca919c3", "Design");
        let mut harness = Harness::builder()
            .with_size(egui::vec2(width, 620.))
            .wgpu()
            .build_state(
                move |ctx, panel: &mut BrowserImport| {
                    egui::TopBottomPanel::top("projects").show(ctx, |ui| panel.trigger(ui, false));
                    panel.show(
                        ctx,
                        &handle,
                        Some(account.clone()),
                        "http://127.0.0.1:0",
                        Some(&project),
                        false,
                    );
                },
                BrowserImport::default(),
            );
        harness.run();
        harness.get_by_label("Browser import").click();
        harness.run();
        for id in ["companion.pair", "companion.check"] {
            assert!(harness
                .root()
                .children_recursive()
                .any(|n| n.accesskit_node().author_id() == Some(id)));
        }
        let (tx, rx) = oneshot::channel();
        harness.state_mut().pending = Some(rx);
        assert!(tx
            .send(Ok(Delivery::Paired {
                root: "fixture-root".into(),
                code: "fixture-code".into(),
                issued: Instant::now(),
                profile: "Operator · 4ead05bf-81c0-4a14-875c-df35db7d110f".into()
            }))
            .is_ok());
        harness.run();
        assert!(harness.query_by_label("Check this import").is_some());
        assert!(harness.query_by_label("Copy pairing code").is_some());
        assert!(harness.query_by_label("Revoke code").is_some());
        assert!(harness.query_by_label("fixture-code").is_none());
        if let Some(dir) = std::env::var_os("HANDSHAKE_COMPANION_TEST_IMAGES") {
            let image = harness.render().expect("headless render");
            image
                .save(std::path::PathBuf::from(dir).join(format!("browser-import-{width}.png")))
                .unwrap();
        }
        harness.state_mut().pairing = Some((
            Instant::now() - Duration::from_secs(301),
            "fixture-code".into(),
        ));
        harness.run();
        assert!(harness.query_by_label("Copy pairing code").is_none());
        assert!(harness.query_by_label("Allow import and pair").is_some());
        assert!(harness
            .query_by_label("Code expired. Check the last receipt before pairing again.")
            .is_some());
        if let Some(dir) = std::env::var_os("HANDSHAKE_COMPANION_TEST_IMAGES") {
            harness
                .render()
                .expect("headless render")
                .save(
                    std::path::PathBuf::from(dir)
                        .join(format!("browser-import-expired-{width}.png")),
                )
                .unwrap();
        }
        for (stage, feedback) in [
            (
                "denied",
                Err("Access denied. Sign in again or check the project's import permissions."),
            ),
            (
                "offline",
                Err("Desktop is offline or did not respond. Retry when connected."),
            ),
            (
                "uncertain",
                Err("No response. Check the project before retrying."),
            ),
            ("revoked", Ok(Delivery::Revoked)),
            (
                "receipt",
                Ok(Delivery::Recent(Resource {
                    origin: "https://sample.test/preview".into(),
                    text: "Café".into(),
                    annotation: "Heading".into(),
                    receipt: "KREC-9db0fb4af17c4c33be98f92aeca919c3".into(),
                    captured: "2026-12-15T12:00:00Z".into(),
                })),
            ),
        ] {
            *harness.state_mut() = BrowserImport {
                open: true,
                ..Default::default()
            };
            if matches!(stage, "revoked" | "receipt") {
                let panel = harness.state_mut();
                panel.root = Some("fixture-root".into());
                panel.profile = Some("Operator · 4ead05bf-81c0-4a14-875c-df35db7d110f".into());
                panel.checking_pairing = true;
                panel.pairing = Some((Instant::now(), "fixture-code".into()));
            }
            let (tx, rx) = oneshot::channel();
            harness.state_mut().pending = Some(rx);
            assert!(tx.send(feedback).is_ok());
            harness.run_steps(3);
            assert_eq!(
                harness.query_by_label("Pairing revoked.").is_some(),
                stage == "revoked"
            );
            if matches!(stage, "denied" | "offline" | "uncertain") {
                assert!(harness.query_by_label("Profile  Operator").is_none());
                assert!(harness.query_by_label("Check latest receipt").is_some());
            }
            if stage == "receipt" {
                harness.get_by_label("Open selection").focus();
                harness.run_steps(3);
                harness.get_by_label("Open selection").click();
                harness.run_steps(3);
                assert!(harness.state().expanded);
            }
            if let Some(dir) = std::env::var_os("HANDSHAKE_COMPANION_TEST_IMAGES") {
                harness
                    .render()
                    .expect("headless render")
                    .save(
                        std::path::PathBuf::from(dir)
                            .join(format!("browser-import-{stage}-{width}.png")),
                    )
                    .unwrap();
            }
            if stage == "receipt" {
                assert!(harness.query_by_label("Selected text").is_some());
                assert!(harness.query_by_label("Your note").is_some());
                assert!(harness.query_by_label("Café").is_some());
                assert!(harness.query_by_label("Heading").is_some());
            }
        }
    }
}

#[test]
fn companion_revoke_failure_preserves_uncertainty_until_confirmed() {
    let mut panel = BrowserImport {
        open: true,
        closing: true,
        pairing: Some((Instant::now(), "fixture-code".into())),
        ..Default::default()
    };
    let (tx, rx) = oneshot::channel();
    panel.pending = Some(rx);
    assert!(tx
        .send(Err(
            "Revocation unconfirmed. Keep the code private until it expires."
        ))
        .is_ok());
    panel.settle();
    assert!(panel.open && !panel.closing && panel.message.is_some());
    panel.closing = true;
    let (tx, rx) = oneshot::channel();
    panel.pending = Some(rx);
    assert!(tx.send(Ok(Delivery::Revoked)).is_ok());
    panel.settle();
    assert!(!panel.open && panel.pairing.is_none());
}
