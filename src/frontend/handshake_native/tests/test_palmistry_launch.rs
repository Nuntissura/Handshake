//! WP-KERNEL-012 MT-094 — Handshake LAUNCHES Palmistry + the startup IPC HANDSHAKE
//! (Master Spec v02.196 §6.13.3 "launched WITH Handshake at startup" + §6.13.2).
//!
//! Proof structure (the MT-094 anti-hang rules baked in — NOTHING here ever launches the real windowed
//! handshake-native binary or calls `eframe::run_native`; EVERY child/IPC wait is hard-bounded):
//!
//! - UNCONDITIONAL (always run): the `main()` WIRING (launch before `run_native`) is proven by a
//!   SOURCE-SCAN on `main.rs` (AC-014-1); HBR-QUIET spawn flags (CREATE_NO_WINDOW, no focus steal) +
//!   the not-kill-on-job-close commitment are proven by SOURCE-SCANs on the launcher (AC-014-2/3); the
//!   install_payload carries `palmistry.exe` (AC-014-6); and GRACEFUL DEGRADATION is proven through the
//!   settlement `main()` uses (`watcher_start_or_degrade`, source-scanned on `main.rs`): a missing binary
//!   and a failed signed spawn each return `None` promptly and record one typed `PalmistryHandshake`
//!   `Degraded` marker in the internal_diagnostics recorder the panel reads (AC-014-5).
//! - LIVE SPAWN PROOF (AC-014-1 + AC-014-4): when a built `palmistry` binary is resolvable (the
//!   `HANDSHAKE_PALMISTRY_EXE` env override or a discovered build output), the test calls
//!   `launch_palmistry_at()` DIRECTLY against the REAL binary and asserts (a) a real child process
//!   spawns, (b) the startup handshake ACKS over the MT-089 control socket, (c) a clean `Shutdown` reaps
//!   it with a SUCCESS exit and NO crash record written (a clean shutdown is not a crash). The real
//!   windowed binary is NEVER executed (it would hang the suite — the MT-094 HANG lesson). This live
//!   proof is `#[ignore]`d so a DEFAULT `cargo test` reports it as not-run (a visible "ignored", never a
//!   FALSE green that masks an un-run handshake proof); the governed lane MUST build palmistry
//!   (into `../../../../Handshake_Artifacts/handshake-cargo-target/debug`) and run it via
//!   `cargo test ... -- --include-ignored`. When the live test IS run but no `palmistry` binary is
//!   discoverable it HARD-FAILS (build `-p palmistry` or set `HANDSHAKE_PALMISTRY_EXE`) — it NEVER
//!   silently skips, so a passing live result is durable proof the real cross-process handshake ran.

#[path = "native_gui_support/source_provenance.rs"]
mod source_provenance;

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use handshake_diag_ring::{DiagEventCode, DiagPhase, DiagRingWriter, DEFAULT_CAPACITY};
use handshake_native::diagnostics::{
    self, control_socket_name, launch_palmistry_at, DiagSession, ShutdownOutcome, ENV_PALMISTRY_EXE,
};

/// Serializes the tests that count launcher markers in the process-global recorder, so one test's
/// marker cannot be counted by another running in parallel.
static MARKER_COUNT_LOCK: Mutex<()> = Mutex::new(());

/// How many `PalmistryHandshake` markers with `phase` the internal_diagnostics recorder holds (the
/// in-process buffer the Diagnostics Panel reads).
fn palmistry_handshake_markers(phase: DiagPhase) -> usize {
    diagnostics::snapshot_last_n(diagnostics::recorder::BUFFER_CAP)
        .iter()
        .filter(|event| {
            event.event_code == DiagEventCode::PalmistryHandshake as u16
                && event.phase_marker == phase as u8
        })
        .count()
}

// ── Source-of-truth scans (compile-time embeds; disk-agnostic, no cwd dependency) ────────────────────

const MAIN_RS: &str = include_str!("../src/main.rs");
const LAUNCHER_RS: &str = include_str!("../../handshake_host_ports/palmistry_launch/src/lib.rs");
const CARGO_TOML: &str = include_str!("../Cargo.toml");

/// Strip full-line `//` / `///` / `//!` comments so a SOURCE-SCAN matches CODE, not prose. (The doc
/// comments deliberately NAME the APIs they ban / the ordering they require, which would false-positive a
/// naive `contains` scan.) Trailing inline comments are kept with their code line, but none of the
/// scanned tokens appear in a trailing inline comment in these files.
fn code_only(src: &str) -> String {
    src.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The crate-relative external artifacts root (CX-212E), disk-agnostic: four `..` reach `<repo>/..`
/// where `Handshake_Artifacts` sits beside the repo worktree. The ring + any Palmistry sibling records
/// land HERE (never repo-local) — the same convention `test_code_editor_panel.rs` uses.
fn external_artifact_dir(subdir: &str) -> PathBuf {
    Path::new("../../../../Handshake_Artifacts/handshake-test").join(subdir)
}

/// CX-212E hygiene guard: NO repo-local artifact dir may exist under the crate (artifacts go external).
fn assert_no_local_artifact_dir() {
    for local in ["test_output", "tests/screenshots"] {
        let p = Path::new(local);
        assert!(
            !p.exists(),
            "CX-212E: no repo-local artifact dir may exist — artifacts go to the external \
             Handshake_Artifacts/handshake-test root only (found {})",
            p.display()
        );
    }
}

// ── AC-014-1 (wiring): main() launches Palmistry BEFORE eframe::run_native ───────────────────────────

#[test]
fn main_launches_palmistry_before_run_native() {
    let main_code = code_only(MAIN_RS);
    let (_, main_code) = main_code
        .split_once("\nfn main()")
        .expect("main.rs must define the native entry point");
    let ring_create_idx = main_code
        .find("let writer = handshake_diag_ring::ring::DiagRingWriterV2::create(")
        .expect("AC-014-1 requires main to create the diagnostics ring");
    let ring_install_idx = main_code
        .find("diagnostics::recorder::install_v2(writer)")
        .expect("AC-014-1 requires main to install the ring writer");
    let session_handoff_idx = main_code
        .find("diagnostics::set_preinstalled_diag_session(session.clone())")
        .expect("AC-014-1 requires main to hand off the diagnostics session");
    let launch_idx = main_code
        .find("diagnostics::palmistry_launch::launch_palmistry_signed_at(")
        .expect("AC-014-1 requires the signed Palmistry launch");
    let run_idx = main_code
        .find("eframe::run_native(")
        .expect("main.rs must call eframe::run_native");
    assert!(
        ring_create_idx < ring_install_idx
            && ring_install_idx < session_handoff_idx
            && session_handoff_idx < launch_idx
            && launch_idx < run_idx,
        "AC-014-1 requires ring creation, recorder install, session handoff and signed launch in that order before eframe::run_native"
    );
    let watcher_handoff_idx = main_code
        .find("if let Some(handle) = palmistry {\n                app.set_palmistry_handle(handle);")
        .expect("AC-014-4 requires the running shell to own the Palmistry handle");
    assert!(
        run_idx < watcher_handoff_idx,
        "AC-014-4 requires transferring the handle to the shell so on_exit sends Shutdown"
    );
}

// ── AC-014-2 (HBR-QUIET) + AC-014-3 (not kill-on-job-close): launcher source discipline ───────────────

#[test]
fn launcher_spawn_is_quiet_and_free_standing() {
    // Scan CODE only — the doc comments deliberately NAME the banned APIs they forbid, which would
    // false-positive a naive scan of the raw source.
    let launcher_code = code_only(LAUNCHER_RS);
    // HBR-QUIET (AC-014-2): CREATE_NO_WINDOW + null stdio, the SAME discipline as the MT-088 LSP spawn.
    assert!(
        launcher_code.contains("creation_flags") && launcher_code.contains("0x0800_0000"),
        "AC-014-2: the spawn must set CREATE_NO_WINDOW (0x0800_0000) so it never flashes a console"
    );
    assert!(
        launcher_code.contains("Stdio::null()"),
        "AC-014-2: stdio must be null (not inherited) so the watcher never steals the console"
    );
    // No focus-steal anywhere (also enforced crate-wide by tests/test_focus_audit_quiet.rs which scans
    // every src/**/*.rs — this file is covered there too).
    for banned in [
        "SetForegroundWindow",
        "BringWindowToTop",
        "AllowSetForegroundWindow",
    ] {
        assert!(
            !launcher_code.contains(banned),
            "AC-014-2: the launcher must not call the foreground/focus-steal API '{banned}'"
        );
    }
    // NOT kill-on-job-close (AC-014-3): the launcher adds NO Win32 Job Object membership — a plain
    // free-standing Command::spawn. Assert the job APIs are ABSENT and the commitment is greppable.
    for job_api in [
        "AssignProcessToJobObject",
        "SetInformationJobObject",
        "CreateJobObject",
        "JobObjectExtendedLimitInformation",
    ] {
        assert!(
            !launcher_code.contains(job_api),
            "AC-014-3: the launcher must NOT use the Win32 Job Object API '{job_api}' (a kill-on-close \
             job would terminate the watcher at the instant of parent death — the opposite of §6.13.3)"
        );
    }
    assert!(
        diagnostics::SPAWN_NOT_KILL_ON_JOB_CLOSE.contains("6.13.3"),
        "AC-014-3: the not-kill-on-job-close commitment must be greppable + name §6.13.3"
    );
    // Portability (AC-014-6): the exe resolves via current_exe()-relative sibling lookup (no hardcoded path).
    assert!(
        LAUNCHER_RS.contains("current_exe"),
        "AC-014-6: the palmistry binary must resolve relative to the running exe (portable, no hardcoded path)"
    );
}

// ── AC-014-6: install_payload ships palmistry.exe side-by-side ────────────────────────────────────────

#[test]
fn install_payload_includes_palmistry() {
    // The install metadata must list palmistry.exe so the installer ships it beside handshake-native.exe.
    let line = CARGO_TOML
        .lines()
        .find(|l| l.trim_start().starts_with("install_payload"))
        .expect("AC-014-6: Cargo.toml must declare install_payload");
    assert!(
        line.contains("palmistry.exe"),
        "AC-014-6: install_payload must include palmistry.exe (the installer ships it side-by-side): {line}"
    );
}

// ── AC-014-5 (graceful degradation): a failed watcher start never blocks startup and is recorded typed ──

#[test]
fn failed_watcher_start_degrades_with_typed_marker_without_blocking() {
    assert_no_local_artifact_dir();
    let _markers = MARKER_COUNT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // main() settles the whole signed startup (ring, lease, provenance, resolve, signed launch) through
    // `watcher_start_or_degrade`; this test drives that same settlement with the production resolver and
    // the production signed launch.
    let main_code = code_only(MAIN_RS);
    assert!(
        main_code.contains("diagnostics::palmistry_launch::watcher_start_or_degrade(startup)"),
        "AC-014-5: main() must settle the watcher start through watcher_start_or_degrade"
    );
    assert!(
        !main_code.contains("match startup {"),
        "AC-014-5: main() must not settle the watcher start inline (the typed Degraded marker lives in the settlement)"
    );

    let bogus = std::env::temp_dir().join("handshake-no-such-palmistry-mt094.exe");
    let _ = std::fs::remove_file(&bogus);

    // (1) Missing palmistry.exe: the production resolver. Save + restore any pre-existing override so this
    // test cannot disturb the live tests' binary discovery (which prefers the env override).
    let prev = std::env::var_os(ENV_PALMISTRY_EXE);
    std::env::set_var(ENV_PALMISTRY_EXE, &bogus);
    let resolved = diagnostics::resolve_palmistry_exe();
    match prev {
        Some(v) => std::env::set_var(ENV_PALMISTRY_EXE, v),
        None => std::env::remove_var(ENV_PALMISTRY_EXE),
    }
    assert!(resolved.is_err(), "a missing palmistry.exe must not resolve");
    let degraded_before = palmistry_handshake_markers(DiagPhase::Degraded);
    let started = std::time::Instant::now();
    let settled = diagnostics::palmistry_launch::watcher_start_or_degrade(resolved);
    assert!(
        settled.is_none(),
        "AC-014-5: a missing palmistry.exe must degrade to None (Handshake still starts), not block/crash"
    );
    assert_eq!(
        palmistry_handshake_markers(DiagPhase::Degraded),
        degraded_before + 1,
        "AC-014-5: a missing palmistry.exe must record one typed PalmistryHandshake Degraded marker"
    );

    // (2) Failed signed spawn: the production signed launch against the missing binary, with valid
    // signed inputs (canonical lease, existing v2 ring) so the refusal is the spawn itself.
    let dir = external_artifact_dir("wp-kernel-012-mt-094");
    std::fs::create_dir_all(&dir).expect("create external artifact dir");
    let session_id = uuid::Uuid::now_v7();
    let native_lease = handshake_runtime_instance::acquire_embedded_runtime_instance_lease(
        session_id,
        "mt094-degrade-signed-spawn",
    )
    .expect("native lease");
    let nonce = [0x5a; 16];
    let ring_path = dir.join(format!("ring-degrade-{session_id}.ring"));
    let writer = handshake_diag_ring::ring::DiagRingWriterV2::create(&ring_path, DEFAULT_CAPACITY, nonce)
        .expect("create v2 diag ring");
    writer.write_heartbeat(1, 2);
    let session = DiagSession {
        session_id: session_id.to_string(),
        ring_path: ring_path.clone(),
    };
    let launched = diagnostics::palmistry_launch::launch_palmistry_signed_at(
        &bogus,
        &session,
        &ring_path,
        &control_socket_name(&session.session_id),
        &native_lease,
        uuid::Uuid::now_v7(),
        nonce,
        zeroize::Zeroizing::new(vec![0x77; 32]),
        [0x88; 32],
    );
    let spawn_error = launched.as_ref().err().map(std::io::Error::kind);
    assert_eq!(
        spawn_error,
        Some(std::io::ErrorKind::NotFound),
        "the signed launch of a missing binary must fail at the spawn"
    );
    let degraded_before = palmistry_handshake_markers(DiagPhase::Degraded);
    let settled = diagnostics::palmistry_launch::watcher_start_or_degrade(launched);
    let elapsed = started.elapsed();
    assert!(
        settled.is_none(),
        "AC-014-5: a failed signed spawn must degrade to None (Handshake still starts)"
    );
    assert_eq!(
        palmistry_handshake_markers(DiagPhase::Degraded),
        degraded_before + 1,
        "AC-014-5: a failed signed spawn must record one typed PalmistryHandshake Degraded marker"
    );
    // Neither failure spawns or waits on a watcher, so degradation is prompt: no startup stall.
    assert!(
        elapsed < Duration::from_secs(2),
        "AC-014-5: graceful degradation must be prompt (a failed start must not block startup); took {elapsed:?}"
    );
    drop(writer);
    let _ = std::fs::remove_file(&ring_path);
}

// ── AC-014-1 + AC-014-4 (LIVE): real spawn + handshake ack + clean shutdown + no crash record ─────────

/// Resolve a built `palmistry` binary for the LIVE proof: the `HANDSHAKE_PALMISTRY_EXE` override first
/// (what the build pipeline / coder sets), then the conventional external build output dirs Palmistry's
/// own `.cargo/config` targets. `None` => the live proof soft-skips (build `-p palmistry` to enable it).
fn find_palmistry_binary() -> Option<PathBuf> {
    source_provenance::binary(ENV_PALMISTRY_EXE, "palmistry")
}

fn unique_session_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("mt094-{}-{}", std::process::id(), nanos)
}

#[test]
#[ignore = "LIVE cross-process proof (AC-014-1/AC-014-4): needs a built palmistry binary, so it is \
            #[ignore]d to keep a default `cargo test` from reporting a FALSE green that masks an un-run \
            handshake proof. The governed lane builds `-p palmistry` then runs \
            `cargo test ... -- --include-ignored`. Run without a discoverable binary => HARD FAIL, never \
            a silent skip."]
fn live_spawn_handshake_then_clean_shutdown_no_crash() {
    assert_no_local_artifact_dir();
    // This launch records a Start marker; keep it out of the marker-counting tests' windows.
    let _markers = MARKER_COUNT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // HARD-FAIL (never soft-skip) once this live proof is actually invoked: if the live handshake was
    // asked for but no palmistry binary is discoverable, that is a proof-SETUP failure, not a pass. A
    // silent `return` here would let a green count mask the fact that the real HandshakeHello/Ack never
    // crossed the MT-089 socket — exactly the false-completion the #[ignore] gate + this assert prevent.
    let exe = find_palmistry_binary().unwrap_or_else(|| {
        panic!(
            "AC-014-1/AC-014-4 LIVE proof requires a built palmistry binary, but none was discoverable. \
             Build it (`cargo build -p palmistry`) or set {ENV_PALMISTRY_EXE} to the built binary, then \
             re-run with `-- --include-ignored`. (This test is #[ignore]d; reaching here means it was \
             explicitly invoked, so a missing binary is a hard failure — never a silent skip.)"
        )
    });

    // Real MT-081 ring (the file Palmistry maps) under the EXTERNAL artifact root, so Palmistry's sibling
    // survivor/crash records also land externally (CX-212E), never repo-local.
    let dir = external_artifact_dir("wp-kernel-012-mt-094");
    std::fs::create_dir_all(&dir).expect("create external artifact dir");
    let session_id = unique_session_id();
    let ring_path = dir.join(format!("ring-{session_id}.ring"));
    // Keep the writer alive for the whole test so the mapped ring file stays valid + carries a heartbeat
    // (Palmistry's initial passive liveness read finds a real value).
    let writer = DiagRingWriter::create(&ring_path, DEFAULT_CAPACITY).expect("create diag ring");
    let now_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    writer.write_heartbeat(1, now_nanos);

    let session = DiagSession {
        session_id: session_id.clone(),
        ring_path: ring_path.clone(),
    };
    let control_socket = control_socket_name(&session_id);

    // The Palmistry sibling record paths (clean shutdown must write NEITHER crash file).
    let crash_json = dir.join(format!("palmistry-crash-{session_id}.json"));
    let crash_dmp = dir.join(format!("palmistry-crash-{session_id}.dmp"));
    let survivor_json = dir.join(format!("palmistry-survivor-{session_id}.json"));
    for p in [&crash_json, &crash_dmp, &survivor_json] {
        let _ = std::fs::remove_file(p);
    }

    // (1) LAUNCH the REAL palmistry.exe via the FUNCTION (never the windowed app) + (2) complete the
    // startup HANDSHAKE — all bounded inside launch_palmistry_at.
    let mut handle = launch_palmistry_at(&exe, &session, &ring_path, &control_socket)
        .expect("AC-014-1: launching the real palmistry binary must succeed (spawn ok)");

    assert!(
        handle.child_id() > 0,
        "AC-014-1(a): a real palmistry.exe child process must have spawned"
    );
    assert!(
        handle.handshake_acked(),
        "AC-014-1(b): the startup IPC handshake must ACK over the MT-089 control socket (pid/session/ring)"
    );

    // (3) CLEAN SHUTDOWN: send the explicit Shutdown control message + reap (bounded). Palmistry must
    // exit cleanly (success) and write NO crash record (a clean shutdown is not a crash — §6.13).
    let outcome = handle.request_shutdown_and_wait(Duration::from_secs(10));
    match outcome {
        ShutdownOutcome::ExitedCleanly(status) => assert!(
            status.success(),
            "AC-014-4: a clean Shutdown must make palmistry exit with success (got {status:?})"
        ),
        other => panic!(
            "AC-014-4: palmistry must exit cleanly on Shutdown (not killed/timed-out); got {other:?}"
        ),
    }

    // NO crash record + NO minidump on a clean shutdown (the §6.13 clean-shutdown rule).
    assert!(
        !crash_json.exists(),
        "AC-014-4: a clean shutdown must write NO crash record ({} should not exist)",
        crash_json.display()
    );
    assert!(
        !crash_dmp.exists(),
        "AC-014-4: a clean shutdown must write NO minidump ({} should not exist)",
        crash_dmp.display()
    );
    // The survivor record (always written on a lifecycle end) must classify a CLEAN shutdown — not an
    // abnormal/crash exit. Substring assertion (dependency-free) over the pretty-JSON record.
    let survivor = std::fs::read_to_string(&survivor_json)
        .expect("AC-014-4: palmistry must persist a survivor record on shutdown");
    assert!(
        survivor.contains("CleanShutdown"),
        "AC-014-4: the survivor record must classify the exit as CleanShutdown; got: {survivor}"
    );
    assert!(
        survivor.contains("\"abnormal_parent_exit\": false"),
        "AC-014-4: the survivor record must record NO abnormal parent exit; got: {survivor}"
    );

    drop(writer);
    // MT-094 hardening (must-fix): DO NOT delete this run's survivor / ring / crash artifacts. They are
    // the DURABLE RECEIPT of the live handshake + clean-shutdown proof — the survivor record (classified
    // CleanShutdown, asserted above) plus the ring the run mapped. A green `-- --include-ignored` run
    // previously wiped them here, leaving an EMPTY external artifact dir — the exact "no durable proof"
    // state the reopen distrusted. The artifacts live under the EXTERNAL Handshake_Artifacts/handshake-test
    // root (CX-212E), NEVER repo-local, so keeping them does not trip assert_no_local_artifact_dir() below;
    // each run uses a fresh unique session id, so kept receipts never collide. (crash_json / crash_dmp do
    // not exist on a clean shutdown — asserted above — so there is nothing there to keep or delete.)
    eprintln!(
        "MT-094 live-proof receipts kept (durable, external): survivor={} ring={}",
        survivor_json.display(),
        ring_path.display()
    );
    assert_no_local_artifact_dir();
}

#[test]
#[cfg(target_os = "windows")]
#[ignore = "requires the current separately built watcher and admitted compile/runtime target"]
fn signed_current_owned_launch_binds_actual_child_and_retains_clean_shutdown() {
    use handshake_diag_ring::ring::DiagRingWriterV2;
    use handshake_native::diagnostics::palmistry_launch::launch_palmistry_signed_at;
    let exe =
        find_palmistry_binary().expect("current watcher binary required; never silently skip");
    let _markers = MARKER_COUNT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let dir = external_artifact_dir("wp-kernel-012-mt-094");
    std::fs::create_dir_all(&dir).unwrap();
    let session_id = uuid::Uuid::now_v7();
    let instance = uuid::Uuid::now_v7();
    let native_lease = handshake_runtime_instance::acquire_embedded_runtime_instance_lease(
        session_id,
        "signed-current-owned-launch-test",
    )
    .unwrap();
    let native_descriptor = native_lease.descriptor().clone();
    let parent_generation =
        handshake_runtime_instance::process_creation_time_100ns(std::process::id())
            .unwrap();
    assert_ne!(parent_generation, 0);
    let nonce = [0x66; 16];
    let path = dir.join(format!("ring-signed-{session_id}.ring"));
    let writer = DiagRingWriterV2::create(&path, DEFAULT_CAPACITY, nonce).unwrap();
    writer.write_heartbeat(1, 2);
    let session = DiagSession {
        session_id: session_id.to_string(),
        ring_path: path.clone(),
    };
    let seed = zeroize::Zeroizing::new(vec![0x77; 32]);
    let exact_seed = zeroize::Zeroizing::new(<[u8; 32]>::try_from(seed.as_slice()).unwrap());
    let expected_verifier = ed25519_dalek::SigningKey::from_bytes(&exact_seed)
        .verifying_key()
        .to_bytes();
    let transport_secret = zeroize::Zeroizing::new([0x88; 32]);
    let transport_public =
        curve25519_dalek::montgomery::MontgomeryPoint::mul_base_clamped(*transport_secret)
            .to_bytes();
    let started_before = palmistry_handshake_markers(DiagPhase::Start);
    let degraded_before = palmistry_handshake_markers(DiagPhase::Degraded);
    let mut handle = launch_palmistry_signed_at(
        &exe,
        &session,
        &path,
        &control_socket_name(&session.session_id),
        &native_lease,
        instance,
        nonce,
        seed,
        transport_public,
    )
    .unwrap();
    let receipt = handle
        .signed_ready()
        .expect("Hello/Ack alone is not signed readiness");
    // AC-014-5 / internal_diagnostics: verified signed readiness records one typed Start marker through
    // the session's marker sink, and no Degraded marker.
    assert_eq!(
        palmistry_handshake_markers(DiagPhase::Start),
        started_before + 1,
        "verified signed readiness must record one PalmistryHandshake Start marker"
    );
    assert_eq!(palmistry_handshake_markers(DiagPhase::Degraded), degraded_before);
    assert_eq!(receipt.identity.session_id, session_id);
    assert_eq!(receipt.identity.process_instance_id, instance);
    assert_eq!(receipt.identity.watcher_pid, handle.child_id());
    assert_eq!(receipt.identity.parent_pid, std::process::id());
    assert_eq!(receipt.identity.launch_nonce, nonce);
    assert_eq!(receipt.identity.ring_version, 2);
    assert_eq!(receipt.identity.record_size, 120);
    assert_eq!(receipt.identity.runtime_instance_schema_id,
        handshake_runtime_instance::EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID);
    assert_eq!(receipt.identity.runtime_instance_id, native_descriptor.instance_id);
    assert_eq!(receipt.identity.runtime_host_scope_id, native_descriptor.host_scope_id);
    assert_eq!(receipt.identity.runtime_lease_protocol, native_descriptor.lease_protocol);
    assert_eq!(receipt.identity.runtime_lease_address, native_descriptor.loopback_address);
    assert_eq!(receipt.identity.runtime_lease_port, native_descriptor.loopback_port);
    assert_eq!(receipt.identity.parent_os_creation_time_100ns, parent_generation);
    assert_ne!(receipt.identity.runtime_instance_id, receipt.identity.process_instance_id);
    assert!(std::net::UdpSocket::bind((
        native_descriptor.loopback_address,
        native_descriptor.loopback_port,
    )).is_err());
    assert_eq!(receipt.public_verifier, expected_verifier);
    assert_ne!(receipt.challenge, [0; 32]);
    assert_eq!(receipt.transport_public_key, transport_public);
    assert!(handle.handshake_acked());
    let original_receipt = handle.signed_ready().unwrap().clone();
    let child_pid = handle.child_id();
    // The signed watcher closes an EMPTY frame after one second. No held startup stream is reusable.
    std::thread::sleep(Duration::from_millis(1100));
    let progress = dir.join(format!("signed-child-progress-{session_id}.txt"));
    std::fs::write(&progress, "1").unwrap();
    handle
        .register_child_liveness_file(std::process::id(), 77, &progress, Duration::from_secs(30))
        .unwrap();
    assert_eq!(handle.child_id(), child_pid);
    assert_eq!(
        handle.signed_ready().unwrap().signature,
        original_receipt.signature
    );
    assert_eq!(
        handle.signed_ready().unwrap().challenge,
        original_receipt.challenge
    );
    std::thread::sleep(Duration::from_millis(1100));
    handle.deregister_child(std::process::id(), 77).unwrap();
    assert!(handle.deregister_child(std::process::id(), 77).is_err());
    // A denied on-demand operation does not replace/remove the original verified launch receipt.
    assert_eq!(
        handle.signed_ready().unwrap().identity,
        original_receipt.identity
    );
    assert_eq!(
        handle.signed_ready().unwrap().signature,
        original_receipt.signature
    );
    assert_eq!(
        handle.signed_ready().unwrap().challenge,
        original_receipt.challenge
    );
    std::thread::sleep(Duration::from_millis(1100));
    match handle.request_shutdown_and_wait(Duration::from_secs(10)) {
        ShutdownOutcome::ExitedCleanly(status) => assert!(status.success()),
        other => panic!("same owned signed child must shutdown cleanly: {other:?}"),
    }
    assert!(std::net::UdpSocket::bind((
        native_descriptor.loopback_address,
        native_descriptor.loopback_port,
    )).is_err());
    let prefix = format!("palmistry-failed-{session_id}-");
    let failed_socket = format!("{prefix}{}", "x".repeat(1024 - prefix.len()));
    assert!(palmistry::control::ControlServer::bind(&failed_socket).is_err());

    let started_before = palmistry_handshake_markers(DiagPhase::Start);
    let degraded_before = palmistry_handshake_markers(DiagPhase::Degraded);
    let started = std::time::Instant::now();
    let mut failed = launch_palmistry_signed_at(
        &exe,
        &session,
        &path,
        &failed_socket,
        &native_lease,
        uuid::Uuid::now_v7(),
        nonce,
        zeroize::Zeroizing::new(vec![0x79; 32]),
        transport_public,
    )
    .expect("post-spawn control bind failure must retain the actual child");

    assert!(started.elapsed() < Duration::from_secs(15));
    let failed_pid = failed.child_id();
    assert!(failed_pid > 0);
    assert!(!failed.handshake_acked());
    assert!(failed.signed_ready().is_none());
    assert!(failed.handshake_error().is_some());
    // AC-014-5 / internal_diagnostics: a failed signed handshake records one typed Degraded marker and
    // no Start marker.
    assert_eq!(
        palmistry_handshake_markers(DiagPhase::Degraded),
        degraded_before + 1,
        "a failed signed handshake must record one PalmistryHandshake Degraded marker"
    );
    assert_eq!(palmistry_handshake_markers(DiagPhase::Start), started_before);
    assert!(std::net::UdpSocket::bind((
        native_descriptor.loopback_address,
        native_descriptor.loopback_port,
    ))
    .is_err());

    match failed.request_shutdown_and_wait(Duration::from_secs(10)) {
        ShutdownOutcome::ExitedUncleanly { acknowledgement, status } => {
            assert_eq!(status.code(), Some(2));
            assert!(matches!(
                acknowledgement,
                diagnostics::palmistry_launch::ShutdownAcknowledgement::SignedUnconfirmed(_),
            ));
        }
        other => panic!("failed startup must reap its actual child: {other:?}"),
    }
    assert_eq!(failed.child_id(), failed_pid);
    assert!(matches!(
        failed.request_shutdown_and_wait(Duration::from_secs(10)),
        ShutdownOutcome::AlreadyDone,
    ));
    drop(native_lease);
    let released_lease = std::net::UdpSocket::bind((
        native_descriptor.loopback_address,
        native_descriptor.loopback_port,
    )).expect("native lease releases only after the owned watcher shutdown and reap");
    drop(released_lease);
    drop(writer);
}
