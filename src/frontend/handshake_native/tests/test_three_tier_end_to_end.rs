//! WP-KERNEL-012 MT-096 (G2 end-to-end CAPSTONE) — the integrated three-tier diagnostic proof on the
//! REAL binaries (Master Spec v02.196 §5.8 + §6.13 + §10.12.5; HBR-INT-009).
//!
//! This is the WP's INTEGRATION gate: it WIRES the tiers built in MT-081..095 and proves them as a WHOLE,
//! it does NOT re-implement any tier. It runs the four §6.13 incident scenarios and asserts each on the
//! real runtime, then emits a proof manifest + a Diagnostics-Panel proof.
//!
//! # What runs where
//!
//! - LIVE real-binary gates (`live_real_binary::*`, `#[ignore]`d, MT-096 FAIL_V2 B1): the shipped
//!   `handshake-native` binary is started on a desktop of the test's own; its `main.rs` creates the V2
//!   ring and launches the signed `palmistry.exe`. The test freezes the app (suspends its UI thread) or
//!   crashes it (a thread started at an unmapped address) from outside, and checks what the watcher
//!   recorded: the freeze survivor record, or the out-of-process minidump, rich crash record and crash
//!   survivor record. The dump's `minidump`-reader validation runs in palmistry
//!   (`test_end_to_end_support::native_crash_minidump_reader_validation`), which carries that reader.
//! - In-process halves (default run): the REAL `HandshakeApp` through egui_kittest's `build_eframe` path
//!   publishes an ADVANCING-then-STALE heartbeat into the REAL MT-081 ring that a ZERO-COOPERATION reader
//!   observes (SCENARIO 1); the app stays RESPONSIVE with the backend DOWN (the 2026-06-26 freeze does
//!   NOT recur, SCENARIO 3); and the proof manifest derives every scenario verdict from verdict artifacts
//!   bound to the current sources and binaries (SCENARIO 5).
//! - `palmistry/tests/test_end_to_end_support.rs` drives the REAL `palmistry` types against a ring written
//!   exactly as Handshake writes it (READ -> DETECT -> SURVIVE -> RECORD).
//! - The system-wide privacy scan over the real emitted output is `test_three_tier_privacy_allowlist`.
//!
//! # Honest gating (AC-016-6) + bounded tests (packet `palmistry_test_bound_policy`)
//!
//! The FR-forward LIVE round-trip (MT-093) needs a managed SurrealDB/backend; it is gated and recorded
//! `NEEDS_MANAGED_RESOURCE_PROOF` (the palmistry support test proves it returns a typed blocker, not a
//! faked success). The live tests that start processes are hard-bounded AND `#[ignore]`d (run with
//! `--ignored --test-threads=1` on a real host with `HANDSHAKE_PALMISTRY_EXE` set and a short TMP).
//! Every default-run proof here is in-process + bounded.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(feature = "integration")]
use egui_kittest::kittest::NodeT;
#[path = "native_gui_support/screenshot_harness.rs"]
mod screenshot_harness;
#[path = "native_gui_support/source_provenance.rs"]
mod source_provenance;
// The canonical shared authenticated fixture (CX-VERIFY-004) is needed only by the live-backend panel
// proof, which runs under `--features integration` like the crate's other managed-backend proofs.
#[cfg(feature = "integration")]
#[path = "backend_proof_support/mod.rs"]
mod backend_proof_support;
use screenshot_harness::ScreenshotHarness as Harness;

use handshake_diag_ring::{
    DiagEventCode, DiagRingReader, DiagTier, Heartbeat, ThreeTierDiagnosticWiringRecord, TierWiring,
};
use handshake_native::app::HandshakeApp;
use handshake_native::backend_client::BACKEND_CONNECT_TIMEOUT;
#[cfg(feature = "integration")]
use handshake_native::diagnostics::DIAGNOSTICS_PANEL_AUTHOR_ID;
use handshake_native::diagnostics::{self, BUFFER_CAP};

// ── artifact root + hygiene (CX-212E / the SCREENSHOT-TEST-ARTIFACT rule) ───────────────────────────────

/// The MT-096 external artifact leaf under the disk-agnostic `Handshake_Artifacts/handshake-test` root.
const MT096_ARTIFACT_SUBDIR: &str = "wp-kernel-012-mt-096";

/// The configured test-artifact root, never a `..` path relative to the working directory (HSK-ART-001;
/// the same resolution as tests/test_find_in_files.rs): `HANDSHAKE_TEST_ARTIFACTS_ROOT` (the assigned owner
/// scope) when set, else `HANDSHAKE_ARTIFACTS_ROOT/handshake-test`, else discovered from this crate's
/// location (the nearest ancestor that IS `Handshake_Artifacts`, otherwise the nearest ancestor that holds
/// one).
fn external_artifact_root() -> PathBuf {
    let configured = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if let Some(owner_root) = configured("HANDSHAKE_TEST_ARTIFACTS_ROOT") {
        return owner_root;
    }
    if let Some(root) = configured("HANDSHAKE_ARTIFACTS_ROOT") {
        return root.join("handshake-test");
    }
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let inside = crate_dir
        .ancestors()
        .find(|ancestor| {
            ancestor
                .file_name()
                .is_some_and(|name| name == "Handshake_Artifacts")
        })
        .map(Path::to_path_buf);
    let beside = || {
        crate_dir
            .ancestors()
            .map(|ancestor| ancestor.join("Handshake_Artifacts"))
            .find(|candidate| candidate.is_dir())
    };
    inside
        .or_else(beside)
        .map(|root| root.join("handshake-test"))
        .unwrap_or_else(|| {
            panic!(
                "no Handshake_Artifacts root found above {}; set HANDSHAKE_ARTIFACTS_ROOT",
                crate_dir.display()
            )
        })
}

/// An EXTERNAL artifact leaf (CX-212E): the manifest, screenshot, three-tier evidence and the live-run
/// outputs land HERE — never repo-local.
fn external_artifact_dir(subdir: &str) -> PathBuf {
    external_artifact_root().join(subdir)
}

/// Fail if a repo-local `test_output/` OR `tests/screenshots/` dir exists — artifacts go to the EXTERNAL
/// root ONLY (CX-212E). A tracked artifact under `src/` is a hygiene FAILURE the reviewer also catches
/// with `git ls-files "src/**/*.png"`.
fn assert_no_local_artifact_dir() {
    for local in ["test_output", "tests/screenshots"] {
        let p = Path::new(local);
        assert!(
            !p.exists(),
            "CX-212E: no repo-local '{local}' dir may exist — artifacts go to the external \
             Handshake_Artifacts/handshake-test root only (found {})",
            p.display()
        );
    }
}

// ── live-app + live-ring helpers ────────────────────────────────────────────────────────────────────────

/// The process-global LIVE ring path: the backing file the FIRST `HandshakeApp::new` in this test binary
/// installed onto the process-global diagnostics recorder. EVERY later `HandshakeApp`'s `bump_heartbeat`
/// writes the SAME global ring (the recorder is a one-shot `OnceLock`), so this single memoized path is
/// the live ring regardless of which test constructs an app — the freeze scenario reads it back. `None`
/// only if no app ever installed a ring (impossible once any app is built in this binary).
fn live_ring_path() -> &'static std::sync::Mutex<Option<PathBuf>> {
    static LIVE: std::sync::OnceLock<std::sync::Mutex<Option<PathBuf>>> =
        std::sync::OnceLock::new();
    LIVE.get_or_init(|| std::sync::Mutex::new(None))
}

/// Record this app's installed ring path into the process-global memo if it has not been set yet. Only the
/// app whose construction WON the one-shot install carries `diag_session()`; the first such app sets the
/// memo and every later heartbeat (from any app) writes that same ring.
fn memoize_ring_from(harness: &Harness<'_, HandshakeApp>) {
    if let Some(session) = harness.state().diag_session() {
        let mut slot = live_ring_path().lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_none() {
            *slot = Some(session.ring_path.clone());
        }
    }
}

/// The memoized live ring path (the global recorder's installed ring), if any app installed one.
fn memoized_ring_path() -> Option<PathBuf> {
    live_ring_path()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

/// SERIALIZE every test that constructs + STEPS a `HandshakeApp`. Each app writes the MT-084 heartbeat
/// into the SAME process-global ring, so two tests stepping concurrently would interleave heartbeat
/// writes — and the freeze scenario (which proves the heartbeat STOPS advancing once its frame loop
/// stalls) would see another test's heartbeat still advancing the shared ring. Holding this lock for the
/// whole body of each app-driving test makes the ring quiescent for the one test driving it (and also
/// serializes the single wgpu device, the documented Windows concurrent-device hazard). A poisoned lock
/// is recovered so a panicking test never wedges the rest.
fn app_drive_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

// ── SCENARIO 1 (FREEZE end-to-end, Tier-2 write-side): real app -> advancing-then-stale ring heartbeat ──

/// SCENARIO 1 (FREEZE), the handshake-native half. Drive the REAL `HandshakeApp` frame loop so the MT-084
/// heartbeat advances into the REAL MT-081 ring, then STALL the loop (stop stepping — a frozen frame loop)
/// and assert a SEPARATE zero-cooperation `DiagRingReader` observes the heartbeat go STALE while the
/// last-N typed events stay readable. This is the freeze write-side + the §6.13.4 zero-cooperation
/// observability the Tier-3 detector (proven on the palmistry side) keys on — the two halves meet at this
/// real ring. (Why "stop stepping" is a faithful freeze: see `diagnostics::test_seams::FREEZE_MODEL_DOC`.)
#[test]
fn scenario1_freeze_real_app_heartbeat_goes_stale_zero_cooperation() {
    let _drive = app_drive_lock(); // quiesce the shared ring: no other app may step during the freeze.

    // Ensure an MT-081 ring backs this in-process proof. The shipped binary preinstalls the ring in
    // `main.rs` BEFORE `HandshakeApp::new` (which then REUSES it via the preinstalled-session slot); the
    // kittest `build_eframe` harness has no such preinstall, so the process-global recorder is only
    // claimed the first time an app is built here. Install the ring EXPLICITLY (the same call `main.rs`
    // makes) and memoize its path, so the app's per-frame heartbeat writes THIS ring and the
    // zero-cooperation reader below observes it. Idempotent: if the global recorder was already claimed
    // (a prior app-driving test), `create_and_install_diag_ring` returns `None` and the memo from that
    // installer stands. If NO ring backs the app, the read-back below fails the test.
    if memoized_ring_path().is_none() {
        if let Some(session) = HandshakeApp::create_and_install_diag_ring() {
            let mut slot = live_ring_path().lock().unwrap_or_else(|p| p.into_inner());
            if slot.is_none() {
                *slot = Some(session.ring_path);
            }
        }
    }

    let mut harness: Harness<HandshakeApp> =
        Harness::builder().build_eframe(|cc| HandshakeApp::new(cc));
    memoize_ring_from(&harness);

    // The in-process heartbeat oracle (always available): the frame counter advances as frames run.
    let counter_before = harness.state().frame_counter();
    let advance: u64 = 12;
    for _ in 0..advance {
        harness.step();
    }
    let counter_after = harness.state().frame_counter();
    assert_eq!(
        counter_after - counter_before,
        advance,
        "the MT-084 UI-thread heartbeat (frame counter) advanced by N over N frames (the app is alive)"
    );

    // The zero-cooperation RING observability: a SEPARATE reader maps the live ring Handshake wrote and
    // observes the heartbeat. The read-back is mandatory (validation_v2_20261216 B1): a run in which no
    // ring backs the app proves nothing about the ring and FAILS here instead of passing on the
    // in-process frame counter alone.
    let ring_path = memoized_ring_path().expect(
        "AC-016-1: no MT-081 ring backs the app in this test binary (the process-global recorder was \
         claimed without a ring); the zero-cooperation read-back cannot run",
    );
    let reader = DiagRingReader::open(&ring_path)
        .expect("a zero-cooperation reader maps the SAME backing file Handshake wrote");

    // The reader observes a real, advancing heartbeat (the writer published it from the frame loop).
    let hb_running = wait_for_heartbeat(&reader)
        .expect("the live app published a readable heartbeat into the ring");
    assert!(
        hb_running.counter > 0,
        "the zero-cooperation reader observes the live heartbeat counter advancing (got {})",
        hb_running.counter
    );

    // FREEZE: stop stepping the frame loop. The heartbeat counter now stops advancing — the exact stale
    // signal Palmistry's detector confirms. Read twice across a real gap WITHOUT stepping: the counter
    // does NOT move (the writer is "frozen"). The ring stays mapped + readable (zero cooperation).
    let frozen_at = reader
        .read_heartbeat()
        .expect("heartbeat readable at the freeze instant");
    std::thread::sleep(Duration::from_millis(120));
    let still_frozen = reader
        .read_heartbeat()
        .expect("the stale heartbeat stays readable zero-coop");
    assert_eq!(
        frozen_at.counter, still_frozen.counter,
        "AC-016-1: with the frame loop stalled the heartbeat counter STOPS advancing — the stale signal \
         a zero-cooperation reader observes (the freeze the Tier-3 detector confirms)"
    );

    // The last-N typed events the writer published before the freeze stay readable zero-coop (the evidence
    // bundle Palmistry captures). They are POD integers — never text (the typed-allowlist by construction).
    let events = reader.read_last_n(8);
    assert!(
        !events.is_empty(),
        "the last-N typed events published before the freeze stay readable zero-cooperation"
    );

    drop(reader);
    assert_no_local_artifact_dir();
}

/// Step the live app until the ring carries a readable heartbeat (bounded); returns it. The first frames
/// after construction set up wgpu/fonts, so a couple of steps may precede the first published heartbeat.
fn wait_for_heartbeat(reader: &DiagRingReader) -> Option<Heartbeat> {
    for _ in 0..50 {
        if let Some(hb) = reader.read_heartbeat() {
            if hb.counter > 0 {
                return Some(hb);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    reader.read_heartbeat()
}

fn count_backend_unreachable_events() -> usize {
    diagnostics::snapshot_last_n(BUFFER_CAP)
        .iter()
        .filter(|e| e.event_code == DiagEventCode::BackendUnreachable.as_u16())
        .count()
}

// ── SCENARIO 3 (BACKEND-DOWN re-prove, MT-088 at the integrated level): real app stays RESPONSIVE ───────

/// SCENARIO 3. Drive the REAL `HandshakeApp` with the backend DOWN (a genuinely connection-refusing dead
/// port — NOT a mock) and assert it stays RESPONSIVE: every frame completes far below the connect timeout
/// AND the MT-084 heartbeat advances by exactly N over N frames. This re-proves at the INTEGRATED level
/// that the 2026-06-26 freeze (a UI-thread `block_on` on an unreachable backend) does NOT recur. Mirrors
/// the MT-088 deliverable proof, run inside the capstone.
#[test]
fn scenario3_backend_down_real_app_stays_responsive() {
    const DEAD_BACKEND_URL: &str = "http://127.0.0.1:1"; // port 1 on loopback: connection reliably refused.

    let _drive = app_drive_lock();
    let mut harness: Harness<HandshakeApp> =
        Harness::builder().build_eframe(|cc| HandshakeApp::new(cc));
    memoize_ring_from(&harness);
    let unreachable_before = count_backend_unreachable_events();
    harness
        .state_mut()
        .set_backend_unreachable_for_test(DEAD_BACKEND_URL);

    let frame_budget = Duration::from_millis(1000);
    assert!(
        frame_budget < BACKEND_CONNECT_TIMEOUT,
        "the per-frame responsiveness budget ({frame_budget:?}) must be below the backend connect timeout \
         ({BACKEND_CONNECT_TIMEOUT:?}) — a blocked frame would take at least the connect timeout"
    );

    let mut worst_frame = Duration::ZERO;
    let deadline = Instant::now() + Duration::from_secs(20);
    while !harness.state().backend_is_down() && Instant::now() < deadline {
        let t0 = Instant::now();
        harness.step();
        let dt = t0.elapsed();
        worst_frame = worst_frame.max(dt);
        assert!(
            dt < frame_budget,
            "AC-016-3: backend-down detection frame took {dt:?} — a responsive frame must complete well under the connect \
             timeout ({frame_budget:?}); a frame near/above it means a UI-thread backend call is blocking \
             the frame loop (the 2026-06-26 freeze)"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        harness.state().backend_is_down(),
        "AC-016-3: the real app must enter the degraded backend-down state against {DEAD_BACKEND_URL}"
    );
    let unreachable_after = count_backend_unreachable_events();
    assert_eq!(
        unreachable_after - unreachable_before,
        1,
        "AC-016-3: exactly one typed BackendUnreachable event must be recorded on the down edge"
    );

    let indicator = harness.state().status_bar_health_text();
    assert!(
        indicator.contains("Disconnected"),
        "AC-016-3: the status bar must show the finite degraded backend state, got {indicator:?}"
    );

    let counter_before = harness.state().frame_counter();
    let n: u64 = 30;
    for i in 0..n {
        let t0 = Instant::now();
        harness.step();
        let dt = t0.elapsed();
        worst_frame = worst_frame.max(dt);
        assert!(
            dt < frame_budget,
            "AC-016-3: steady degraded frame {i} took {dt:?} — a responsive frame must complete well under \
             the connect timeout ({frame_budget:?})"
        );
    }
    let counter_after = harness.state().frame_counter();
    assert_eq!(
        counter_after - counter_before,
        n,
        "AC-016-3: the heartbeat advanced by exactly N over N frames with the backend DOWN — the UI thread \
         is never stalled (the 2026-06-26 CPU->0 freeze does NOT recur). Worst frame was {worst_frame:?}."
    );

    // The outcome as a verdict bound to these sources and this test binary, for the scenario5 manifest.
    let out_dir = external_artifact_dir(MT096_ARTIFACT_SUBDIR);
    std::fs::create_dir_all(&out_dir).expect("create the external MT-096 artifact dir");
    let verdict = serde_json::json!({
        "schema_version": "hsk.mt096.backend_down_verdict@1",
        "scenario": "AC-016-3",
        "pass": true,
        "source_sha": source_provenance::source_sha(),
        "test_binary_sha256": source_provenance::sha256_file(
            &std::env::current_exe().expect("current test binary")
        ),
        "dead_backend_url": DEAD_BACKEND_URL,
        "backend_unreachable_events": unreachable_after - unreachable_before,
        "steady_frames": n,
        "worst_frame_ms": worst_frame.as_secs_f64() * 1000.0,
        "frame_budget_ms": frame_budget.as_millis() as u64,
        "generated_at": handshake_diag_ring::run_at_now(),
    });
    std::fs::write(
        out_dir.join("backend_down_verdict.json"),
        format!(
            "{}\n",
            serde_json::to_string_pretty(&verdict).expect("serialize")
        ),
    )
    .expect("write the backend-down verdict");

    assert_no_local_artifact_dir();
}

// ── SCENARIO 5 (PROOF MANIFEST + whole-WP three-tier evidence + Diagnostics-Panel proof) ───────────────

/// One scenario's verdict line in the proof manifest.
#[derive(serde::Serialize)]
struct ScenarioVerdict {
    id: &'static str,
    name: &'static str,
    verdict: String,
    proof: String,
}

/// What the current run is, so a verdict artifact made from other sources or other binaries is refused
/// (validation_v2_20261216 non-blocking: the manifest bound no verdict to a commit or binary).
struct CurrentIdentity {
    source_sha: String,
    source_dirty: bool,
    handshake_native_sha256: String,
    palmistry_sha256: Option<String>,
}

/// Whether the product sources under `src/frontend` differ from the committed tree (a verdict made from
/// uncommitted sources is not bound to `source_sha`).
fn source_is_dirty() -> bool {
    let root = source_provenance::repo_root();
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["status", "--porcelain", "--", "src/frontend"])
        .output()
        .expect("run git status");
    !output.status.success() || !output.stdout.is_empty()
}

fn current_identity() -> CurrentIdentity {
    CurrentIdentity {
        source_sha: source_provenance::source_sha(),
        source_dirty: source_is_dirty(),
        handshake_native_sha256: source_provenance::sha256_file(Path::new(env!(
            "CARGO_BIN_EXE_handshake-native"
        ))),
        palmistry_sha256: find_palmistry_binary().map(|exe| source_provenance::sha256_file(&exe)),
    }
}

fn read_json(path: &Path) -> Option<serde_json::Value> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

/// Why a native live verdict cannot be counted for the current sources and binaries, if it cannot.
fn identity_mismatch(verdict: &serde_json::Value, current: &CurrentIdentity) -> Option<String> {
    let identity = &verdict["identity"];
    if current.source_dirty {
        return Some("the current src/frontend tree has uncommitted changes".to_owned());
    }
    if identity["source_sha"].as_str() != Some(current.source_sha.as_str()) {
        return Some(format!(
            "made from source {} (current {})",
            identity["source_sha"], current.source_sha
        ));
    }
    if identity["handshake_native_sha256"].as_str()
        != Some(current.handshake_native_sha256.as_str())
    {
        return Some("made with a different handshake-native binary".to_owned());
    }
    match &current.palmistry_sha256 {
        None => Some(format!(
            "{} is not set, so the watcher binary cannot be compared",
            diagnostics::ENV_PALMISTRY_EXE
        )),
        Some(sha) if identity["palmistry_sha256"].as_str() != Some(sha.as_str()) => {
            Some("made with a different palmistry binary".to_owned())
        }
        Some(_) => None,
    }
}

/// DERIVE a scenario verdict from a native live-gate verdict artifact
/// (`live_real_binary_*_captured/detected_*`), written only after every assertion of that gate held. PASS
/// only when the artifact passed AND was made from the current committed sources with the current
/// binaries; otherwise the typed reason. Returns `(verdict, proof, Some(artifact) when PASS)`.
fn derive_native_live_verdict(
    live_native: &Path,
    file_name: &str,
    scenario: &str,
    gate: &str,
    current: &CurrentIdentity,
) -> (String, String, Option<String>) {
    let path = live_native.join(file_name);
    let Some(verdict) = read_json(&path) else {
        return (
            "NEEDS_REAL_HOST_PROOF".to_owned(),
            format!(
                "no native live verdict at {}; run `cargo test --test test_three_tier_end_to_end -- \
                 --ignored --test-threads=1` with {} set",
                path.display(),
                diagnostics::ENV_PALMISTRY_EXE
            ),
            None,
        );
    };
    if verdict["schema_version"] != "hsk.mt096.native_live_verdict@1"
        || verdict["scenario"] != scenario
        || verdict["gate"] != gate
        || verdict["pass"] != serde_json::Value::Bool(true)
    {
        return (
            "FAIL".to_owned(),
            format!("{} is not a passing {gate} verdict", path.display()),
            None,
        );
    }
    if let Some(reason) = identity_mismatch(&verdict, current) {
        return (
            "STALE_VERDICT".to_owned(),
            format!("{}: {reason}", path.display()),
            None,
        );
    }
    let abs = path_display(&path);
    (
        "PASS".to_owned(),
        format!(
            "DERIVED from {abs} (run {}, source {}, generated_at {}): the shipped handshake-native, \
             watched by the signed palmistry.exe it launched, on a private desktop",
            verdict["run_tag"].as_str().unwrap_or("?"),
            current.source_sha,
            verdict["generated_at"].as_str().unwrap_or("?")
        ),
        Some(abs),
    )
}

/// The crash scenario also needs the palmistry-side `minidump` reader verdict for the SAME run and dump.
fn derive_crash_reader_verdict(live_native: &Path) -> Result<String, String> {
    let crash_path = live_native.join("native_crash_live_verdict.json");
    let reader_path = live_native.join("native_crash_minidump_reader_verdict.json");
    let crash = read_json(&crash_path).ok_or("no native crash verdict")?;
    let reader = read_json(&reader_path).ok_or_else(|| {
        format!(
            "no minidump reader verdict at {} (run palmistry `--test test_end_to_end_support -- \
             --ignored native_crash_minidump_reader_validation`)",
            reader_path.display()
        )
    })?;
    if reader["schema_version"] != "hsk.mt096.native_crash_minidump_reader_verdict@1"
        || reader["pass"] != serde_json::Value::Bool(true)
    {
        return Err(format!(
            "{} is not a passing reader verdict",
            reader_path.display()
        ));
    }
    if reader["native_run_tag"] != crash["run_tag"]
        || reader["native_minidump_sha256"] != crash["minidump_sha256"]
    {
        return Err("the reader verdict is for another run or dump".to_owned());
    }
    let validated = PathBuf::from(reader["validated_minidump"].as_str().unwrap_or(""));
    if !validated.is_file()
        || crash["minidump_sha256"].as_str()
            != Some(source_provenance::sha256_file(&validated).as_str())
    {
        return Err("the validated dump no longer matches the native verdict's sha256".to_owned());
    }
    Ok(path_display(&reader_path))
}

/// The mandatory real-output privacy scan verdict (test_three_tier_privacy_allowlist
/// `real_emitted_three_tier_telemetry_is_typed_allowlist`) for the current sources and live runs.
fn derive_privacy_verdict(
    out_dir: &Path,
    live_native: &Path,
    current: &CurrentIdentity,
) -> (String, String, Option<String>) {
    let path = out_dir.join("privacy_real_output_scan_verdict.json");
    let Some(verdict) = read_json(&path) else {
        return (
            "NEEDS_REAL_OUTPUT_SCAN".to_owned(),
            format!(
                "no real-output scan verdict at {}; run `cargo test --test \
                 test_three_tier_privacy_allowlist -- --ignored` after the live gates",
                path.display()
            ),
            None,
        );
    };
    let latest: Vec<Option<String>> = [
        "native_freeze_live_verdict.json",
        "native_crash_live_verdict.json",
    ]
    .iter()
    .map(|name| {
        read_json(&live_native.join(name)).and_then(|v| v["run_tag"].as_str().map(str::to_owned))
    })
    .collect();
    let scanned: Vec<&str> = verdict["scanned_runs"]
        .as_array()
        .map(|runs| runs.iter().filter_map(|r| r.as_str()).collect())
        .unwrap_or_default();
    let covers_latest = latest
        .iter()
        .all(|tag| tag.as_deref().is_some_and(|tag| scanned.contains(&tag)));
    if verdict["pass"] != serde_json::Value::Bool(true) || !covers_latest {
        return (
            "FAIL".to_owned(),
            format!("{} did not pass over the latest live runs", path.display()),
            None,
        );
    }
    if current.source_dirty || verdict["source_sha"].as_str() != Some(current.source_sha.as_str()) {
        return (
            "STALE_VERDICT".to_owned(),
            format!("{} was made from other sources", path.display()),
            None,
        );
    }
    let abs = path_display(&path);
    (
        "PASS".to_owned(),
        format!(
            "DERIVED from {abs}: recursive scan of the real emitted output of the live runs {scanned:?} \
             (counts {}), keys derived from the production record types",
            verdict["counts"]
        ),
        Some(abs),
    )
}

/// The MT-096 end-to-end PROOF MANIFEST (AC-016-5). Lists each scenario verdict, the whole-WP
/// `ThreeTierDiagnosticWiringRecord` (MT-095 format, all three tiers accounted), the artifacts produced,
/// and the HONEST open gates. Emitted to the external root.
#[derive(serde::Serialize)]
struct ProofManifest {
    schema_version: &'static str,
    wp_id: &'static str,
    mt_id: &'static str,
    generated_at: String,
    source_sha: String,
    source_dirty: bool,
    handshake_native_sha256: String,
    palmistry_sha256: Option<String>,
    scenarios: Vec<ScenarioVerdict>,
    three_tier_wiring: ThreeTierDiagnosticWiringRecord,
    open_gates: Vec<String>,
    artifacts: Vec<String>,
    supplementary: Vec<String>,
    screenshot: Option<serde_json::Value>,
}

/// SCENARIO 5. Emit the whole-WP three-tier evidence record + the end-to-end proof manifest to the
/// EXTERNAL root, with every scenario verdict DERIVED from verdict artifacts bound to the current sources
/// and binaries. The live Diagnostics Panel proof (and the interim PNG) comes from
/// `scenario5_diagnostics_panel_live_with_authenticated_fixture`; the AC-016-5 screenshot itself is the
/// Vulkan-shell capture, OPEN under host_integration (host_lead_decision_20261216_b1_b3).
#[test]
fn scenario5_proof_manifest() {
    let out_dir = external_artifact_dir(MT096_ARTIFACT_SUBDIR);
    std::fs::create_dir_all(&out_dir).expect("create the external MT-096 artifact dir");
    let live_native = out_dir.join("live-native");
    let current = current_identity();

    // (1) The whole-WP three-tier wiring record (MT-095 format) — all three tiers accounted with the
    // honest FR-forward gating. Emitted as the canonical evidence file too.
    let wiring = whole_wp_three_tier_record();
    wiring
        .validate()
        .expect("the whole-WP three-tier record is well-formed HBR-INT-009 evidence");
    let evidence_path = wiring
        .emit(&out_dir)
        .expect("emit the whole-WP three-tier evidence file to the external root");

    // (2) The Diagnostics-Panel proof of the authenticated-fixture test, if made from these sources.
    let panel = current_panel_verdict(&out_dir, &current);
    let screenshot = panel
        .as_ref()
        .and_then(|verdict| verdict["interim_screenshot"].as_object().cloned())
        .map(serde_json::Value::Object);

    // (3) Scenario verdicts DERIVED from verdict artifacts bound to the current sources and binaries.
    let (freeze_verdict, freeze_proof, freeze_artifact) = derive_native_live_verdict(
        &live_native,
        "native_freeze_live_verdict.json",
        "AC-016-1",
        "native_freeze_live",
        &current,
    );
    let (mut crash_verdict, mut crash_proof, mut crash_artifact) = derive_native_live_verdict(
        &live_native,
        "native_crash_live_verdict.json",
        "AC-016-2",
        "native_crash_live",
        &current,
    );
    if crash_verdict == "PASS" {
        match derive_crash_reader_verdict(&live_native) {
            Ok(reader) => crash_proof = format!("{crash_proof}; minidump reader verdict {reader}"),
            Err(reason) => {
                crash_verdict = "NEEDS_MINIDUMP_READER_VALIDATION".to_owned();
                crash_proof = format!("{crash_proof}; {reason}");
                crash_artifact = None;
            }
        }
    }
    let (privacy_verdict, privacy_proof, privacy_artifact) =
        derive_privacy_verdict(&out_dir, &live_native, &current);
    let backend_down = read_json(&out_dir.join("backend_down_verdict.json"));
    let (backend_verdict, backend_proof) = match &backend_down {
        Some(v)
            if v["pass"] == serde_json::Value::Bool(true)
                && !current.source_dirty
                && v["source_sha"].as_str() == Some(current.source_sha.as_str())
                && v["test_binary_sha256"].as_str()
                    == Some(
                        source_provenance::sha256_file(
                            &std::env::current_exe().expect("current test binary"),
                        )
                        .as_str(),
                    ) =>
        {
            (
                "PASS".to_owned(),
                format!(
                    "DERIVED from {} written by scenario3_backend_down_real_app_stays_responsive in this \
                     test binary (worst frame {} ms, {} frames)",
                    path_display(&out_dir.join("backend_down_verdict.json")),
                    v["worst_frame_ms"],
                    v["steady_frames"]
                ),
            )
        }
        _ => (
            "NOT_RUN_IN_THIS_BINARY".to_owned(),
            "run scenario3_backend_down_real_app_stays_responsive before scenario5 in the same test \
             binary (`--test-threads=1` runs them in name order)"
                .to_owned(),
        ),
    };

    let mut open_gates = vec![
        "FR-forward LIVE round-trip (MT-093 §6.13.7): needs a managed SurrealDB/backend on \
         127.0.0.1:37501; gated requires_surrealdb; the kept-as-is route returns a typed blocker (AC-016-6)."
            .to_string(),
        "AC-016-5 final screenshot: the Diagnostics Panel captured on the Vulkan shell host \
         (host_integration.gui_host vulkan_shell_client) stays OPEN under host_integration \
         (host_lead_decision_20261216_b1_b3); any PNG here is interim evidence only."
            .to_string(),
    ];
    for (id, verdict, proof) in [
        ("AC-016-1", &freeze_verdict, &freeze_proof),
        ("AC-016-2", &crash_verdict, &crash_proof),
        ("AC-016-3", &backend_verdict, &backend_proof),
        ("AC-016-4", &privacy_verdict, &privacy_proof),
    ] {
        if verdict != "PASS" {
            open_gates.push(format!("{id} {verdict}: {proof}"));
        }
    }

    let mut artifacts = vec![path_display(&evidence_path)];
    artifacts.extend(freeze_artifact.clone());
    artifacts.extend(crash_artifact.clone());
    artifacts.extend(privacy_artifact.clone());
    // The palmistry-side gates with app-shaped children stay as supplementary watcher evidence; they are
    // not the basis of AC-016-1/2 (validation_v2_20261216 B1).
    let supplementary: Vec<String> = [
        "freeze_live_capture_verdict.json",
        "crash_live_capture_verdict.json",
    ]
    .iter()
    .map(|name| out_dir.join("live").join(name))
    .filter(|path| path.is_file())
    .map(|path| path_display(&path))
    .collect();

    let manifest = ProofManifest {
        schema_version: "hsk.mt096.end_to_end_proof_manifest@0.2",
        wp_id: "WP-KERNEL-012-Native-Editors-Obsidian-VSCode-Parity-v1",
        mt_id: "MT-096",
        generated_at: handshake_diag_ring::run_at_now(),
        source_sha: current.source_sha.clone(),
        source_dirty: current.source_dirty,
        handshake_native_sha256: current.handshake_native_sha256.clone(),
        palmistry_sha256: current.palmistry_sha256.clone(),
        scenarios: vec![
            ScenarioVerdict {
                id: "AC-016-1",
                name: "FREEZE end-to-end (real binary, real signed watcher)",
                verdict: freeze_verdict,
                proof: freeze_proof,
            },
            ScenarioVerdict {
                id: "AC-016-2",
                name: "CRASH end-to-end (real binary, real signed watcher, reader-validated dump)",
                verdict: crash_verdict,
                proof: crash_proof,
            },
            ScenarioVerdict {
                id: "AC-016-3",
                name: "BACKEND-DOWN re-prove (2026-06-26 does not recur)",
                verdict: backend_verdict,
                proof: backend_proof,
            },
            ScenarioVerdict {
                id: "AC-016-4",
                name: "TYPED-ALLOWLIST system-wide (real emitted output)",
                verdict: privacy_verdict,
                proof: privacy_proof,
            },
            ScenarioVerdict {
                id: "AC-016-5",
                name: "PROOF MANIFEST + Diagnostics Panel screenshot",
                verdict: "OPEN_VULKAN_HOST_CAPTURE".to_string(),
                proof: format!(
                    "this manifest is emitted; live panel: {}; {}",
                    match &panel {
                        Some(_) => format!(
                            "asserted through AccessKit by \
                             scenario5_diagnostics_panel_live_with_authenticated_fixture ({})",
                            path_display(&out_dir.join(PANEL_VERDICT))
                        ),
                        None => "NOT RUN for these sources (needs the canonical authenticated fixture \
                                 with a live backend; Settings opens only after account + workspace \
                                 activation)"
                            .to_owned(),
                    },
                    match &screenshot {
                        Some(shot) => format!(
                            "INTERIM screenshot {} (egui harness on the current host, not the Vulkan \
                             shell host)",
                            shot["path"].as_str().unwrap_or("?")
                        ),
                        None => "no interim PNG for these sources".to_owned(),
                    }
                ),
            },
            ScenarioVerdict {
                id: "AC-016-6",
                name: "HONEST GATING (FR-forward live half)",
                verdict: "NEEDS_MANAGED_RESOURCE_PROOF".to_string(),
                proof: "palmistry fr_forward_live_half_is_an_honest_typed_blocker_not_faked (typed blocker, \
                        not faked); live round-trip needs managed SurrealDB/backend; the freeze and crash \
                        halves are AC-016-1/2 above"
                    .to_string(),
            },
        ],
        three_tier_wiring: wiring,
        open_gates,
        artifacts,
        supplementary,
        screenshot: screenshot.clone(),
    };

    let manifest_path = out_dir.join("three_tier_end_to_end_proof_manifest.json");
    let json = serde_json::to_string_pretty(&manifest).expect("serialize the proof manifest");
    std::fs::write(&manifest_path, format!("{json}\n"))
        .expect("write the proof manifest externally");
    assert!(
        manifest_path.exists(),
        "the proof manifest was written to the external root"
    );
    println!("MT-096 proof manifest: {}", path_display(&manifest_path));
    if let Some(shot) = &screenshot {
        println!("MT-096 INTERIM Diagnostics-Panel screenshot: {shot}");
    }

    assert_no_local_artifact_dir();
}

/// The whole-WP `ThreeTierDiagnosticWiringRecord` (MT-095 format) for the three-tier diagnostic system:
/// all three tiers accounted exactly once, with proof_refs to the proving MTs and an HONEST DEFERRED for
/// the FR-forward live round-trip that needs a managed backend (NEEDS_MANAGED_RESOURCE_PROOF, AC-016-6).
fn whole_wp_three_tier_record() -> ThreeTierDiagnosticWiringRecord {
    ThreeTierDiagnosticWiringRecord::new(
        "WP-KERNEL-012-Native-Editors-Obsidian-VSCode-Parity-v1",
        "MT-096",
        "three_tier_diagnostic_system_end_to_end",
        handshake_diag_ring::run_at_now(),
        vec![
            // Tier 1: the FR-forward recovery path is wired (MT-093) but the LIVE round-trip needs a
            // managed backend — DEFERRED honestly, never faked (AC-016-6).
            TierWiring::deferred(
                DiagTier::FlightRecorder,
                "FR-forward recovery path is wired (MT-093) and returns an HONEST typed blocker against \
                 the kept-as-is route; the LIVE round-trip needs managed SurrealDB/backend \
                 (NEEDS_MANAGED_RESOURCE_PROOF, gated requires_surrealdb) — proven by palmistry \
                 fr_forward_live_half_is_an_honest_typed_blocker_not_faked",
            ),
            // Tier 2: internal_diagnostics proven end-to-end on the real app (heartbeat, backend-down, panel).
            TierWiring::wired(
                DiagTier::InternalDiagnostics,
                "MT-096 live_real_binary_freeze_detected_by_signed_palmistry (the shipped binary's V2 ring: \
                 heartbeat advancing, stopping while frozen, PalmistryHandshake Start marker) + scenario1 \
                 (kittest app heartbeat -> stale ring, zero-coop) + scenario3 (backend-down responsive, \
                 2026-06-26 re-prove) + scenario5 (live Diagnostics Panel AccessKit proof); MT-084/088/087",
            ),
            // Tier 3: Palmistry proven end-to-end on the real binaries (detect+survive+record freeze & crash).
            TierWiring::wired(
                DiagTier::Palmistry,
                "MT-096 live_real_binary_freeze_detected_by_signed_palmistry + \
                 live_real_binary_crash_captured_by_signed_palmistry (the shipped handshake-native and the \
                 signed palmistry.exe it launches: freeze survivor record, out-of-process minidump \
                 validated by palmistry native_crash_minidump_reader_validation, crash survivor record, \
                 clean-shutdown-no-crash) + palmistry test_end_to_end_support; MT-089/090/091/092/093/094",
            ),
        ],
    )
}

/// The settings search field, found by its stable AccessKit author id.
#[cfg(feature = "integration")]
fn settings_search<'h>(harness: &'h Harness<'_, HandshakeApp>) -> Option<egui_kittest::Node<'h>> {
    harness.root().children_recursive().find(|node| {
        node.accesskit_node().author_id()
            == Some(handshake_native::settings_dialog::SETTINGS_SEARCH_AUTHOR_ID)
    })
}

/// Surface Settings -> Diagnostics the same deterministic way MT-087 does: run a few live frames so the
/// heartbeat/frame/resource state is real, open Settings, filter to the Diagnostics section, and assert
/// the REAL panel container is in the live tree.
#[cfg(feature = "integration")]
fn drive_diagnostics_panel(harness: &mut Harness<HandshakeApp>) {
    harness.run_steps(4);
    harness.state_mut().open_settings();
    harness.step();
    // Target the search field by its stable AccessKit author id (validation_v2_20261216 B3): the visible
    // "Search settings" text is a separate label next to the field (settings_dialog.rs), not its name.
    let mut frames = 0;
    while settings_search(harness).is_none() && frames < 20 {
        harness.step();
        frames += 1;
    }
    if settings_search(harness).is_none() {
        let ids: Vec<String> = harness
            .root()
            .children_recursive()
            .filter_map(|node| node.accesskit_node().author_id().map(str::to_owned))
            .take(80)
            .collect();
        panic!(
            "the settings search field (author id settings.search) is not in the live tree after {frames} \
             frames; settings_open={}, author ids present: {ids:?}",
            harness.state().settings_open()
        );
    }
    settings_search(harness)
        .expect("the settings search field is in the live tree")
        .focus();
    harness.step();
    settings_search(harness)
        .expect("the settings search field stays in the live tree")
        .type_text("diagnostics");
    harness.run_steps(3);
    let query = settings_search(harness)
        .and_then(|node| node.accesskit_node().value())
        .map(|value| value.to_string());
    assert_eq!(
        query.as_deref(),
        Some("diagnostics"),
        "the settings search field took the typed query"
    );

    // The REAL diagnostics panel container must be present in the live tree (not a placeholder).
    let panel_present = harness
        .root()
        .children_recursive()
        .any(|n| n.accesskit_node().author_id() == Some(DIAGNOSTICS_PANEL_AUTHOR_ID));
    assert!(
        panel_present,
        "AC-016-5: the live Diagnostics Panel ('{DIAGNOSTICS_PANEL_AUTHOR_ID}') must render"
    );
}

/// The panel-proof verdict the authenticated-fixture test writes, and the interim PNG it may save.
const PANEL_VERDICT: &str = "diagnostics_panel_live_verdict.json";
#[cfg(feature = "integration")]
const INTERIM_SCREENSHOT: &str = "MT-096-diagnostics-panel-INTERIM.png";

/// AC-016-5 (panel half) and the INTERIM screenshot. Settings, and so Settings -> Diagnostics, is reached
/// only after an active account AND an admitted workspace (app.rs `ui`: the local-account surface, then
/// the workspace-activation gate; without them the live tree holds only account.* / project-tabs nodes,
/// observed in MT-096 r03 report B3). Workspace activation is acknowledged by the backend, so this proof
/// takes its authority from the one canonical shared authenticated fixture (CX-VERIFY-004:
/// backend_proof_support::require_live_backend, the same mounting as test_backend_down_responsive).
/// With `--features wgpu_screenshots` it also saves an INTERIM PNG through the existing egui screenshot
/// harness on the current host; per host_lead_decision_20261216_b1_b3 (Operator D7/D1) that is not the
/// AC-016-5 capture (the Vulkan shell host's), which stays OPEN under host_integration.
#[cfg(feature = "integration")]
#[test]
#[ignore = "needs the canonical authenticated fixture with a live product backend (HSK_TEST_BACKEND_BIN or \
            HSK_TEST_BASE, backend_proof_support): Settings opens only after account + workspace activation"]
fn scenario5_diagnostics_panel_live_with_authenticated_fixture() {
    let _drive = app_drive_lock();
    let out_dir = external_artifact_dir(MT096_ARTIFACT_SUBDIR);
    std::fs::create_dir_all(&out_dir).expect("create the external MT-096 artifact dir");
    let mut backend = backend_proof_support::require_live_backend();
    let backend_base = backend.base.clone();
    let workspace_id = backend.workspace_id.clone();
    let account = backend.account_context.clone();
    let builder = Harness::builder().with_size(egui::vec2(900.0, 800.0));
    #[cfg(feature = "wgpu_screenshots")]
    let builder = builder.wgpu();
    let mut harness: Harness<HandshakeApp> = builder.build_eframe(|cc| {
        let mut app = HandshakeApp::new(cc);
        app.bind_initial_account(account.clone())
            .expect("bind the fixture's authenticated proof account");
        app.bind_managed_backend_for_test(&backend_base);
        app.set_active_project_id_for_test(workspace_id.clone());
        app
    });
    memoize_ring_from(&harness);
    drive_diagnostics_panel(&mut harness);
    let screenshot = save_interim_screenshot(&mut harness, &out_dir);
    let verdict = serde_json::json!({
        "schema_version": "hsk.mt096.diagnostics_panel_verdict@1",
        "scenario": "AC-016-5",
        "pass": true,
        "source_sha": source_provenance::source_sha(),
        "panel_author_id": DIAGNOSTICS_PANEL_AUTHOR_ID,
        "interim_screenshot": screenshot,
        "closes_ac_016_5": false,
        "final_capture": "Diagnostics Panel on the Vulkan shell host (host_integration, OPEN)",
        "generated_at": handshake_diag_ring::run_at_now(),
    });
    std::fs::write(
        out_dir.join(PANEL_VERDICT),
        format!(
            "{}\n",
            serde_json::to_string_pretty(&verdict).expect("serialize")
        ),
    )
    .expect("write the panel verdict");
    drop(harness);
    backend.assert_cleanup();
    assert_no_local_artifact_dir();
}

#[cfg(all(feature = "integration", feature = "wgpu_screenshots"))]
fn save_interim_screenshot(
    harness: &mut Harness<HandshakeApp>,
    out_dir: &Path,
) -> Option<serde_json::Value> {
    let image = match harness.render() {
        Ok(image) => image,
        Err(error) => {
            println!("MT-096 interim screenshot: render unavailable on this host: {error}");
            return None;
        }
    };
    let (w, h) = (image.width(), image.height());
    assert!(
        w > 0 && h > 0,
        "the rendered Diagnostics-Panel image is non-empty"
    );
    let png_path = out_dir.join(INTERIM_SCREENSHOT);
    image
        .save(&png_path)
        .expect("save the interim Diagnostics-Panel PNG to the external root");
    println!(
        "MT-096 INTERIM Diagnostics-Panel screenshot: {w}x{h} -> {}",
        path_display(&png_path)
    );
    Some(serde_json::json!({
        "path": path_display(&png_path),
        "sha256": source_provenance::sha256_file(&png_path),
        "width": w,
        "height": h,
        "interim": true,
        "capture_host": "egui_kittest wgpu screenshot harness on the current host",
    }))
}

#[cfg(all(feature = "integration", not(feature = "wgpu_screenshots")))]
fn save_interim_screenshot(
    _harness: &mut Harness<HandshakeApp>,
    _out_dir: &Path,
) -> Option<serde_json::Value> {
    None
}

/// The panel verdict of the authenticated-fixture test, when it was made from the current sources.
fn current_panel_verdict(out_dir: &Path, current: &CurrentIdentity) -> Option<serde_json::Value> {
    let verdict = read_json(&out_dir.join(PANEL_VERDICT))?;
    (verdict["pass"] == serde_json::Value::Bool(true)
        && !current.source_dirty
        && verdict["source_sha"].as_str() == Some(current.source_sha.as_str()))
    .then_some(verdict)
}

// ── AC-016-7 (source review): the freeze/crash injection seams are feature-gated + not shipped ─────────

/// AC-016-7. The crash-injection seam (`test_seams::force_crash_abort` / `process::abort`) MUST be
/// feature-gated and unreachable in the shipped binary. Proven by a SOURCE review: the seam module is
/// declared under `#[cfg(any(test, feature = "diag-test-seams"))]`, and neither the production `main.rs`
/// nor `app.rs` references the crash trigger or the seam module. (The freeze scenario uses NO production
/// hook at all — see `test_seams::FREEZE_MODEL_DOC`.)
#[test]
fn freeze_crash_injection_seams_are_feature_gated_not_shipped() {
    let mod_src = include_str!("../src/diagnostics/mod.rs");
    let main_src = include_str!("../src/main.rs");
    let app_src = include_str!("../src/app.rs");

    // The seam module is feature/test gated (never compiled into a default/release build).
    assert!(
        mod_src.contains("#[cfg(any(test, feature = \"diag-test-seams\"))]")
            && mod_src.contains("pub mod test_seams;"),
        "AC-016-7: the test_seams module must be gated behind cfg(test)/feature = diag-test-seams"
    );

    // The production entrypoints must NOT reference the crash trigger or the seam module.
    for (label, src) in [("main.rs", main_src), ("app.rs", app_src)] {
        let code = strip_line_comments(src);
        for banned in [
            "test_seams",
            "force_crash_abort",
            "maybe_force_crash_from_env",
        ] {
            assert!(
                !code.contains(banned),
                "AC-016-7: production {label} must not reference the test-only seam '{banned}' \
                 (the crash trigger is unreachable in the shipped binary)"
            );
        }
        // A literal process::abort() must not appear in production code either (the only abort lives in
        // the feature-gated seam). `strip_line_comments` keeps the doc text out of the scan.
        assert!(
            !code.contains("process::abort()") && !code.contains("std::process::abort()"),
            "AC-016-7: production {label} must contain no process abort (the crash trigger is the seam only)"
        );
    }

    assert_no_local_artifact_dir();
}

// ── #[ignore]d LIVE cross-process: launch the REAL palmistry.exe against the capstone ring ─────────────

/// Resolve a built `palmistry` binary for the LIVE proof. MT-096 requires an explicit
/// `HANDSHAKE_PALMISTRY_EXE` so the real-host capstone cannot accidentally run a stale artifact from a
/// prior external target dir.
fn find_palmistry_binary() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os(diagnostics::ENV_PALMISTRY_EXE) {
        let p = PathBuf::from(raw);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// LIVE cross-process integration touchpoint (#[ignore]d — the known IPC hazard): launch the REAL
/// `palmistry.exe` against a REAL MT-081 ring (the capstone's ring contract) and prove the launched-with-
/// Handshake startup handshake ACKs over the MT-089 control socket, then a clean Shutdown reaps it with NO
/// crash record. It uses the unsigned launch (`launch_palmistry_at`, V1 ring), which the launcher still
/// offers; the shipped binary's signed V2 launch with a real freeze and crash is proven by the
/// `live_real_binary::*` gates below. Every wait is hard-bounded; run with `cargo build -p palmistry` then
/// `cargo test ... -- --include-ignored`.
#[test]
#[ignore = "LIVE cross-process: needs a built palmistry binary + spawns a child (the known IPC hazard). \
            #[ignore]d so a default `cargo test` never spawns palmistry. Build palmistry, set \
            HANDSHAKE_PALMISTRY_EXE to that fresh binary, then run with `-- --include-ignored` on a real \
            host; reaching here with no binary is a HARD FAIL, never a silent skip."]
fn live_real_palmistry_launched_with_handshake_on_capstone_ring() {
    use handshake_diag_ring::{DiagRingWriter, DEFAULT_CAPACITY};
    use handshake_native::diagnostics::{
        control_socket_name, launch_palmistry_at, DiagSession, ShutdownOutcome,
    };

    let _drive = app_drive_lock();
    assert_no_local_artifact_dir();
    let exe = find_palmistry_binary().unwrap_or_else(|| {
        panic!(
            "MT-096 LIVE proof requires a built palmistry binary; build `cargo build -p palmistry` or set \
             {} to the freshly built binary (this test is #[ignore]d — reaching here means it was \
             explicitly invoked, so a missing binary is a hard failure, never a silent skip).",
            diagnostics::ENV_PALMISTRY_EXE
        )
    });

    let dir = external_artifact_dir(MT096_ARTIFACT_SUBDIR).join("live");
    std::fs::create_dir_all(&dir).expect("create external live dir");
    let session_id = format!(
        "mt096-live-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let ring_path = dir.join(format!("ring-{session_id}.ring"));
    let writer =
        DiagRingWriter::create(&ring_path, DEFAULT_CAPACITY).expect("create capstone ring");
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

    let mut handle = launch_palmistry_at(&exe, &session, &ring_path, &control_socket)
        .expect("MT-096 LIVE: launching the real palmistry binary must succeed (spawn ok)");
    assert!(
        handle.child_id() > 0,
        "a real palmistry.exe child must have spawned"
    );
    // Name the cause if the handshake fails (validation_v2_20261216 B2 saw only "never acknowledged").
    let launcher_error = handle.handshake_error().map(str::to_owned);
    let watcher_exited = handle.host_slot_and_child_probe().1.has_exited().ok();
    assert!(
        handle.handshake_acked(),
        "MT-096 LIVE: the launched-with-Handshake startup IPC must ACK over the MT-089 control socket \
         (launcher error: {launcher_error:?}; watcher exited: {watcher_exited:?})"
    );

    // Advance the ring heartbeat a few times (the watcher is now reading the capstone ring).
    for c in 2..=6u64 {
        writer.write_heartbeat(c, now_nanos + c);
        std::thread::sleep(Duration::from_millis(10));
    }

    // Clean shutdown (bounded): the watcher exits cleanly with NO crash record (a clean shutdown is not a
    // crash — §6.13).
    let outcome = handle.request_shutdown_and_wait(Duration::from_secs(10));
    match outcome {
        ShutdownOutcome::ExitedCleanly(status) => {
            assert!(
                status.success(),
                "a clean Shutdown must make palmistry exit success (got {status:?})"
            )
        }
        other => panic!("MT-096 LIVE: palmistry must exit cleanly on Shutdown, got {other:?}"),
    }
    let crash_json = dir.join(format!("palmistry-crash-{session_id}.json"));
    assert!(
        !crash_json.exists(),
        "a clean shutdown must write NO crash record"
    );

    drop(writer);
    let _ = std::fs::remove_file(&ring_path);
    assert_no_local_artifact_dir();
}

// ── B1 (FAIL_V2): the REAL handshake-native binary, frozen and crashed under the REAL signed Palmistry ──

/// The live real-binary capstone (validation_v2_20261216 B1; host_lead_decision_20261216_b1_b3 keeps it
/// in MT-096). It starts the shipped `handshake-native` binary exactly as an operator would — no test seam,
/// no app-shaped stand-in: `main.rs` creates the V2 ring, takes the native runtime lease and launches the
/// signed Palmistry watcher (`launch_palmistry_signed_at`), then late-arms the crash client. The test only
/// observes and injects the incident from outside the process:
///
/// - FREEZE: the app's UI thread (the thread that owns its top-level window) is suspended with
///   `SuspendThread`, so its frame loop, heartbeat and message pump all stop at once.
/// - CRASH: a thread whose start address is the unmapped address 0x10 is created in the app with
///   `CreateRemoteThread`, a real unhandled access violation inside the running app.
///
/// HBR-QUIET: the app (and the watcher it spawns, which inherits its desktop) runs on a desktop created
/// for the test (`CreateDesktopW`), which receives no input and is never shown, so no window appears on
/// the Operator's desktop and none can take the foreground there; a sampler asserts that no window of the
/// app or the watcher is ever the Operator's foreground window. `HANDSHAKE_NATIVE_TEST=1` also makes the
/// app open its window inactive (main.rs).
///
/// Every wait is bounded. Processes started here are terminated by pid on every exit path.
#[cfg(windows)]
mod live_native {
    use std::ffi::{c_void, OsStr, OsString};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::IntoRawHandle;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use handshake_diag_ring::ring::DiagRingReaderV2;
    use handshake_diag_ring::{DiagEventCode, DiagPhase, Heartbeat};
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, SetHandleInformation, FILETIME, HANDLE, HANDLE_FLAG_INHERIT,
        HWND, LPARAM, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::StationsAndDesktops::{
        CloseDesktop, CreateDesktopW, EnumDesktopWindows, SetThreadDesktop, HDESK,
    };
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, CreateRemoteThread, GetExitCodeProcess, GetProcessTimes, OpenProcess,
        OpenThread, ResumeThread, SuspendThread, TerminateProcess, WaitForSingleObject,
        CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, STARTF_USESTDHANDLES, STARTUPINFOW,
        THREAD_SUSPEND_RESUME,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
        PostMessageW, WM_CLOSE,
    };

    /// Every right to a desktop (the value `handshake_shell` window tests use for theirs).
    const GENERIC_ALL: u32 = 0x1000_0000;
    /// STILL_ACTIVE as returned by GetExitCodeProcess for a running process.
    const STILL_ACTIVE: u32 = 0x103;
    /// The exit code of a process killed by an unhandled access violation.
    pub const STATUS_ACCESS_VIOLATION: u32 = 0xC000_0005;
    /// AF_UNIX `sun_path` budget for the crash socket (palmistry::crash_capture).
    const CRASH_SOCKET_PATH_MAX_BYTES: usize = 107;
    /// `hsk-crash-` + the 40-char socket token + `.sock`: the crash socket's file name under the child's
    /// temp dir (`diagnostics::crash_socket_path`; the control socket of a UUID session is 56 chars, so
    /// its token is always truncated to 40).
    const CRASH_SOCKET_FILE_NAME_LEN: usize = 10 + 40 + 5;

    pub fn wide(text: &OsStr) -> Vec<u16> {
        text.encode_wide().chain(Some(0)).collect()
    }

    pub fn now_unix_ms() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    }

    /// A desktop of the test's own in the process's window station. It receives no input and is never
    /// switched to, so nothing on it can be seen by, or take the foreground from, the Operator.
    pub struct PrivateDesktop {
        pub handle: HDESK,
        pub name: String,
    }

    impl PrivateDesktop {
        pub fn create(label: &str) -> Self {
            static NUMBER: AtomicU32 = AtomicU32::new(0);
            let name = format!(
                "hsk-mt096-{label}-{}-{}",
                std::process::id(),
                NUMBER.fetch_add(1, Ordering::Relaxed)
            );
            let wide_name = wide(OsStr::new(&name));
            // SAFETY: the name outlives the call; default device, mode and security.
            let handle = unsafe {
                CreateDesktopW(
                    wide_name.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    GENERIC_ALL,
                    std::ptr::null(),
                )
            };
            assert!(
                !handle.is_null(),
                "BLOCKED(environment): no private desktop for the live run: error {}",
                // SAFETY: no arguments.
                unsafe { GetLastError() }
            );
            Self { handle, name }
        }

        /// Run `work` on a new thread bound to this desktop (messages to its windows and window
        /// enumeration are desktop-scoped).
        pub fn on_desktop<T: Send + 'static>(
            &self,
            work: impl FnOnce() -> T + Send + 'static,
        ) -> T {
            let handle = self.handle as usize;
            std::thread::spawn(move || {
                // SAFETY: the thread is new and owns no window or hook; the desktop outlives it.
                let bound = unsafe { SetThreadDesktop(handle as HDESK) };
                assert_ne!(
                    bound,
                    0,
                    "thread not bound to the private desktop: error {}",
                    unsafe { GetLastError() }
                );
                work()
            })
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        }
    }

    impl Drop for PrivateDesktop {
        fn drop(&mut self) {
            // SAFETY: created by this value; the processes on it have exited or been terminated.
            unsafe { CloseDesktop(self.handle) };
        }
    }

    /// An owned process handle (closed on drop).
    pub struct ProcessHandle {
        pub handle: HANDLE,
        pub pid: u32,
    }

    unsafe impl Send for ProcessHandle {}

    impl ProcessHandle {
        pub fn open_for_wait(pid: u32) -> Option<Self> {
            // SAFETY: plain values; a null return is checked.
            let handle = unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    0,
                    pid,
                )
            };
            (!handle.is_null()).then_some(Self { handle, pid })
        }

        /// The exit code once the process has exited within `timeout`, else `None`.
        pub fn wait_exit(&self, timeout: Duration) -> Option<u32> {
            let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
            // SAFETY: an owned process handle.
            if unsafe { WaitForSingleObject(self.handle, millis) } != WAIT_OBJECT_0 {
                return None;
            }
            self.exit_code().filter(|code| *code != STILL_ACTIVE)
        }

        pub fn is_running(&self) -> bool {
            // SAFETY: an owned process handle; zero timeout.
            unsafe { WaitForSingleObject(self.handle, 0) != WAIT_OBJECT_0 }
        }

        pub fn exit_code(&self) -> Option<u32> {
            let mut code = 0u32;
            // SAFETY: an owned process handle and a local out value.
            (unsafe { GetExitCodeProcess(self.handle, &mut code) } != 0).then_some(code)
        }

        /// The process exit time in 100 ns units since 1601 (0 while it runs).
        pub fn exit_time_100ns(&self) -> u64 {
            let zero = FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            };
            let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
            // SAFETY: an owned process handle and local out values.
            let ok = unsafe {
                GetProcessTimes(
                    self.handle,
                    &mut created,
                    &mut exited,
                    &mut kernel,
                    &mut user,
                )
            };
            if ok == 0 {
                return 0;
            }
            (u64::from(exited.dwHighDateTime) << 32) | u64::from(exited.dwLowDateTime)
        }

        /// Terminate (only processes this test started or that its app started), then wait briefly.
        pub fn terminate_if_running(&self) {
            if self.is_running() {
                // SAFETY: an owned process handle of a process this test started (or its watcher).
                unsafe { TerminateProcess(self.handle, 1) };
                let _ = self.wait_exit(Duration::from_secs(5));
            }
        }
    }

    impl Drop for ProcessHandle {
        fn drop(&mut self) {
            // SAFETY: owned handle.
            unsafe { CloseHandle(self.handle) };
        }
    }

    /// The child's environment: this process's, with the live-run overrides. `HANDSHAKE_CRASH_SOCK` is
    /// removed so the shipped late-arm path (not the override seam) arms the crash client.
    fn environment_block(overrides: &[(&str, OsString)]) -> Vec<u16> {
        let removed = ["HANDSHAKE_CRASH_SOCK", "RUST_LOG"];
        let mut vars: Vec<(OsString, OsString)> = std::env::vars_os()
            .filter(|(key, _)| {
                let upper = key.to_string_lossy().to_ascii_uppercase();
                !removed.contains(&upper.as_str())
                    && !overrides
                        .iter()
                        .any(|(name, _)| name.eq_ignore_ascii_case(&upper))
            })
            .collect();
        vars.extend(
            overrides
                .iter()
                .map(|(name, value)| (OsString::from(name), value.clone())),
        );
        vars.sort_by_key(|(key, _)| key.to_string_lossy().to_ascii_uppercase());
        let mut block = Vec::new();
        for (key, value) in vars {
            block.extend(key.encode_wide());
            block.push(u16::from(b'='));
            block.extend(value.encode_wide());
            block.push(0);
        }
        block.push(0);
        block
    }

    /// The real app run of one live scenario.
    pub struct LiveApp {
        pub desktop: PrivateDesktop,
        pub app: ProcessHandle,
        pub app_main_thread: HANDLE,
        pub run_dir: PathBuf,
        pub child_tmp: PathBuf,
        pub survivor_dir: PathBuf,
        pub log_path: PathBuf,
        pub started_unix_ms: u128,
        pub watcher: Option<ProcessHandle>,
        pub foreground: ForegroundSampler,
    }

    impl Drop for LiveApp {
        fn drop(&mut self) {
            self.foreground.stop();
            // Never leave a process of this run behind (a suspended UI thread included).
            self.app.terminate_if_running();
            if let Some(watcher) = &self.watcher {
                watcher.terminate_if_running();
            }
            // SAFETY: the thread handle returned by CreateProcessW, closed once here.
            unsafe { CloseHandle(self.app_main_thread) };
        }
    }

    /// Samples the Operator's foreground window while the run lives; counts samples whose window
    /// belongs to the app or its watcher (HBR-QUIET: must stay 0).
    pub struct ForegroundSampler {
        stop: Arc<AtomicBool>,
        pub samples: Arc<AtomicU64>,
        pub ours: Arc<AtomicU64>,
        watched: Arc<std::sync::Mutex<Vec<u32>>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl ForegroundSampler {
        fn start() -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let samples = Arc::new(AtomicU64::new(0));
            let ours = Arc::new(AtomicU64::new(0));
            let watched = Arc::new(std::sync::Mutex::new(Vec::<u32>::new()));
            let (s, n, o, w) = (stop.clone(), samples.clone(), ours.clone(), watched.clone());
            let thread = std::thread::spawn(move || {
                while !s.load(Ordering::Acquire) {
                    // SAFETY: no arguments; reads the input desktop's foreground window.
                    let hwnd = unsafe { GetForegroundWindow() };
                    if !hwnd.is_null() {
                        let mut pid = 0u32;
                        // SAFETY: a window handle value and a local out value.
                        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
                        if w.lock().unwrap().contains(&pid) {
                            o.fetch_add(1, Ordering::AcqRel);
                        }
                    }
                    n.fetch_add(1, Ordering::AcqRel);
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
            Self {
                stop,
                samples,
                ours,
                watched,
                thread: Some(thread),
            }
        }

        pub fn watch(&self, pid: u32) {
            self.watched.lock().unwrap().push(pid);
        }

        pub fn stop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// Launch the shipped binary on a private desktop with a short private temp dir (the ring, crash
    /// socket, minidump and Palmistry's ring-sibling records land there) and a per-run survivor dir.
    pub fn launch(app_exe: &Path, palmistry_exe: &Path, run_dir: &Path, kind: &str) -> LiveApp {
        static RUN: AtomicU32 = AtomicU32::new(0);
        let child_tmp = std::env::temp_dir().join(format!(
            "{kind}{}{}",
            std::process::id() % 100_000,
            RUN.fetch_add(1, Ordering::Relaxed)
        ));
        let socket_len = child_tmp.as_os_str().len() + 1 + CRASH_SOCKET_FILE_NAME_LEN;
        assert!(
            socket_len <= CRASH_SOCKET_PATH_MAX_BYTES,
            "BLOCKED(environment): the app's crash socket would be {socket_len} bytes under {} (AF_UNIX \
             allows {CRASH_SOCKET_PATH_MAX_BYTES}); run with a short TMP/TEMP",
            child_tmp.display()
        );
        std::fs::create_dir_all(&child_tmp).expect("create the child's temp dir");
        let survivor_dir = run_dir.join("emitted").join("survivors");
        let state_dir = run_dir.join("state");
        let logs_dir = run_dir.join("logs");
        for dir in [&survivor_dir, &state_dir, &logs_dir] {
            std::fs::create_dir_all(dir).expect("create live run dir");
        }
        let log_path = logs_dir.join("handshake-native.log");
        let log = std::fs::File::create(&log_path).expect("create the app log");
        let log_handle = log.into_raw_handle() as HANDLE;
        // SAFETY: a file handle owned here; made inheritable only for the child's stdout/stderr.
        unsafe { SetHandleInformation(log_handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };

        let desktop = PrivateDesktop::create(kind);
        let overrides: Vec<(&str, OsString)> = vec![
            ("TMP", child_tmp.clone().into_os_string()),
            ("TEMP", child_tmp.clone().into_os_string()),
            ("HANDSHAKE_NATIVE_TEST", "1".into()),
            // A backend beside the app keeps its store here, not in the user's data folder.
            ("HANDSHAKE_DATA_DIR", child_tmp.join("data").into_os_string()),
            (
                "HANDSHAKE_PALMISTRY_EXE",
                palmistry_exe.as_os_str().to_owned(),
            ),
            ("HANDSHAKE_HOST_SCOPE_ID", "mt096-capstone-live".into()),
            (
                "HANDSHAKE_PALMISTRY_SURVIVOR_DIR",
                survivor_dir.clone().into_os_string(),
            ),
            (
                "LOCALAPPDATA",
                state_dir.join("localappdata").into_os_string(),
            ),
            (
                "HANDSHAKE_NATIVE_PERSISTENCE_PATH",
                state_dir.join("persistence").into_os_string(),
            ),
            (
                "RUST_LOG",
                "info,wgpu_core=warn,wgpu_hal=warn,naga=warn".into(),
            ),
        ];
        let _ = std::fs::create_dir_all(state_dir.join("localappdata"));
        let mut environment = environment_block(&overrides);
        let application = wide(app_exe.as_os_str());
        let mut command_line = wide(OsStr::new(&format!("\"{}\"", app_exe.display())));
        let mut desktop_name = wide(OsStr::new(&desktop.name));
        let current_dir = wide(state_dir.as_os_str());
        // SAFETY: plain data, filled below.
        let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
        startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        startup.lpDesktop = desktop_name.as_mut_ptr();
        startup.dwFlags = STARTF_USESTDHANDLES;
        startup.hStdInput = std::ptr::null_mut();
        startup.hStdOutput = log_handle;
        startup.hStdError = log_handle;
        // SAFETY: plain data, written by CreateProcessW.
        let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        let started_unix_ms = now_unix_ms();
        // SAFETY: every buffer outlives the call; the environment block is UTF-16 and double-NUL ended.
        let created = unsafe {
            CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
                environment.as_mut_ptr() as *const c_void,
                current_dir.as_ptr(),
                &startup,
                &mut info,
            )
        };
        // SAFETY: the parent's copy of the log handle is no longer needed after the spawn.
        unsafe { CloseHandle(log_handle) };
        assert_ne!(
            created,
            0,
            "spawn {}: error {}",
            app_exe.display(),
            unsafe { GetLastError() }
        );
        let foreground = ForegroundSampler::start();
        foreground.watch(info.dwProcessId);
        LiveApp {
            desktop,
            app: ProcessHandle {
                handle: info.hProcess,
                pid: info.dwProcessId,
            },
            app_main_thread: info.hThread,
            run_dir: run_dir.to_path_buf(),
            child_tmp,
            survivor_dir,
            log_path,
            started_unix_ms,
            watcher: None,
            foreground,
        }
    }

    impl LiveApp {
        pub fn log_tail(&self) -> String {
            let text = std::fs::read_to_string(&self.log_path).unwrap_or_default();
            let lines: Vec<&str> = text.lines().collect();
            lines[lines.len().saturating_sub(40)..].join("\n")
        }

        pub fn fail(&self, what: &str) -> ! {
            panic!(
                "{what}\n--- handshake-native log tail ({}) ---\n{}",
                self.log_path.display(),
                self.log_tail()
            )
        }

        /// The single `handshake-diag-<session>.ring` the app created in its private temp dir.
        pub fn ring_path(&self) -> Option<PathBuf> {
            let entries = std::fs::read_dir(&self.child_tmp).ok()?;
            let rings: Vec<PathBuf> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| {
                            name.starts_with("handshake-diag-") && name.ends_with(".ring")
                        })
                })
                .collect();
            (rings.len() == 1).then(|| rings[0].clone())
        }

        /// The Palmistry watcher the app spawned (a `palmistry.exe` whose parent is the app).
        pub fn find_watcher_pid(&self) -> Option<u32> {
            // SAFETY: a process snapshot handle, closed below.
            let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
            if snapshot.is_null() || snapshot as isize == -1 {
                return None;
            }
            // SAFETY: plain data with its size set.
            let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut found = None;
            // SAFETY: the snapshot handle and the local entry.
            let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
            while more {
                let end = entry
                    .szExeFile
                    .iter()
                    .position(|c| *c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                if entry.th32ParentProcessID == self.app.pid
                    && name.eq_ignore_ascii_case("palmistry.exe")
                {
                    found = Some(entry.th32ProcessID);
                    break;
                }
                // SAFETY: as above.
                more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
            }
            // SAFETY: the snapshot handle opened above.
            unsafe { CloseHandle(snapshot) };
            found
        }

        /// The app's main window on the private desktop (visible, titled "Handshake" as main.rs builds it)
        /// and the thread that owns it (the UI thread that runs the frame loop and pumps its messages).
        /// winit also owns a visible "Winit Thread Event Target" window on that thread; it must not be
        /// the target of WM_CLOSE (DefWindowProc would destroy it and with it the loop's wake-ups).
        pub fn find_window(&self) -> Option<(usize, u32)> {
            let pid = self.app.pid;
            let desktop = self.desktop.handle as usize;
            self.desktop.on_desktop(move || {
                struct Search {
                    pid: u32,
                    found: Option<(usize, u32)>,
                }
                unsafe extern "system" fn visit(hwnd: HWND, lparam: LPARAM) -> i32 {
                    // SAFETY: lparam is the &mut Search passed below, alive for the enumeration.
                    let search = unsafe { &mut *(lparam as *mut Search) };
                    let mut owner = 0u32;
                    // SAFETY: a window handle from the enumeration and a local out value.
                    let thread = unsafe { GetWindowThreadProcessId(hwnd, &mut owner) };
                    let mut title = [0u16; 64];
                    // SAFETY: as above; the buffer and its length are this function's.
                    let length =
                        unsafe { GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32) };
                    let titled = usize::try_from(length)
                        .ok()
                        .is_some_and(|n| String::from_utf16_lossy(&title[..n]) == "Handshake");
                    // SAFETY: as above.
                    if owner == search.pid && titled && unsafe { IsWindowVisible(hwnd) } != 0 {
                        search.found = Some((hwnd as usize, thread));
                        return 0;
                    }
                    1
                }
                let mut search = Search { pid, found: None };
                // SAFETY: the desktop outlives the call; the callback only touches `search`.
                unsafe {
                    EnumDesktopWindows(
                        desktop as HDESK,
                        Some(visit),
                        &mut search as *mut Search as LPARAM,
                    )
                };
                search.found
            })
        }

        /// Wait until the app is up and watched: its ring exists, the watcher it launched is running,
        /// and its window is visible. Returns (ring, watcher pid, hwnd, UI thread id).
        pub fn wait_until_watched(&mut self, limit: Duration) -> (PathBuf, u32, usize, u32) {
            let deadline = Instant::now() + limit;
            loop {
                if !self.app.is_running() {
                    self.fail(&format!(
                        "the real app exited during startup with code {:?}",
                        self.app.exit_code()
                    ));
                }
                let ring = self.ring_path();
                let watcher = self.find_watcher_pid();
                let window = self.find_window();
                if let (Some(ring), Some(watcher_pid), Some((hwnd, thread))) =
                    (ring, watcher, window)
                {
                    if self.watcher.is_none() {
                        self.watcher = ProcessHandle::open_for_wait(watcher_pid);
                        self.foreground.watch(watcher_pid);
                    }
                    if self.watcher.is_some() {
                        return (ring, watcher_pid, hwnd, thread);
                    }
                }
                if Instant::now() >= deadline {
                    self.fail("the real app did not come up watched (ring + Palmistry child + visible window) in time");
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }

        pub fn post_close(&self, hwnd: usize) -> bool {
            self.desktop.on_desktop(move || {
                // SAFETY: a window of the app on this thread's desktop; WM_CLOSE asks it to close.
                unsafe { PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0) != 0 }
            })
        }

        /// Copy what the run emitted into the private temp dir (ring, ring-sibling records, minidump)
        /// into the run's external `emitted/tmp` dir. Returns every file found there, copied or not.
        pub fn collect_emitted_tmp(&self) -> Vec<String> {
            let dest = self.run_dir.join("emitted").join("tmp");
            std::fs::create_dir_all(&dest).expect("create emitted/tmp");
            let mut listed = Vec::new();
            for entry in std::fs::read_dir(&self.child_tmp)
                .expect("read child tmp")
                .flatten()
            {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                let is_file = std::fs::symlink_metadata(&path)
                    .map(|meta| meta.file_type().is_file())
                    .unwrap_or(false);
                // The crash socket is an AF_UNIX reparse point, not data; it is listed, not copied.
                if is_file && !name.ends_with(".sock") {
                    std::fs::copy(&path, dest.join(&name)).expect("copy an emitted file");
                    listed.push(format!("copied:{name}"));
                } else {
                    listed.push(format!("not_copied:{name}"));
                }
            }
            listed.sort();
            listed
        }
    }

    /// The ring's launch nonce, read from the header like any zero-cooperation observer (bytes 48..64;
    /// layout validation only, it authenticates nothing).
    pub fn ring_nonce(ring: &Path) -> Option<[u8; 16]> {
        let bytes = std::fs::read(ring).ok()?;
        bytes.get(48..64)?.try_into().ok()
    }

    pub fn open_ring(ring: &Path) -> Option<DiagRingReaderV2> {
        DiagRingReaderV2::open(ring, ring_nonce(ring)?).ok()
    }

    pub fn heartbeat(reader: &DiagRingReaderV2) -> Option<Heartbeat> {
        reader.read_heartbeat()
    }

    /// How many PalmistryHandshake markers of `phase` the app published into its ring.
    pub fn handshake_markers(reader: &DiagRingReaderV2, phase: DiagPhase) -> usize {
        reader
            .read_last_n(reader.capacity())
            .iter()
            .filter(|record| {
                record.event.event_code == DiagEventCode::PalmistryHandshake.as_u16()
                    && record.event.phase_marker == phase.as_u8()
            })
            .count()
    }

    /// Suspend the thread `thread_id` (the app's UI thread). Returns the open thread handle for resume.
    pub fn suspend_thread(thread_id: u32) -> usize {
        // SAFETY: plain values; null is checked.
        let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, thread_id) };
        assert!(
            !thread.is_null(),
            "open the app's UI thread: error {}",
            unsafe { GetLastError() }
        );
        // SAFETY: an owned thread handle with suspend/resume access.
        let previous = unsafe { SuspendThread(thread) };
        assert_ne!(
            previous,
            u32::MAX,
            "suspend the app's UI thread: error {}",
            unsafe { GetLastError() }
        );
        thread as usize
    }

    pub fn resume_thread(thread: usize) {
        // SAFETY: the handle returned by `suspend_thread`, closed here once.
        unsafe {
            ResumeThread(thread as HANDLE);
            CloseHandle(thread as HANDLE);
        }
    }

    /// Start a thread in the app at the unmapped address 0x10: its first instruction raises a real
    /// unhandled access violation inside the app. Returns the new thread's id.
    pub fn crash_with_remote_thread(app: &ProcessHandle) -> u32 {
        // The address is never called in this process; it only names where the new thread in the app
        // starts. 0x10 lies in the always-unmapped first page of every Windows process.
        let address: *const c_void = std::ptr::without_provenance(0x10);
        // SAFETY: a pointer-sized value reinterpreted as a function pointer type for the OS call only.
        let start = unsafe {
            std::mem::transmute::<*const c_void, unsafe extern "system" fn(*mut c_void) -> u32>(
                address,
            )
        };
        let mut thread_id = 0u32;
        // SAFETY: the app's process handle (full access from CreateProcessW); no attributes/parameter.
        let thread = unsafe {
            CreateRemoteThread(
                app.handle,
                std::ptr::null(),
                0,
                Some(start),
                std::ptr::null(),
                0,
                &mut thread_id,
            )
        };
        assert!(
            !thread.is_null(),
            "inject the crash thread: error {}",
            unsafe { GetLastError() }
        );
        // SAFETY: the returned thread handle, not needed further.
        unsafe { CloseHandle(thread) };
        thread_id
    }
}

// ── B1 live tests: freeze + crash of the REAL binary under the REAL signed watcher ─────────────────────

#[cfg(windows)]
mod live_real_binary {
    use super::*;

    /// The shipped watcher binary for the live real-binary runs. `HANDSHAKE_PALMISTRY_EXE` is required (the
    /// same override `main.rs` reads through `resolve_palmistry_exe`), so a stale artifact is never picked up.
    fn required_palmistry_binary() -> PathBuf {
        let exe = find_palmistry_binary().unwrap_or_else(|| {
            panic!(
                "MT-096 LIVE: set {} to the freshly built palmistry binary (this test is #[ignore]d; reaching \
                 here means it was invoked, so a missing binary is a hard failure)",
                diagnostics::ENV_PALMISTRY_EXE
            )
        });
        std::fs::canonicalize(&exe).unwrap_or(exe)
    }

    /// The external dir of the native live runs: `<artifact root>/wp-kernel-012-mt-096/live-native`.
    fn live_native_dir() -> PathBuf {
        external_artifact_dir(MT096_ARTIFACT_SUBDIR).join("live-native")
    }

    fn new_live_run_dir(kind: &str) -> (String, PathBuf) {
        let tag = format!(
            "{kind}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        );
        let dir = live_native_dir().join("runs").join(&tag);
        std::fs::create_dir_all(&dir).expect("create the live run dir");
        (tag, dir)
    }

    /// The fixed identity every native live verdict carries, so the manifest can refuse a verdict produced by
    /// other sources or other binaries (validation_v2_20261216 non-blocking: bind verdict inputs).
    fn live_identity(app_exe: &Path, palmistry_exe: &Path) -> serde_json::Value {
        serde_json::json!({
            "source_sha": source_provenance::source_sha(),
            "handshake_native_exe": path_display(app_exe),
            "handshake_native_sha256": source_provenance::sha256_file(app_exe),
            "palmistry_exe": path_display(palmistry_exe),
            "palmistry_sha256": source_provenance::sha256_file(palmistry_exe),
        })
    }

    /// Every regular file under `dir`, with its sha256 and size (the verdict's emitted-artifact inventory).
    fn inventory(dir: &Path) -> Vec<serde_json::Value> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        walk(&path, out);
                    } else if path.is_file() {
                        out.push(path);
                    }
                }
            }
        }
        let mut files = Vec::new();
        walk(dir, &mut files);
        files.sort();
        files
            .iter()
            .map(|path| {
                serde_json::json!({
                    "path": path_display(path),
                    "sha256": source_provenance::sha256_file(path),
                    "bytes": std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
                })
            })
            .collect()
    }

    fn write_live_verdict(name: &str, verdict: &serde_json::Value, run_dir: &Path) -> PathBuf {
        let text = format!(
            "{}\n",
            serde_json::to_string_pretty(verdict).expect("serialize verdict")
        );
        std::fs::write(run_dir.join(name), &text).expect("write the run verdict");
        let latest = live_native_dir().join(name);
        std::fs::write(&latest, &text).expect("write the latest verdict");
        latest
    }

    /// The ring session id from `handshake-diag-<session>.ring`.
    fn ring_session(ring: &Path) -> String {
        ring.file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix("handshake-diag-"))
            .and_then(|n| n.strip_suffix(".ring"))
            .expect("ring file name carries the session")
            .to_owned()
    }

    /// Read a heartbeat that keeps advancing over `window` (the app's frame loop is alive).
    fn advancing_heartbeat(
        run: &live_native::LiveApp,
        reader: &handshake_diag_ring::ring::DiagRingReaderV2,
        window: Duration,
    ) -> (u64, u64) {
        let first = live_native::heartbeat(reader)
            .unwrap_or_else(|| run.fail("the app published no heartbeat"))
            .counter;
        std::thread::sleep(window);
        let second = live_native::heartbeat(reader)
            .unwrap_or_else(|| run.fail("the app heartbeat disappeared"))
            .counter;
        if second <= first {
            run.fail(&format!(
                "the app heartbeat did not advance over {window:?} ({first} -> {second})"
            ));
        }
        (first, second)
    }

    /// Common start: launch, wait until watched, prove the signed launch through the app's own ring (one
    /// PalmistryHandshake Start marker, no Degraded) and an advancing heartbeat.
    struct WatchedRun {
        run: live_native::LiveApp,
        ring: PathBuf,
        session: String,
        watcher_pid: u32,
        hwnd: usize,
        ui_thread: u32,
        reader: handshake_diag_ring::ring::DiagRingReaderV2,
        start_markers: usize,
    }

    fn start_watched_run(
        kind: &str,
        app_exe: &Path,
        palmistry_exe: &Path,
        run_dir: &Path,
    ) -> WatchedRun {
        let mut run = live_native::launch(app_exe, palmistry_exe, run_dir, kind);
        let (ring, watcher_pid, hwnd, ui_thread) = run.wait_until_watched(Duration::from_secs(90));
        let reader = live_native::open_ring(&ring).unwrap_or_else(|| {
            run.fail("a zero-cooperation reader could not map the app's V2 ring")
        });
        // The launcher records Start only on verified signed readiness (palmistry_launch, MT-094 r03).
        let deadline = Instant::now() + Duration::from_secs(20);
        let start_markers = loop {
            let started =
                live_native::handshake_markers(&reader, handshake_diag_ring::DiagPhase::Start);
            let degraded =
                live_native::handshake_markers(&reader, handshake_diag_ring::DiagPhase::Degraded);
            if degraded > 0 {
                run.fail("the app recorded a PalmistryHandshake Degraded marker: the signed launch failed");
            }
            if started > 0 {
                break started;
            }
            if Instant::now() >= deadline {
                run.fail("no PalmistryHandshake Start marker: the signed watcher launch was not verified");
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        // The app is up when its frame loop publishes an advancing heartbeat.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let counter = live_native::heartbeat(&reader)
                .map(|hb| hb.counter)
                .unwrap_or(0);
            if counter > 2 {
                break;
            }
            if Instant::now() >= deadline {
                run.fail("the app's frame loop published no heartbeat within 60 s");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let session = ring_session(&ring);
        WatchedRun {
            run,
            ring,
            session,
            watcher_pid,
            hwnd,
            ui_thread,
            reader,
            start_markers,
        }
    }

    /// The crash client is armed by the shipped late-arm step (main.rs); its log line is the only external
    /// sign before a crash, so wait for it (bounded) to avoid crashing before the client connects.
    fn wait_crash_client_armed(run: &live_native::LiveApp) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let log = std::fs::read_to_string(&run.log_path).unwrap_or_default();
            if log.contains("crash client connected to Palmistry's derived crash socket") {
                return;
            }
            if log.contains("crash client could not connect")
                || log.contains("cannot use Palmistry's derived crash socket")
            {
                run.fail("the shipped crash client did not arm");
            }
            if Instant::now() >= deadline {
                run.fail("the shipped crash client did not report armed in time");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The session's freeze survivor record, if the watcher has written one.
    fn latest_freeze(dir: &Path) -> Option<(palmistry::survivor_store::SurvivorRecord, PathBuf)> {
        survivor_records(dir).into_iter().find(|(record, _)| {
            record.kind == palmistry::survivor_store::SurvivorRecordKind::Freeze
        })
    }

    fn survivor_records(dir: &Path) -> Vec<(palmistry::survivor_store::SurvivorRecord, PathBuf)> {
        palmistry::survivor_store::SurvivorStore::open(dir)
            .map(|store| {
                store
                    .records()
                    .iter()
                    .map(|stored| (stored.record.clone(), stored.path.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// AC-016-1 on the real binaries: the shipped app, watched by the signed watcher it launched, is frozen
    /// (its UI thread suspended); the watcher detects it through the stale heartbeat AND the hung-window
    /// probe, keeps running, and persists the freeze survivor record carrying the counter the app last wrote.
    /// After the thread resumes, a normal window close is a clean shutdown with NO crash record.
    #[test]
    #[ignore = "LIVE real-binary gate (AC-016-1, B1): starts the shipped handshake-native on a private desktop \
                (it launches the signed palmistry.exe), suspends its UI thread for up to ~35 s and closes it. \
                Needs HANDSHAKE_PALMISTRY_EXE, a Vulkan-capable host and a short TMP. Bounded; run with \
                --ignored --test-threads=1."]
    fn live_real_binary_freeze_detected_by_signed_palmistry() {
        let _drive = app_drive_lock();
        assert_no_local_artifact_dir();
        let app_exe = PathBuf::from(env!("CARGO_BIN_EXE_handshake-native"));
        let palmistry_exe = required_palmistry_binary();
        let (tag, run_dir) = new_live_run_dir("freeze");
        let mut watched = start_watched_run("f", &app_exe, &palmistry_exe, &run_dir);
        let app_pid = watched.run.app.pid;

        // A freeze the watcher recorded while the app was starting (before its first frame the UI thread is
        // busy in renderer and app construction; observed > 5 s on this host) is kept as an observation.
        // The store keeps one freeze record per session (latest capture wins), so the induced freeze below
        // is told apart by its capture time.
        let startup_freeze = latest_freeze(&watched.run.survivor_dir);
        if let Some((record, path)) = &startup_freeze {
            let observations = run_dir.join("observations");
            std::fs::create_dir_all(&observations).expect("create observations dir");
            std::fs::copy(path, observations.join("startup-freeze-record.json"))
                .expect("keep the startup freeze record");
            println!(
                "MT-096 observation: freeze recorded during app startup (stale_ms {}, heartbeat {})",
                record.stale_ms, record.last_heartbeat_counter
            );
        }
        let before_healthy = startup_freeze.as_ref().map(|(r, _)| r.captured_at_unix_ms);

        // Healthy window: the app pumps, the heartbeat advances, and no freeze is recorded (no false positive
        // past the 5 s threshold).
        let (healthy_from, healthy_to) =
            advancing_heartbeat(&watched.run, &watched.reader, Duration::from_millis(6500));
        if latest_freeze(&watched.run.survivor_dir).map(|(r, _)| r.captured_at_unix_ms)
            != before_healthy
        {
            watched
                .run
                .fail("a freeze was recorded while the app was healthy (false positive)");
        }

        // FREEZE: suspend the UI thread. Its frame loop, heartbeat writes and message pump stop together.
        let suspended_unix_ms = live_native::now_unix_ms();
        let suspended = live_native::suspend_thread(watched.ui_thread);
        let frozen_at = Instant::now();
        std::thread::sleep(Duration::from_millis(1500));
        let frozen_counter = live_native::heartbeat(&watched.reader).map(|hb| hb.counter);
        std::thread::sleep(Duration::from_millis(1500));
        let still_frozen = live_native::heartbeat(&watched.reader).map(|hb| hb.counter);
        if frozen_counter.is_none() || frozen_counter != still_frozen {
            live_native::resume_thread(suspended);
            watched.run.fail(&format!(
                "the heartbeat kept moving with the UI thread suspended ({frozen_counter:?} -> {still_frozen:?})"
            ));
        }
        let frozen_counter = frozen_counter.unwrap();

        let deadline = frozen_at + Duration::from_secs(35);
        let (record, record_path) = loop {
            let found = latest_freeze(&watched.run.survivor_dir)
                .filter(|(record, _)| record.captured_at_unix_ms > suspended_unix_ms);
            if let Some(found) = found {
                break found;
            }
            if Instant::now() >= deadline {
                live_native::resume_thread(suspended);
                watched
                    .run
                    .fail("AC-016-1: the signed watcher recorded no freeze for the suspended app");
            }
            std::thread::sleep(Duration::from_millis(250));
        };
        let detected_after_ms = frozen_at.elapsed().as_millis();
        // Captured + survived: the watcher is running and the frozen app is alive (frozen, not dead).
        let watcher_running_while_frozen =
            watched.run.watcher.as_ref().is_some_and(|w| w.is_running());
        let app_running_while_frozen = watched.run.app.is_running();
        live_native::resume_thread(suspended);

        assert_eq!(
            record.session_id, watched.session,
            "the freeze record names the app's ring session"
        );
        assert_eq!(
            record.process_id, app_pid,
            "the freeze record names the frozen app"
        );
        assert_eq!(
            record.probe_result,
            palmistry::survivor_store::SurvivorProbeResult::NotResponding,
            "AC-016-1: the hung-window probe corroborated the freeze against the app's real window"
        );
        assert!(
            record.stale_ms >= 5_000,
            "confirmed past the 5 s threshold (stale_ms={})",
            record.stale_ms
        );
        assert_eq!(
            record.last_heartbeat_counter, frozen_counter,
            "the watcher recorded the counter the frozen app last wrote into its ring"
        );
        assert!(
            watcher_running_while_frozen,
            "AC-016-1: Palmistry stays running while the app is frozen"
        );
        assert!(
            app_running_while_frozen,
            "the frozen app is alive, not dead"
        );

        // Recovery: the resumed app advances its heartbeat again.
        let (recovered_from, recovered_to) =
            advancing_heartbeat(&watched.run, &watched.reader, Duration::from_millis(1500));

        // Clean shutdown through the normal window close: the app's on_exit sends Shutdown to the watcher.
        assert!(
            watched.run.post_close(watched.hwnd),
            "post WM_CLOSE to the app window"
        );
        let app_code = watched.run.app.wait_exit(Duration::from_secs(45));
        if app_code != Some(0) {
            watched.run.fail(&format!(
                "the app must exit 0 after a window close, got {app_code:?}"
            ));
        }
        let watcher_code = watched
            .run
            .watcher
            .as_ref()
            .and_then(|w| w.wait_exit(Duration::from_secs(20)));
        assert_eq!(
            watcher_code,
            Some(0),
            "the watcher exits 0 after the app's Shutdown"
        );

        let crash_json = watched
            .run
            .child_tmp
            .join(format!("palmistry-crash-{}.json", watched.session));
        assert!(
            !crash_json.exists(),
            "AC-016-2 gate: a clean shutdown writes no crash record"
        );
        assert!(
            !survivor_records(&watched.run.survivor_dir)
                .iter()
                .any(|(record, _)| record.kind
                    == palmistry::survivor_store::SurvivorRecordKind::Crash),
            "a clean shutdown writes no crash survivor record"
        );
        let lifecycle_path = watched
            .run
            .child_tmp
            .join(format!("palmistry-survivor-{}.json", watched.session));
        let lifecycle: serde_json::Value = serde_json::from_slice(
            &std::fs::read(&lifecycle_path).expect("the watcher wrote its lifecycle record"),
        )
        .expect("lifecycle record parses");
        assert_eq!(
            lifecycle["exit_reason"]["reason"], "CleanShutdown",
            "lifecycle: {lifecycle}"
        );
        assert_eq!(
            lifecycle["shutdown_received"], true,
            "lifecycle: {lifecycle}"
        );
        assert_eq!(
            lifecycle["abnormal_parent_exit"], false,
            "lifecycle: {lifecycle}"
        );
        assert_eq!(
            lifecycle["parent_pid"].as_u64(),
            Some(u64::from(app_pid)),
            "lifecycle: {lifecycle}"
        );

        watched.run.foreground.stop();
        let fg_samples = watched
            .run
            .foreground
            .samples
            .load(std::sync::atomic::Ordering::Acquire);
        let fg_ours = watched
            .run
            .foreground
            .ours
            .load(std::sync::atomic::Ordering::Acquire);
        assert!(fg_samples > 0, "the Operator foreground sampler ran");
        assert_eq!(
            fg_ours, 0,
            "HBR-QUIET: no window of the app or watcher was ever the Operator's foreground"
        );

        let tmp_listing = watched.run.collect_emitted_tmp();
        let verdict = serde_json::json!({
            "schema_version": "hsk.mt096.native_live_verdict@1",
            "scenario": "AC-016-1",
            "gate": "native_freeze_live",
            "pass": true,
            "run_tag": tag,
            "identity": live_identity(&app_exe, &palmistry_exe),
            "app_pid": app_pid,
            "app_started_unix_ms": watched.run.started_unix_ms as u64,
            "watcher_pid": watched.watcher_pid,
            "session_id": watched.session,
            "ring": path_display(&watched.ring),
            "private_desktop": watched.run.desktop.name,
            "ui_thread_id": watched.ui_thread,
            "palmistry_handshake_start_markers": watched.start_markers,
            "healthy_heartbeat": [healthy_from, healthy_to],
            "frozen_heartbeat_counter": frozen_counter,
            "startup_freeze_observed": startup_freeze.as_ref().map(|(r, _)| serde_json::json!({
                "stale_ms": r.stale_ms,
                "last_heartbeat_counter": r.last_heartbeat_counter,
                "captured_at_unix_ms": r.captured_at_unix_ms as u64,
                "copy": path_display(&run_dir.join("observations").join("startup-freeze-record.json")),
            })),
            "suspended_at_unix_ms": suspended_unix_ms as u64,
            "freeze_detected_after_ms": detected_after_ms,
            "survivor_record": path_display(&record_path),
            "stale_ms": record.stale_ms,
            "probe_result": "NotResponding",
            "watcher_running_while_frozen": watcher_running_while_frozen,
            "app_running_while_frozen": app_running_while_frozen,
            "recovered_heartbeat": [recovered_from, recovered_to],
            "app_exit_code": 0,
            "watcher_exit_code": 0,
            "lifecycle_exit_reason": "CleanShutdown",
            "crash_record_written": false,
            "operator_foreground_samples": fg_samples,
            "operator_foreground_hits": fg_ours,
            "child_temp_dir": watched.run.child_tmp.display().to_string(),
            "child_temp_listing": tmp_listing,
            "emitted": inventory(&run_dir.join("emitted")),
            "app_log": path_display(&watched.run.log_path),
            "generated_at": handshake_diag_ring::run_at_now(),
        });
        drop(watched);
        let latest = write_live_verdict("native_freeze_live_verdict.json", &verdict, &run_dir);
        println!("AC-016-1 native live verdict: {}", path_display(&latest));
        assert_no_local_artifact_dir();
    }

    /// AC-016-2 on the real binaries: a real unhandled access violation inside the shipped app, watched by the
    /// signed watcher it launched. The shipped crash client asks the watcher for an out-of-process minidump;
    /// the watcher outlives the app, writes the rich crash record and the crash survivor record, and exits 0.
    /// The dump's reader validation runs in palmistry (`native_crash_minidump_reader_validation`, the crate
    /// that carries the `minidump` reader), keyed by the dump sha256 recorded here.
    #[test]
    #[ignore = "LIVE real-binary gate (AC-016-2, B1): starts the shipped handshake-native on a private desktop \
                (it launches the signed palmistry.exe) and crashes it with a real access violation. Needs \
                HANDSHAKE_PALMISTRY_EXE, a Vulkan-capable host and a short TMP. Bounded; run with --ignored \
                --test-threads=1."]
    fn live_real_binary_crash_captured_by_signed_palmistry() {
        let _drive = app_drive_lock();
        assert_no_local_artifact_dir();
        let app_exe = PathBuf::from(env!("CARGO_BIN_EXE_handshake-native"));
        let palmistry_exe = required_palmistry_binary();
        let (tag, run_dir) = new_live_run_dir("crash");
        let mut watched = start_watched_run("c", &app_exe, &palmistry_exe, &run_dir);
        let app_pid = watched.run.app.pid;
        wait_crash_client_armed(&watched.run);
        // Run past the crash server's 2 s stale timeout so the keep-alive is what keeps the client connected.
        let _ = advancing_heartbeat(&watched.run, &watched.reader, Duration::from_millis(3000));
        let last_counter = live_native::heartbeat(&watched.reader)
            .map(|hb| hb.counter)
            .unwrap_or(0);

        let faulting_thread = live_native::crash_with_remote_thread(&watched.run.app);
        let app_code = watched.run.app.wait_exit(Duration::from_secs(45));
        let Some(app_code) = app_code else {
            watched
                .run
                .fail("the app did not die after the injected access violation");
        };
        assert_eq!(
            app_code,
            live_native::STATUS_ACCESS_VIOLATION,
            "the app died of the real access violation (exit {app_code:#x})"
        );
        let watcher = watched.run.watcher.as_ref().expect("watcher handle");
        let watcher_code = watcher.wait_exit(Duration::from_secs(45));
        assert_eq!(
            watcher_code,
            Some(0),
            "AC-016-2: the watcher finishes its post-death work and exits 0"
        );
        let app_exit = watched.run.app.exit_time_100ns();
        let watcher_exit = watcher.exit_time_100ns();
        assert!(
            app_exit > 0 && watcher_exit > app_exit,
            "AC-016-2: Palmistry survived the app's death (watcher exit {watcher_exit} after app exit {app_exit})"
        );

        let crash_path = watched
            .run
            .child_tmp
            .join(format!("palmistry-crash-{}.json", watched.session));
        let crash: serde_json::Value = serde_json::from_slice(
            &std::fs::read(&crash_path)
                .unwrap_or_else(|e| watched.run.fail(&format!("no crash record: {e}"))),
        )
        .expect("crash record parses");
        assert_eq!(
            crash["detection"]["detection"], "CrashContextMinidump",
            "rich record: {crash}"
        );
        assert_eq!(
            crash["process_id"].as_u64(),
            Some(u64::from(app_pid)),
            "crash record: {crash}"
        );
        assert_eq!(
            crash["faulting_thread_id"].as_u64(),
            Some(u64::from(faulting_thread)),
            "the crash record names the thread that faulted: {crash}"
        );
        let dump_path = PathBuf::from(crash["minidump_path"].as_str().unwrap_or(""));
        let dump_bytes = std::fs::metadata(&dump_path).map(|m| m.len()).unwrap_or(0);
        assert!(
            dump_bytes > 1024,
            "AC-016-2: an out-of-process minidump was written ({dump_bytes} bytes)"
        );
        let dump_sha256 = source_provenance::sha256_file(&dump_path);

        let crash_survivor = survivor_records(&watched.run.survivor_dir)
            .into_iter()
            .find(|(record, _)| record.kind == palmistry::survivor_store::SurvivorRecordKind::Crash)
            .unwrap_or_else(|| watched.run.fail("AC-016-2: no crash survivor record"));
        assert_eq!(crash_survivor.0.process_id, app_pid);
        assert_eq!(crash_survivor.0.session_id, watched.session);
        assert_eq!(
            crash_survivor.0.minidump_path.as_deref(),
            Some(dump_path.as_path())
        );
        assert_eq!(
            crash_survivor.0.faulting_thread_id,
            Some(u64::from(faulting_thread))
        );
        let lifecycle_path = watched
            .run
            .child_tmp
            .join(format!("palmistry-survivor-{}.json", watched.session));
        let lifecycle: serde_json::Value = serde_json::from_slice(
            &std::fs::read(&lifecycle_path).expect("the watcher wrote its lifecycle record"),
        )
        .expect("lifecycle record parses");
        assert_eq!(
            lifecycle["abnormal_parent_exit"], true,
            "lifecycle: {lifecycle}"
        );
        assert_eq!(
            lifecycle["parent_exit_code"].as_u64(),
            Some(u64::from(app_code)),
            "lifecycle: {lifecycle}"
        );

        watched.run.foreground.stop();
        let fg_samples = watched
            .run
            .foreground
            .samples
            .load(std::sync::atomic::Ordering::Acquire);
        let fg_ours = watched
            .run
            .foreground
            .ours
            .load(std::sync::atomic::Ordering::Acquire);
        assert!(fg_samples > 0, "the Operator foreground sampler ran");
        assert_eq!(
            fg_ours, 0,
            "HBR-QUIET: no window of the app or watcher was ever the Operator's foreground"
        );

        let tmp_listing = watched.run.collect_emitted_tmp();
        let dump_name = dump_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned();
        let verdict = serde_json::json!({
            "schema_version": "hsk.mt096.native_live_verdict@1",
            "scenario": "AC-016-2",
            "gate": "native_crash_live",
            "pass": true,
            "run_tag": tag,
            "identity": live_identity(&app_exe, &palmistry_exe),
            "app_pid": app_pid,
            "app_started_unix_ms": watched.run.started_unix_ms as u64,
            "watcher_pid": watched.watcher_pid,
            "session_id": watched.session,
            "ring": path_display(&watched.ring),
            "private_desktop": watched.run.desktop.name,
            "palmistry_handshake_start_markers": watched.start_markers,
            "last_heartbeat_counter_before_crash": last_counter,
            "faulting_thread_id": faulting_thread,
            "app_exit_code": app_code,
            "watcher_exit_code": 0,
            "app_exit_time_100ns": app_exit,
            "watcher_exit_time_100ns": watcher_exit,
            "crash_record": path_display(&crash_path),
            "detection": "CrashContextMinidump",
            "minidump": path_display(&dump_path),
            "minidump_copy": path_display(&run_dir.join("emitted").join("tmp").join(&dump_name)),
            "minidump_bytes": dump_bytes,
            "minidump_sha256": dump_sha256,
            "crash_survivor_record": path_display(&crash_survivor.1),
            "operator_foreground_samples": fg_samples,
            "operator_foreground_hits": fg_ours,
            "child_temp_dir": watched.run.child_tmp.display().to_string(),
            "child_temp_listing": tmp_listing,
            "emitted": inventory(&run_dir.join("emitted")),
            "app_log": path_display(&watched.run.log_path),
            "generated_at": handshake_diag_ring::run_at_now(),
        });
        drop(watched);
        let latest = write_live_verdict("native_crash_live_verdict.json", &verdict, &run_dir);
        println!("AC-016-2 native live verdict: {}", path_display(&latest));
        assert_no_local_artifact_dir();
    }
}

// ── helpers ────────────────────────────────────────────────────────────────────────────────────────────

fn path_display(p: &Path) -> String {
    std::fs::canonicalize(p)
        .unwrap_or_else(|_| p.to_path_buf())
        .display()
        .to_string()
}

/// Strip `//` line comments so a source-review scan checks CODE, not the doc comments that legitimately
/// NAME the banned seam tokens. Conservative: cuts from the first `//` not inside a string literal.
fn strip_line_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    for line in src.lines() {
        let mut in_str = false;
        let mut prev = '\0';
        let chars: Vec<char> = line.chars().collect();
        let mut cut = chars.len();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if c == '"' && prev != '\\' {
                in_str = !in_str;
            }
            if !in_str && c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
                cut = i;
                break;
            }
            prev = c;
            i += 1;
        }
        out.extend(chars[..cut].iter());
        out.push('\n');
    }
    out
}
