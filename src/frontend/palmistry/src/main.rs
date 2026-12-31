//! `palmistry` — the Tier 3 EXTERNAL out-of-process watcher binary (WP-KERNEL-012 MT-089).
//!
//! Master Spec v02.196 §6.13.2 ("a separate palmistry executable, distinct from the Handshake
//! process") + §6.13.3 ("Lifecycle inversion (HARD)"). Palmistry follows the Google-Crashpad model: a
//! SIBLING process, NOT a thread, NOT an in-process subsystem. It is:
//!
//! - launched WITH Handshake (the spawn is MT-094's job),
//! - controlled over a local socket ([`control`]),
//! - and lifecycle-INVERTED ([`lifecycle`]): it closes ONLY on an explicit `Shutdown`, and it SURVIVES
//!   the parent's death so it can record + persist the evidence precisely when Handshake freezes or
//!   crashes.
//!
//! This MT builds the executable + its argument/env intake + its control socket + the inverted
//! lifecycle. The ring READER (MT-090), freeze detection (MT-091), crash/minidump (MT-092), survivor
//! store + FR forward (MT-093), and the Handshake-side launch (MT-094) build on this.
//!
//! # Run shape
//!
//! ```text
//! palmistry --parent-pid <PID> --session-id <ID> --ring-path <PATH> --control-socket <NAME>
//! # or via env: HANDSHAKE_PARENT_PID / HANDSHAKE_SESSION_ID / HANDSHAKE_RING_PATH / HANDSHAKE_CONTROL_SOCK
//! ```
//!
//! Exit codes: `0` = clean lifecycle end (Shutdown, or post-death finalize after recording an abnormal
//! parent exit). `2` = a configuration / startup error (refused a partial start, or could not bind the
//! control socket). The startup error is printed to stderr.

#[cfg(windows)]
mod p8b_shutdown_receipt;

// The watcher's reusable modules live in the `palmistry` LIBRARY crate (src/lib.rs) so the integration
// tests under `tests/` can drive the REAL production types. The binary is a thin entrypoint over them.
use palmistry::{
    child_registry, child_stall, cli, control, crash_capture, fr_forward, freeze_detect,
    hung_window_probe, lifecycle, ring_reader, survivor_store,
};

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cli::{PalmistryConfig, RingFormat};
use control::{ControlOutcome, ControlServer};
use crash_capture::{
    minidump_path_for, persist_crash_record, CrashRecord, CrashServerHandler,
    CRASH_SERVER_STALE_TIMEOUT,
};
use fr_forward::FrForwarder;
use freeze_detect::{FreezeDetector, FreezeState};
use hung_window_probe::HungWindowProbe;
use lifecycle::{
    build_survivor_record, run_lifecycle, spawn_parent_watch, LifecycleConfig, LifecycleState,
    ParentWatch,
};
use palmistry_control_protocol::SurvivorMinidumpStatus;
use ring_reader::{PalmistryRingReader, PalmistryRingReaderV2};
use survivor_store::{SurvivorChild, SurvivorChildKind, SurvivorStore};

/// Startup-error exit code (refused partial start / could not bind control socket).
const EXIT_CONFIG_ERROR: i32 = 2;

/// Bounded backoff slept after a control-socket accept/read error before retrying. A persistent accept
/// fault (corrupted/closed listener, repeating OS accept error) MUST NOT busy-spin the control thread —
/// that would pin a CPU core and flood the log at unbounded rate while Handshake is up, the opposite of
/// a quiet background watcher (HBR-QUIET). The sleep both throttles the retry and re-checks the run flag
/// so a clean shutdown still breaks promptly.
const CONTROL_ERROR_BACKOFF: Duration = Duration::from_millis(50);

/// Consecutive-accept-error ceiling. After this many back-to-back errors the control thread stops
/// retrying (the listener is presumed unrecoverable) rather than spinning forever; the parent-watch loop
/// and the lifecycle continue, so the watcher still records a parent death and can be reaped. A single
/// successful `serve_connection` resets the counter.
const CONTROL_ERROR_CEILING: u32 = 64;

fn main() {
    // MT-092 hardening (the cross-process proof seams): handle the headless `--crash-server-probe` /
    // `--crash-client-probe` flags BEFORE the normal watcher config parse (which rejects unknown args).
    // These run the REAL production `CrashServerHandler` (server) and the REAL crash-handler client
    // install (client) in SEPARATE processes, so an end-to-end test crosses a REAL process boundary and
    // exercises the SHIPPED server handler — not a same-process thread + an inline reimplementation. They
    // never open a window and exit deterministically (HBR-QUIET).
    if let Some(code) = handle_probe_flags() {
        std::process::exit(code);
    }

    // Palmistry's own logging, separate from Handshake's. RUST_LOG / PALMISTRY_LOG controllable; quiet
    // by default so a spawned sibling does not spam. Never opens a window (HBR-QUIET).
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("PALMISTRY_LOG")
                .or_else(|_| tracing_subscriber::EnvFilter::try_new("info"))
                .unwrap_or_default(),
        )
        .with_writer(std::io::stderr)
        .try_init();

    let config = match PalmistryConfig::parse_from_process() {
        Ok(c) => c,
        Err(err) => {
            // AC-009-2: refuse a partial / malformed start with a clear non-zero error (not a silent
            // half-start).
            eprintln!("palmistry: refusing to start: {err}");
            std::process::exit(EXIT_CONFIG_ERROR);
        }
    };

    tracing::info!(
        parent_pid = config.parent_pid,
        session_id = %config.session_id,
        ring_path = %config.ring_path,
        control_socket = %config.control_socket,
        "palmistry starting (Tier 3 external watcher, lifecycle-inverted)"
    );
    // Surface the HARD launcher contract (AC-009-5): the watcher itself assumes NO Win32 Job Object
    // membership and the MT-094 launcher must not add it to a kill-on-job-close job.
    tracing::info!(
        contract = lifecycle::JOB_OBJECT_CONTRACT,
        "launcher contract"
    );

    match run_watcher(config, RunOptions::default()) {
        Ok(()) => std::process::exit(0),
        Err(err) => {
            eprintln!("palmistry: startup error: {err}");
            std::process::exit(EXIT_CONFIG_ERROR);
        }
    }
}

// ----------------------------------------------------------------------------------------------------
// MT-092 hardening — the CROSS-PROCESS crash proof seams (the §6.13.6 out-of-process invariant proven
// across a REAL process boundary, against the SHIPPED `CrashServerHandler`).
// ----------------------------------------------------------------------------------------------------
//
// The original AC-012-1 proof ran a `minidumper::Server` and its `minidumper::Client` + the crash on the
// SAME process (different threads), so `minidump-writer` dumped the test process's own memory from another
// THREAD — never another PROCESS. That asserts the dump is real (validated by the reader) but NOT the
// cross-PROCESS boundary that is the entire point of §6.13.6 / RISK-012-1. It also ran an INLINE
// reimplementation of the server handler, leaving the production `CrashServerHandler` untested at runtime.
//
// These two flags fix both: `--crash-server-probe` runs the REAL production `CrashServerHandler` through
// `minidumper::Server::run` and, on a captured dump, writes the REAL RICH `CrashRecord`
// (`CrashRecord::with_minidump` + `persist_crash_record`, naming the thread id captured by the handler's
// own `on_message`). `--crash-client-probe`, run as a SEPARATE process, installs the REAL crash-handler
// client, reports the faulting thread id, and fires `simulate_exception` so the server dumps a DIFFERENT
// process's memory across a real OS boundary. The integration test
// (`tests/test_crash_capture.rs::cross_process_*`) spawns both and asserts a validated minidump + the
// `detection=CrashContextMinidump` record written by the shipped handler.

/// Dispatch the headless crash-proof probe flags. Returns `Some(exit_code)` when a probe flag was handled
/// (the caller exits with it) or `None` to fall through to the normal watcher launch. Only the FIRST
/// recognized probe flag is acted on; ordinary watcher args (`--parent-pid`, env-driven launch) are left
/// for `PalmistryConfig::parse_from_process`.
fn handle_probe_flags() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        // `--crash-server-probe <socket> <dump_path> <record_path>`: run the REAL CrashServerHandler.
        Some("--crash-server-probe") => Some(run_crash_server_probe(&args[1..])),
        // `--crash-client-probe <socket>`: connect + fire a simulated exception (SEPARATE process).
        Some("--crash-client-probe") => Some(run_crash_client_probe(&args[1..])),
        // `--child-stall-helper <liveness_path>`: write one progress tick, then stay alive silently.
        Some("--child-stall-helper") => Some(run_child_stall_helper(&args[1..])),
        _ => None,
    }
}

/// CHILD-STALL HELPER (MT-106 capstone). Writes a single file-counter progress tick, then stays alive
/// without advancing it. A test launches this as a REAL child process and Palmistry confirms
/// process-alive + no-progress through the normal child registry. It never opens a window and the parent
/// test kills it with a bounded `try_wait` loop.
fn run_child_stall_helper(args: &[String]) -> i32 {
    let path = match args {
        [p] => PathBuf::from(p),
        _ => {
            eprintln!("palmistry --child-stall-helper needs <liveness_path>; got {args:?}");
            return EXIT_CONFIG_ERROR;
        }
    };
    if let Some(parent) = path.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            eprintln!("child-stall-helper: could not create liveness parent dir: {err}");
            return 1;
        }
    }
    if let Err(err) = std::fs::write(&path, b"1\n") {
        eprintln!("child-stall-helper: could not write initial progress: {err}");
        return 1;
    }
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

/// SERVER PROBE (the SHIPPED handler under a real process boundary). Binds a `minidumper::Server` on
/// `args[0]` (socket), runs the REAL [`CrashServerHandler`] (writing the dump to `args[1]`), and on a
/// captured dump persists the REAL RICH [`CrashRecord`] to `args[2]` — exactly the production
/// `with_minidump` + `persist`-shaped record, naming the faulting thread id the handler's own `on_message`
/// captured. Exits 0 once a dump is captured + the record is written, 1 on any failure. Used by the
/// cross-process test; never opens a window.
fn run_crash_server_probe(args: &[String]) -> i32 {
    let (socket, dump_path, record_path) = match args {
        [s, d, r] => (s.clone(), PathBuf::from(d), PathBuf::from(r)),
        _ => {
            eprintln!(
                "palmistry --crash-server-probe needs <socket> <dump_path> <record_path>; got {args:?}"
            );
            return EXIT_CONFIG_ERROR;
        }
    };

    // Construct the SHIPPED handler (not an inline copy) so the test exercises the real
    // create_minidump_file / on_minidump_created / on_message + captured/thread-id latches.
    let handler = CrashServerHandler::new(dump_path.clone());
    let captured = handler.captured_flag();
    let thread_id = handler.faulting_thread_id_handle();
    let write_error = handler.write_error_handle();

    let mut server = match default_crash_server(&socket) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("crash-server-probe: bind failed on '{socket}': {err}");
            return 1;
        }
    };
    // Signal readiness on stdout so the test parent can launch the client only after the bind succeeds
    // (avoids a connect race). A single line; the test reads it before spawning the client probe.
    println!("CRASH_SERVER_PROBE_READY");
    let _ = std::io::stdout().flush();

    // minidumper's `shutdown` flag STOPS the loop when `true`; start it `false` so the server keeps
    // accepting until the handler returns `LoopAction::Exit` (after the first dump). (The inverted polarity
    // is the production bug this probe exists to catch — see the `crash_shutdown` flag in `run_watcher`.)
    let shutdown = Arc::new(AtomicBool::new(false));
    if let Err(err) = server.run(
        Box::new(handler),
        &shutdown,
        Some(CRASH_SERVER_STALE_TIMEOUT),
    ) {
        eprintln!("crash-server-probe: server loop error: {err}");
        return 1;
    }

    if !captured.load(Ordering::SeqCst) {
        let err = write_error
            .lock()
            .ok()
            .and_then(|s| s.clone())
            .unwrap_or_else(|| "no dump captured (client never requested one)".to_string());
        eprintln!("crash-server-probe: no minidump captured: {err}");
        return 1;
    }

    // Write the REAL RICH crash record naming the dump + the faulting thread id the SHIPPED handler's
    // on_message captured. This is the production `with_minidump` shape (detection=CrashContextMinidump).
    let faulting_thread_id = thread_id.load(Ordering::SeqCst);
    let record = CrashRecord::with_minidump(
        "crash-server-probe",
        std::process::id(),
        faulting_thread_id,
        dump_path.clone(),
        None,
        &[],
    );
    let json = match serde_json::to_string_pretty(&record) {
        Ok(j) => j,
        Err(err) => {
            eprintln!("crash-server-probe: record serialize failed: {err}");
            return 1;
        }
    };
    if let Err(err) = std::fs::write(&record_path, json) {
        eprintln!("crash-server-probe: record write failed: {err}");
        return 1;
    }
    0
}

/// CLIENT PROBE (a SEPARATE process from the server). Connects a `minidumper::Client` to `args[0]`
/// (socket), installs the REAL crash-handler, reports the faulting thread id (typed 8-byte LE u64, never
/// text), and fires `simulate_exception` so the SERVER process dumps THIS process's memory across a real
/// OS boundary. Mirrors the production handshake-native client callback exactly. Exits 0 when the dump
/// request was handled, 1 otherwise. Never opens a window.
fn run_crash_client_probe(args: &[String]) -> i32 {
    let socket = match args {
        [s] => s.clone(),
        _ => {
            eprintln!("palmistry --crash-client-probe needs <socket>; got {args:?}");
            return EXIT_CONFIG_ERROR;
        }
    };
    // Bounded connect-retry: across a REAL process boundary the server's AF_UNIX listen() backlog can
    // briefly race the client's first connect (Windows returns WSAECONNREFUSED 10061 in that window), so
    // retry with a short backoff until connected or the bounded deadline elapses. This is the field-
    // standard cross-process rendezvous hardening the MT-094 launcher will also need; it never busy-spins
    // (it sleeps between attempts) and is bounded (it gives up + reports rather than hanging).
    let connect_deadline = std::time::Instant::now() + Duration::from_secs(10);
    let client = loop {
        match minidumper::Client::with_name(minidumper::SocketName::path(&socket)) {
            Ok(c) => break Arc::new(c),
            Err(err) => {
                if std::time::Instant::now() >= connect_deadline {
                    eprintln!("crash-client-probe: connect failed on '{socket}': {err}");
                    return 1;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    let client_cb = Arc::clone(&client);
    #[allow(unsafe_code)]
    let handler = match crash_handler::CrashHandler::attach(unsafe {
        crash_handler::make_crash_event(move |cc: &crash_handler::CrashContext| {
            // Report the faulting thread id FIRST (so the server's on_message can name it in the RICH
            // record), then request the OUT-OF-PROCESS dump — the EXACT production client shape.
            #[cfg(windows)]
            let tid: u64 = cc.thread_id as u64;
            #[cfg(not(windows))]
            let tid: u64 = 0;
            let _ = client_cb.send_message(
                crash_capture::MSG_KIND_FAULTING_THREAD_ID,
                tid.to_le_bytes(),
            );
            crash_handler::CrashEventResult::Handled(client_cb.request_dump(cc).is_ok())
        })
    }) {
        Ok(h) => h,
        Err(err) => {
            eprintln!("crash-client-probe: attach failed: {err}");
            return 1;
        }
    };
    // FIRE a REAL simulated exception (a real captured context) WITHOUT killing this process. The callback
    // signals the SERVER process, which writes the dump out-of-process across the boundary.
    let handled = matches!(
        handler.simulate_exception(None),
        crash_handler::CrashEventResult::Handled(true)
    );
    drop(handler);
    if handled {
        0
    } else {
        eprintln!(
            "crash-client-probe: the simulated exception was not handled (dump request failed)"
        );
        1
    }
}

/// Options controlling how `run_watcher` opens its OS resources. The defaults are the real production
/// behavior used by `main()` (`RunOptions::default()`), and are the path the integration tests exercise
/// end-to-end by driving the compiled binary (`CARGO_BIN_EXE_palmistry`) — the binary's `pub` items are
/// not importable by `tests/`, so the tests do not construct `RunOptions` directly. The seams here
/// (`parent_watch_factory` to swap the parent watch, `on_ready` to observe "started + staying alive")
/// exist so an in-crate caller or future `[lib]` extraction can inject a fake watch or readiness probe
/// without forking the run path.
pub struct RunOptions {
    /// Builds the parent watch for a pid. Default = the real Windows watch (or a never-exits stub off
    /// Windows so the crate still builds + the lifecycle is exercisable cross-platform).
    pub parent_watch_factory: Box<dyn Fn(u32) -> Box<dyn ParentWatch>>,
    /// Opens the MT-090 ring reader for a ring path. Default = the bounded open-retry against the real
    /// backing file ([`PalmistryRingReader::open_with_default_retry`]). The seam exists so an in-crate
    /// caller / future `[lib]` extraction can inject a faster-retry or pre-opened reader without forking
    /// the run path; the integration tests drive the real default through the compiled binary.
    pub ring_reader_factory: RingReaderFactory,
    /// Explicit nonce-aware v2 factory; never auto-detects or falls back.
    pub ring_reader_v2_factory: RingReaderV2Factory,
    /// Builds the MT-091 hung-window probe for the watched pid. Default = the real Win32
    /// `SendMessageTimeoutW(WM_NULL)` probe on Windows (a never-finds-a-window stub off Windows). The
    /// seam exists so an in-crate caller / future `[lib]` extraction can inject a fake probe; the
    /// freeze-detector unit + integration tests exercise the double-signal gate through fakes directly.
    pub hung_window_probe_factory: HungWindowProbeFactory,
    /// Lifecycle timing. Default = production timings.
    pub lifecycle: LifecycleConfig,
    /// MT-092: builds the Embark `minidumper::Server` for the derived crash-socket name. Default = the
    /// real `minidumper::Server::with_name(SocketName::path(..))`. The seam exists so an in-crate caller /
    /// future `[lib]` extraction can inject a pre-bound or fake server; the integration tests drive the
    /// real default through the compiled binary. An `Err` is NON-FATAL (the post-mortem floor still
    /// records a crash).
    pub crash_server_factory: CrashServerFactory,
    /// Optional callback invoked once the watcher is fully started (control socket bound, parent watch
    /// armed) and about to enter its run loop. Used by tests to assert "started + staying alive".
    pub on_ready: Option<Box<dyn FnOnce() + Send>>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            parent_watch_factory: Box::new(default_parent_watch),
            ring_reader_factory: Box::new(default_ring_reader),
            ring_reader_v2_factory: Box::new(default_ring_reader_v2),
            hung_window_probe_factory: Box::new(default_hung_window_probe),
            lifecycle: LifecycleConfig::default(),
            crash_server_factory: Box::new(default_crash_server),
            on_ready: None,
        }
    }
}

/// Factory that builds the MT-092 Embark `minidumper::Server` for a crash-socket name. Boxed so a caller
/// can inject a pre-bound / fake server without forking the run path. Aliased to keep the [`RunOptions`]
/// field type legible (clippy type-complexity).
pub type CrashServerFactory = Box<dyn Fn(&str) -> Result<minidumper::Server, minidumper::Error>>;

/// The real crash-server factory: bind a `minidumper::Server` on the derived crash socket (a Windows
/// named pipe / a Unix domain socket path). This is the SERVER side of the §6.13.6 out-of-process dump
/// pipeline — it accepts the crashing client's `request_dump` and writes the minidump from OUTSIDE the
/// dying process. An `Err` (name taken / invalid) is propagated and the caller degrades to the
/// post-mortem floor (non-fatal).
fn default_crash_server(crash_socket: &str) -> Result<minidumper::Server, minidumper::Error> {
    minidumper::Server::with_name(minidumper::SocketName::path(crash_socket))
}

/// Factory that opens the MT-090 ring reader for a given ring path. Boxed so a caller can inject a
/// fake / faster-retry reader without forking the run path. Aliased to keep the [`RunOptions`] field
/// type legible (clippy type-complexity).
pub type RingReaderFactory = Box<dyn Fn(&str) -> std::io::Result<PalmistryRingReader>>;
pub type RingReaderV2Factory =
    Box<dyn Fn(&str, [u8; 16]) -> std::io::Result<PalmistryRingReaderV2>>;
fn default_ring_reader_v2(path: &str, nonce: [u8; 16]) -> std::io::Result<PalmistryRingReaderV2> {
    PalmistryRingReaderV2::open_with_default_retry(Path::new(path), nonce)
}

// One current watcher map owner; full typed v2 records remain intact through the read boundary.
enum WatcherRingReader {
    V1(PalmistryRingReader),
    V2(PalmistryRingReaderV2),
}
enum WatcherRingEvents {
    V1(Vec<handshake_diag_ring::DiagEvent>),
    V2(Vec<handshake_diag_ring::schema::DiagEventV2>),
}
impl WatcherRingEvents {
    fn ordinary_events(&self) -> Vec<handshake_diag_ring::DiagEvent> {
        use handshake_diag_ring::{schema::DiagEventV2, DiagEventCode};
        match self {
            Self::V1(events) => events
                .iter()
                .copied()
                .filter(|event| event.event_code != DiagEventCode::ModelLaneBehaviorObservation.as_u16())
                .take(survivor_store::MAX_SURVIVOR_EVENTS)
                .collect(),
            Self::V2(events) => events
                .iter()
                .filter_map(|record| {
                    let ordinary = DiagEventV2::ordinary(record.event)?;
                    (ordinary == *record).then_some(record.event)
                })
                .take(survivor_store::MAX_SURVIVOR_EVENTS)
                .collect(),
        }
    }

    fn count(&self) -> u32 {
        match self {
            Self::V1(events) => events.len() as u32,
            Self::V2(events) => events.len() as u32,
        }
    }
}
impl WatcherRingReader {
    fn capacity(&self) -> u32 {
        match self {
            Self::V1(reader) => reader.capacity(),
            Self::V2(reader) => reader.capacity(),
        }
    }
    fn read_heartbeat(&self) -> Option<handshake_diag_ring::Heartbeat> {
        match self {
            Self::V1(reader) => reader.read_heartbeat(),
            Self::V2(reader) => reader.read_heartbeat(),
        }
    }
    fn read_last_events(&self, n: u32) -> WatcherRingEvents {
        match self {
            Self::V1(reader) => WatcherRingEvents::V1(reader.read_last_events(n)),
            Self::V2(reader) => WatcherRingEvents::V2(reader.read_last_events(n)),
        }
    }
}

/// The real ring-reader factory: bounded open-retry against the backing file at `ring_path`. Retries
/// with a bounded backoff until the ring appears + validates or the bounded deadline elapses, so a
/// startup race with Handshake is tolerated without crashing or busy-spinning (MT-090 / AC-010-3).
fn default_ring_reader(ring_path: &str) -> std::io::Result<PalmistryRingReader> {
    PalmistryRingReader::open_with_default_retry(Path::new(ring_path))
}

/// Factory that builds the MT-091 hung-window probe for a watched pid. Boxed so a caller can inject a
/// fake probe without forking the run path. Aliased to keep the [`RunOptions`] field type legible
/// (clippy type-complexity).
pub type HungWindowProbeFactory = Box<dyn Fn(u32) -> Box<dyn HungWindowProbe>>;

/// The real hung-window-probe factory: the Win32 `SendMessageTimeoutW(WM_NULL)` probe on Windows; off
/// Windows a probe that never finds a window (so the freeze detector can only ever SUSPECT, never confirm
/// a hard freeze, on a non-Windows build — the real corroboration is Windows-only, matching the proof
/// host).
fn default_hung_window_probe(pid: u32) -> Box<dyn HungWindowProbe> {
    #[cfg(windows)]
    {
        Box::new(hung_window_probe::Win32HungWindowProbe::new(pid))
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        Box::new(hung_window_probe::FakeHungWindowProbe::new(
            hung_window_probe::ProbeResult::WindowNotFound,
        ))
    }
}

/// The real parent-watch factory: the Windows `OpenProcess`/`WaitForSingleObject` watch on Windows. If
/// the process cannot be opened (already gone / denied), a watch that reports the parent vanished
/// immediately is returned so the lifecycle still records an abnormal disappearance rather than
/// blocking forever.
fn default_parent_watch(pid: u32) -> Box<dyn ParentWatch> {
    #[cfg(windows)]
    {
        match lifecycle::WindowsParentWatch::open(pid) {
            Some(w) => Box::new(w),
            None => Box::new(VanishedParentWatch),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        // Off Windows (the proof host is Windows): a watch that never reports an exit, so the lifecycle
        // is still driven by the control socket. The real cross-platform impl is a future MT; the seam
        // exists so this builds everywhere.
        Box::new(NeverExitsParentWatch)
    }
}

/// A watch that reports the parent already gone (used when OpenProcess fails — the pid was already
/// dead/denied at startup). Yields a `Vanished` exit on the first wait.
struct VanishedParentWatch;
impl ParentWatch for VanishedParentWatch {
    fn wait_for_parent_exit(&self, _timeout: std::time::Duration) -> Option<lifecycle::ParentExit> {
        Some(lifecycle::ParentExit::Vanished)
    }
}

/// A watch that never observes an exit (the non-Windows build stub). Sleeps the slice then yields None.
#[cfg(not(windows))]
struct NeverExitsParentWatch;
#[cfg(not(windows))]
impl ParentWatch for NeverExitsParentWatch {
    fn wait_for_parent_exit(&self, timeout: std::time::Duration) -> Option<lifecycle::ParentExit> {
        std::thread::sleep(timeout);
        None
    }
}

/// The latest freeze verdict the MT-091 poll thread published, shared into the watcher so the survivor
/// store (MT-093) and any observer can read the current state + whether a freeze was EVER confirmed
/// during the session. `freeze_ever_confirmed` latches true on the first confirmed freeze (a freeze that
/// later recovers is still evidence MT-093 must forward), while `latest` reflects the live current state
/// (which CAN return to Healthy on recovery — AC-011-4).
#[derive(Debug)]
pub struct FreezeStatus {
    /// The most recent [`FreezeState`] the poll thread observed.
    latest: Mutex<FreezeState>,
    /// Latches true the first time a freeze is CONFIRMED in this session (never cleared, so MT-093 can
    /// see a freeze happened even after recovery).
    freeze_ever_confirmed: AtomicBool,
}

impl Default for FreezeStatus {
    fn default() -> Self {
        Self {
            latest: Mutex::new(FreezeState::Healthy),
            freeze_ever_confirmed: AtomicBool::new(false),
        }
    }
}

impl FreezeStatus {
    /// The live current freeze state.
    pub fn latest(&self) -> FreezeState {
        *self.latest.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether a freeze was ever CONFIRMED in this session (latched; survives a later recovery).
    pub fn freeze_ever_confirmed(&self) -> bool {
        self.freeze_ever_confirmed.load(Ordering::SeqCst)
    }

    /// Record the latest observed state, latching `freeze_ever_confirmed` on a confirmed freeze.
    fn record(&self, state: FreezeState) {
        if state.is_frozen() {
            self.freeze_ever_confirmed.store(true, Ordering::SeqCst);
        }
        *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = state;
    }
}

/// Spawn the MT-091 FREEZE-POLL thread (§6.13.5). On a dedicated thread (NOT the control loop —
/// RISK-011-4: the bounded hung-window probe must never block the control path), it polls the
/// [`FreezeDetector`] every [`freeze_detect::POLL_INTERVAL`] with the heartbeat read PASSIVELY through
/// the zero-cooperation MT-090 reader and the hung-window probe. On a Healthy->Frozen transition it
/// records the freeze (a `FreezeSuspected`-style marker in Palmistry's own log + the shared
/// [`FreezeStatus`]); the durable survivor record is MT-093. It stops when `run` is cleared by the
/// lifecycle. Returns the join handle.
#[allow(clippy::too_many_arguments)]
fn spawn_freeze_poll(
    mut detector: FreezeDetector,
    reader: Arc<WatcherRingReader>,
    probe: Box<dyn HungWindowProbe>,
    status: Arc<FreezeStatus>,
    run: Arc<AtomicBool>,
    poll_interval: Duration,
    session_id: String,
    parent_pid: u32,
    store: Arc<Mutex<SurvivorStore>>,
    forwarder: Arc<FrForwarder>,
    signer: Option<Arc<control::WatcherSigningBootstrap>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut last_was_reported = false;
        while run.load(Ordering::SeqCst) {
            // PASSIVE liveness read (§6.13.4): a pure seqlock read of shared memory — no call into / lock
            // against / wait on the (possibly frozen) writer. A frozen writer's last heartbeat stays
            // readable, which is exactly the staleness the detector keys on.
            let heartbeat = reader.read_heartbeat();
            let state = detector.poll(std::time::Instant::now(), heartbeat, probe.as_ref());
            let now_reported = state.is_reported();

            // Record a `FreezeSuspected`-style marker on the Healthy->Frozen EDGE (not every tick) so the
            // log/state is not spammed while a freeze persists. MT-093 turns this into the durable
            // survivor record (here) + the Tier-1 FR forward at recovery (the Frozen->Healthy edge below).
            match (last_was_reported, &state) {
                (false, FreezeState::Frozen(report)) => {
                    tracing::warn!(
                        diag_event_code = handshake_diag_ring::DiagEventCode::FreezeSuspected.as_u16(),
                        stale_ms = report.stale_ms,
                        last_heartbeat_counter = report.last_heartbeat_counter,
                        last_heartbeat_ts_nanos = report.last_heartbeat_ts_nanos,
                        "FREEZE CONFIRMED (heartbeat stale + hung-window probe not responding) — \
                         the §6.13.5 double-signal gate fired; persisting the durable survivor record (MT-093)"
                    );
                    // MT-093 (AC-013-1/2): retain the raw count and bounded ordinary-event snapshot.
                    let last_events = reader.read_last_events(reader.capacity().min(64));
                    let record = survivor_store::SurvivorRecord::from_freeze(
                        &session_id,
                        parent_pid,
                        report,
                        last_events.count(),
                        survivor_store::SurvivorProbeResult::NotResponding,
                    )
                    .with_last_events(&last_events.ordinary_events());
                    put_signed_report(
                        &store,
                        signer.as_deref(),
                        &record,
                        None,
                        SurvivorMinidumpStatus::NotRequested,
                    );
                    match store.lock().unwrap_or_else(|e| e.into_inner()).put(record) {
                        Ok(path) => tracing::warn!(
                            path = %path.display(),
                            "durable freeze survivor record persisted (§6.13.7); forward at recovery"
                        ),
                        Err(err) => {
                            tracing::warn!(%err, "failed to persist the freeze survivor record")
                        }
                    }
                }
                (false, FreezeState::StartStalled(report)) => {
                    tracing::warn!(
                        waited_ms = report.waited_ms,
                        probe = ?report.probe,
                        "START STALLED (no first frame within the start limit); not a freeze, nothing ran \
                         yet; persisting a durable local record"
                    );
                    let last_events = reader.read_last_events(reader.capacity().min(64));
                    let record = survivor_store::SurvivorRecord::from_start_stall(
                        &session_id,
                        parent_pid,
                        report,
                        last_events.count(),
                    )
                    .with_last_events(&last_events.ordinary_events());
                    match store.lock().unwrap_or_else(|e| e.into_inner()).put(record) {
                        Ok(path) => {
                            tracing::warn!(path = %path.display(), "durable start-stall record persisted")
                        }
                        Err(err) => tracing::warn!(%err, "failed to persist the start-stall record"),
                    }
                }
                (true, FreezeState::Healthy) => {
                    tracing::info!(
                        "freeze or stalled start RECOVERED — heartbeat resumed advancing (§6.13.5 recovery); draining \
                         unforwarded survivor records to the Flight Recorder (MT-093 §6.13.7)"
                    );
                    // MT-093 (AC-013-5): on the recovery edge (unfreeze), DRAIN the unforwarded survivor
                    // records and forward them to the Tier-1 Flight Recorder. Honest typed blocker if the
                    // existing route cannot carry the shape (the record stays pending — AC-013-4).
                    //
                    // WP-016 CO-OBLIGATION: before the FR route becomes Compatible, move drain_and_forward
                    // OFF this freeze-poll thread (dedicated forwarding thread) — a blocking POST here
                    // pauses freeze detection. TODAY this call is INERT: the FR route is Incompatible, so
                    // the honesty gate inside `forward` returns a typed blocker BEFORE any network I/O, so
                    // the drain never blocks. Once WP-016 makes the route Compatible, each pending record's
                    // blocking POST (<=5s each) would stall THIS poll loop and pause freeze detection for
                    // the whole drain. Deferred here (not moved to an ad-hoc per-edge thread) on purpose: a
                    // correct fix is a SINGLE long-lived forwarding thread draining a channel; an ad-hoc
                    // thread-per-recovery-edge would race two concurrent drains into a double-forward (both
                    // read `unforwarded()` before either `mark_forwarded()`). Do the dedicated-thread move
                    // as part of WP-016 when the route flips Compatible.
                    drain_and_forward(&store, &forwarder);
                }
                (false, FreezeState::Suspected { stale_ms }) => {
                    // Suspected-only: log at debug so a borderline long frame does not flood warnings.
                    tracing::debug!(
                        stale_ms,
                        "heartbeat stale but window still responding — SUSPECTED only, not a confirmed \
                         freeze (double-signal gate held)"
                    );
                }
                _ => {}
            }

            status.record(state);
            last_was_reported = now_reported;
            std::thread::sleep(poll_interval);
        }
    })
}

fn spawn_child_stall_poll(
    registry: Arc<child_registry::ChildRegistry>,
    reader: Arc<WatcherRingReader>,
    run: Arc<AtomicBool>,
    poll_interval: Duration,
    session_id: String,
    parent_pid: u32,
    store: Arc<Mutex<SurvivorStore>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        while run.load(Ordering::SeqCst) {
            // MT-108 (MT-106 residual): use the full observation stream so Suspected and NoBaseline child
            // stalls are surfaced as diagnostics events too, not only confirmed stalls. Confirmed stalls
            // additionally persist a durable survivor record.
            let observations = registry.poll_observations(std::time::Instant::now());
            for observation in observations {
                match observation.kind {
                    child_registry::ChildObservationKind::Stalled(report) => {
                        tracing::warn!(
                            diag_event_code = handshake_diag_ring::DiagEventCode::Other.as_u16(),
                            child_pid = report.child_pid,
                            child_session_id = report.child_session_id,
                            stale_ms = report.stale_ms,
                            last_progress_counter = report.last_progress_counter,
                            "CHILD STALL CONFIRMED (child alive + passive progress stale); persisting durable survivor record"
                        );
                        let last_events = reader.read_last_events(reader.capacity().min(64));
                        let record = survivor_store::SurvivorRecord::from_child_stall(
                            &session_id,
                            parent_pid,
                            &report,
                            last_events.count(),
                        )
                        .with_last_events(&last_events.ordinary_events());
                        match store.lock().unwrap_or_else(|e| e.into_inner()).put(record) {
                            Ok(path) => tracing::warn!(
                                path = %path.display(),
                                "durable child-stall survivor record persisted (§6.13.7/MT-106)"
                            ),
                            Err(err) => {
                                tracing::warn!(%err, "failed to persist the child-stall survivor record")
                            }
                        }
                    }
                    child_registry::ChildObservationKind::Exited(end) => {
                        let last_events = reader.read_last_events(reader.capacity().min(64));
                        let record = survivor_store::SurvivorRecord::from_child_exit(
                            &session_id,
                            parent_pid,
                            observation.child_pid,
                            observation.child_session_id,
                            end,
                            last_events.count(),
                        )
                        .with_last_events(&last_events.ordinary_events());
                        match store.lock().unwrap_or_else(|e| e.into_inner()).put(record) {
                            Ok(path) => tracing::info!(
                                path = %path.display(),
                                child_pid = observation.child_pid,
                                exit_code = ?end.exit_code,
                                "child process ended; durable survivor record persisted"
                            ),
                            Err(err) => {
                                tracing::warn!(%err, "failed to persist the child-exit survivor record")
                            }
                        }
                    }
                    child_registry::ChildObservationKind::Suspected { stale_ms } => {
                        tracing::warn!(
                            diag_event_code = handshake_diag_ring::DiagEventCode::Other.as_u16(),
                            child_pid = observation.child_pid,
                            child_session_id = observation.child_session_id,
                            stale_ms,
                            "CHILD STALL SUSPECTED (progress stale but process not proven alive / source unavailable); observation only, no durable record"
                        );
                    }
                    child_registry::ChildObservationKind::NoBaseline { waited_ms } => {
                        tracing::warn!(
                            diag_event_code = handshake_diag_ring::DiagEventCode::Other.as_u16(),
                            child_pid = observation.child_pid,
                            child_session_id = observation.child_session_id,
                            waited_ms,
                            "CHILD NO LIVENESS BASELINE (registered child never established a progress baseline within the threshold); observation only, no durable record"
                        );
                    }
                }
            }
            std::thread::sleep(poll_interval);
        }
    })
}

/// Drain the survivor store's UNFORWARDED records and forward each to the Tier-1 Flight Recorder via the
/// EXISTING route (reuse-via-API, MT-093 §6.13.7). On a FAITHFUL forward (HTTP success against a route
/// that can carry the survivor shape) the record is marked forwarded IDEMPOTENTLY (RISK-013-5). On a
/// typed blocker — the existing chat-event route cannot carry the survivor shape (AC-013-4), the route is
/// absent, or it rejected the body — the record STAYS pending + flagged honestly for the next recovery;
/// the FR is NEVER edited and a success is NEVER faked. Returns `(forwarded, blocked)` counts.
fn drain_and_forward(store: &Arc<Mutex<SurvivorStore>>, forwarder: &FrForwarder) -> (usize, usize) {
    // Snapshot the pending records WITHOUT holding the store lock across the network post (so a slow FR
    // never blocks the freeze-poll loop on the lock).
    let pending = {
        let guard = store.lock().unwrap_or_else(|e| e.into_inner());
        guard.unforwarded()
    };
    if pending.is_empty() {
        return (0, 0);
    }
    let mut forwarded = 0usize;
    let mut blocked = 0usize;
    for stored in pending {
        match forwarder.forward(&stored.record) {
            Ok(()) => {
                // FAITHFUL forward: mark the record forwarded idempotently (survives a restart).
                match store
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .mark_forwarded(&stored.path)
                {
                    Ok(_) => {
                        forwarded += 1;
                        tracing::info!(
                            path = %stored.path.display(),
                            "survivor record forwarded to the Flight Recorder + marked forwarded (MT-093)"
                        );
                    }
                    Err(err) => tracing::warn!(%err, "failed to mark a survivor record forwarded"),
                }
            }
            Err(blocker) => {
                // HONEST typed blocker (AC-013-4): the record stays LOCAL + pending; the FR is untouched.
                blocked += 1;
                tracing::warn!(
                    path = %stored.path.display(),
                    blocker = %blocker,
                    "survivor record NOT forwarded — typed blocker (record kept local, forward pending; \
                     the FR is kept as-is, no fake success)"
                );
            }
        }
    }
    (forwarded, blocked)
}

/// Writes the signed report of a crash or a freeze, which the backend can import. A watcher that was started without a
/// signing key writes none. The local record is written in any case.
fn put_signed_report(
    store: &Mutex<SurvivorStore>,
    signer: Option<&control::WatcherSigningBootstrap>,
    record: &survivor_store::SurvivorRecord,
    parent_exit_code: Option<u32>,
    minidump_status: SurvivorMinidumpStatus,
) {
    let Some(signer) = signer else { return };
    let written = match signer.sign_report(record, parent_exit_code, minidump_status) {
        Ok(Some(report)) => store.lock().unwrap_or_else(|e| e.into_inner()).put_report(&report),
        Ok(None) => return,
        Err(err) => Err(err),
    };
    match written {
        Ok(path) => tracing::info!(path = %path.display(), "signed survivor report written"),
        Err(err) => tracing::warn!(%err, "no signed survivor report; the backend cannot import this event"),
    }
}

/// Persist a detected CRASH as a DURABLE survivor record in the survivor store (MT-093 §6.13.7), if the
/// store opened. Best-effort: a `None` store (open failed) or a write error is logged, never fatal — the
/// ring-sibling crash record still covers the crash. The durable survivor record is what a later recovery
/// (or the next Palmistry instance's startup drain) forwards to the Tier-1 Flight Recorder.
fn put_crash_survivor(
    store: &Option<Arc<Mutex<SurvivorStore>>>,
    crash: &CrashRecord,
    events: &[handshake_diag_ring::DiagEvent],
    signer: Option<&control::WatcherSigningBootstrap>,
    parent_exit_code: Option<u32>,
    minidump_status: SurvivorMinidumpStatus,
    children: Vec<SurvivorChild>,
) {
    let Some(store) = store else { return };
    let record = survivor_store::SurvivorRecord::from_crash(crash)
        .with_last_events(events)
        .with_children(children);
    put_signed_report(store, signer, &record, parent_exit_code, minidump_status);
    match store.lock().unwrap_or_else(|e| e.into_inner()).put(record) {
        Ok(path) => tracing::warn!(
            path = %path.display(),
            "durable crash survivor record persisted (§6.13.7); forwarded at the next recovery"
        ),
        Err(err) => tracing::warn!(%err, "failed to persist the crash survivor record"),
    }
}

/// Run the watcher to lifecycle completion. The library-shaped entrypoint (tested directly): it binds
/// the control socket, arms the parent watch, spawns the control thread + parent-watch thread, runs the
/// lifecycle, and persists the survivor record next to the ring. Returns `Err` only for a STARTUP
/// failure (bad ring path / control bind) — a normal lifecycle end returns `Ok(())`.
pub fn run_watcher(config: PalmistryConfig, options: RunOptions) -> std::io::Result<()> {
    // MT-090: OPEN the MT-081 ring on the read side, with BOUNDED open-retry (AC-010-3 / RISK-010-3).
    // Palmistry is launched WITH Handshake (MT-094) and may WIN the startup race, so the ring file may
    // not exist (or not yet carry a valid header) at this instant. `open_with_retry` retries with a
    // bounded backoff until the ring appears + validates or a bounded deadline elapses — it does NOT
    // crash on a missing ring and does NOT busy-spin. A still-absent / invalid ring after the deadline
    // is a clear startup error (a misconfigured ring path), not a silently broken watcher.
    //
    // The resulting reader is the ZERO-COOPERATION passive observer (§6.13.4): it reads Handshake's
    // heartbeat + last-N events from plain shared memory with no call into, lock against, or wait on the
    // (possibly frozen) writer. It is held live for the watcher's life so the freeze-probe (MT-091) and
    // the survivor store (MT-093) read through it. Wrapped in `Arc` so a future freeze-probe thread can
    // share it without re-opening the map.
    let selected_reader = match config.ring_format {
        RingFormat::V1 => {
            (options.ring_reader_factory)(&config.ring_path).map(WatcherRingReader::V1)
        }
        RingFormat::V2 { expected_nonce } => {
            (options.ring_reader_v2_factory)(&config.ring_path, expected_nonce)
                .map(WatcherRingReader::V2)
        }
    };
    let ring_reader = Arc::new(selected_reader.map_err(|err| {
        std::io::Error::new(
            err.kind(),
            format!(
                "ring path '{}' is not a valid diagnostic ring (open-retry exhausted): {err}",
                config.ring_path
            ),
        )
    })?);
    tracing::info!(
        ring_path = %config.ring_path,
        capacity = ring_reader.capacity(),
        "diag ring opened (Tier 3 zero-cooperation reader ready)"
    );

    // Only an explicitly requested current-child bootstrap reads the inherited private seed.
    // The actual v2 map has already validated the immutable expected nonce above.
    let signing_bootstrap = match config.signing_process_instance {
        None => None,
        Some(process_instance_id) => {
            let RingFormat::V2 { expected_nonce } = config.ring_format else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "signing requires v2",
                ));
            };
            let session_id = uuid::Uuid::parse_str(&config.session_id).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "invalid original signing session",
                )
            })?;
            let runtime_identity = config
                .signing_runtime_identity
                .as_ref()
                .filter(|identity| identity.is_valid_for_session(session_id))
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "signing requires canonical native runtime identity",
                    )
                })?;
            let seed = control::read_private_signing_seed(Duration::from_secs(1))?;
            Some(Arc::new(control::WatcherSigningBootstrap::from_private_seed(
                control::WatcherSigningIdentity {
                    protocol_version: 1,
                    session_id,
                    process_instance_id,
                    parent_pid: config.parent_pid,
                    watcher_pid: std::process::id(),
                    ring_version: 2,
                    record_size: 120,
                    launch_nonce: expected_nonce,
                    runtime_instance_schema_id: runtime_identity.runtime_instance_schema_id.clone(),
                    runtime_instance_id: runtime_identity.runtime_instance_id,
                    runtime_host_scope_id: runtime_identity.runtime_host_scope_id.clone(),
                    runtime_lease_protocol: runtime_identity.runtime_lease_protocol.clone(),
                    runtime_lease_address: runtime_identity.runtime_lease_address,
                    runtime_lease_port: runtime_identity.runtime_lease_port,
                    parent_os_creation_time_100ns: runtime_identity.parent_os_creation_time_100ns,
                },
                seed,
            )?))
        }
    };

    // Bind the control socket. A watcher with no control channel can never be cleanly shut down, so a
    // bind failure is fatal (startup error).
    let server = ControlServer::bind(&config.control_socket)?;
    tracing::info!(socket = %server.socket_name(), "control socket bound");

    let state = Arc::new(LifecycleState::new());
    let run = Arc::new(AtomicBool::new(true));
    let child_registry = Arc::new(child_registry::ChildRegistry::new(
        child_registry::default_child_watch_factory(),
    ));

    // Arm the parent watch + spawn its thread (the inversion engine).
    let watch = (options.parent_watch_factory)(config.parent_pid);
    let watch_handle = spawn_parent_watch(
        watch,
        Arc::clone(&state),
        Arc::clone(&run),
        options.lifecycle.parent_watch_slice,
    );

    // Spawn the control thread: accept connections and feed Shutdown into the shared state. It loops
    // accepting connections so a dropped control connection does NOT end the watcher (only a Shutdown
    // message does — §6.13.3). It stops when `run` is cleared by the lifecycle.
    let control_state = Arc::clone(&state);
    let control_run = Arc::clone(&run);
    let control_child_registry = Arc::clone(&child_registry);
    let control_signer = signing_bootstrap.clone();
    let control_handle = std::thread::spawn(move || {
        let mut serve_once = || {
            let mut on_msg =
                |msg: &control::ControlMessage| -> Result<(), control::ControlErrorCode> {
                    tracing::debug!(?msg, "control message");
                    match msg {
                        // The control loop commits lifecycle shutdown after the bounded ACK exchange.
                        control::ControlMessage::Shutdown => {},
                        control::ControlMessage::RegisterChild {
                            pid,
                            child_session_id,
                            liveness_kind,
                            liveness_ref,
                            threshold_ms,
                            creation_time_100ns,
                            mcp_server,
                        } => match liveness_kind {
                            control::ControlChildLivenessKind::FileCounter => {
                                if let Err(err) = control_child_registry
                                    .register_identified_file_child(
                                        *pid,
                                        *child_session_id,
                                        *creation_time_100ns,
                                        if *mcp_server {
                                            SurvivorChildKind::McpServer
                                        } else {
                                            SurvivorChildKind::Other
                                        },
                                        liveness_ref.clone(),
                                        Duration::from_millis(*threshold_ms),
                                        std::time::Instant::now(),
                                    )
                                {
                                    tracing::warn!(
                                        %err,
                                        child_pid = *pid,
                                        child_session_id = *child_session_id,
                                        "failed to register child process for passive stall detection"
                                    );
                                    return Err(control::ControlErrorCode::ChildRegisterFailed);
                                } else {
                                    tracing::info!(
                                        child_pid = *pid,
                                        child_session_id = *child_session_id,
                                        threshold_ms = *threshold_ms,
                                        "child process registered for passive stall detection"
                                    );
                                }
                            }
                        },
                        control::ControlMessage::DeregisterChild {
                            pid,
                            child_session_id,
                            unexpected_end,
                        } => {
                            let removed = control_child_registry.deregister_child(
                                *pid,
                                *child_session_id,
                                *unexpected_end,
                            );
                            tracing::debug!(
                                child_pid = *pid,
                                child_session_id = *child_session_id,
                                removed,
                                "child process deregistered from passive stall detection"
                            );
                            if !removed {
                                return Err(control::ControlErrorCode::ChildNotRegistered);
                            }
                        }
                        _ => {}
                    }
                    Ok(())
                };
            match server.serve_connection_with_signer(&mut on_msg, control_signer.as_deref()) {
                Ok(outcome) => Ok(outcome),
                Err(control::ControlConnectionError::Listener(error)) => Err(error),
                Err(control::ControlConnectionError::Peer(error)) => {
                    tracing::warn!(%error, "rejected signed control peer; listener remains available");
                    std::thread::sleep(CONTROL_ERROR_BACKOFF);
                    Ok(ControlOutcome::Continue)
                }
            }
        };
        run_control_loop(
            &mut serve_once,
            &control_run,
            CONTROL_ERROR_BACKOFF,
            CONTROL_ERROR_CEILING,
            |reason| match reason {
                ControlLoopExit::Shutdown => control_state.request_shutdown(),
                ControlLoopExit::RunCleared => {}
                ControlLoopExit::ErrorCeiling { consecutive_errors } => {
                    // The control socket is presumed unrecoverable. Do NOT spin forever; record the fault
                    // and stop accepting. The parent-watch loop + lifecycle keep running so a parent death
                    // is still recorded and the watcher can be reaped (it is no longer remotely shut down).
                    tracing::error!(
                        consecutive_errors,
                        "control socket accept failed repeatedly; abandoning the control accept loop \
                         (watcher keeps watching the parent; remote Shutdown is no longer available)"
                    );
                }
            },
        );
    });

    // MT-093 (§6.13.7): open the DURABLE SURVIVOR STORE + build the recovery-time FR FORWARDER. The store
    // is the folder that the app names, else a per-user data dir
    // (`dirs::data_local_dir()/handshake/palmistry/survivors/`, the MT-083 convention), with a
    // ring-sibling fallback so a record is ALWAYS durable locally. Opening READS ALL
    // existing records on startup (AC-013-1 / AC-013-5), so a survivor record captured by a PRIOR Palmistry
    // instance (e.g. a crash that the previous session persisted) is loaded and can be forwarded by THIS
    // instance once Handshake reconnects — the crash-restart recovery path. The store is shared (Arc<Mutex>)
    // so the freeze-poll thread and the lifecycle-end crash path both write through it. A store-open failure
    // is NON-FATAL: the watcher degrades to the existing ring-sibling crash/survivor records (best-effort)
    // rather than refusing to watch.
    let ring_dir = Path::new(&config.ring_path)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let survivor_store = match SurvivorStore::open_default_or_sibling(&ring_dir) {
        Ok(store) => {
            tracing::info!(
                dir = %store.dir().display(),
                pending = store.unforwarded_count(),
                "durable survivor store opened (§6.13.7); existing records read on startup"
            );
            Some(Arc::new(Mutex::new(store)))
        }
        Err(err) => {
            tracing::warn!(
                %err,
                "could not open the durable survivor store; freeze/crash survivor records this session \
                 fall back to the ring-sibling crash records only (MT-093 best-effort)"
            );
            None
        }
    };
    // The recovery-time forwarder targets the EXISTING verified FR route (reuse-via-API). Its honesty
    // verdict is baked in via `for_existing_fr`: the kept-as-is chat-event route cannot faithfully carry a
    // survivor record, so a forward returns the typed SchemaIncompatible blocker (HONEST, not faked) and
    // the record stays local pending — WP-KERNEL-016 must add a proper ingestion shape WITHOUT editing the
    // FR here (AC-013-4 / RISK-013-1/2). The FR base URL is the verified loopback (overridable via env).
    let fr_base_url = std::env::var("HANDSHAKE_FR_BASE_URL")
        .unwrap_or_else(|_| fr_forward::FR_DEFAULT_BASE_URL.to_owned());
    let forwarder = Arc::new(FrForwarder::for_existing_fr(fr_base_url));

    // MT-093 (AC-013-5, crash-restart recovery): on startup, attempt to drain any survivor records a PRIOR
    // session left pending (a previous crash). This is the "new Handshake instance reconnects after a
    // crash-restart" recovery path: the next Palmistry instance forwards the previous instance's evidence.
    // An incompatible/absent route is the honest typed blocker (the record stays pending), never a fake.
    if let Some(store) = &survivor_store {
        let (fwd, blocked) = drain_and_forward(store, &forwarder);
        if fwd > 0 || blocked > 0 {
            tracing::info!(
                forwarded = fwd,
                blocked,
                "startup survivor drain complete (prior-session records; §6.13.7 crash-restart recovery)"
            );
        }
    }

    // Spawn the MT-091 FREEZE-POLL thread (§6.13.5). On its OWN thread (NOT the control loop —
    // RISK-011-4: the bounded hung-window probe must never block control), it polls the FreezeDetector
    // every POLL_INTERVAL with the heartbeat read PASSIVELY through the zero-cooperation reader and the
    // hung-window probe, and publishes the typed verdict into the shared FreezeStatus. The reader is
    // shared (Arc) so the poll thread reads the SAME map without re-opening it. On the freeze edge it
    // persists a durable survivor record (MT-093); on the recovery edge it drains+forwards (MT-093). It
    // stops when `run` is cleared by the lifecycle.
    let freeze_status = Arc::new(FreezeStatus::default());
    let probe = (options.hung_window_probe_factory)(config.parent_pid);
    // A store handle for the freeze thread (a no-op store when the open failed, so the thread signature is
    // uniform; a None store simply never persists/forwards — the ring-sibling crash record still covers a
    // crash). Build a throwaway in-temp store as the inert fallback so the Arc is always Some.
    let freeze_store = match &survivor_store {
        Some(s) => Arc::clone(s),
        None => Arc::new(Mutex::new(
            SurvivorStore::open(std::env::temp_dir().join(format!(
                "hsk-palmistry-survivors-inert-{}",
                std::process::id()
            )))
            .unwrap_or_else(|_| {
                // Last-resort inert store in the CWD; if even this fails the freeze thread's put() just
                // logs an error (best-effort), never panicking.
                SurvivorStore::open(".survivors-inert").expect("inert survivor store")
            }),
        )),
    };
    let freeze_handle = spawn_freeze_poll(
        FreezeDetector::new(),
        Arc::clone(&ring_reader),
        probe,
        Arc::clone(&freeze_status),
        Arc::clone(&run),
        freeze_detect::POLL_INTERVAL,
        config.session_id.clone(),
        config.parent_pid,
        Arc::clone(&freeze_store),
        Arc::clone(&forwarder),
        signing_bootstrap.clone(),
    );
    tracing::info!(
        poll_interval_ms = freeze_detect::POLL_INTERVAL.as_millis() as u64,
        freeze_threshold_ms = freeze_detect::FREEZE_THRESHOLD.as_millis() as u64,
        start_limit_ms = freeze_detect::START_LIMIT.as_millis() as u64,
        idle_heartbeat_cadence_ms = freeze_detect::MT084_IDLE_HEARTBEAT_CADENCE.as_millis() as u64,
        "freeze-detection poll thread armed (§6.13.5 double-signal gate)"
    );

    let child_stall_handle = spawn_child_stall_poll(
        Arc::clone(&child_registry),
        Arc::clone(&ring_reader),
        Arc::clone(&run),
        child_stall::CHILD_STALL_POLL_INTERVAL,
        config.session_id.clone(),
        config.parent_pid,
        Arc::clone(&freeze_store),
    );
    tracing::info!(
        poll_interval_ms = child_stall::CHILD_STALL_POLL_INTERVAL.as_millis() as u64,
        child_stall_threshold_ms = child_stall::CHILD_STALL_THRESHOLD.as_millis() as u64,
        "child-process stall poll thread armed (process-alive + passive progress gate)"
    );

    // MT-092: spawn the CRASH minidumper SERVER thread (§6.13.6). On its OWN dedicated thread it runs the
    // Embark `minidumper::Server`, listening on a DEDICATED minidumper socket (derived from the control
    // socket name so the launcher can pass exactly one base name). When the CLIENT (Handshake) signals a
    // crash with a `CrashContext`, the server writes a MINIDUMP OUT-OF-PROCESS (reading the crashing
    // client's memory cross-process via minidump-writer) to a LOCAL `.dmp` sibling of the ring. The
    // server loop exits after the first dump (one crash per session) or when `run` is cleared. The
    // `captured` latch tells the post-lifecycle code whether a rich minidump was written, so it does not
    // ALSO write a post-mortem record for the same crash. The handler holds the LOCAL dump path; there is
    // NO upload anywhere (§6.13.8 local-only). A crash-socket BIND failure is logged but NOT fatal: the
    // process-handle-wait post-mortem path (the FLOOR) still records a crash, so the watcher degrades to
    // best-effort capture rather than refusing to watch.
    let minidump_path = minidump_path_for(Path::new(&config.ring_path), &config.session_id);
    let crash_handler = CrashServerHandler::new(minidump_path.clone());
    let crash_captured = crash_handler.captured_flag();
    let crash_thread_id = crash_handler.faulting_thread_id_handle();
    let crash_write_error = crash_handler.write_error_handle();
    let crash_socket = crash_capture::crash_socket_path(&config.control_socket);
    // The minidumper `Server::run` `shutdown` flag uses INVERTED polarity from our `run` flag: minidumper
    // STOPS when its flag is `true`, whereas our `run` is `true` while the watcher is ALIVE. Passing `run`
    // directly would make the crash server return IMMEDIATELY at startup (the CrashContext-driven RICH
    // minidump path would silently never fire). So the crash server gets its OWN dedicated flag,
    // `crash_shutdown`, that starts `false` (keep running) and is flipped to `true` at teardown once the
    // lifecycle has ended — the correct minidumper polarity (§6.13.6 / RISK-012-1).
    let crash_shutdown = Arc::new(AtomicBool::new(false));
    let crash_server_shutdown = Arc::clone(&crash_shutdown);
    let crash_server = crash_capture::check_crash_socket_path(&crash_socket)
        .map_err(minidumper::Error::Io)
        .and_then(|()| (options.crash_server_factory)(&crash_socket));
    let crash_handle = match crash_server {
        Ok(mut server) => {
            tracing::info!(
                socket = %crash_socket,
                minidump_path = %minidump_path.display(),
                "crash minidumper server bound (§6.13.6 out-of-process dump writer armed)"
            );
            Some(std::thread::spawn(move || {
                // `minidumper::Server::run` blocks accepting + serving the client until a dump is written
                // (handler returns LoopAction::Exit) or `crash_server_shutdown` is SET (true). A
                // stale-timeout reaps a silent (crashed/exited) client connection so the loop never blocks
                // forever.
                if let Err(err) = server.run(
                    Box::new(crash_handler),
                    &crash_server_shutdown,
                    Some(CRASH_SERVER_STALE_TIMEOUT),
                ) {
                    tracing::warn!(%err, "crash minidumper server loop ended with an error");
                }
            }))
        }
        Err(err) => {
            // NON-FATAL: the FLOOR (post-mortem) path still records a crash. Record + continue.
            tracing::warn!(
                %err,
                socket = %crash_socket,
                "could not bind the crash minidumper socket; the CrashContext-driven minidump path is \
                 unavailable this session — the process-handle-wait post-mortem record (the floor) still \
                 covers a crash (§6.13.6 best-effort)"
            );
            None
        }
    };

    // Fully started: control socket bound, parent watch armed, ring reader open. Take an initial
    // PASSIVE liveness reading through the zero-cooperation reader so the watcher records, at readiness,
    // that it can observe Handshake's published heartbeat from shared memory (the data source the
    // MT-091 freeze probe + the MT-093 survivor store consume). This is a pure seqlock read — no call
    // into / lock against / wait on the writer (§6.13.4). `None` here is not fatal: Handshake may not
    // have published its first heartbeat yet (MT-091 owns the stall/no-heartbeat policy).
    match ring_reader.read_heartbeat() {
        Some(hb) => tracing::info!(
            heartbeat_counter = hb.counter,
            heartbeat_ts_nanos = hb.timestamp_nanos,
            "initial passive liveness reading taken from the diag ring"
        ),
        None => tracing::info!("no heartbeat published yet (Handshake may still be starting)"),
    }

    // Signal readiness (tests assert started-and-staying-alive here) and enter the run loop. The reader
    // is shared into the callback so an in-crate caller / future freeze-probe thread (MT-091) can read
    // liveness without re-opening the map.
    if let Some(cb) = options.on_ready {
        cb();
    }

    // Drive the lifecycle to its terminal reason. This BLOCKS until Shutdown or a recorded abnormal
    // parent death + finalize. The `ring_reader` is held live across this whole window so the freeze
    // probe (MT-091) and survivor store (MT-093) can read Handshake's last-published state even while
    // the writer is frozen.
    let reason = run_lifecycle(&state, &run, options.lifecycle);
    tracing::info!(?reason, "lifecycle ended");

    // Persist the survivor record next to the ring (a sibling JSON file). MT-093 forwards it to the FR;
    // here we durably write the lifecycle facts so the evidence survives even if nothing else runs.
    let record = build_survivor_record(&config.session_id, config.parent_pid, &state, reason);
    if let Err(err) = persist_survivor_record(&config.ring_path, &config.session_id, &record) {
        // A persist failure is logged but does not change the exit class — the lifecycle still ended
        // correctly; the record write is best-effort durable evidence.
        tracing::warn!(%err, "failed to persist survivor record");
    }

    // Surface the freeze evidence the poll thread accumulated (MT-093 will persist it durably; here it is
    // logged so a session that observed a freeze is visible even before MT-093 lands).
    if freeze_status.freeze_ever_confirmed() {
        tracing::warn!(
            latest = ?freeze_status.latest(),
            "a freeze was CONFIRMED during this session (§6.13.5); MT-093 owns the durable survivor capture"
        );
    }

    // MT-092: CRASH RECORD decision (§6.13.6 + §6.13 clean-shutdown rule). Two outcomes produce a crash
    // record; a CLEAN shutdown produces NEITHER (RISK-012-2):
    //
    //   (a) RICH: a `CrashContext` arrived and the minidumper server wrote an out-of-process minidump
    //       (`crash_captured` latched). Write a typed crash record NAMING the local dump file.
    //   (b) FLOOR: the parent died ABNORMALLY (the MT-089 `abnormal_parent_exit` signal) with NO
    //       CrashContext (a hard kill delivers none). Write a best-effort post-mortem crash record (exit
    //       code + last heartbeat/events) — no minidump (impossible post-mortem without the client).
    //
    // A clean Shutdown (`state.parent_exit_abnormal()` is false) writes NO crash record + NO minidump —
    // the §6.13 clean-shutdown rule (AC-012-2). The two paths are mutually exclusive here: if a rich
    // minidump was captured we do NOT also write a floor record for the same crash.
    let last_heartbeat = ring_reader.read_heartbeat();
    let last_events = ring_reader.read_last_events(ring_reader.capacity().min(64));
    let survivor_events = last_events.ordinary_events();
    if crash_captured.load(Ordering::SeqCst) {
        // (a) RICH: a CrashContext-driven out-of-process minidump was written. Record it.
        let faulting_thread_id = crash_thread_id.load(Ordering::SeqCst);
        let crash = CrashRecord::with_minidump_with_event_count(
            &config.session_id,
            config.parent_pid,
            faulting_thread_id,
            minidump_path.clone(),
            last_heartbeat,
            last_events.count(),
        );
        match persist_crash_record(Path::new(&config.ring_path), &crash) {
            Ok(path) => tracing::warn!(
                diag_event_code = handshake_diag_ring::DiagEventCode::CrashDetected.as_u16(),
                minidump_path = %minidump_path.display(),
                record_path = %path.display(),
                faulting_thread_id,
                "CRASH CAPTURED — out-of-process minidump written (§6.13.6) + typed crash record persisted"
            ),
            Err(err) => tracing::warn!(%err, "failed to persist the crash record"),
        }
        // MT-093 (§6.13.7 / AC-013-1): ALSO persist the crash as a DURABLE survivor record in the survivor
        // store, so the next recovery (this session's recovery edge, or — after the process exits — the
        // NEXT Palmistry instance's startup drain) forwards it to the Tier-1 Flight Recorder. The store
        // record reuses the crash record's typed fields (minidump path is a LOCAL reference only).
        put_crash_survivor(
            &survivor_store,
            &crash,
            &survivor_events,
            signing_bootstrap.as_deref(),
            state.parent_exit_code(),
            SurvivorMinidumpStatus::Written,
            child_registry.snapshot(),
        );
    } else if state.parent_exit_abnormal() {
        // (b) FLOOR: abnormal parent death, no CrashContext — best-effort post-mortem record. Surface a
        // crash-socket write error if one occurred so a missed RICH dump is visible.
        let mut minidump_status = SurvivorMinidumpStatus::NotRequested;
        if let Ok(slot) = crash_write_error.lock() {
            if let Some(err) = slot.as_ref() {
                minidump_status = SurvivorMinidumpStatus::FailedWhileRunning;
                tracing::warn!(error = %err, "the crash minidumper server reported a dump-write error");
            }
        }
        let crash = CrashRecord::post_mortem_with_event_count(
            &config.session_id,
            config.parent_pid,
            state.parent_exit_code(),
            last_heartbeat,
            last_events.count(),
        );
        match persist_crash_record(Path::new(&config.ring_path), &crash) {
            Ok(path) => tracing::warn!(
                diag_event_code = handshake_diag_ring::DiagEventCode::CrashDetected.as_u16(),
                exit_code = ?state.parent_exit_code(),
                record_path = %path.display(),
                "CRASH RECORDED (post-mortem, no CrashContext — hard kill / abrupt exit); a full minidump \
                 needs the CrashContext path (§6.13.6 floor)"
            ),
            Err(err) => tracing::warn!(%err, "failed to persist the post-mortem crash record"),
        }
        // MT-093: also persist the post-mortem crash as a durable survivor record (forwarded by the next
        // recovery / the next Palmistry instance's startup drain).
        put_crash_survivor(
            &survivor_store,
            &crash,
            &survivor_events,
            signing_bootstrap.as_deref(),
            state.parent_exit_code(),
            minidump_status,
            child_registry.snapshot(),
        );
    } else {
        // CLEAN shutdown: NO crash record, NO minidump (§6.13 clean-shutdown rule, AC-012-2). The crash
        // server never wrote a dump (no CrashContext arrived) and the exit was not abnormal, so there is
        // nothing to write and nothing to clean up.
        tracing::debug!("clean shutdown — no crash record or minidump written (§6.13)");
        #[cfg(windows)]
        if reason == lifecycle::ExitReason::CleanShutdown {
            if let Err(error) = p8b_shutdown_receipt::write_shutdown_receipt(&config, &last_events)
            {
                tracing::warn!(kind = ?error.kind(), "P8b shutdown receipt unavailable");
            }
        }
    }

    // Tear down: `run` is already false (set by run_lifecycle). The parent-watch thread observes it and
    // returns; the freeze-poll thread observes it on its next sleep boundary; the control thread is woken
    // by `run` going false on its next accept boundary. We join the watch + freeze threads (bounded) and
    // detach the control thread (its blocking accept may outlive us harmlessly — the process is exiting).
    let _ = watch_handle.join();
    let _ = freeze_handle.join();
    let _ = child_stall_handle.join();
    // SIGNAL the crash server to stop (its flag is INVERTED vs `run`: minidumper stops when its flag is
    // `true`), then join it (bounded). The server loop re-checks the flag every ~10ms, so it returns
    // promptly. If it already exited after writing a dump, the flag is moot and the join is immediate.
    crash_shutdown.store(true, Ordering::SeqCst);
    if let Some(handle) = crash_handle {
        let _ = handle.join();
    }
    drop(control_handle); // detached; the process exit closes the socket.
    drop(ring_reader); // unmap the diag ring; the watcher no longer needs Handshake's published state.

    Ok(())
}

// NOTE (MT-092/MT-094 remediation): `crash_socket_path` MOVED to the LIBRARY crate
// (`palmistry::crash_capture::crash_socket_path`) so the handshake-native launcher's mirrored
// derivation can be pinned EQUAL by a cross-crate wire test. The binary imports it via the
// `crash_capture` re-use below (see `run_watcher`).

/// Why the control accept loop terminated. Returned to the loop's `on_exit` callback so the caller owns
/// the side effects (request a shutdown, record a fault) instead of the loop hard-coding them — which is
/// what makes the loop unit-testable without a real socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlLoopExit {
    /// A `Shutdown` control message resolved the connection: begin a clean exit.
    Shutdown,
    /// The shared `run` flag was cleared (the lifecycle ended for another reason); stop accepting.
    RunCleared,
    /// `CONTROL_ERROR_CEILING` consecutive accept/read errors occurred: the listener is presumed
    /// unrecoverable, so the loop STOPS rather than busy-spinning forever.
    ErrorCeiling {
        /// The consecutive-error count that tripped the ceiling.
        consecutive_errors: u32,
    },
}

/// The control accept loop, factored out of `run_watcher` so the error/backoff behavior is unit-testable
/// without a real socket (see the `#[cfg(test)]` `control_loop_*` tests). It repeatedly calls
/// `serve_once` (which accepts one connection and serves it) while `run` is set:
///
/// - `Ok(Shutdown)` => exit via [`ControlLoopExit::Shutdown`].
/// - `Ok(Continue)` => the peer disconnected without a Shutdown; loop and accept again. Resets the
///   consecutive-error counter.
/// - `Err(_)` => an accept/read error must NOT crash the watcher AND must NOT busy-spin (the bug this
///   guards): sleep `backoff` (which also bounds the retry rate and the log rate), re-check `run`, and
///   retry. After `error_ceiling` consecutive errors the loop gives up via
///   [`ControlLoopExit::ErrorCeiling`] instead of spinning forever.
///
/// The `run` flag is re-checked after every error sleep so a clean shutdown still breaks promptly.
fn run_control_loop<S, E>(
    serve_once: &mut S,
    run: &AtomicBool,
    backoff: Duration,
    error_ceiling: u32,
    on_exit: E,
) where
    S: FnMut() -> std::io::Result<ControlOutcome>,
    E: FnOnce(ControlLoopExit),
{
    let mut consecutive_errors: u32 = 0;
    let reason = loop {
        if !run.load(Ordering::SeqCst) {
            break ControlLoopExit::RunCleared;
        }
        match serve_once() {
            Ok(ControlOutcome::Shutdown) => break ControlLoopExit::Shutdown,
            Ok(ControlOutcome::Continue) => {
                // Peer disconnected without a Shutdown; a successful accept clears the error streak.
                consecutive_errors = 0;
                continue;
            }
            Err(err) => {
                consecutive_errors += 1;
                // BOUNDED backoff: never busy-spin on a persistent accept fault (CPU/log hog while
                // Handshake is up — HBR-QUIET). Re-check `run` after sleeping so a clean shutdown breaks.
                tracing::warn!(
                    %err,
                    consecutive_errors,
                    "control connection error; backing off before retry"
                );
                if consecutive_errors >= error_ceiling {
                    break ControlLoopExit::ErrorCeiling { consecutive_errors };
                }
                std::thread::sleep(backoff);
                if !run.load(Ordering::SeqCst) {
                    break ControlLoopExit::RunCleared;
                }
                continue;
            }
        }
    };
    on_exit(reason);
}

/// Write the survivor record as a JSON sibling of the ring file: `<ring_dir>/palmistry-survivor-<session>.json`.
/// A numeric/typed record only (no project content). MT-093 reads + forwards it.
fn persist_survivor_record(
    ring_path: &str,
    session_id: &str,
    record: &lifecycle::SurvivorRecord,
) -> std::io::Result<()> {
    let ring = Path::new(ring_path);
    let dir = ring.parent().unwrap_or_else(|| Path::new("."));
    let safe: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let out = dir.join(format!("palmistry-survivor-{safe}.json"));
    let json = serde_json::to_string_pretty(record).map_err(std::io::Error::other)?;
    std::fs::write(&out, json)?;
    tracing::info!(path = %out.display(), "survivor record persisted");
    Ok(())
}

#[cfg(test)]
mod control_loop_tests {
    //! Regression coverage for the control-thread accept-error path (the perf-lens must-fix): a
    //! persistent accept error must NOT busy-spin the control thread (no sleep => 100% CPU + unbounded
    //! log flood while Handshake is up). These tests drive `run_control_loop` directly with a fake
    //! `serve_once` so the error/backoff/ceiling behavior is provable without a real socket.

    use super::*;
    use std::time::Instant;

    /// A persistent accept error must (a) NOT spin unboundedly — it sleeps the bounded backoff between
    /// retries, and (b) eventually give up at the consecutive-error ceiling instead of looping forever.
    /// Without the fix this loop never sleeps and never breaks, so this test would hang / spin.
    #[test]
    fn persistent_accept_error_backs_off_and_hits_ceiling_instead_of_spinning() {
        let run = AtomicBool::new(true);
        let calls = std::cell::Cell::new(0u32);
        let mut serve_once = || -> std::io::Result<ControlOutcome> {
            calls.set(calls.get() + 1);
            Err(std::io::Error::other("persistent accept fault"))
        };

        let ceiling: u32 = 8;
        let backoff = Duration::from_millis(5);
        let exit = std::cell::Cell::new(None);
        let start = Instant::now();
        run_control_loop(&mut serve_once, &run, backoff, ceiling, |reason| {
            exit.set(Some(reason));
        });
        let elapsed = start.elapsed();

        // It STOPPED (did not spin forever) and reported the ceiling.
        assert_eq!(
            exit.get(),
            Some(ControlLoopExit::ErrorCeiling {
                consecutive_errors: ceiling
            }),
            "a persistent accept error must escalate to the ceiling, not spin forever"
        );
        // It called serve_once exactly `ceiling` times (one per consecutive error), proving a bounded
        // retry count rather than an unbounded busy-spin.
        assert_eq!(
            calls.get(),
            ceiling,
            "exactly one retry per consecutive error up to the ceiling"
        );
        // It actually SLEPT between retries: with (ceiling - 1) backoff sleeps of `backoff` each, the
        // wall-clock must be at least roughly that. This is the anti-busy-spin guard: a no-sleep loop
        // would finish in microseconds. (The last error trips the ceiling BEFORE sleeping.)
        let min_expected = backoff * (ceiling - 1);
        assert!(
            elapsed >= min_expected,
            "the error path must back off (sleep) between retries — elapsed {elapsed:?} < expected \
             >= {min_expected:?}; a busy-spin would return near-instantly"
        );
    }

    /// A clean shutdown (the `run` flag cleared by the lifecycle) must break the loop PROMPTLY even while
    /// accept errors are occurring — the backoff sleep re-checks `run`, so teardown is not blocked.
    #[test]
    fn run_cleared_during_error_backoff_breaks_promptly() {
        let run = Arc::new(AtomicBool::new(true));
        let run_in_loop = Arc::clone(&run);
        // Clear `run` on the 3rd call so the loop observes it after the backoff sleep and breaks.
        let calls = std::cell::Cell::new(0u32);
        let mut serve_once = || -> std::io::Result<ControlOutcome> {
            let n = calls.get() + 1;
            calls.set(n);
            if n >= 3 {
                run_in_loop.store(false, Ordering::SeqCst);
            }
            Err(std::io::Error::other("transient accept fault"))
        };

        let exit = std::cell::Cell::new(None);
        // A high ceiling so the RunCleared path is what ends the loop, not the ceiling.
        run_control_loop(
            &mut serve_once,
            &run,
            Duration::from_millis(1),
            10_000,
            |reason| exit.set(Some(reason)),
        );

        assert_eq!(
            exit.get(),
            Some(ControlLoopExit::RunCleared),
            "a cleared run flag must break the error-backoff loop promptly (clean shutdown)"
        );
        assert!(
            calls.get() <= 4,
            "the loop must stop within a retry of the run flag clearing"
        );
    }

    /// A `Shutdown` outcome exits the loop with `Shutdown`, and a `Continue` (peer disconnect) resets the
    /// consecutive-error streak so an intermittent error does not creep toward the ceiling.
    #[test]
    fn shutdown_exits_and_success_resets_error_streak() {
        let run = AtomicBool::new(true);
        // Sequence: Err, Err, Continue (resets streak), Err, Shutdown.
        let step = std::cell::Cell::new(0u32);
        let mut serve_once = || -> std::io::Result<ControlOutcome> {
            let s = step.get();
            step.set(s + 1);
            match s {
                0 | 1 | 3 => Err(std::io::Error::other("blip")),
                2 => Ok(ControlOutcome::Continue),
                _ => Ok(ControlOutcome::Shutdown),
            }
        };

        let exit = std::cell::Cell::new(None);
        // Ceiling of 3: if the Continue did NOT reset the streak, the 2 pre-Continue errors + the 1
        // post-Continue error would trip the ceiling before the Shutdown. The reset is what lets Shutdown
        // win — proving the streak resets on success.
        run_control_loop(
            &mut serve_once,
            &run,
            Duration::from_millis(1),
            3,
            |reason| exit.set(Some(reason)),
        );

        assert_eq!(
            exit.get(),
            Some(ControlLoopExit::Shutdown),
            "a successful Continue must reset the error streak so a later Shutdown still wins"
        );
    }
}

#[cfg(test)]
mod survivor_producer_tests {
    use super::*;
    use handshake_diag_ring::{
        ring::DiagRingWriterV2, schema::DiagEventV2, DiagEvent, DiagEventCode, DiagPhase,
        DiagSeverity,
    };
    use std::time::Instant;
    use survivor_store::{assert_typed_allowlist, SurvivorRecordKind, MAX_SURVIVOR_EVENTS};

    struct TestDirectory(PathBuf);

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct SnapshotFixture {
        _writer: DiagRingWriterV2,
        reader: Arc<WatcherRingReader>,
        store: Arc<Mutex<SurvivorStore>>,
        expected: Vec<DiagEvent>,
        directory: TestDirectory,
    }

    impl SnapshotFixture {
        fn new() -> Self {
            let directory = TestDirectory(std::env::temp_dir().join(format!(
                "palmistry-survivor-producer-{}", uuid::Uuid::now_v7()
            )));
            std::fs::create_dir_all(&directory.0).unwrap();
            let path = directory.0.join("events.ring");
            let nonce = [0x55; 16];
            let writer = DiagRingWriterV2::create(&path, 128, nonce).unwrap();
            writer.write_heartbeat(7, 11);
            let mut expected = Vec::new();
            for sequence in 0..96 {
                let mut event = DiagEvent::generic(
                    DiagEventCode::Other, DiagPhase::End, DiagSeverity::Info, 0,
                    sequence, 0x4755_4900_0000_0008, 3, 0, sequence,
                );
                match sequence % 16 {
                    0 => {
                        assert!(writer.write(DiagEventV2::behavior_observation(
                            sequence, 7, 13, nonce, [0xa7; 32],
                        )));
                        continue;
                    }
                    1 => event.phase_marker = u8::MAX,
                    2 => event.severity = u8::MAX,
                    3 => event._reserved = [1; 4],
                    _ => {
                        if sequence >= 32 {
                            expected.push(event);
                        }
                    }
                }
                assert!(writer.write(DiagEventV2::ordinary(event).unwrap()));
            }
            expected.reverse();
            let reader = Arc::new(WatcherRingReader::V2(
                PalmistryRingReaderV2::open(&path, nonce).unwrap(),
            ));
            let store = Arc::new(Mutex::new(
                SurvivorStore::open(directory.0.join("survivors")).unwrap(),
            ));
            Self { _writer: writer, reader, store, expected, directory }
        }

        fn wait_for_record(&self, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if self.store.try_lock().is_ok_and(|store| !store.records().is_empty()) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            false
        }

        fn assert_persisted_snapshot(&self, kind: SurvivorRecordKind) {
            let reopened = SurvivorStore::open(self.directory.0.join("survivors")).unwrap();
            assert_eq!(reopened.records().len(), 1);
            let record = &reopened.records()[0].record;
            assert_eq!(record.kind, kind);
            assert_eq!(record.schema_version, survivor_store::SURVIVOR_SCHEMA_VERSION);
            assert_eq!(record.session_id, "snapshot-session");
            assert_eq!(record.process_id, 1234);
            assert_eq!(record.last_event_count as usize, MAX_SURVIVOR_EVENTS);
            assert_eq!(record.last_events, self.expected);
            assert_eq!(record.last_events.len(), 48);
            assert!(record.last_events.len() <= MAX_SURVIVOR_EVENTS);
            assert!(!record.forwarded);
            assert_typed_allowlist(record).unwrap();
            let json = serde_json::to_value(record).unwrap();
            for event in json["last_events"].as_array().unwrap() {
                assert!(event.get("correlation_hmac").is_none());
                assert!(event.get("launch_nonce").is_none());
            }
            if kind == SurvivorRecordKind::ChildStall {
                assert_eq!(record.child_process_id, Some(5678));
                assert_eq!(record.child_session_id, Some(42));
                assert_eq!(record.last_progress_counter, Some(9));
            }
        }
    }

    struct PollThread {
        run: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl PollThread {
        fn finish(mut self) {
            self.run.store(false, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_secs(2);
            let handle = self.handle.as_ref().unwrap();
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(handle.is_finished(), "owned poll thread did not settle before deadline");
            self.handle.take().unwrap().join().unwrap();
        }
    }

    impl Drop for PollThread {
        fn drop(&mut self) {
            self.run.store(false, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let deadline = Instant::now() + Duration::from_secs(2);
                while !handle.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                if handle.is_finished() {
                    let _ = handle.join();
                }
            }
        }
    }

    fn test_signer() -> control::WatcherSigningBootstrap {
        let session_id = uuid::Uuid::from_u128(1);
        control::WatcherSigningBootstrap::from_private_seed(
            control::WatcherSigningIdentity {
                protocol_version: 1,
                session_id,
                process_instance_id: uuid::Uuid::from_u128(2),
                parent_pid: 1234,
                watcher_pid: std::process::id(),
                ring_version: 2,
                record_size: 120,
                launch_nonce: [0x55; 16],
                runtime_instance_schema_id: cli::RUNTIME_INSTANCE_SCHEMA_ID.to_owned(),
                runtime_instance_id: session_id,
                runtime_host_scope_id: "this-host".to_owned(),
                runtime_lease_protocol: cli::RUNTIME_LEASE_PROTOCOL.to_owned(),
                runtime_lease_address: std::net::Ipv4Addr::LOCALHOST.into(),
                runtime_lease_port: 1,
                parent_os_creation_time_100ns: 42,
            },
            zeroize::Zeroizing::new(vec![7; 32]),
        )
        .unwrap()
    }

    /// Reads the one report as the app and the backend do: the name from the index, the signature over the keys in the
    /// order of the file.
    fn assert_signed_report_of_a_freeze(survivors: &Path, signer: &control::WatcherSigningBootstrap) {
        use ed25519_dalek::{Signature, VerifyingKey};
        use palmistry_control_protocol::{SurvivorReport, SurvivorReportKind, SURVIVOR_INDEX_FILE_NAME};

        let index = std::fs::read_to_string(survivors.join(SURVIVOR_INDEX_FILE_NAME)).unwrap();
        let name = index.trim_end();
        let report: SurvivorReport =
            serde_json::from_slice(&std::fs::read(survivors.join(name)).unwrap()).unwrap();
        assert_eq!(name, report.file_name());
        assert_eq!(report.kind, SurvivorReportKind::GuiFreeze);
        assert!(report.os_hung_window_confirmed && report.heartbeat_stale_ms.is_some());
        let proof: Vec<u8> = (0..report.source_proof.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&report.source_proof[at..at + 2], 16).unwrap())
            .collect();
        let proof: [u8; 64] = proof.try_into().unwrap();
        let signed = serde_json::to_vec(&SurvivorReport { source_proof: String::new(), ..report }).unwrap();
        VerifyingKey::from_bytes(&signer.public_verifier())
            .unwrap()
            .verify_strict(&signed, &Signature::from_bytes(&proof))
            .unwrap();
    }

    #[test]
    fn freeze_poll_persists_bounded_ordinary_events() {
        let fixture = SnapshotFixture::new();
        let signer = Arc::new(test_signer());
        let run = Arc::new(AtomicBool::new(true));
        let handle = spawn_freeze_poll(
            FreezeDetector::new(),
            Arc::clone(&fixture.reader),
            Box::new(hung_window_probe::FakeHungWindowProbe::new(
                hung_window_probe::ProbeResult::NotResponding,
            )),
            Arc::new(FreezeStatus::default()), Arc::clone(&run), Duration::from_millis(5),
            "snapshot-session".to_owned(), 1234, Arc::clone(&fixture.store),
            Arc::new(FrForwarder::for_existing_fr(String::new())),
            Some(Arc::clone(&signer)),
        );
        let poll = PollThread { run, handle: Some(handle) };
        let recorded = fixture.wait_for_record(
            freeze_detect::FREEZE_THRESHOLD + Duration::from_secs(3),
        );
        poll.finish();
        assert!(recorded, "freeze producer did not persist before deadline");
        fixture.assert_persisted_snapshot(SurvivorRecordKind::Freeze);
        if cfg!(windows) {
            assert_signed_report_of_a_freeze(&fixture.directory.0.join("survivors"), &signer);
        }
    }

    /// A hung start gives one local record of its own kind, and no signed report: the only kind the backend
    /// knows for a silent window is a freeze, which this is not.
    #[test]
    fn start_stall_persists_its_own_kind_and_no_freeze_report() {
        let fixture = SnapshotFixture::new();
        fixture._writer.write_heartbeat(0, 0);
        let run = Arc::new(AtomicBool::new(true));
        let status = Arc::new(FreezeStatus::default());
        let handle = spawn_freeze_poll(
            FreezeDetector::new().with_start_limit(Duration::from_millis(50)),
            Arc::clone(&fixture.reader),
            Box::new(hung_window_probe::FakeHungWindowProbe::new(
                hung_window_probe::ProbeResult::NotResponding,
            )),
            Arc::clone(&status), Arc::clone(&run), Duration::from_millis(5),
            "snapshot-session".to_owned(), 1234, Arc::clone(&fixture.store),
            Arc::new(FrForwarder::for_existing_fr(String::new())),
            Some(Arc::new(test_signer())),
        );
        let poll = PollThread { run, handle: Some(handle) };
        let recorded = fixture.wait_for_record(Duration::from_secs(3));
        poll.finish();
        assert!(recorded, "stalled start did not persist before deadline");
        fixture.assert_persisted_snapshot(SurvivorRecordKind::StartStall);
        assert!(!status.freeze_ever_confirmed());
        let index = palmistry_control_protocol::SURVIVOR_INDEX_FILE_NAME;
        assert!(!fixture.directory.0.join("survivors").join(index).exists());
    }

    struct AliveChild;

    impl child_registry::ChildProcessProbe for AliveChild {
        fn state(&self) -> child_stall::ChildProcessState {
            child_stall::ChildProcessState::Alive
        }
    }

    #[test]
    fn child_stall_poll_persists_bounded_ordinary_events() {
        let fixture = SnapshotFixture::new();
        let progress = fixture.directory.0.join("child-progress");
        std::fs::write(&progress, "9").unwrap();
        let registry = Arc::new(child_registry::ChildRegistry::new(
            Arc::new(|_| Box::new(AliveChild)),
        ));
        registry.register_file_child(
            5678, 42, progress, Duration::from_millis(5), Instant::now(),
        ).unwrap();
        let run = Arc::new(AtomicBool::new(true));
        let handle = spawn_child_stall_poll(
            registry, Arc::clone(&fixture.reader), Arc::clone(&run), Duration::from_millis(5),
            "snapshot-session".to_owned(), 1234, Arc::clone(&fixture.store),
        );
        let poll = PollThread { run, handle: Some(handle) };
        let recorded = fixture.wait_for_record(Duration::from_secs(3));
        poll.finish();
        assert!(recorded, "child-stall producer did not persist before deadline");
        fixture.assert_persisted_snapshot(SurvivorRecordKind::ChildStall);
    }
}
