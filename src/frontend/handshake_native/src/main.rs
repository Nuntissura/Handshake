// WP-KERNEL-011 Handshake native GUI — binary entrypoint (thin; logic lives in the lib).
// Opens a real native wgpu window (no webview/Tauri/Electron) and runs the egui shell.

use handshake_native::app::{log_startup_step, HandshakeApp};
use handshake_native::diagnostics;
use handshake_native::diagnostics::gui_events::{
    record_gui_observation, GuiDiagnosticOperation, GuiDiagnosticPhase,
};
use handshake_native::installer;
use handshake_native::quiet_mode::focus_guard;

// WP-KERNEL-012 MT-092 (CLIENT side of §6.13.6 crash detection). handshake-native is the CLIENT in the
// Embark out-of-process crash pipeline; Palmistry (the separate watcher process) is the SERVER/writer.
//
// HOW THE CLIENT FINDS THE SOCKET (MT-092/MT-094 remediation): in PRODUCTION the crash-socket path is
// DERIVED, not injected — `diagnostics::crash_socket_path(control_socket)` mirrors palmistry's exact
// derivation rule (pinned equal by a cross-crate wire test), and `main()` arms the client AFTER the
// MT-094 launcher has spawned Palmistry (whose crash server binds that same derived path). This env var
// is an explicit OVERRIDE seam only (tests / operator config): when set, it wins over the derivation
// and the client connects EARLY at handler-install time. It is set by no production code path.
//
// When no client is armed (no watcher this run), the crash-handler is still installed but its callback
// no-ops the dump request — the MT-083 in-process panic hook + Palmistry's post-mortem floor still
// cover the death modes.
const ENV_CRASH_SOCKET: &str = "HANDSHAKE_CRASH_SOCK";

/// The process-global MT-092 minidumper CLIENT slot. The OS exception handler is installed EARLY in
/// `main()` (so a startup crash is covered), but in production the crash socket only EXISTS after the
/// MT-094 launcher spawns Palmistry (whose crash server binds the derived path) — so the client is
/// armed LATE via [`arm_crash_client_late`] and the crash callback reads THIS slot at crash time.
/// `OnceLock` is the right primitive for a compromised-context read: `get()` after initialization is a
/// lock-free atomic load (no mutex a dead thread could hold).
static CRASH_CLIENT: std::sync::OnceLock<std::sync::Arc<minidumper::Client>> =
    std::sync::OnceLock::new();

/// The minidumper user-message kind the CLIENT uses to report the faulting thread id to Palmistry ahead
/// of the dump request (mirrors `palmistry::crash_capture::MSG_KIND_FAULTING_THREAD_ID`). minidumper does
/// not surface the CrashContext thread id to the server handler, so the client sends it as a typed 8-byte
/// LE u64 user message (never text) so Palmistry's typed crash record can name the thread.
const MSG_KIND_FAULTING_THREAD_ID: u32 = 1;

/// The minidumper user-message kind the CLIENT's keep-alive thread sends (mirrors
/// `palmistry::crash_capture::MSG_KIND_KEEPALIVE`). Empty payload; Palmistry ignores its content. Any
/// message refreshes the server's per-connection `last_update`, so the connection is never reaped as
/// stale while this process is alive.
const MSG_KIND_KEEPALIVE: u32 = 2;

/// Interval between client keep-alive messages. Palmistry's crash server reaps a connection that has
/// been silent for `palmistry::crash_capture::CRASH_SERVER_STALE_TIMEOUT` (2 s); 500 ms leaves four
/// keep-alives per stale window.
const CRASH_CLIENT_KEEPALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// The running keep-alive thread for the armed [`CRASH_CLIENT`] (at most one per process). Only
/// [`arm_crash_client`] and [`stop_crash_client_keepalive`] touch this; the crash callback never does.
static CRASH_KEEPALIVE: std::sync::Mutex<Option<CrashClientKeepAlive>> = std::sync::Mutex::new(None);

/// A dedicated thread that keeps the minidumper client connection alive (MT-092).
///
/// minidumper 0.10.1 `Server::run` drops any client connection that has sent nothing for its
/// `stale_timeout`. The client is armed once at startup and is otherwise silent until a crash, so
/// without this thread a crash more than about 2 s after arming would find its connection closed and
/// no dump would be written.
///
/// The thread sends a user message (`Client::send_message`), not `Client::ping`. `ping` sends and then
/// blocks in `recv` for the PONG on the same socket that `request_dump` reads its CRASH_ACK from; a
/// ping in flight at crash time could take the crash ACK (leaving the crash path blocked) or hand the
/// PONG to the crash path (making `request_dump` fail early). `send_message` never reads, and
/// minidumper documents it as callable from multiple threads with each message sent whole. The crash
/// callback therefore never waits on this thread or on any lock it holds.
struct CrashClientKeepAlive {
    stop: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    thread: std::thread::JoinHandle<()>,
}

impl CrashClientKeepAlive {
    fn start(client: std::sync::Arc<minidumper::Client>) -> std::io::Result<Self> {
        let stop = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let thread_stop = std::sync::Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("hsk-crash-keepalive".to_owned())
            .spawn(move || {
                let (lock, cvar) = &*thread_stop;
                loop {
                    let Ok(guard) = lock.lock() else { return };
                    let Ok((stopped, _)) = cvar.wait_timeout_while(
                        guard,
                        CRASH_CLIENT_KEEPALIVE_INTERVAL,
                        |stopped| !*stopped,
                    ) else {
                        return;
                    };
                    if *stopped {
                        return;
                    }
                    drop(stopped);
                    if let Err(err) = client.send_message(MSG_KIND_KEEPALIVE, []) {
                        // The server closed the connection (Palmistry shut down, or it already wrote
                        // this session's dump). Nothing is left to keep alive.
                        tracing::debug!(%err, "MT-092 crash client keep-alive stopped: connection closed");
                        return;
                    }
                }
            })?;
        Ok(Self { stop, thread })
    }

    fn stop(self) {
        let (lock, cvar) = &*self.stop;
        if let Ok(mut stopped) = lock.lock() {
            *stopped = true;
        }
        cvar.notify_all();
        let _ = self.thread.join();
    }
}

/// Store `client` as the process crash client and start its keep-alive thread. Returns false (and
/// drops `client`) if a client is already armed.
fn arm_crash_client(client: minidumper::Client) -> bool {
    let client = std::sync::Arc::new(client);
    if CRASH_CLIENT.set(std::sync::Arc::clone(&client)).is_err() {
        return false;
    }
    match CrashClientKeepAlive::start(client) {
        Ok(keepalive) => {
            if let Ok(mut slot) = CRASH_KEEPALIVE.lock() {
                *slot = Some(keepalive);
            }
        }
        Err(err) => tracing::warn!(
            %err,
            "MT-092 could not start the crash client keep-alive thread; Palmistry will drop the idle \
             connection after its stale timeout and a later crash falls back to the post-mortem record"
        ),
    }
    true
}

/// Stop and join the crash client keep-alive thread. Called after the GUI has exited (the Palmistry
/// Shutdown has already been sent). Bounded: the thread only waits on its condvar or sends one short
/// message.
fn stop_crash_client_keepalive() {
    let keepalive = CRASH_KEEPALIVE.lock().ok().and_then(|mut slot| slot.take());
    if let Some(keepalive) = keepalive {
        keepalive.stop();
    }
}

/// minidumper binds an AF_UNIX socket whose path must fit `sockaddr_un.sun_path` (108 bytes including
/// the terminating NUL) on every platform it supports.
const CRASH_SOCKET_PATH_MAX_BYTES: usize = 107;

/// Reject a crash-socket path that cannot fit `sun_path`, with a message that names the cause.
fn check_crash_socket_path(crash_socket: &str) -> Result<(), String> {
    let len = crash_socket.len();
    if len > CRASH_SOCKET_PATH_MAX_BYTES {
        Err(format!(
            "crash socket path is {len} bytes; AF_UNIX sun_path allows at most \
             {CRASH_SOCKET_PATH_MAX_BYTES} (shorten TMP/TEMP)"
        ))
    } else {
        Ok(())
    }
}

/// MT-031 single-installer self-check. `--self-check` proves, on the installed machine, that the
/// single-installer bundle is self-contained (HBR-STOP): it verifies every required bundled asset
/// relative to the running exe, prints a machine-readable JSON verdict, and exits 0 (all present) or 1
/// (a required asset is missing) WITHOUT starting the egui event loop, opening a window, or touching
/// the backend's embedded SurrealDB store — so it is safe in a minimal/headless CI sandbox.
/// `--version` / `--help` are the standard
/// headless-launch smokes the build proof uses to assert the single binary actually runs.
///
/// Returns `Some(exit_code)` when a flag was handled (caller should exit with it); `None` to fall
/// through to the normal GUI launch.
fn handle_cli_flags() -> Option<i32> {
    // Skip argv[0] (the program path). Only the first recognised flag is acted on.
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--self-check" => {
                let (json, code) = installer::run_self_check();
                println!("{json}");
                return Some(code);
            }
            "--version" | "-V" => {
                println!(
                    "handshake-native {} (build {})",
                    env!("HANDSHAKE_NATIVE_VERSION"),
                    env!("HANDSHAKE_BUILD_DATE"),
                );
                return Some(0);
            }
            "--help" | "-h" => {
                println!(
                    "handshake-native {}\n\nUSAGE:\n  handshake-native [FLAGS]\n\nFLAGS:\n  \
                     --self-check   Verify the installed single-installer bundle is self-contained and exit\n  \
                     --version, -V  Print version and exit\n  --help, -h     Print this help and exit\n\n\
                     With no flags, launches the native work-surface shell.",
                    env!("HANDSHAKE_NATIVE_VERSION"),
                );
                return Some(0);
            }
            // WP-KERNEL-012 MT-092 (AC-012-4 proof seam): a HEADLESS, in-process end-to-end check that
            // the crash-handler install + its callback genuinely signal a minidumper client and a dump is
            // written OUT-OF-PROCESS — WITHOUT crashing this process (uses crash-handler's
            // `simulate_exception` test seam). It stands up a minidumper SERVER on its OWN thread in this
            // same process on a temp socket, installs the crash-handler pointed at that socket, fires a
            // simulated exception, and asserts a real minidump file was written + the callback ran. Prints
            // a machine-readable JSON verdict and exits 0 (ok) / 1 (failed). No GUI, no event loop, no
            // embedded SurrealDB store — safe in a headless sandbox. This is the SAME "drive the compiled binary" proof
            // shape MT-089 uses (the binary's items are not importable by tests/).
            "--crash-client-selftest" => {
                let (json, code) = run_crash_client_selftest();
                println!("{json}");
                return Some(code);
            }
            // WP-KERNEL-012 MT-092 (AC-012-1/AC-012-4 proof seam): drive the PRODUCTION client path
            // against an already running Palmistry crash server: install the OS handler with the shipped
            // `make_crash_event`, arm the shipped `CRASH_CLIENT` slot + keep-alive through
            // `arm_crash_client_late`, stay idle for `<idle_ms>`, then fire `simulate_exception` (the
            // crash-handler test seam; this process does not die). Prints a JSON verdict; exit 0 only if
            // the callback reported the out-of-process dump as handled.
            "--crash-client-armed-probe" => {
                let rest: Vec<String> = std::env::args().skip(2).collect();
                let (json, code) = run_crash_client_armed_probe(&rest);
                println!("{json}");
                return Some(code);
            }
            // Unknown args are ignored (eframe/winit may pass platform args); fall through to GUI.
            _ => {}
        }
    }
    None
}

/// Build the [`crash_handler::CrashEvent`] that, on an unhandled OS exception, signals Palmistry (the
/// minidumper SERVER) to write a minidump of THIS process OUT-OF-PROCESS. The callback does the MINIMUM
/// in the crashing process (§6.13.6): report the faulting thread id, then `request_dump` — the EXTERNAL
/// writer does the heavy dump. The client is read from the process-global [`CRASH_CLIENT`] slot AT
/// CRASH TIME (a lock-free `OnceLock::get`), so a client armed LATE (after the MT-094 launcher brought
/// Palmistry up — [`arm_crash_client_late`]) is used by a handler installed EARLY. If no client was
/// ever armed (no watcher this run) the callback is a no-op dump request that still returns cleanly so
/// the exception propagates to the default handler (the panic/abort path is unaffected; the MT-083
/// panic hook covers the Rust-panic death mode separately).
///
/// SAFETY: `make_crash_event` is `unsafe` because `on_crash` runs in a compromised post-exception
/// context. The callback is written to do as little as possible (an atomic slot read + a single
/// `request_dump` IPC send) per the crash-handler safety guidance — no allocation-heavy work, no locks
/// that could be held by a dead thread (`OnceLock::get` never blocks once set).
#[allow(unsafe_code)]
fn make_crash_event() -> Box<dyn crash_handler::CrashEvent> {
    unsafe {
        crash_handler::make_crash_event(
            |cc: &crash_handler::CrashContext| -> crash_handler::CrashEventResult {
                let handled = match CRASH_CLIENT.get() {
                    Some(client) => {
                        // Report the faulting thread id first (typed 8-byte LE u64, never text) so
                        // Palmistry's crash record can name it, then request the out-of-process dump.
                        // On Windows the CrashContext carries `thread_id`; ship it best-effort.
                        #[cfg(windows)]
                        let tid: u64 = cc.thread_id as u64;
                        #[cfg(not(windows))]
                        let tid: u64 = 0;
                        let _ = client.send_message(MSG_KIND_FAULTING_THREAD_ID, tid.to_le_bytes());
                        // `request_dump` BLOCKS until Palmistry has written the minidump from OUTSIDE this
                        // process (§6.13.6). Returns Ok on a successful out-of-process dump.
                        client.request_dump(cc).is_ok()
                    }
                    // No client armed this run: do not attempt a dump (nothing is listening). Return
                    // not-handled so the default abort/unwind still runs — the death is not swallowed.
                    None => false,
                };
                crash_handler::CrashEventResult::Handled(handled)
            },
        )
    }
}

/// Install the MT-092 CLIENT crash handler EARLY in `main()` (§6.13.6) so even a STARTUP crash is
/// covered. The OS exception handler is attached immediately; the minidumper CLIENT that gives it an
/// out-of-process dump path is normally armed LATER by [`arm_crash_client_late`] (once the MT-094
/// launcher has brought Palmistry — and therefore the derived crash socket — up). If the
/// [`ENV_CRASH_SOCKET`] override seam is set (tests / operator config), the client is connected + armed
/// EARLY right here instead. Returns the attached [`crash_handler::CrashHandler`] (kept alive for the
/// process lifetime) so the OS exception handler stays installed, or `None` if attaching the OS handler
/// failed (logged; non-fatal — the MT-083 panic hook still covers Rust panics).
///
/// This COMPLEMENTS the MT-083 in-process panic hook installed just above: the panic hook catches Rust
/// `panic!`s (an orderly unwind/abort with a backtrace), while THIS catches a hard unhandled OS exception
/// / Windows SEH (an access violation, illegal instruction, stack overflow — a death the Rust panic
/// machinery never sees). Together they cover both death modes (AC-012-7); neither is silently uncovered.
fn install_crash_client() -> Option<crash_handler::CrashHandler> {
    // The explicit OVERRIDE seam (tests / operator config): a supplied socket wins over the production
    // derive-late path and is connected immediately.
    if let Ok(socket) = std::env::var(ENV_CRASH_SOCKET) {
        if !socket.trim().is_empty() {
            match minidumper::Client::with_name(minidumper::SocketName::path(&socket)) {
                Ok(c) => {
                    arm_crash_client(c);
                    tracing::info!(
                        crash_socket = %socket,
                        "MT-092 crash client connected via the {ENV_CRASH_SOCKET} override seam \
                         (out-of-process minidump armed early)"
                    );
                }
                Err(err) => {
                    // The override names a socket nothing is listening on (yet). Non-fatal: the handler
                    // still installs (no-op dump) and the late-arm step may still connect the derived path.
                    tracing::warn!(
                        %err,
                        crash_socket = %socket,
                        "MT-092 crash client could not connect to the {ENV_CRASH_SOCKET} override socket; \
                         installing the OS exception handler unarmed (the late-arm step may still connect)"
                    );
                }
            }
        }
    } else {
        tracing::debug!(
            "no {ENV_CRASH_SOCKET} override; the crash client arms LATE against the derived crash \
             socket once the MT-094 launcher has brought Palmistry up"
        );
    }

    match crash_handler::CrashHandler::attach(make_crash_event()) {
        Ok(handler) => {
            tracing::info!(
                "MT-092 OS exception handler installed (Windows SEH / unix signals) — complements the \
                 MT-083 Rust-panic hook; both death modes covered (§6.13.6 + §5.8.2)"
            );
            Some(handler)
        }
        Err(err) => {
            tracing::warn!(%err, "failed to attach the OS exception handler (MT-092); Rust panics are \
                 still covered by the MT-083 panic hook");
            None
        }
    }
}

/// How long [`arm_crash_client_late`] retries connecting to Palmistry's derived crash socket. The
/// launcher's bounded handshake has normally completed by the time this runs (so the crash server is
/// already bound); the retry window only covers the small startup race where the control-socket ACK is
/// served before the crash server binds. Bounded so a missing/failed watcher can never stall startup.
const CRASH_CLIENT_ARM_DEADLINE: std::time::Duration = std::time::Duration::from_secs(3);
/// Backoff between crash-socket connect attempts during the late-arm window.
const CRASH_CLIENT_ARM_RETRY: std::time::Duration = std::time::Duration::from_millis(100);

/// LATE-ARM the MT-092 minidumper CLIENT (the §6.13.6 rendezvous, MT-092/MT-094 remediation): connect
/// to the crash socket the launched Palmistry's crash server bound — the path DERIVED from the control
/// socket by the shared rule (`diagnostics::crash_socket_path`, mirrored by
/// `palmistry::crash_capture::crash_socket_path`, pinned equal by a cross-crate wire test) — and store
/// the client into the process-global [`CRASH_CLIENT`] slot the EARLY-installed exception handler reads
/// at crash time, then start its keep-alive thread ([`CrashClientKeepAlive`]) so Palmistry's stale
/// timeout never drops the idle connection. Bounded retries cover the bind race; every failure path
/// degrades gracefully (the handler stays installed unarmed; Palmistry's post-mortem floor still
/// records a crash). A derived path too long for AF_UNIX `sun_path` is rejected up front with a clear
/// warning instead of failing as an opaque connect error.
///
/// No-op if a client is already armed (the [`ENV_CRASH_SOCKET`] override seam connected early).
fn arm_crash_client_late(crash_socket: &str) {
    if CRASH_CLIENT.get().is_some() {
        tracing::debug!(
            "MT-092 crash client already armed (override seam); skipping the late-arm step"
        );
        return;
    }
    if let Err(reason) = check_crash_socket_path(crash_socket) {
        tracing::warn!(
            crash_socket,
            %reason,
            "MT-092 crash client cannot use Palmistry's derived crash socket; running WITHOUT an \
             out-of-process dump path this session (Palmistry's post-mortem floor still records a crash)"
        );
        return;
    }
    let deadline = std::time::Instant::now() + CRASH_CLIENT_ARM_DEADLINE;
    let mut attempts = 0u32;
    loop {
        attempts += 1;
        match minidumper::Client::with_name(minidumper::SocketName::path(crash_socket)) {
            Ok(c) => {
                arm_crash_client(c);
                tracing::info!(
                    crash_socket,
                    attempts,
                    "MT-092 crash client connected to Palmistry's derived crash socket \
                     (out-of-process minidump armed, §6.13.6)"
                );
                return;
            }
            Err(err) => {
                if std::time::Instant::now() >= deadline {
                    tracing::warn!(
                        %err,
                        crash_socket,
                        attempts,
                        "MT-092 crash client could not connect to Palmistry's derived crash socket \
                         within the bounded arm window; running WITHOUT an out-of-process dump path \
                         this session (Palmistry's post-mortem floor still records a crash)"
                    );
                    return;
                }
                std::thread::sleep(CRASH_CLIENT_ARM_RETRY);
            }
        }
    }
}

/// MT-092 AC-012-4 in-process end-to-end self-check (the `--crash-client-selftest` flag). Proves, against
/// the REAL Embark stack and WITHOUT crashing this process, that: (1) a `minidumper::Server` writes a
/// minidump OUT-OF-PROCESS when (2) a crash-handler-installed client's callback fires (via
/// `simulate_exception`, the crash-handler test seam) and calls `request_dump`. Returns a
/// machine-readable JSON verdict + an exit code (0 ok / 1 failed). All artifacts go to the OS temp dir
/// (never repo-local). Returns cleanly on every path (no panic) so the flag is safe in a headless CI.
fn run_crash_client_selftest() -> (String, i32) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    // A unique temp socket + dump path for this run (no collision across parallel runs).
    let tag = format!(
        "hsk-crash-selftest-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    // minidumper binds an AF_UNIX socket on every platform (including Windows 10+), not a named pipe.
    // Its Windows implementation and own runtime tests use a short relative `sun_path`; an absolute
    // temp path can bind successfully yet make `connect` fail with WSAEINVAL (10022). Both endpoints
    // run in this process with one stable cwd, so use that supported form on Windows and clean it below.
    #[cfg(windows)]
    let socket = format!("hsk-cself-{}.sock", std::process::id());
    #[cfg(not(windows))]
    let socket = std::env::temp_dir()
        .join(format!("hsk-cself-{}.sock", std::process::id()))
        .to_string_lossy()
        .into_owned();
    let _ = std::fs::remove_file(&socket); // a stale socket file from a prior run would block bind
    let dump_path = std::env::temp_dir().join(format!("{tag}.dmp"));

    // The server handler writes the dump to `dump_path` and latches `captured` on success.
    struct SelfTestHandler {
        dump_path: std::path::PathBuf,
        captured: Arc<AtomicBool>,
        error: Arc<Mutex<Option<String>>>,
    }
    impl minidumper::ServerHandler for SelfTestHandler {
        fn create_minidump_file(
            &self,
        ) -> Result<(std::fs::File, std::path::PathBuf), std::io::Error> {
            let f = std::fs::File::create(&self.dump_path)?;
            Ok((f, self.dump_path.clone()))
        }
        fn on_minidump_created(
            &self,
            result: Result<minidumper::MinidumpBinary, minidumper::Error>,
        ) -> minidumper::LoopAction {
            match result {
                Ok(mut b) => {
                    use std::io::Write as _;
                    let _ = b.file.flush();
                    self.captured.store(true, Ordering::SeqCst);
                }
                Err(e) => {
                    if let Ok(mut slot) = self.error.lock() {
                        *slot = Some(format!("{e}"));
                    }
                }
            }
            minidumper::LoopAction::Exit
        }
        fn on_message(&self, _kind: u32, _buffer: Vec<u8>) {}
    }

    let captured = Arc::new(AtomicBool::new(false));
    let server_error = Arc::new(Mutex::new(None));
    let shutdown = Arc::new(AtomicBool::new(false));

    // Bind the server BEFORE the client connects.
    let mut server = match minidumper::Server::with_name(minidumper::SocketName::path(&socket)) {
        Ok(s) => s,
        Err(e) => {
            return (
                format!(r#"{{"ok":false,"stage":"server_bind","error":"{e}"}}"#),
                1,
            )
        }
    };
    let handler = SelfTestHandler {
        dump_path: dump_path.clone(),
        captured: Arc::clone(&captured),
        error: Arc::clone(&server_error),
    };
    let server_shutdown = Arc::clone(&shutdown);
    let server_loop_error = Arc::clone(&server_error);
    let server_loop = std::thread::spawn(move || {
        if let Err(error) = server.run(
            Box::new(handler),
            &server_shutdown,
            Some(std::time::Duration::from_secs(5)),
        ) {
            if let Ok(mut slot) = server_loop_error.lock() {
                *slot = Some(format!("server_loop: {error}"));
            }
        }
    });

    // Connect the client + install the crash handler pointed at it (the REAL production install path).
    let client = match minidumper::Client::with_name(minidumper::SocketName::path(&socket)) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            shutdown.store(true, Ordering::SeqCst);
            let _ = server_loop.join();
            let server_detail = server_error
                .lock()
                .ok()
                .and_then(|slot| slot.clone())
                .unwrap_or_else(|| "none".to_owned());
            return (
                format!(
                    r#"{{"ok":false,"stage":"client_connect","error":"{e}","server_error":"{server_detail}"}}"#
                ),
                1,
            );
        }
    };
    let callback_ran = Arc::new(AtomicBool::new(false));
    let cb_flag = Arc::clone(&callback_ran);
    let client_for_cb = Arc::clone(&client);
    #[allow(unsafe_code)]
    let handler_attach = crash_handler::CrashHandler::attach(unsafe {
        crash_handler::make_crash_event(move |cc: &crash_handler::CrashContext| {
            cb_flag.store(true, Ordering::SeqCst);
            #[cfg(windows)]
            let tid: u64 = cc.thread_id as u64;
            #[cfg(not(windows))]
            let tid: u64 = 0;
            let _ = client_for_cb.send_message(MSG_KIND_FAULTING_THREAD_ID, tid.to_le_bytes());
            crash_handler::CrashEventResult::Handled(client_for_cb.request_dump(cc).is_ok())
        })
    });
    let handler_attach = match handler_attach {
        Ok(h) => h,
        Err(e) => {
            shutdown.store(true, Ordering::SeqCst);
            let _ = server_loop.join();
            return (
                format!(r#"{{"ok":false,"stage":"attach","error":"{e}"}}"#),
                1,
            );
        }
    };

    // FIRE a SIMULATED exception (the crash-handler test seam) — this runs the callback WITHOUT crashing
    // the process. The callback signals the server, which writes the dump out-of-process.
    let sim = handler_attach.simulate_exception(None);
    let sim_handled = matches!(sim, crash_handler::CrashEventResult::Handled(true));

    // The server loop exits after writing the dump; join it (bounded by its stale-timeout).
    let _ = server_loop.join();
    drop(handler_attach); // detach the OS handler.

    let dump_exists = dump_path.exists();
    let dump_len = std::fs::metadata(&dump_path).map(|m| m.len()).unwrap_or(0);
    let cb = callback_ran.load(Ordering::SeqCst);
    let cap = captured.load(Ordering::SeqCst);
    let srv_err = server_error.lock().ok().and_then(|s| s.clone());

    // Clean up the temp dump (the proof already read its existence + size).
    let _ = std::fs::remove_file(&dump_path);

    let ok = cb && sim_handled && cap && dump_exists && dump_len > 0;
    let json = format!(
        r#"{{"ok":{ok},"callback_ran":{cb},"sim_handled":{sim_handled},"minidump_captured":{cap},"dump_existed":{dump_exists},"dump_len":{dump_len},"server_error":{}}}"#,
        match srv_err {
            Some(e) => format!(r#""{}""#, e.replace('"', "'")),
            None => "null".to_string(),
        }
    );
    (json, if ok { 0 } else { 1 })
}

/// `--crash-client-armed-probe <crash_socket> <idle_ms>`: see `handle_cli_flags`. Uses only production
/// items (`make_crash_event`, `arm_crash_client_late`, `CRASH_CLIENT`, the keep-alive thread); the
/// test supplies the server.
fn run_crash_client_armed_probe(args: &[String]) -> (String, i32) {
    let (Some(socket), Some(idle_ms)) = (args.first(), args.get(1).and_then(|v| v.parse::<u64>().ok()))
    else {
        return (
            r#"{"ok":false,"stage":"args","error":"usage: --crash-client-armed-probe <crash_socket> <idle_ms>"}"#
                .to_owned(),
            2,
        );
    };
    let handler = match crash_handler::CrashHandler::attach(make_crash_event()) {
        Ok(h) => h,
        Err(e) => {
            return (
                format!(r#"{{"ok":false,"stage":"attach","error":"{}"}}"#, e.to_string().replace('"', "'")),
                1,
            )
        }
    };
    // The test launches Palmistry with this process as its parent, so the crash socket appears only
    // after this probe has started. Wait for it (bounded) before the production late-arm step, whose own
    // retry window is sized for the real launcher (which returns after Palmistry's handshake).
    let socket_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    // `symlink_metadata`: an AF_UNIX socket file on Windows is a reparse point that `exists()` (which
    // follows reparse points) may fail to open.
    while std::fs::symlink_metadata(socket).is_err() && std::time::Instant::now() < socket_deadline {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    arm_crash_client_late(socket);
    let armed = CRASH_CLIENT.get().is_some();
    let keepalive_running = CRASH_KEEPALIVE
        .lock()
        .map(|slot| slot.is_some())
        .unwrap_or(false);
    std::thread::sleep(std::time::Duration::from_millis(idle_ms));
    let sim = handler.simulate_exception(None);
    let sim_handled = matches!(sim, crash_handler::CrashEventResult::Handled(true));
    stop_crash_client_keepalive();
    drop(handler);
    let ok = armed && keepalive_running && sim_handled;
    (
        format!(
            r#"{{"ok":{ok},"armed":{armed},"keepalive_running":{keepalive_running},"idle_ms":{idle_ms},"sim_handled":{sim_handled},"pid":{}}}"#,
            std::process::id()
        ),
        if ok { 0 } else { 1 },
    )
}

fn main() -> eframe::Result<()> {
    // MT-031: handle headless CLI flags (--self-check / --version / --help) BEFORE any tracing init or
    // event-loop setup, so the self-check stays a pure path-existence probe with no GUI side effects.
    if let Some(code) = handle_cli_flags() {
        std::process::exit(code);
    }

    // HBR-QUIET: a governed model or CI run marks its launch. It gets no dialog and no activation.
    let controlled_quiet_launch =
        std::env::var("HANDSHAKE_NATIVE_TEST").ok().as_deref() == Some("1");

    handshake_native::app::start_startup_clock();

    // MT-227: start the backend that lies beside the app. It sets the computer's name in the environment, so
    // it comes before everything that reads it; a second start with one app open ends here.
    if let Some(code) = handshake_native::own_backend::start_beside_app(controlled_quiet_launch) {
        std::process::exit(code);
    }

    // WP-KERNEL-012 MT-083 (D2 — internal_diagnostics, Tier 2): install the durable-local-crash-record
    // panic hook EARLY — before tracing init and `eframe::run_native` — so a panic during STARTUP is
    // also captured. Generate the process-start session id HERE; the panic hook names the crash file
    // with it AND publishes it process-globally via `diagnostics::set_process_session_id` so a later
    // host-mount MT (which owns app.rs, outside MT-083's allowed_paths) can have the MT-081 ring REUSE
    // the SAME id (`diagnostics::process_session_id()`) and a watcher correlates the crash file to the
    // ring. The crash dir resolves via `dirs` to a PORTABLE per-user path (NOT a hardcoded absolute path
    // — GLOBAL-PORTABILITY); if no local-data dir exists (rare), fall back to a still-portable temp dir.
    let process_session_uuid = uuid::Uuid::new_v4();
    let process_session_id = process_session_uuid.to_string();
    let native_runtime_lease = handshake_runtime_instance::resolve_embedded_runtime_host_scope()
        .and_then(|host_scope| {
            handshake_runtime_instance::acquire_embedded_runtime_instance_lease(
                process_session_uuid,
                host_scope,
            )
        });
    let crash_dir = diagnostics::default_crash_dir()
        .unwrap_or_else(|| std::env::temp_dir().join("handshake").join("crash"));
    diagnostics::install_panic_hook(crash_dir, &process_session_id);

    // WP-KERNEL-012 MT-092 (CLIENT side, §6.13.6): install the OS exception handler (Windows SEH / unix
    // signals) EARLY so an UNHANDLED hard OS exception (access violation, illegal instruction, stack
    // overflow) during STARTUP is already covered. This COMPLEMENTS the MT-083 Rust-panic hook installed
    // just above: panics unwind/abort with a backtrace; OS exceptions never reach the panic machinery, so
    // both death modes are covered (AC-012-7). The returned handler is held alive for the whole process
    // lifetime (`_crash_handler`); dropping it would detach the OS handler. The minidumper CLIENT that
    // gives the handler an out-of-process dump path is armed LATER (`arm_crash_client_late`, below) once
    // the MT-094 launcher has brought Palmistry — and therefore the DERIVED crash socket — up; the
    // HANDSHAKE_CRASH_SOCK env var is an explicit override seam only (tests / operator config), set by no
    // production code path. Until a client is armed the handler does not request a dump (nothing is
    // listening) — non-fatal.
    let _crash_handler = install_crash_client();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "handshake_native=debug,eframe=info".into()),
        )
        .init();

    // HBR-QUIET (MT-030): assert the quiet-operation guard is installed before the event loop. In
    // debug builds this logs the active invariant; the binding enforcement is the source audit in
    // tests/test_focus_audit_quiet.rs (the shell makes no Win32 foreground/input-injection call).
    focus_guard::assert_quiet_mode_installed();

    // The panic hook, ring and watcher share the process-start session. Only backend adoption of
    // this signed child can activate receipt signing; startup never creates an account or grant.
    let launch_nonce = *uuid::Uuid::new_v4().as_bytes();
    let startup = (|| -> std::io::Result<_> {
        let ring_path = handshake_diag_ring::default_backing_path(&process_session_id);
        let writer = handshake_diag_ring::ring::DiagRingWriterV2::create(
            &ring_path,
            handshake_diag_ring::DEFAULT_CAPACITY,
            launch_nonce,
        )?;
        if !diagnostics::recorder::install_v2(writer) {
            return Err(std::io::Error::other("diagnostics recorder already initialized"));
        }
        let session = diagnostics::DiagSession {
            session_id: process_session_id.clone(),
            ring_path,
        };
        diagnostics::set_preinstalled_diag_session(session.clone());
        let control_socket = diagnostics::control_socket_name(&session.session_id);
        let native_lease = native_runtime_lease
            .as_ref()
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        let provenance =
            handshake_native::internal_diagnostics::AdoptedDiagnosticProvenance::for_current_owner(
                process_session_uuid,
                launch_nonce,
            )
            .map_err(std::io::Error::other)?;
        let executable = diagnostics::resolve_palmistry_exe()?;
        let signing_seed = zeroize::Zeroizing::new(rand::random::<[u8; 32]>());
        let handle = diagnostics::palmistry_launch::launch_palmistry_signed_at(
            &executable,
            &session,
            &session.ring_path,
            &control_socket,
            native_lease,
            uuid::Uuid::now_v7(),
            launch_nonce,
            zeroize::Zeroizing::new(signing_seed.to_vec()),
            provenance.transport_public_key(),
        )?;
        Ok((handle, provenance))
    })();
    // A failed start degrades through the one host settlement (typed Degraded marker, AC-014-5); a launched
    // watcher's handshake outcome is marked by the launcher through the session's marker sink.
    let (palmistry, diagnostic_provenance) =
        match diagnostics::palmistry_launch::watcher_start_or_degrade(startup) {
            Some((handle, provenance)) => (Some(handle), Some(provenance)),
            None => (None, None),
        };

    // WP-KERNEL-012 MT-092/MT-094 remediation — LATE-ARM the crash CLIENT (§6.13.6 rendezvous): now
    // that Palmistry is up (its crash server binds the crash socket DERIVED from the control socket by
    // the shared rule), connect the minidumper client to the handle's derived crash-socket path and
    // store it in the slot the EARLY-installed exception handler reads at crash time. Bounded — a
    // slow/failed connect degrades to an unarmed handler (Palmistry's post-mortem floor still records a
    // crash) and never stalls startup. Skipped when the watcher was not launched (nothing listening).
    if let Some(handle) = &palmistry {
        arm_crash_client_late(handle.crash_socket());
    }

    let mcp_startup = handshake_native::mcp::startup::NativeMcpStartup::start();

    let mut root_viewport = egui::ViewportBuilder::default()
        .with_title("Handshake")
        .with_inner_size([1280.0, 800.0])
        // Without a saved window the app fills the screen: the three columns of the start layout need the width.
        .with_maximized(true)
        .with_min_inner_size([640.0, 480.0]);
    if controlled_quiet_launch {
        // HBR-QUIET: governed model/CI desktop audits launch a real visible shell but must not take the
        // operator's foreground activation. Ordinary interactive launches retain the platform default.
        root_viewport = root_viewport.with_active(false);
    }
    let requested_backend = kumihimo_egui::native::NativeBackend::Vulkan;
    let mut wgpu_options = requested_backend.configuration();
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut wgpu_options.wgpu_setup {
        // A window that changes to a screen with another scale can for a moment be larger than the
        // default limit of 8192 pixels, which stops the app. Ask for what the graphics card offers.
        let describe = std::sync::Arc::clone(&setup.device_descriptor);
        setup.device_descriptor = std::sync::Arc::new(move |adapter| {
            log_startup_step("graphics card chosen");
            let mut device = describe(adapter);
            let offered = adapter.limits().max_texture_dimension_2d.min(16_384);
            let limit = &mut device.required_limits.max_texture_dimension_2d;
            *limit = (*limit).max(offered);
            device
        });
    }
    let native_options = eframe::NativeOptions {
        viewport: root_viewport,
        // Runs after a saved window is applied, which is on a connected screen by then. One closed at full size is saved
        // with the size of the screen, a minimized one with hardly any: both get the normal size, the first for when it
        // leaves full size. A controlled launch is never at full size, because Windows then gives the window the
        // foreground.
        window_builder: Some(Box::new(move |window| {
            let full_size = window.maximized == Some(true);
            let too_small = window.inner_size.is_some_and(|size| size.x.round() < 640.0 || size.y.round() < 480.0);
            let window = if full_size || too_small { window.with_inner_size([1280.0, 800.0]) } else { window };
            window.with_maximized(full_size && !controlled_quiet_launch)
        })),
        renderer: eframe::Renderer::Wgpu,
        wgpu_options,
        persistence_path: std::env::var_os("HANDSHAKE_NATIVE_PERSISTENCE_PATH")
            .filter(|path| !path.is_empty())
            .map(std::path::PathBuf::from),
        ..Default::default()
    };

    let pending_renderer_observation = std::sync::Arc::new(std::sync::Mutex::new(None::<GuiDiagnosticPhase>));
    let pending_renderer_slot = std::sync::Arc::clone(&pending_renderer_observation);

    log_startup_step("watcher and MCP server up, window and renderer next");
    let result = eframe::run_native(
        "handshake-native",
        native_options,
        Box::new(move |cc| {
            // Between "graphics card chosen" and this line lies the first swapchain. The NVIDIA driver opens a
            // D3D12 device for it, for which Windows keeps a shader cache on disk per program: building that
            // cache, at the first start of a program file, waits for many forced disk writes.
            log_startup_step("renderer ready");
            // Validate the actual existing renderer before constructing any application host.
            let renderer_binding = match cc.wgpu_render_state.as_ref() {
                Some(render) => requested_backend
                    .validate_actual(render.adapter.get_info().backend)
                    .map_err(|_| std::io::Error::other("requested Vulkan backend does not match the actual renderer")),
                None => Err(std::io::Error::other("Vulkan renderer is unavailable")),
            };
            let phase = match &renderer_binding {
                Ok(()) => GuiDiagnosticPhase::Accepted,
                Err(_) if cc.wgpu_render_state.is_none() => GuiDiagnosticPhase::Unavailable,
                Err(_) => GuiDiagnosticPhase::Rejected,
            };
            let pending = if record_gui_observation(GuiDiagnosticOperation::RendererBinding, phase) {
                None
            } else {
                Some(phase)
            };
            *pending_renderer_slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = pending;
            renderer_binding?;
            let mut app = HandshakeApp::new_with_prestarted_mcp(
                cc, diagnostic_provenance, mcp_startup,
            );
            // Hand the running shell the Palmistry handle so a clean exit (`HandshakeApp::on_exit`) sends
            // the explicit Shutdown control message (§6.13.3). `None` when the watcher was not launched
            // (graceful degradation) — the app simply runs without it.
            if let Some(handle) = palmistry {
                app.set_palmistry_handle(handle);
            }
            app.try_install_kumihimo(cc)?;
            // Adapter validation does not establish trusted GPU ownership or accounting.
            tracing::warn!("framework Vulkan/Kumihimo initialization; trusted GPU ownership/accounting not bound; no authoritative GPU budget");
            Ok(Box::new(app))
        }),
    );
    // The GUI has exited and the app has sent Palmistry its Shutdown; stop the crash client keep-alive.
    stop_crash_client_keepalive();
    // The app and its watcher finish shutdown/reaping before the native lease is released.
    drop(native_runtime_lease);
    let pending = pending_renderer_observation
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(phase) = pending {
        if !record_gui_observation(GuiDiagnosticOperation::RendererBinding, phase) {
            tracing::warn!("renderer binding observation unavailable: diagnostic ring writer not ready");
        }
    }
    result
}
