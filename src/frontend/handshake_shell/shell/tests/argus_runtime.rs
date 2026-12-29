//! HP215-RUNTIME. The shared Argus cases drive the shell's real UI loop on a private desktop.
//! The test supplies AccessKit content. Readback covers the shell surface only.
#![cfg(all(windows, target_arch = "x86_64"))]

#[path = "../../../handshake_host_ports/mcp_wire/tests/support/conformance.rs"]
mod conformance;
#[path = "../../../handshake_host_ports/ui_heartbeat/tests/support/limits.rs"]
mod limits;
#[path = "../../surface/tests/support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use conformance::{Fixture, Widgets, BUTTON, DISABLED, FIELD, STATUS};
use frame_capture::CaptureAttribution;
use handshake_diag_ring::ring::{DiagRingReaderV2, DiagRingWriterV2, Heartbeat};
use handshake_diag_ring::{DiagEventCode, DEFAULT_CAPACITY};
use handshake_shell::{
    run_program, Action, Argus, ArgusContent, DetachedSpec, DeviceAuthority, ExitKind, NoWatcher,
    ProgramConfig, TestBinary, WindowKind,
};
use handshake_shell_accessibility::accesskit::{Action as AccessAction, Node, Rect, Role};
use handshake_shell_accessibility::{
    AccessRequest, AccessTarget, Attribution, NodeKey, Origin, RequestData, SemanticFrame, SemanticNode,
};
use handshake_shell_window::LogicalSize;
use limits::{RingFile, TimeLimit};
use mcp_wire::diagnostics::{ArgusOperation, ArgusOutcome};
use mcp_wire::plain::PlainUi;
use semantic_snapshot::FrameState;
use support::desktop::on_private_desktop;
use support::gpu_env::{in_own_process, ran_in_its_own_process};

const DETACHED: &str = "detached-1";
const WAIT: Duration = Duration::from_secs(4);
const CLICK: NodeKey = NodeKey(1);
const EDIT: NodeKey = NodeKey(3);

#[derive(Debug)]
enum Control {
    Operator(bool, SyncSender<()>),
    Block(SyncSender<()>, Receiver<()>),
}

struct Content {
    main: Widgets,
    detached: Widgets,
    first_click: Option<Attribution>,
    control: Receiver<Control>,
    operator_active: bool,
}

impl Content {
    fn widgets(&mut self, id: &str) -> &mut Widgets {
        match id {
            "main" => &mut self.main,
            DETACHED => &mut self.detached,
            _ => panic!("unexpected shell window {id}"),
        }
    }
}

impl ArgusContent for Content {
    fn operator_input(&self, id: &str) -> bool {
        id == "main" && self.operator_active
    }

    fn frame(&mut self, id: &str) -> SemanticFrame {
        if let Ok(command) = self.control.try_recv() {
            match command {
                Control::Operator(active, acknowledged) => {
                    self.operator_active = active;
                    acknowledged.send(()).unwrap();
                }
                Control::Block(entered, resume) => {
                    entered.send(()).unwrap();
                    resume.recv_timeout(WAIT).expect("the reader releases the owned UI block");
                }
            }
        }
        let widgets = self.widgets(id);
        let item = |key: NodeKey, role, author: &str| {
            let mut node = Node::new(role);
            node.set_author_id(author);
            let y = (key.0 - 1) as f64 * 24.0;
            node.set_bounds(Rect::new(0.0, y, 150.0, y + 22.0));
            SemanticNode::new(key, node)
        };
        let mut button = item(CLICK, Role::Button, BUTTON);
        button.node.add_action(AccessAction::Click);
        let mut status = item(NodeKey(2), Role::Label, STATUS);
        status.node.set_value(format!("clicks: {}", widgets.clicks));
        let mut field = item(EDIT, Role::TextInput, FIELD);
        field.node.set_value(widgets.field.clone());
        field.node.add_action(AccessAction::SetValue);
        let mut disabled = item(NodeKey(4), Role::Button, DISABLED);
        disabled.node.add_action(AccessAction::Click);
        disabled.node.set_disabled();
        let nodes = vec![button, status, field, disabled];
        SemanticFrame {
            name: Some(if id == "main" { "Handshake" } else { "Detached" }.to_owned()),
            top: nodes.iter().map(|n| n.key).collect(),
            nodes,
            focus: None,
        }
    }

    fn apply(&mut self, id: &str, request: &AccessRequest) -> bool {
        let Origin::ModelAction(who) = request.origin() else {
            panic!("a wire action lost its model attribution")
        };
        match (request.action(), request.target(), request.data()) {
            (AccessAction::Click, AccessTarget::Node(CLICK), _) => {
                if id == "main" {
                    if let Some(first) = self.first_click {
                        assert_ne!(first.actor, who.actor);
                        assert_ne!(first.session, who.session);
                        assert_ne!(first.correlation, who.correlation);
                    } else {
                        self.first_click = Some(who);
                    }
                }
                self.widgets(id).clicks += 1;
            }
            (AccessAction::SetValue, AccessTarget::Node(EDIT), Some(RequestData::Value(text))) => {
                self.widgets(id).field = text.clone();
            }
            _ => panic!("unexpected request {request:?}"),
        }
        true
    }
}

struct Running {
    ui: PlainUi,
    address: String,
    token: String,
    control: SyncSender<Control>,
    refresh: Arc<dyn Fn() + Send + Sync>,
}

impl Fixture for Running {
    fn address(&self) -> String {
        self.address.clone()
    }

    fn token(&self) -> String {
        self.token.clone()
    }

    fn reports_window_geometry(&self) -> bool {
        true
    }

    fn detached_window(&self) -> Option<String> {
        Some(DETACHED.to_owned())
    }

    fn set_operator_active(&self, active: bool) {
        let (ack, result) = sync_channel(1);
        self.control.try_send(Control::Operator(active, ack)).unwrap();
        (self.refresh)();
        result.recv_timeout(WAIT).expect("UI applied the Operator state before client dispatch");
    }

    fn capture_size(&self, id: &str) -> (u32, u32) {
        let Some(FrameState::Presented { geometry, .. }) = self.ui.frame_state(id) else {
            panic!("no presented frame for {id}")
        };
        (geometry.physical_width, geometry.physical_height)
    }

    fn check_capture(&self, id: &str, sha256: &str, _request_id: u64) -> Option<CaptureAttribution> {
        let records = self.ui.captures().records();
        let record = records.last().expect("a completed readback");
        assert_eq!(record.window_id, id);
        assert_eq!(record.content_sha256, sha256);
        assert!(record.renderer.strip_prefix("vulkan ").is_some_and(|name| !name.is_empty()));
        assert!(record.revision > 0);
        if let Some(previous) = records.iter().rev().skip(1).find(|entry| entry.window_id == id) {
            assert!(record.revision > previous.revision, "reused a previous frame");
        }
        let region = record.region;
        assert_eq!((region.x, region.y), (0, 0));
        assert_eq!((region.width, region.height), self.capture_size(id));
        let attribution = record.attribution.as_ref().expect("attributed wire capture");
        eprintln!(
            "HSK_GPU HP215_READBACK window={id} renderer={:?} region={region:?} revision={} sha256={sha256}",
            record.renderer, record.revision
        );
        Some(attribution.clone())
    }
}

fn wait_for(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for the UI loop");
        thread::sleep(Duration::from_millis(5));
    }
}

fn next_beat(reader: &DiagRingReaderV2, after: u64) -> Heartbeat {
    let mut sample = None;
    wait_for(|| {
        sample = reader.read_heartbeat().filter(|beat| beat.counter > after);
        sample.is_some()
    });
    sample.unwrap()
}

fn check_ring(reader: &DiagRingReaderV2) {
    let retained = reader.read_last_n(reader.capacity());
    for (operation, outcome) in [
        (ArgusOperation::Action, ArgusOutcome::Completed),
        (ArgusOperation::Action, ArgusOutcome::Rejected),
        (ArgusOperation::Action, ArgusOutcome::Failed),
        (ArgusOperation::Snapshot, ArgusOutcome::Completed),
        (ArgusOperation::Snapshot, ArgusOutcome::Rejected),
        (ArgusOperation::Capture, ArgusOutcome::Completed),
    ] {
        assert!(retained.iter().any(|entry| {
            entry.event.event_code == DiagEventCode::Other.as_u16()
                && entry.event.counter_a == operation as u64
                && entry.event.counter_b == outcome as u64
        }), "missing ring event {operation:?} {outcome:?}");
        eprintln!("HSK_GPU HP215_RING {operation:?} {outcome:?}");
    }
    assert_eq!(retained.iter().filter(|entry| {
        entry.event.event_code == DiagEventCode::Shutdown.as_u16()
    }).count(), 1);
}

// Only the parent owns this freshly created discovery directory. The GPU child inherits it
// at launch, so neither the Operator's binding nor the test runner's environment changes.
struct Discovery(PathBuf);

impl Drop for Discovery {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            eprintln!("HSK_GPU_LEFTOVER {} {error}", self.0.display());
            assert!(thread::panicking(), "Argus test directory not reclaimed");
        }
    }
}

#[test]
fn quiet_argus_runtime() {
    let base = Path::new(env!("CARGO_TARGET_TMPDIR"));
    if std::env::var_os("HANDSHAKE_VULKAN_TEST_PROCESS").is_none() {
        let dir = base.join(format!("argus-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&dir).expect("a fresh discovery directory");
        let owned = Discovery(dir);
        in_own_process!(&[("LOCALAPPDATA", owned.0.to_str().unwrap())]);
        unreachable!("the test's parent returns after the GPU child exits");
    }
    let data = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap());
    assert_eq!(data.parent(), Some(base));
    assert!(data.file_name().unwrap().to_string_lossy().starts_with("argus-"));

    let _limit = TimeLimit::new(Duration::from_secs(75));
    let ring = RingFile::new("argus");
    let path = ring.path().to_owned();
    let nonce = rand::random();
    let outcome = on_private_desktop(Duration::from_secs(90), move || {
        let writer = DiagRingWriterV2::create(&path, DEFAULT_CAPACITY, nonce).unwrap();
        let reader = DiagRingReaderV2::open(&path, nonce).unwrap();
        // Public pre-login content only. Both clients authenticate with the server-issued token.
        let ui = PlainUi::new();
        assert_eq!(ui.frame_state("main"), Some(FrameState::NoFrameYet));
        let (control, requested) = sync_channel(1);
        let argus = Argus::new(ui.clone()).with_content(Box::new(Content {
            main: Widgets::new(),
            detached: Widgets::new(),
            first_click: None,
            control: requested,
            operator_active: false,
        }));
        let refresh = argus.refresh();
        let mut config = ProgramConfig::new(Some(writer));
        config.title = "Handshake".to_owned();
        config.size = LogicalSize::new(300.0, 180.0);
        config.plan.push(Action::Open(DetachedSpec::new(
            WindowKind::DetachedPane, "Detached", LogicalSize::new(240.0, 140.0),
        ).unwrap()));
        config.argus = Some(argus);
        config.end_after.time = Some(Duration::from_secs(15));
        let authority = DeviceAuthority::Test(TestBinary::declare("argus_runtime"));
        assert!(authority.receipt().contains("product=false"));

        thread::scope(|scope| {
            let clients = scope.spawn(move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2).enable_all().build().unwrap();
                let mut server = runtime.block_on(Argus::serve(&ui)).expect("shell TCP service");
                let fixture = Running {
                    ui, address: server.tcp_addr().to_owned(), token: server.binding().token.clone(),
                    control, refresh,
                };
                wait_for(|| matches!(fixture.ui.frame_state(DETACHED), Some(FrameState::Presented { .. })));
                runtime.block_on(conformance::run(&fixture));

                let before = next_beat(&reader, 0);
                let idle = next_beat(&reader, before.counter);
                assert!(idle.timestamp_nanos > before.timestamp_nanos);
                assert!(idle.timestamp_nanos - before.timestamp_nanos <= 250_000_000);
                let (entered, blocked) = sync_channel(1);
                let (resume, released) = sync_channel(1);
                fixture.control.try_send(Control::Block(entered, released)).unwrap();
                (fixture.refresh)();
                blocked.recv_timeout(WAIT).expect("the shell entered the owned UI block");
                let frozen = reader.read_heartbeat().unwrap();
                thread::sleep(Duration::from_millis(500));
                let stale = reader.read_heartbeat().unwrap();
                resume.send(()).unwrap();
                assert_eq!(stale, frozen, "a background writer masked a UI block");
                let recovered = next_beat(&reader, frozen.counter);
                assert!(recovered.timestamp_nanos > frozen.timestamp_nanos);
                eprintln!("HSK_GPU HP215_BEATS {before:?} {idle:?} {frozen:?} {stale:?} {recovered:?}");
                server.shutdown();
                assert!(server.binding_removed());
            });
            let result = run_program(config, authority, Box::new(NoWatcher));
            eprintln!("HSK_GPU HP215_RUNTIME {}", result.line());
            clients.join().unwrap();
            result
        })
    });
    assert_eq!(outcome.kind, ExitKind::Clean, "{}", outcome.line());
    let report = outcome.report.unwrap();
    assert_eq!(report.run.windows_created, 2);
    assert_eq!(report.run.windows_destroyed, 2);
    assert_eq!(report.run.quiet_broken, 0);
    assert_eq!(report.attach_refused, 0);
    assert_eq!(report.argus_observations_dropped, 0);
    assert_eq!(report.access.frames_refused, 0);
    assert!(report.access.frames >= 2);
    assert_eq!(report.ledger_admitted, 2);
    assert_eq!(report.present.errors, 0);
    assert_eq!(report.present.captures, 3, "two main readbacks and one detached");
    assert_eq!(report.present.claims_abandoned, 0);
    assert_eq!(report.present.claims_settled, 2);
    assert!(report.settled && report.ring_marked);
    support::assert_shutdown_proved(&report.present, 2);
    check_ring(&DiagRingReaderV2::open(ring.path(), nonce).unwrap());
}
