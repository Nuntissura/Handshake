//! MT-203 joint check: the shell program itself (`run_program`, what the product binary calls) under a declared test
//! authority, with the gate's Kumihimo painter installed on the root and one detached window, Argus readback of both
//! over the wire, and the standalone signed watcher, in one run on the one GPU owner.
//!
//! The windows are quiet. Run it only on an attested private desktop, as the other window cases of this gate.
#![cfg(windows)]

#[path = "../../handshake_host_ports/ui_heartbeat/tests/support/limits.rs"]
mod limits;
#[allow(dead_code)] // The staged cases of the shell use the rest.
#[path = "../../handshake_shell/shell/tests/palmistry_live_support/mod.rs"]
mod live;
mod support;

use std::cell::{Cell, RefCell};
use std::io::{BufRead, BufReader, Cursor, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine;
use handshake_diag_ring::ring::DiagRingReaderV2;
use handshake_diag_ring::schema::DiagEventV2;
use handshake_diag_ring::{DiagEventCode, DiagPhase, DiagSeverity};
use handshake_shell::palmistry::{self, PalmistryWatcher, Seams};
use handshake_shell::{
    Action, Argus, ArgusContent, ContentInstaller, DetachedSpec, DeviceAuthority, EndAfter, ExitKind,
    NoWatcher, ProgramConfig, TestBinary, WatcherAck, WindowKind, run_program,
};
use handshake_shell_accessibility::{AccessRequest, SemanticFrame};
use handshake_shell_gate::kumihimo_frame::{FrameSlot, install_window_painter};
use handshake_shell_surface::DEFAULT_RESERVE_PER_WINDOW;
use handshake_shell_window::{Display, LogicalSize, PhysicalPosition, Placement};
use handshake_vulkan_renderer::{
    ClaimInfo, DeviceClass, DeviceFate, DeviceIdentity, Extent, LedgerUsage, MemorySnapshot,
    OperationKind, OwnerPhase, RecordAborted,
};
use kumihimo_ui::gallery::{GalleryIcons, Scene};
use kumihimo_ui::paint::{Canvas, paint};
use kumihimo_ui::tokens::{ColorToken, Theme};
use kumihimo_vulkan::prepare::{FrameCaps, PreparedFrame, prepare_frame};
use kumihimo_vulkan::ui::UiLimits;
use limits::TimeLimit;
use mcp_wire::binding::{ProcessBirthIdentity, process_birth_identity};
use mcp_wire::diagnostics::{ArgusOperation, ArgusOutcome};
use mcp_wire::plain::PlainUi;
use semantic_snapshot::FrameState;
use serde_json::{Value, json};
use support::{DrainOnExit, largest_difference, panel};

static ROOT: FrameSlot = FrameSlot::new();
static DETACHED: FrameSlot = FrameSlot::new();
const MAIN: &str = "main";
const PANE: &str = "detached-1";
const WAIT: Duration = Duration::from_secs(10);
/// Frames the plan waits for before it closes the detached window. Two idle quiet windows present a handful by
/// themselves; the reader presents the rest on purpose, after it read both windows back.
const CLOSE_AFTER: u64 = 24;
/// Frames after which the program ends by itself: the reader presents them after it read the survivor back. Far more
/// than one of the plan's 100 ms turns can add to `CLOSE_AFTER`.
const END_AFTER: u64 = 144;
/// A closed window proves its presents ended before it is destroyed, within two seconds (`Shell::close_window`).
const CLOSE_PROOF: Duration = Duration::from_millis(2500);
/// The shell's packing of an owner row: `GPU | number << 16 | module` in `counter_a` (`gpu_diagnostics.rs`).
const GPU: u64 = 0x4750_5500 << 32;
const PHASE: u64 = GPU | 1 << 16;
const SHUTDOWN_OUTSTANDING: u64 = GPU | 14 << 16;
const CHARGED_BYTES: u64 = GPU | 240 << 16;

struct Named;

impl ArgusContent for Named {
    fn frame(&mut self, id: &str) -> SemanticFrame {
        SemanticFrame::named_group(id, "Kumihimo gallery")
    }

    fn apply(&mut self, _: &str, _: &AccessRequest) -> bool {
        false
    }
}

fn background() -> [u8; 4] {
    let color = ColorToken::SurfacePanel.resolve(Theme::Dark);
    [color.r, color.g, color.b, color.a]
}

fn scene_frame(scene: Scene, extent: Extent) -> Result<(PreparedFrame, [u8; 4]), RecordAborted> {
    let (panel, mut text, scale) = panel(scene, extent);
    let frame = prepare_frame(
        (extent.width, extent.height), &[panel.display_list()], scale, &mut text,
        &mut GalleryIcons::default(), UiLimits::default(), FrameCaps::default(), false,
    ).map_err(|_| RecordAborted)?;
    let stats = frame.stats();
    if stats.glyph_refusals != 0 || stats.missing_resources != 0 {
        return Err(RecordAborted);
    }
    Ok((frame, background()))
}

fn cpu_painting(scene: Scene, size: Extent) -> Canvas {
    let (panel, mut text, scale) = panel(scene, size);
    let mut cpu = Canvas::new(size.width, size.height, ColorToken::SurfacePanel.resolve(Theme::Dark)).unwrap();
    paint(&mut cpu, panel.display_list(), scale, &mut text, &mut GalleryIcons::default());
    cpu
}

/// What the owner held when a window's painter was installed.
struct Mounted {
    kind: WindowKind,
    window: u64,
    device: DeviceIdentity,
    usage: LedgerUsage,
    memory: Option<MemorySnapshot>,
}

/// One Argus readback, decoded.
struct Shot {
    window: &'static str,
    size: Extent,
    rgba: Vec<u8>,
    sha256: String,
    renderer: String,
    revision: u64,
}

struct Wire {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
    token: String,
    next_id: u64,
}

impl Wire {
    fn connect(address: &str, token: String) -> Self {
        let writer = TcpStream::connect(address).expect("connect to the shell's Argus server");
        writer.set_read_timeout(Some(Duration::from_secs(20))).expect("a bounded read");
        let reader = BufReader::new(writer.try_clone().expect("the read half"));
        Self { reader, writer, token, next_id: 0 }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let mut line = json!({
            "jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params,
            "session_token": self.token, "client_session_id": "joint-client", "agent_label": "joint-agent",
        })
        .to_string();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).expect("write a request");
        let mut response = String::new();
        let read = self.reader.read_line(&mut response).expect("read a response");
        assert!(read > 0, "{method}: the server closed the connection");
        let response: Value = serde_json::from_str(&response).expect("a response is one JSON line");
        assert_eq!(response["id"], self.next_id, "{method}");
        response
    }

    /// One readback of `window` at its listed revision, asked again when a frame replaced that revision in between.
    fn shot(&mut self, ui: &PlainUi, window: &'static str) -> Shot {
        for _ in 0..5 {
            let listed = self.call("argus.list_windows", json!({}));
            let revision = listed["result"]["windows"]
                .as_array()
                .and_then(|windows| windows.iter().find(|entry| entry["window_id"] == window))
                .and_then(|entry| entry["revision"].as_u64())
                .unwrap_or_else(|| panic!("{window} is not listed"));
            let response = self.call("argus.screenshot", json!({ "window_id": window, "expected_revision": revision }));
            let error = &response["error"];
            if error["message"].as_str().is_some_and(|message| message.contains("stale")) {
                continue;
            }
            assert!(error.is_null(), "{window}: {error}");
            let result = &response["result"];
            assert_eq!(result["window_id"], window);
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(result["png_base64"].as_str().expect("the PNG"))
                .expect("standard base64");
            let mut decoder = png::Decoder::new(Cursor::new(bytes)).read_info().expect("a PNG header");
            let mut rgba = vec![0; decoder.output_buffer_size().expect("a PNG that fits")];
            let image = decoder.next_frame(&mut rgba).expect("PNG pixels");
            assert_eq!((image.color_type, image.bit_depth), (png::ColorType::Rgba, png::BitDepth::Eight));
            let size = Extent { width: image.width, height: image.height };
            assert_eq!(result["width"], size.width);
            assert_eq!(result["height"], size.height);
            // The shell's own record of what it read back from the presented swapchain image.
            let record = ui.captures().records().pop().expect("a completed readback");
            assert_eq!(record.window_id, window);
            assert_eq!(result["sha256"], record.content_sha256.as_str());
            assert_eq!((record.region.x, record.region.y), (0, 0));
            assert_eq!((record.region.width, record.region.height), (size.width, size.height));
            assert!(record.attribution.is_some(), "an attributed wire readback");
            return Shot {
                window,
                size,
                rgba,
                sha256: record.content_sha256,
                renderer: record.renderer,
                revision: record.revision,
            };
        }
        panic!("{window}: the window revision never held still");
    }
}

fn wait_for(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// The Argus client: reads both windows back, lets the plan close the detached one, reads the survivor back once that
/// window is gone, and lets the program end.
fn read_back(ui: PlainUi, refresh: Arc<dyn Fn() + Send + Sync>, survivor: Arc<AtomicBool>) -> Vec<Shot> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("the server's runtime");
    let mut server = runtime.block_on(Argus::serve(&ui)).expect("the shell's Argus server");
    let mut wire = Wire::connect(server.tcp_addr(), server.binding().token.clone());
    wait_for("both windows to present", || {
        [MAIN, PANE].iter().all(|id| matches!(ui.frame_state(id), Some(FrameState::Presented { .. })))
    });
    let mut shots = vec![wire.shot(&ui, MAIN), wire.shot(&ui, PANE)];
    // Each refresh has every open window present again, which is what the plan's close waits for.
    wait_for("the plan to close the detached window", || {
        refresh();
        ui.frame_state(PANE).is_none()
    });
    thread::sleep(CLOSE_PROOF);
    survivor.store(true, Ordering::Release);
    shots.push(wire.shot(&ui, MAIN));
    while !ui.is_retired() {
        refresh();
        thread::sleep(Duration::from_millis(5));
    }
    server.shutdown();
    assert!(server.binding_removed(), "the Argus binding file stays behind");
    shots
}

/// The Argus server publishes its binding below `LOCALAPPDATA`: a fresh directory of this proof root, never the
/// Operator's own.
fn confine_app_data(proof_root: &Path) {
    let data = PathBuf::from(std::env::var_os("LOCALAPPDATA").expect("LOCALAPPDATA"))
        .canonicalize()
        .expect("the proof's app-data directory");
    assert!(data != proof_root && data.starts_with(proof_root), "LOCALAPPDATA outside the proof root: {data:?}");
    assert!(std::fs::read_dir(&data).expect("app-data directory").next().is_none(), "LOCALAPPDATA is not fresh");
}

fn rows(events: &[DiagEventV2], key: u64) -> Vec<u64> {
    events.iter().rev().filter(|row| row.event.counter_a == key).map(|row| row.event.counter_b).collect()
}

#[test]
#[ignore = "MT-203 joint: attested private desktop, physical Vulkan GPU, standalone signed watcher, fresh proof root"]
fn the_program_presents_kumihimo_frames_to_argus_under_the_signed_watcher() {
    let _limit = TimeLimit::new(Duration::from_secs(90));
    let directory = live::proof_dir("joint", "HANDSHAKE_PALMISTRY_EXE");
    confine_app_data(directory.parent().expect("proof root"));
    let _cleanup = [DrainOnExit(&ROOT), DrainOnExit(&DETACHED)];

    let ring_path = directory.join("watcher.ring");
    let prepared = palmistry::prepare(Some(&ring_path), &Seams::production());
    assert_eq!(prepared.degrade, None);
    let lease = prepared.lease.expect("the shell holds the lease");
    let inputs = prepared.inputs;
    let mut handle = palmistry_launch::launch_palmistry_signed_at(
        &palmistry_launch::resolve_palmistry_exe().expect("built watcher"),
        &inputs.session,
        &ring_path,
        &inputs.control_socket,
        &lease,
        inputs.process_instance_id,
        inputs.launch_nonce,
        inputs.signing_seed(),
        inputs.transport_public_key,
    )
    .expect("signed launch");
    let registration = handle
        .registration_ready()
        .map(|(ready, birth)| (ready.identity.clone(), ready.public_verifier, birth));
    let watcher = PalmistryWatcher::from_handle(handle);
    let (identity, public_verifier, watcher_birth) = registration.expect("authenticated live watcher");
    assert!(watcher.confirmed() && watcher.holds_watcher());
    let session = inputs.session.session_id.clone();
    live::publish_identity(
        &directory,
        (&session, inputs.process_instance_id, inputs.launch_nonce),
        &identity,
        public_verifier,
        watcher_birth,
    );
    let Ok(ProcessBirthIdentity::Windows { creation_time_100ns: born }) = process_birth_identity(std::process::id())
    else {
        panic!("this process has no readable birth");
    };
    assert_eq!((identity.parent_pid, identity.parent_os_creation_time_100ns), (std::process::id(), born));

    let claims: [Rc<Cell<Option<ClaimInfo>>>; 2] = Default::default();
    let drift = Rc::new(Cell::new(false));
    let mounted = Rc::new(RefCell::new(Vec::new()));
    let survivor = Arc::new(AtomicBool::new(false));
    let install: ContentInstaller = {
        let (claims, drift, mounted, survivor) = (claims.clone(), drift.clone(), mounted.clone(), survivor.clone());
        Box::new(move |shell, window, kind| {
            let owner = shell.owner();
            mounted.borrow_mut().push(Mounted {
                kind,
                window: window.number(),
                device: owner.identity(),
                usage: owner.usage(),
                memory: owner.memory_snapshot().ok(),
            });
            let root = kind == WindowKind::Root;
            let claim = claims[usize::from(!root)].clone();
            let (drift, survivor) = (drift.clone(), survivor.clone());
            install_window_painter(shell, window, if root { &ROOT } else { &DETACHED }, move |info, extent| {
                // No device is lost in this run, so a window keeps the claim it was admitted with.
                if claim.replace(Some(*info)).is_some_and(|prior| prior != *info) {
                    drift.set(true);
                    return Err(RecordAborted);
                }
                let scene = match (root, survivor.load(Ordering::Acquire)) {
                    (true, false) => Scene::Toolbar,
                    (true, true) => Scene::Slider,
                    (false, _) => Scene::LayerRow,
                };
                scene_frame(scene, extent)
            })
        })
    };

    let ui = PlainUi::new();
    let argus = Argus::new(ui.clone()).with_content(Box::new(Named));
    let refresh = argus.refresh();
    let mut config = ProgramConfig::new(Some(prepared.ring.expect("the launcher's V2 ring")));
    config.title = "Handshake".to_owned();
    config.size = LogicalSize::new(360.0, 120.0);
    config.placement = Some(Placement::At(PhysicalPosition::new(40, 40)));
    config.end_after = EndAfter {
        time: Some(Duration::from_secs(30)),
        frames_presented: Some(END_AFTER),
    };
    let pane = DetachedSpec::new(WindowKind::DetachedPane, "Detached", LogicalSize::new(400.0, 160.0))
        .expect("a detached pane");
    config.plan = vec![
        Action::Open(pane),
        Action::AwaitCreated(2),
        Action::AwaitPresented(CLOSE_AFTER),
        Action::CloseDetached(0),
        Action::AwaitSurvivors,
    ];
    config.argus = Some(argus);
    config.content = Some(install);
    let authority = DeviceAuthority::Test(TestBinary::declare("joint_program_painter"));
    let receipt = authority.receipt();
    assert!(receipt.contains("product=false"), "{receipt}");

    let (outcome, shots) = thread::scope(|scope| {
        let reader = {
            let survivor = survivor.clone();
            scope.spawn(move || read_back(ui, refresh, survivor))
        };
        let outcome = run_program(config, authority, Box::new(watcher));
        drop(lease);
        (outcome, reader.join())
    });
    assert_eq!(outcome.kind, ExitKind::Clean, "{}", outcome.line());
    let shots = shots.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    let report = outcome.report.expect("the loop ran");

    // One program, two windows of two kinds, quiet, and the plan closed the detached one while the root went on.
    assert_eq!((report.windows.of(WindowKind::Root), report.windows.of(WindowKind::DetachedPane)), (1, 1));
    assert_eq!((report.run.windows_created, report.run.windows_destroyed, report.run.windows_left), (2, 2, 0));
    assert_eq!((report.run.quiet_broken, report.key_reuse, report.plan_refused), (0, 0, 0));
    assert!(report.plan_done, "{report:?}");
    assert_eq!((report.windows_closed_early, report.survivors_presented), (1, Some(true)));
    assert_eq!((report.attach_refused, report.watch_refused, report.argus_observations_dropped), (0, 0, 0));
    assert_eq!(report.access.frames_refused, 0);

    // One owner, one device generation, one Display claim per window, each with its own painter.
    let mounted = mounted.borrow();
    let [root, pane] = mounted.as_slice() else {
        panic!("{} painters were installed", mounted.len());
    };
    assert_eq!((root.kind, pane.kind), (WindowKind::Root, WindowKind::DetachedPane));
    assert_ne!(root.window, pane.window);
    assert_eq!(root.device, pane.device);
    let device = &root.device;
    assert!(!matches!(device.class, DeviceClass::Cpu | DeviceClass::Other), "{device:?}");
    assert!(!drift.get(), "a window drew under a second claim");
    let claims = claims.each_ref().map(|claim| claim.get().expect("a window's claim"));
    assert_ne!(claims[0].id, claims[1].id);
    assert_ne!(claims[0].client, claims[1].client);
    for (claim, at) in claims.iter().zip([root, pane]) {
        assert_eq!(claim.operation, OperationKind::Display);
        assert_eq!(claim.operation_id.0, u128::from(at.window));
        assert_eq!((claim.device, claim.generation), (device.key, 1));
        assert_eq!(claim.reserved_bytes, DEFAULT_RESERVE_PER_WINDOW);
    }
    assert_eq!(claims[0].module, claims[1].module);
    assert_eq!((report.ledger_admitted, report.ledger_generations, report.claims_peak), (2, 1, 2));

    // The ledger at its peak, as the second painter was installed, and at the owner's close.
    assert_eq!((root.usage.open_claims, root.usage.charged_bytes), (1, DEFAULT_RESERVE_PER_WINDOW));
    assert_eq!((pane.usage.open_claims, pane.usage.charged_bytes), (2, 2 * DEFAULT_RESERVE_PER_WINDOW));
    assert_eq!(pane.usage.reserved_bytes, pane.usage.charged_bytes);
    let present = report.present;
    assert_eq!((present.errors, present.device_losses, present.closes_unproven), (0, 0, 0), "{present:?}");
    assert_eq!((present.surfaces_made, present.surfaces_released, present.targets_released), (2, 2, 2));
    assert_eq!((present.claims_settled, present.claims_abandoned, present.captures), (2, 0, 3));
    let closed = present.shutdown.expect("the owner's report at its close");
    assert!(closed.is_settled() && closed.device == DeviceFate::Destroyed, "{closed:?}");
    assert_eq!((closed.open_claims, closed.charged_bytes, closed.in_flight, closed.leases), (0, 0, 0, 0));
    for slot in [&ROOT, &DETACHED] {
        assert!(slot.drain(Duration::ZERO).expect("the window's pass retired").is_none());
    }

    // Argus read what each window presented: the asset's CPU painting of the same list, within one step a channel.
    assert_eq!(shots.iter().map(|shot| shot.window).collect::<Vec<_>>(), [MAIN, PANE, MAIN]);
    assert_ne!(shots[0].size, shots[1].size);
    assert_eq!(shots[0].size, shots[2].size);
    assert!(shots[2].revision > shots[0].revision, "the survivor's readback is a later frame");
    assert!(shots[0].rgba != shots[2].rgba, "stale survivor image");
    let mut readbacks = Vec::new();
    for (shot, (file, scene)) in shots.iter().zip([
        ("root.rgba", Scene::Toolbar),
        ("detached.rgba", Scene::LayerRow),
        ("survivor.rgba", Scene::Slider),
    ]) {
        assert_eq!(shot.renderer, format!("vulkan {}", device.name));
        std::fs::File::create_new(directory.join(file))
            .expect("fresh image")
            .write_all(&shot.rgba)
            .expect("save RGBA8");
        let cpu = cpu_painting(scene, shot.size);
        let painted = shot.rgba.chunks_exact(4).filter(|texel| **texel != background()).count();
        let difference = largest_difference(cpu.rgba(), &shot.rgba);
        assert!(painted > 0 && difference <= 1, "{file}: painted {painted}, difference {difference}");
        readbacks.push(json!({
            "file": file, "window": shot.window, "scene": scene.name(),
            "extent": [shot.size.width, shot.size.height], "frame": shot.revision, "png_sha256": shot.sha256,
            "painted_texels": painted, "largest_channel_difference": difference,
        }));
    }

    // The settled shutdown reached the signed session's ring once and the watcher acknowledged it.
    assert!(report.settled && report.ring_marked, "{report:?}");
    assert_eq!(report.watcher, Some(WatcherAck::Acknowledged));
    let published = report.shutdown_event.expect("the shell published its settled shutdown");
    let reader = DiagRingReaderV2::open(&ring_path, inputs.launch_nonce).expect("signed session's V2 ring");
    let events = reader.read_last_n(reader.capacity());
    let shutdowns: Vec<_> = events
        .iter()
        .filter(|row| row.event.event_code == DiagEventCode::Shutdown.as_u16())
        .collect();
    assert_eq!(shutdowns.len(), 1, "one shutdown in the signed session's ring");
    assert!(DiagEventV2::ordinary(published) == Some(*shutdowns[0]), "the report and the ring disagree");
    assert_eq!(
        (published.phase_marker, published.severity),
        (DiagPhase::End.as_u8(), DiagSeverity::Info.as_u8())
    );
    // The owner's own rows in that ring: its phases in order, the charge it sampled, nothing charged at its close.
    let phases = [OwnerPhase::Opening, OwnerPhase::Open, OwnerPhase::ShuttingDown, OwnerPhase::Closed];
    assert_eq!(rows(&events, PHASE), phases.map(|phase| u64::from(phase.number())));
    let charged = rows(&events, CHARGED_BYTES);
    let reserved = [DEFAULT_RESERVE_PER_WINDOW, 2 * DEFAULT_RESERVE_PER_WINDOW];
    assert!(!charged.is_empty() && charged.iter().all(|bytes| reserved.contains(bytes)), "{charged:?}");
    assert_eq!(rows(&events, SHUTDOWN_OUTSTANDING), [0]);
    let captures = rows(&events, ArgusOperation::Capture as u64)
        .into_iter()
        .filter(|outcome| *outcome == ArgusOutcome::Completed as u64)
        .count();
    assert_eq!(captures, 3, "one completed Argus capture a readback");
    live::lifecycle(&directory, &session, std::process::id(), true);
    for kind in ["json", "dmp"] {
        assert!(!directory.join(format!("palmistry-crash-{session}.{kind}")).exists());
    }

    println!(
        "MT203_JOINT_PROGRAM {}",
        json!({
            "authority": receipt,
            "process": { "pid": std::process::id(), "creation_time_100ns": born },
            "watcher": {
                "session_id": session, "pid": identity.watcher_pid, "creation_time_100ns": watcher_birth.get(),
                "acknowledged": true,
            },
            "device": {
                "backend": "vulkan", "name": device.name, "vendor_id": device.key.vendor_id,
                "device_id": device.key.device_id, "class": device.class.key(), "api_version": device.api_version,
                "driver_version": device.driver_version, "generation": claims[0].generation,
            },
            "claims": claims.iter().zip([root, pane]).map(|(claim, at)| json!({
                "window": at.window, "kind": at.kind.name(), "claim": claim.id.get(), "client": claim.client.0,
                "reserved_bytes": claim.reserved_bytes,
            })).collect::<Vec<_>>(),
            "peak": {
                "open_claims": pane.usage.open_claims, "charged_bytes": pane.usage.charged_bytes,
                "owned_bytes": pane.usage.owned_bytes, "owned_resources": pane.usage.owned_resources,
                "in_flight": pane.usage.in_flight, "leases": pane.usage.leases,
                "memory": format!("{:?}", pane.memory),
            },
            "closed": {
                "open_claims": closed.open_claims, "retained_claims": closed.retained_claims,
                "charged_bytes": closed.charged_bytes, "in_flight": closed.in_flight, "leases": closed.leases,
                "lost_devices_held": closed.lost_devices_held, "device": format!("{:?}", closed.device),
            },
            "present": {
                "frames_presented": present.frames_presented, "captures": present.captures,
                "claims_settled": present.claims_settled, "targets_released": present.targets_released,
                "surfaces_released": present.surfaces_released, "quiet_broken": report.run.quiet_broken,
            },
            "ring": { "owner_phases": rows(&events, PHASE), "charged_bytes": charged, "argus_captures": captures },
            "readbacks": readbacks,
        })
    );
}

#[test]
#[ignore = "MT-203 refused content: attested private desktop and physical Vulkan GPU"]
fn a_refused_installation_ends_the_program_and_shows_nothing() {
    let _limit = TimeLimit::new(Duration::from_secs(60));
    let _cleanup = DrainOnExit(&ROOT);
    let asked = Rc::new(Cell::new(0_u32));
    let hidden = Rc::new(Cell::new(None));
    let drew = Rc::new(Cell::new(false));
    let install: ContentInstaller = {
        let (asked, hidden, drew) = (asked.clone(), hidden.clone(), drew.clone());
        Box::new(move |shell, window, _| {
            asked.set(asked.get() + 1);
            hidden.set(shell.control().window_state(window).map(|state| state.display == Display::Hidden));
            let drew = drew.clone();
            install_window_painter(shell, window, &ROOT, move |_, extent| {
                drew.set(true);
                scene_frame(Scene::Toolbar, extent)
            })?;
            // A window keeps its first provider: the surface refuses a second one.
            install_window_painter(shell, window, &ROOT, |_, _| Err(RecordAborted))
        })
    };
    let mut config = ProgramConfig::new(None);
    config.size = LogicalSize::new(360.0, 120.0);
    config.placement = Some(Placement::At(PhysicalPosition::new(40, 40)));
    config.end_after.time = Some(Duration::from_secs(10));
    config.content = Some(install);
    let authority = DeviceAuthority::Test(TestBinary::declare("joint_program_painter"));
    let outcome = run_program(config, authority, Box::new(NoWatcher));

    assert_eq!(outcome.kind, ExitKind::NoWindow, "{}", outcome.line());
    assert_eq!(outcome.detail, Some("content.already_installed"));
    let report = outcome.report.expect("the loop ran");
    assert_eq!(report.run.exit_code, i32::from(ExitKind::NoWindow.code()));
    // Hidden when it was refused, never shown after it: its provider was not asked for one frame.
    assert_eq!((asked.get(), hidden.get(), drew.get()), (1, Some(true), false), "{:?}", report.present);
    assert_eq!((report.run.windows_created, report.run.windows_destroyed, report.run.windows_left), (1, 1, 0));
    assert_eq!(report.run.quiet_broken, 0);
    // A typed failure is not an orderly close: settled, and neither marked nor acknowledged.
    assert!(report.settled, "{report:?}");
    assert!(!report.ring_marked && report.shutdown_event.is_none() && report.watcher.is_none());
    let present = report.present;
    assert_eq!((present.surfaces_made, present.surfaces_released, present.targets_released), (1, 1, 1));
    assert_eq!((present.claims_settled, present.claims_abandoned), (1, 0));
    let closed = present.shutdown.expect("the owner's report at its close");
    assert!(closed.is_settled() && closed.device == DeviceFate::Destroyed, "{closed:?}");
    assert!(ROOT.drain(Duration::ZERO).expect("no pass was held").is_none());
    println!(
        "MT203_CONTENT_REFUSAL {}",
        json!({
            "kind": outcome.kind.name(), "code": outcome.kind.code(), "detail": outcome.detail,
            "hidden_at_refusal": hidden.get(), "provider_drew": drew.get(),
            "frames_presented": present.frames_presented, "claims_settled": present.claims_settled,
            "windows_destroyed": report.run.windows_destroyed, "quiet_broken": report.run.quiet_broken,
        })
    );
}
