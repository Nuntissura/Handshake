//! WP-KERNEL-012 MT-215 AC215-2: the shared conformance suite against the egui host. The widgets are real egui widgets
//! on a headless context; each tick does what the app's frame loop does: revalidated events in, one pass, the pass's
//! AccessKit tree published and the receipts settled.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use egui::accesskit;
use handshake_native::accessibility::{
    collect_ui_tree_snapshot_with_viewport, SnapshotViewport, ViewportSource,
};
use handshake_native::mcp::argus::acknowledge_action_effect;
use handshake_native::mcp::screenshot::screenshot_from_png;
use handshake_native::mcp::{
    accesskit_string_set_value, ActionChannel, ScreenshotError, SessionToken, SwarmMcpServer,
    WindowSnapshotRegistry,
};
#[cfg(windows)]
mod backend_proof_support;

static BINDING_LOCK: Mutex<()> = Mutex::new(());

#[path = "../../handshake_host_ports/mcp_wire/tests/support/conformance.rs"]
mod conformance;
use conformance::{Fixture, Widgets, BUTTON, CAPTURE_HEIGHT, CAPTURE_WIDTH, DISABLED, FIELD, STATUS};

fn set_author_id(ctx: &egui::Context, id: egui::Id, author_id: &str) {
    ctx.accesskit_node_builder(id, |node| node.set_author_id(author_id.to_owned()));
}

fn show(ctx: &egui::Context, widgets: &mut Widgets) {
    egui::CentralPanel::default().show(ctx, |ui| {
        let button = ui.button("Count");
        set_author_id(ctx, button.id, BUTTON);
        if button.clicked() {
            widgets.clicks += 1;
            acknowledge_action_effect(ctx, BUTTON);
        }
        let status = ui.label(format!("clicks: {}", widgets.clicks));
        set_author_id(ctx, status.id, STATUS);
        let field_id = egui::Id::new(FIELD);
        if let Some(value) = accesskit_string_set_value(ui, field_id) {
            widgets.field = value;
        }
        let field = ui.add(egui::TextEdit::singleline(&mut widgets.field).id(field_id));
        ctx.accesskit_node_builder(field.id, |node| {
            node.set_author_id(FIELD.to_owned());
            node.add_action(accesskit::Action::SetValue);
        });
        let disabled = ui.add_enabled(false, egui::Button::new("Disabled"));
        set_author_id(ctx, disabled.id, DISABLED);
    });
}

fn publish(
    windows: &WindowSnapshotRegistry, ctx: &egui::Context, widgets: &mut Widgets, events: Vec<egui::Event>,
) {
    let root = windows.get("main").unwrap();
    let size = egui::vec2(800.0, 600.0);
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
        events,
        ..Default::default()
    };
    let output = ctx.run(input, |ctx| show(ctx, widgets));
    let update = output.platform_output.accesskit_update.expect("accesskit is enabled");
    let tree = collect_ui_tree_snapshot_with_viewport(
        &update,
        Some(SnapshotViewport { x: 0.0, y: 0.0, w: size.x, h: size.y, source: ViewportSource::LiveWindow }),
    );
    {
        let mut slot = root.snapshot.lock().unwrap();
        let mut channel = root.channel.lock().unwrap();
        let changed = channel.pending() > 0 || slot.root != tree.root || slot.viewport != tree.viewport;
        channel.acknowledge_after_live_render(&tree, Some(ctx));
        *slot = tree;
        windows.note_root_snapshot_locked(Some(ctx), changed);
    }
}

struct Running {
    address: String,
    token: String,
    operator: Arc<Mutex<bool>>,
}

impl Fixture for Running {
    fn address(&self) -> String {
        self.address.clone()
    }

    fn token(&self) -> String {
        self.token.clone()
    }

    fn set_operator_active(&self, active: bool) {
        *self.operator.lock().unwrap() = active;
    }
}

#[test]
fn egui_host_passes_the_shared_conformance_suite() {
    let _binding = BINDING_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    conformance::with_binding(run_headless);
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn run_headless() {
    let snapshot = Arc::new(Mutex::new(semantic_snapshot::empty_snapshot()));
    let channel = Arc::new(Mutex::new(ActionChannel::new()));
    let windows = WindowSnapshotRegistry::new(snapshot.clone(), channel.clone());
    // The OS window capture has no window here; the capture source is the server's injected seam.
    let capture = Arc::new(|| -> Result<_, ScreenshotError> {
        let png = frame_capture::RawFrame {
            width: CAPTURE_WIDTH,
            height: CAPTURE_HEIGHT,
            format: frame_capture::PixelFormat::Rgba8,
            texels: vec![255; (CAPTURE_WIDTH * CAPTURE_HEIGHT * 4) as usize],
            renderer: "conformance".to_owned(),
            revision: 1,
        }.to_png()?;
        Ok(screenshot_from_png(&png, CAPTURE_WIDTH, CAPTURE_HEIGHT))
    });
    let mut server = SwarmMcpServer::bind_with_windows(
        SessionToken::generate(),
        snapshot.clone(),
        channel.clone(),
        capture,
        Arc::new(Mutex::new(windows.clone())),
    )
    .await
    .expect("serve the fixture");

    let operator = Arc::new(Mutex::new(false));
    let pump = {
        let operator = operator.clone();
        conformance::Pump::spawn(move |stop| {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let mut widgets = Widgets::new();
            let mut published = false;
            while !stop.load(Ordering::Acquire) {
                let events = {
                    let operator = operator.lock().unwrap();
                    let current = snapshot.lock().unwrap().clone();
                    let mut channel = channel.lock().unwrap();
                    if *operator {
                        channel.reject_queued_for_operator_input();
                        vec![egui::Event::PointerMoved(egui::pos2(1.0, 1.0))]
                    } else if published {
                        channel.drain_revalidated_into_live_events(&current, &ctx, egui::ViewportId::ROOT)
                    } else {
                        Vec::new()
                    }
                };
                publish(&windows, &ctx, &mut widgets, events);
                published = true;
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };

    let fixture = Running {
        address: server.tcp_addr().to_owned(),
        token: server.binding().token.clone(),
        operator,
    };
    conformance::run(&fixture).await;

    drop(pump);
    server.shutdown();
}

#[cfg(windows)]
#[test]
fn workspace_switch_retires_capture_until_fresh_publication() {
    let _binding = BINDING_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut backend = backend_proof_support::require_owned_backend();
    let windows = WindowSnapshotRegistry::new(
        Arc::new(Mutex::new(semantic_snapshot::empty_snapshot())),
        Arc::new(Mutex::new(ActionChannel::new())),
    );
    let root = windows.get("main").unwrap();
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut workspaces = Vec::new();
    let proof = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        for name in ["capture-owner-first", "capture-owner-second"] {
            let created = backend.create_workspace(name);
            let id = created.get("id").or_else(|| created.pointer("/workspace/id"))
                .and_then(serde_json::Value::as_str).filter(|id| !id.trim().is_empty())
                .expect("workspace creation returned no ID");
            workspaces.push(id.to_owned());
        }
        let first = backend.activated_workspace_id().expect("activated first workspace");
        assert!(first == workspaces[0] && first != workspaces[1]);
        assert!(backend.account().is_some());
        assert!(windows.bind_capture_owner(backend.account(), &first));
        publish(&windows, &ctx, &mut Widgets::new(), Vec::new());
        let prior = windows.admit_capture(&root, root.revision()).unwrap();
        assert_eq!(prior.validate().unwrap(), root.revision());

        backend.activate_workspace(&workspaces[1]);
        let second = backend.activated_workspace_id().expect("activated second workspace");
        assert!(second == workspaces[1]);
        assert!(windows.bind_capture_owner(backend.account(), &second));
        assert!(!root.is_published());
        assert!(prior.validate().is_err());
        assert!(windows.admit_capture(&root, root.revision()).is_err());
        publish(&windows, &ctx, &mut Widgets::new(), Vec::new());
        assert!(prior.validate().is_err());
        let fresh = windows.admit_capture(&root, root.revision()).unwrap();
        assert_eq!(fresh.validate().unwrap(), root.revision());
        fresh
    }));
    // A failed fixture request may already have signed out and reaped its backend.
    if !backend.account_context.is_active() {
        if let Err(panic) = proof {
            std::panic::resume_unwind(panic);
        }
    }
    let statuses: Vec<_> = workspaces.iter().map(|id| backend.delete_workspace(id)).collect();
    backend.assert_cleanup();
    let fresh = proof.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    assert!(statuses.iter().all(|&status| matches!(status, 200..=299 | 404)), "{statuses:?}");
    assert!(fresh.validate().is_err(), "signout must revoke the active ticket");
    publish(&windows, &ctx, &mut Widgets::new(), Vec::new());
    assert!(windows.admit_capture(&root, root.revision()).is_err());
}
