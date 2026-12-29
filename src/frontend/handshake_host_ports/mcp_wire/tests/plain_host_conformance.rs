//! Wire conformance on the plain adapter. The live shell owns the separate Vulkan readback proof.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use accesskit::{Action, ActionData, Node, NodeId, Role, Tree, TreeUpdate};
use frame_capture::{CaptureFailure, PixelFormat, RawFrame, CAPTURE_DEADLINE};
#[path = "support/conformance.rs"]
mod conformance;
use conformance::{Fixture, Widgets, BUTTON, CAPTURE_HEIGHT, CAPTURE_WIDTH, DISABLED, FIELD, STATUS};
use mcp_wire::diagnostics::{ArgusOperation, ArgusOutcome};
use mcp_wire::plain::{AuthorIdError, PlainUi};
use semantic_snapshot::{FrameState, WindowGeometry};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const DETACHED: &str = "detached-1";
const ROOT_ID: NodeId = NodeId(1);
const BUTTON_ID: NodeId = NodeId(2);
const STATUS_ID: NodeId = NodeId(3);
const FIELD_ID: NodeId = NodeId(4);
const DISABLED_ID: NodeId = NodeId(5);
/// A scaled window, so that physical and logical pixels differ.
const GEOMETRY: WindowGeometry = WindowGeometry { physical_width: 1600, physical_height: 1200, scale: 2.0 };

fn fixture_frame() -> RawFrame {
    RawFrame {
        width: CAPTURE_WIDTH,
        height: CAPTURE_HEIGHT,
        format: PixelFormat::Rgba8,
        texels: vec![255; (CAPTURE_WIDTH * CAPTURE_HEIGHT * 4) as usize],
        renderer: "conformance".to_owned(),
        revision: 1,
    }
}

impl Widgets {
    fn tree(&self) -> TreeUpdate {
        let mut root = Node::new(Role::Window);
        root.set_children(vec![BUTTON_ID, STATUS_ID, FIELD_ID, DISABLED_ID]);
        let mut button = Node::new(Role::Button);
        button.set_author_id(BUTTON);
        button.add_action(Action::Click);
        let mut status = Node::new(Role::Label);
        status.set_author_id(STATUS);
        status.set_value(format!("clicks: {}", self.clicks));
        let mut field = Node::new(Role::TextInput);
        field.set_author_id(FIELD);
        field.set_value(self.field.clone());
        field.add_action(Action::SetValue);
        let mut disabled = Node::new(Role::Button);
        disabled.set_author_id(DISABLED);
        disabled.add_action(Action::Click);
        disabled.set_disabled();
        TreeUpdate {
            nodes: vec![
                (ROOT_ID, root),
                (BUTTON_ID, button),
                (STATUS_ID, status),
                (FIELD_ID, field),
                (DISABLED_ID, disabled),
            ],
            tree: Some(Tree::new(ROOT_ID)),
            focus: ROOT_ID,
        }
    }

    /// One frame of one window: the model's actions, their effects, the present.
    fn frame(&mut self, ui: &PlainUi, window_id: &str) {
        for attributed in ui.begin_attributed_frame(window_id) {
            assert!(attributed.is_live(), "an action lost its window or handler reservation");
            assert_ne!(attributed.actor, 0);
            assert_ne!(attributed.session, 0);
            assert_ne!(attributed.correlation, 0);
            let request = attributed.request;
            match (request.action, request.target, request.data) {
                (Action::Click, BUTTON_ID, _) => {
                    self.clicks += 1;
                    ui.applied(window_id, BUTTON);
                }
                (Action::SetValue, FIELD_ID, Some(ActionData::Value(value))) => {
                    self.field = value.to_string();
                    ui.applied(window_id, FIELD);
                }
                _ => {}
            }
        }
        ui.presented(window_id, &self.tree(), GEOMETRY).expect("the fixture tree has unique author ids");
    }
}

struct Running {
    captures: frame_capture::CaptureSlot,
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

    fn reports_window_geometry(&self) -> bool {
        true
    }

    fn check_capture(&self, id: &str, digest: &str, request_id: u64) -> Option<frame_capture::CaptureAttribution> {
        use sha2::{Digest, Sha256};

        let record = self.captures.records().pop().expect("completed capture");
        assert_eq!(record.window_id, id);
        assert_eq!(record.content_sha256, digest);
        let actor = record.attribution.expect("admitted capture");
        assert_eq!(actor.correlation, format!("{:x}", Sha256::digest(request_id.to_string().as_bytes())));
        Some(actor)
    }

    fn detached_window(&self) -> Option<String> {
        Some(DETACHED.to_owned())
    }
}

/// One request on a connection of its own.
async fn request(fixture: &Running, method: &str, params: Value) -> Value {
    let mut stream = tokio::net::TcpStream::connect(&fixture.address).await.unwrap();
    let mut line = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
        "session_token": fixture.token,
        "client_session_id": "sign-out-client",
        "agent_label": "sign-out-agent",
    })
    .to_string();
    line.push('\n');
    stream.write_all(line.as_bytes()).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(20), BufReader::new(stream).read_line(&mut response))
        .await.unwrap().unwrap();
    serde_json::from_str(&response).unwrap()
}

#[test]
fn plain_host_passes_the_shared_conformance_suite() {
    conformance::with_binding(run_headless);
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn run_headless() {
    let ui = PlainUi::new();
    ui.register(DETACHED, "Detached").unwrap();
    let outcomes = Arc::new(Mutex::new(Vec::new()));
    let seen = outcomes.clone();
    ui.set_observer(Arc::new(move |operation, outcome| seen.lock().unwrap().push((operation, outcome))));
    let mut server = ui.serve_presented().await.expect("serve the fixture");

    let operator = Arc::new(Mutex::new(false));
    let pump = {
        let (ui, operator) = (ui.clone(), operator.clone());
        conformance::Pump::spawn(move |stop| {
            let mut main = Widgets::new();
            let mut detached = Widgets::new();
            while !stop.load(Ordering::Acquire) {
                {
                    let operator = operator.lock().unwrap();
                    if *operator {
                        ui.operator_input("main");
                    }
                    main.frame(&ui, "main");
                }
                detached.frame(&ui, DETACHED);
                if let Some(order) = ui.captures().take_order() {
                    order.settle(Ok(fixture_frame()));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };

    let fixture = Running {
        captures: ui.captures(),
        address: server.tcp_addr().to_owned(),
        token: server.binding().token.clone(),
        operator,
    };
    conformance::run(&fixture).await;
    assert_eq!(server.leases().active_resource_count(), 0, "a lease was not released");

    // Confirm which requests reached the capture slot.
    let records = ui.captures().records();
    assert!(records.iter().any(|record| record.window_id == DETACHED && record.renderer == "conformance"));

    drop(pump);

    // AC215-10: what the requests came to reached the host as closed codes.
    let outcomes = outcomes.lock().unwrap().clone();
    for expected in [
        (ArgusOperation::Action, ArgusOutcome::Completed),
        (ArgusOperation::Action, ArgusOutcome::Rejected),
        (ArgusOperation::Action, ArgusOutcome::Failed),
        (ArgusOperation::Snapshot, ArgusOutcome::Completed),
        (ArgusOperation::Snapshot, ArgusOutcome::Rejected),
        (ArgusOperation::Capture, ArgusOutcome::Completed),
    ] {
        assert!(outcomes.contains(&expected), "{expected:?} was not observed");
    }

    // AC215-7: a tree with two nodes at one address is not published.
    let mut duplicated = Widgets::new().tree();
    duplicated.nodes[2].1.set_author_id(BUTTON);
    let refused = ui.presented("main", &duplicated, GEOMETRY);
    assert!(matches!(refused, Err(AuthorIdError::Duplicate { ref author_id }) if author_id == BUTTON));
    assert_eq!(ui.frame_state("main"), Some(FrameState::NoFrameYet));

    // Check the whole composition even when the exposed snapshot is truncated.
    let mut large = Widgets::new().tree();
    let mut children = large.nodes[0].1.children().to_vec();
    for index in 0..semantic_snapshot::MAX_SNAPSHOT_NODES {
        let id = NodeId(6 + index as u64);
        children.push(id);
        large.nodes.push((id, Node::new(Role::Label)));
    }
    large.nodes[0].1.set_children(children);
    large.nodes.last_mut().unwrap().1.set_author_id(BUTTON);
    let refused = ui.presented("main", &large, GEOMETRY);
    assert!(matches!(refused, Err(AuthorIdError::Duplicate { ref author_id }) if author_id == BUTTON));
    assert_eq!(ui.frame_state("main"), Some(FrameState::NoFrameYet));

    // An order already picked up before retirement must not republish a capture.
    ui.presented("main", &Widgets::new().tree(), GEOMETRY).unwrap();
    let before = request(&fixture, "argus.inspect", json!({})).await;
    assert!(before["result"]["root"].to_string().contains(BUTTON));
    let queued = request(&fixture, "argus.click", json!({ "target": BUTTON })).await;
    assert_eq!(queued["result"]["queued"], true);
    let slots = ui.captures();
    let (wake, ready) = std::sync::mpsc::sync_channel(1);
    slots.set_waker(Arc::new(move || { let _ = wake.try_send(()); }));
    std::thread::scope(|scope| {
        let worker = scope.spawn(move || slots.try_capture(DETACHED));
        ready.recv_timeout(CAPTURE_DEADLINE).expect("pending capture");
        let order = ui.captures().take_order().expect("order taken before logout");
        assert_eq!(order.window_id(), DETACHED);
        assert!(matches!(ui.captures().try_capture("main"), Err(CaptureFailure::Busy)));
        ui.retire();
        assert!(ui.is_retired());
        order.settle(Ok(fixture_frame()));
        assert!(matches!(worker.join().unwrap(), Err(CaptureFailure::Revoked)));
    });
    assert!(ui.captures().records().is_empty());
    assert_eq!(ui.frame_state(DETACHED), None);
    for (method, params) in [
        ("argus.inspect", json!({})),
        ("argus.list_windows", json!({})),
        ("argus.screenshot", json!({ "window_id": DETACHED, "expected_revision": 1 })),
        ("argus.click", json!({ "target": BUTTON })),
    ] {
        let denied = request(&fixture, method, params).await;
        assert_eq!(denied["error"]["code"], -32001, "{method}");
        assert!(denied.get("result").is_none());
        assert_eq!(denied["error"]["message"], "Unauthorized");
    }
    ui.presented("main", &Widgets::new().tree(), GEOMETRY).unwrap();
    assert_eq!(ui.frame_state("main"), Some(FrameState::NoFrameYet));
    assert!(ui.begin_frame("main").is_empty(), "an action queued before the sign-out was delivered");
    server.shutdown();
}
