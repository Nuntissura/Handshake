//! The shell program on this machine's real device, as a test binary, quiet, on a private desktop that receives no input,
//! in a process of its own (MT-214 S5, AC214-10, AC214-11, AC214-12): the five crates run as one process, the window is
//! created and shown without activation, its tree is given to the accessibility hub, the heartbeat beats into a ring, and
//! the program ends by itself, drains, settles every claim, marks the ring and asks the watcher exactly once.
//!
//! Never on the Operator's desktop: `on_private_desktop` runs the loop on a thread bound to a desktop of its own and
//! watches the Operator's focus, Z order and input for changes. A machine without a device skips, with the owner's reason,
//! unless `HANDSHAKE_REQUIRE_VULKAN_GPU` says a device is required.
#![cfg(windows)]

#[path = "palmistry_live_support/mod.rs"]
mod live;

#[path = "../../surface/tests/support/mod.rs"]
mod support;

#[path = "../../../handshake_host_ports/ui_heartbeat/tests/support/limits.rs"]
mod limits;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use handshake_diag_ring::ring::{DiagRingReaderV2, DiagRingWriterV2};
use handshake_diag_ring::schema::DiagEventV2;
use handshake_diag_ring::{DiagEventCode, DiagPhase, DiagSeverity, DEFAULT_CAPACITY};
use handshake_shell::{
    run_program, DeviceAuthority, EndAfter, ExitKind, ProgramConfig, ShutdownWatcher, TestBinary, WatcherAck,
};
use handshake_shell_window::{LogicalSize, PhysicalPosition, Placement};

use limits::{RingFile, TimeLimit};
use support::desktop::on_private_desktop;
use support::gpu_env::{in_own_process, is_required, ran_in_its_own_process, REQUIRE_GPU};

const LIMIT: Duration = Duration::from_secs(100);
/// Ends the test before the private desktop's watchdog and the parent process's deadline do, so its ring file is
/// removed first.
const TIME_LIMIT: Duration = Duration::from_secs(90);
/// Long enough for several beats (the port asks for one every 100 ms) and for the window's first frames.
const RUN_FOR: Duration = Duration::from_millis(800);
/// The ring's launch nonce: the program's ring is the launcher's version 2 ring.
const NONCE: [u8; 16] = [0x5a; 16];

/// A watcher that counts how often it was asked.
struct Counting(Arc<AtomicU32>);

impl ShutdownWatcher for Counting {
    fn acknowledge_shutdown(&self) -> WatcherAck {
        self.0.fetch_add(1, Ordering::SeqCst);
        WatcherAck::Acknowledged
    }
}

/// A watcher that never answers.
struct Silent(Arc<AtomicU32>);

impl ShutdownWatcher for Silent {
    fn acknowledge_shutdown(&self) -> WatcherAck {
        self.0.fetch_add(1, Ordering::SeqCst);
        WatcherAck::NotAcknowledged
    }
}

fn config(ring: Option<DiagRingWriterV2>) -> ProgramConfig {
    let mut config = ProgramConfig::new(ring);
    config.title = "shell program test".to_owned();
    config.size = LogicalSize::new(240.0, 140.0);
    config.placement = Some(Placement::At(PhysicalPosition::new(40, 40)));
    config.end_after = EndAfter {
        time: Some(RUN_FOR),
        frames_presented: None,
    };
    config
}

/// `true` after saying why there is no device to run on; fails when one is required.
fn no_device(outcome: &handshake_shell::ProgramOutcome) -> bool {
    if outcome.kind != ExitKind::DeviceUnavailable {
        return false;
    }
    assert!(
        !is_required(std::env::var_os(REQUIRE_GPU).as_deref()),
        "no device to run on ({:?}), and {REQUIRE_GPU} is not 0",
        outcome.detail
    );
    // AC214-9: no device is a typed, readable state with the owner's own code, ending with the typed code.
    let state = outcome.unavailable.expect("a missing device is a typed, readable state");
    assert_eq!(state.code(), outcome.detail.expect("the owner's key"));
    assert_eq!(state.end().code(), ExitKind::DeviceUnavailable.code());
    assert!(outcome.report.is_none(), "no loop ran without a device");
    println!("HSK_GPU_SKIP reason={}", outcome.detail.unwrap_or("none"));
    true
}

#[test]
fn the_program_runs_drains_marks_the_ring_and_asks_the_watcher_once() {
    in_own_process!();
    let _limit = TimeLimit::new(TIME_LIMIT);
    // Out here, so a failure on the loop's thread still unwinds to it and removes the file.
    let ring = RingFile::new("program");
    let path = ring.path().to_owned();
    let asked = Arc::new(AtomicU32::new(0));
    let for_watcher = Arc::clone(&asked);
    let outcome = on_private_desktop(LIMIT, move || {
        let writer = DiagRingWriterV2::create(&path, DEFAULT_CAPACITY, NONCE).expect("the ring");
        let authority = DeviceAuthority::Test(TestBinary::declare("shell_program_test"));
        assert!(authority.receipt().contains("product=false"));
        run_program(config(Some(writer)), authority, Box::new(Counting(for_watcher)))
    });
    if no_device(&outcome) {
        return;
    }
    assert_eq!(outcome.kind, ExitKind::Clean, "{}", outcome.line());
    let report = outcome.report.expect("the loop ran");
    assert_eq!(report.run.windows_created, 1);
    assert_eq!(report.run.windows_destroyed, 1, "the window is gone");
    assert_eq!(report.run.quiet_broken, 0, "the window never took the foreground");
    assert!(report.present.frames_presented >= 1, "a frame was presented: {:?}", report.present);
    assert_eq!(report.present.errors, 0, "{:?}", report.present.last_error);
    assert!(report.settled, "{report:?}");
    assert!(
        report.present.shutdown.is_some_and(|owner| owner.is_settled()),
        "the owner closed with nothing held: {:?}",
        report.present.shutdown
    );
    assert_eq!(report.present.claims_abandoned, 0);
    assert_eq!(report.present.claims_settled, report.present.surfaces_made);
    // E9-F1: the one window's presents were proven ended before its surface was released.
    support::assert_shutdown_proved(&report.present, 1);
    // The accessibility hub: the tree was attached before the first show and the shell frame given, whole, once.
    assert_eq!(report.attach_refused, 0, "{:?}", report.access_code);
    assert_eq!(report.access.frames, 1, "{:?}", report.access);
    assert_eq!(report.access.frames_refused, 0);
    // The heartbeat beat while the loop ran and watched the window's presents.
    assert!(report.beats >= 3, "{report:?}");
    assert_eq!(report.watch_refused, 0);
    // The ring holds the shutdown marker, and the watcher was asked once, after the shutdown settled.
    assert!(report.ring_marked);
    assert_eq!(report.watcher, Some(WatcherAck::Acknowledged));
    assert_eq!(asked.load(Ordering::SeqCst), 1, "asked exactly once");
    let reader = DiagRingReaderV2::open(ring.path(), NONCE).expect("the reader");
    let retained = reader.read_last_n(reader.capacity());
    let mut marked = retained
        .iter()
        .filter(|event| event.event.event_code == DiagEventCode::Shutdown.as_u16());
    let published = marked.next().expect("the shutdown event in the ring");
    assert!(marked.next().is_none(), "one shutdown event in the ring");
    assert_eq!(
        report.shutdown_event,
        Some(published.event),
        "the ring published the complete local shutdown event"
    );
}

#[test]
fn a_watcher_that_does_not_answer_is_a_typed_ending_not_a_clean_one() {
    in_own_process!();
    let _limit = TimeLimit::new(TIME_LIMIT);
    let asked = Arc::new(AtomicU32::new(0));
    let for_watcher = Arc::clone(&asked);
    let outcome = on_private_desktop(LIMIT, move || {
        let authority = DeviceAuthority::Test(TestBinary::declare("shell_program_test"));
        run_program(config(None), authority, Box::new(Silent(for_watcher)))
    });
    if no_device(&outcome) {
        return;
    }
    assert_eq!(outcome.kind, ExitKind::WatcherNotAcknowledged, "{}", outcome.line());
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    let report = outcome.report.expect("the loop ran");
    assert!(report.settled, "it was the watcher's silence, not unsettled work");
    support::assert_shutdown_proved(&report.present, 1);
    assert!(!report.ring_marked, "no ring was given, so none was marked");
    assert_eq!(report.watcher, Some(WatcherAck::NotAcknowledged));
    let local = report.shutdown_event.expect("the settled shutdown was recorded locally");
    assert_eq!(local.event_code, DiagEventCode::Shutdown.as_u16());
    assert_eq!(local.counter_a, report.beats);
}

#[test]
#[ignore = "P8b: named x64 host, required Vulkan GPU, private desktop and standalone signed watcher"]
fn the_private_desktop_program_marks_the_ring_and_waits_for_a_real_watcher() {
    in_own_process!(&[("HSK_MT214_P8B_SHUTDOWN_RECEIPT", "1")]);
    let _limit = TimeLimit::new(TIME_LIMIT);
    let directory = live::proof_dir("p8b", "HANDSHAKE_PALMISTRY_EXE");
    let ring = directory.join("watcher.ring");
    let path = ring.clone();
    let (outcome, session, nonce) = on_private_desktop(LIMIT, move || {
        let started = handshake_shell::palmistry::start(Some(&path));
        assert_eq!(
            started.state,
            handshake_shell::palmistry::LaunchState::Launched,
            "{}",
            started.state_line()
        );
        assert!(started.watcher.confirmed());
        let session = started.inputs.session.session_id.clone();
        let nonce = started.inputs.launch_nonce;
        let lease = started
            .lease
            .expect("the shell holds the signed watcher's lease");
        let mut config = config(Some(started.ring.expect("shell version 2 ring")));
        config.end_after = EndAfter {
            time: None,
            frames_presented: Some(1),
        };
        let authority = DeviceAuthority::Test(TestBinary::declare("shell_program_test"));
        assert!(authority.receipt().contains("product=false"));
        let outcome = run_program(config, authority, Box::new(started.watcher));
        drop(lease);
        (outcome, session, nonce)
    });
    assert_eq!(outcome.kind, ExitKind::Clean, "{}", outcome.line());
    let report = outcome.report.expect("private desktop program ran");
    assert_eq!(report.run.windows_created, 1);
    assert_eq!(report.run.windows_destroyed, 1);
    assert_eq!(report.run.quiet_broken, 0);
    assert!(report.present.frames_presented >= 1, "{:?}", report.present);
    assert_eq!(report.present.errors, 0);
    assert!(report.settled && report.ring_marked, "{report:?}");
    support::assert_shutdown_proved(&report.present, 1);
    assert_eq!(report.watcher, Some(WatcherAck::Acknowledged));
    let published = report
        .shutdown_event
        .expect("the shell published its settled shutdown");
    assert_eq!(published.event_code, DiagEventCode::Shutdown.as_u16());
    assert_eq!(published.phase_marker, DiagPhase::End.as_u8());
    assert_eq!(published.severity, DiagSeverity::Info.as_u8());
    assert!(published.is_survivable_ordinary());
    let events = live::ring_markers(&ring, nonce, true);
    let mut shutdowns = events
        .iter()
        .filter(|row| row.event.event_code == DiagEventCode::Shutdown.as_u16());
    let observed = shutdowns
        .next()
        .expect("signed session ring has its shutdown event");
    assert!(
        shutdowns.next().is_none(),
        "exactly one shutdown in the signed session ring"
    );
    assert!(
        DiagEventV2::ordinary(published) == Some(*observed),
        "the shell program report and its nonce-bound V2 shutdown event must match"
    );
    live::lifecycle(&directory, &session, std::process::id(), true);
    assert!(!directory
        .join(format!("palmistry-crash-{session}.json"))
        .exists());
    assert!(!directory
        .join(format!("palmistry-crash-{session}.dmp"))
        .exists());
    println!(
        "HSK_GPU_MT214_P8B {} {} {} {} {} {} {} {} {} {} {} {}",
        session,
        std::process::id(),
        published.event_code,
        published.phase_marker,
        published.severity,
        u32::from_le_bytes(published._reserved),
        published.thread_id,
        published.sequence_id,
        published.counter_a,
        published.counter_b,
        published.metric_micros,
        published.timestamp_nanos,
    );
}

#[test]
#[ignore = "GPU claim denial: named x64 host, required Vulkan GPU, private desktop and standalone signed watcher"]
fn a_denied_fifth_window_leaves_survivors_and_a_signed_session_without_shutdown() {
    use handshake_shell::palmistry::{self, PalmistryWatcher, Seams};
    use handshake_shell::{Action, DetachedSpec, WindowKind};
    use handshake_shell_surface::PresentError;
    use handshake_vulkan_renderer::AdmissionDenial;
    use serde_json::json;

    in_own_process!();
    let _limit = TimeLimit::new(TIME_LIMIT);
    assert!(is_required(std::env::var_os(REQUIRE_GPU).as_deref()));
    let directory = live::proof_dir("denial", "HANDSHAKE_PALMISTRY_EXE");
    let ring = directory.join("watcher.ring");
    let path = ring.clone();
    let (outcome, session, nonce) = on_private_desktop(LIMIT, move || {
        let prepared = palmistry::prepare(Some(&path), &Seams::production());
        assert_eq!(prepared.degrade, None);
        let lease = prepared.lease.expect("the shell holds the lease");
        let inputs = prepared.inputs;
        let mut handle = palmistry_launch::launch_palmistry_signed_at(
            &palmistry_launch::resolve_palmistry_exe().expect("built watcher"),
            &inputs.session,
            &path,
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
        let (id, public_verifier, birth) = registration.expect("authenticated live watcher");
        assert!(watcher.confirmed() && watcher.holds_watcher());
        assert_eq!(id.parent_pid, std::process::id());
        assert_eq!(id.session_id.to_string(), inputs.session.session_id);
        assert_eq!(id.process_instance_id, inputs.process_instance_id);
        assert_eq!(id.launch_nonce, inputs.launch_nonce);
        assert_eq!((id.ring_version, id.record_size), (2, 120));
        // Let the independent observer bind both live processes and verify the later survivor.
        let receipt = json!({
            "session_id": id.session_id.to_string(),
            "process_instance_id": id.process_instance_id.to_string(),
            "parent_pid": id.parent_pid,
            "parent_os_creation_time_100ns": id.parent_os_creation_time_100ns,
            "watcher_pid": id.watcher_pid,
            "watcher_os_creation_time_100ns": birth.get(),
            "launch_nonce": id.launch_nonce,
            "public_verifier": public_verifier,
        });
        let temporary = directory.join("ready.tmp");
        std::fs::write(&temporary, receipt.to_string()).expect("write observer identity");
        std::fs::rename(temporary, directory.join("ready.json")).expect("publish observer identity");

        let mut config = config(Some(prepared.ring.expect("the launcher's V2 ring")));
        config.end_after.time = Some(Duration::from_secs(6));
        let pane = |title, width| {
            let size = LogicalSize::new(width, 120.0);
            Action::Open(DetachedSpec::new(WindowKind::DetachedPane, title, size).expect("detached pane"))
        };
        config.plan = vec![
            pane("first", 200.0),
            pane("second", 200.0),
            pane("third", 200.0),
            Action::AwaitCreated(4),
            Action::AwaitPresented(4),
            pane("over quota", 200.0),
            Action::CloseDetached(0),
            Action::AwaitSurvivors,
            // A distinct typed failure ends the loop only after the remaining windows presented.
            pane("invalid geometry", 0.0),
        ];
        let authority = DeviceAuthority::Test(TestBinary::declare("shell_program_test"));
        assert!(authority.receipt().contains("product=false"));
        let outcome = run_program(config, authority, Box::new(watcher));
        drop(lease);
        (outcome, inputs.session.session_id, inputs.launch_nonce)
    });

    assert_eq!(outcome.kind, ExitKind::NoWindow, "{}", outcome.line());
    assert_eq!(outcome.detail, Some(handshake_shell_window::Refusal::InvalidGeometry.code()));
    let report = outcome.report.expect("the loop ran");
    assert_eq!(report.run.exit_code, i32::from(ExitKind::NoWindow.code()));
    assert!(report.plan_done && report.settled, "{report:?}");
    assert_eq!(report.plan_refused, 1);
    assert_eq!(report.run.windows_created, 5);
    assert_eq!(report.run.windows_destroyed, 5);
    assert_eq!(report.run.windows_left, 0);
    assert_eq!(report.run.quiet_broken, 0);
    assert_eq!(report.key_reuse, 0);
    assert_eq!(report.ledger_generations, 1);
    assert_eq!(report.claims_peak, 4);
    assert_eq!(report.ledger_admitted, 4);
    assert_eq!(report.present.surfaces_made, 4);
    assert_eq!(report.present.surfaces_released, 4);
    assert_eq!(report.present.claims_settled, 4);
    assert_eq!(report.present.errors, 1);
    let denial = AdmissionDenial::ClaimLimit { max_claims: 4 };
    assert_eq!(report.present.last_error, Some(PresentError::Admission(denial)));
    assert_eq!(report.access.frames, 4, "no tree for the refused window");
    assert_eq!(report.access.frames_refused, 0);
    assert_eq!(report.attach_refused, 0);
    assert_eq!(report.watch_refused, 0);
    // The unsurfaced window closes immediately. The first pane's separate proof can finish during drain.
    assert!((1..=2).contains(&report.windows_closed_early));
    assert_eq!(report.survivors_presented, Some(true));
    assert!(report.present.frames_presented >= 7);
    support::assert_shutdown_proved(&report.present, 3);
    assert!(!report.ring_marked);
    assert!(report.shutdown_event.is_none() && report.watcher.is_none());

    let reader = DiagRingReaderV2::open(&ring, nonce).expect("signed session's V2 ring");
    assert!(report.beats > 0);
    assert_eq!(reader.read_heartbeat().expect("real loop heartbeat").counter, report.beats);
    let events = reader.read_last_n(reader.capacity());
    assert!(!events.iter().any(|row| row.event.event_code == DiagEventCode::Shutdown.as_u16()));
    let mut denied = events.iter().enumerate().filter(|(_, row)| row.event.counter_a == 0x4750_5500_0005_00d6);
    let (index, row) = denied.next().expect("AdmissionDenied for module 214");
    assert!(denied.next().is_none() && index < 64, "one denial in the watcher tail");
    let event = row.event;
    assert_eq!(event.event_code, DiagEventCode::Other.as_u16());
    assert_eq!(event.phase_marker, DiagPhase::Degraded.as_u8());
    assert_eq!(event.severity, DiagSeverity::Warn.as_u8());
    assert_eq!(event.counter_b, u64::from(denial.number()));
    assert_eq!(event.metric_micros, 0);
    assert!(event.sequence_id > 0 && event.timestamp_nanos > 0);
    assert!(event.is_survivable_ordinary() && DiagEventV2::ordinary(event) == Some(*row));

    // The test returns normally. Only the external observer can check the survivor after this process exits.
    println!("HSK_GPU_MT214_DENIAL {}", json!({
        "session_id": session,
        "parent_pid": std::process::id(),
        "program_exit": report.run.exit_code,
        "windows_closed_early": report.windows_closed_early,
        "frames_presented": report.present.frames_presented,
        "beats": report.beats,
        "event": {
            "event_code": event.event_code, "phase_marker": event.phase_marker,
            "severity": event.severity, "_reserved": event._reserved,
            "thread_id": event.thread_id, "sequence_id": event.sequence_id,
            "counter_a": event.counter_a, "counter_b": event.counter_b,
            "metric_micros": event.metric_micros, "timestamp_nanos": event.timestamp_nanos,
        },
    }));
}
