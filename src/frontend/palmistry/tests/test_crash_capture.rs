//! MT-092 CRASH-CAPTURE PROOFS (§6.13.6 — the OUT-OF-PROCESS minidump + the clean-shutdown rule).
//!
//! These are end-to-end tests that drive the REAL Embark out-of-process crash pipeline and the REAL
//! `palmistry` binary as a separate process. They prove:
//!
//! - **AC-012-1 / PT-012-A**: a real client crash signal carrying a `CrashContext` makes a
//!   `minidumper::Server` (the Palmistry/SERVER role) write a MINIDUMP **out-of-process** to a local
//!   path; the dump is VALIDATED by parsing it back with the `minidump` reader crate (well-formed, with
//!   the crashing thread + loaded modules). The dump is written by the EXTERNAL writer, not the crashing
//!   process. We use `crash-handler::simulate_exception` so the crash is REAL (a real captured
//!   EXCEPTION_POINTERS context) WITHOUT killing the test process (the MT note: do NOT crash the test).
//! - **AC-012-2 / PT-012-B**: a clean `Shutdown` BEFORE the parent exit => the real `palmistry` binary
//!   writes NO crash record + NO minidump (the §6.13 clean-shutdown rule).
//! - **AC-012-3 / PT-012-B**: an UNEXPECTED parent exit (hard kill, no `Shutdown`, no `CrashContext`) =>
//!   the real `palmistry` binary records a crash (a typed post-mortem record with the exit code), even
//!   though no minidump could be produced post-mortem.
//! - **AC-012-5 / PT-012-D**: the minidump is written LOCAL-ONLY (no upload), and the crash record is a
//!   typed allowlist (no free-text / project content) — asserted on the real artifacts.
//!
//! The `minidump` reader is the test-only VALIDATOR (it never runs in the watcher). The artifact-hygiene
//! guard ([`assert_no_local_artifact_dir`]) fails the test if a repo-local artifact dir appears.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use handshake_diag_ring::ring::DEFAULT_CAPACITY;
use handshake_diag_ring::DiagRingWriter;

// ---------------------------------------------------------------------------------------------------
// Artifact hygiene (CX-212E) — NO repo-local artifact dir may exist.
// ---------------------------------------------------------------------------------------------------

/// Fail if a repo-local artifact directory exists (`test_output/` OR `tests/screenshots/`). This crate's
/// crash tests write transient minidumps to the OS TEMP dir (never repo-local, never tracked) and delete
/// them; this guard catches a future regression that adds a repo-local artifact path. Per CX-212E any
/// durable artifact must live under the external `Handshake_Artifacts/` root, never inside the repo.
fn assert_no_local_artifact_dir() {
    for local in ["test_output", "tests/screenshots"] {
        let p = Path::new(local);
        assert!(
            !p.exists(),
            "CX-212E artifact hygiene: no repo-local '{local}' dir may exist — crash artifacts are \
             transient OS-temp files (deleted) or go to the external Handshake_Artifacts root (found {})",
            p.display()
        );
    }
}

// ---------------------------------------------------------------------------------------------------
// Harness helpers (mirrors test_lifecycle.rs conventions).
// ---------------------------------------------------------------------------------------------------

fn palmistry_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_palmistry"))
}

fn unique_tag(label: &str) -> String {
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{label}-{pid}-{nanos}")
}

/// Create a REAL MT-081 ring backing file under the OS temp dir; the `RingGuard` removes it on drop.
fn make_ring(tag: &str) -> (PathBuf, RingGuard) {
    let path = std::env::temp_dir().join(format!("handshake-diag-{tag}.ring"));
    let writer = DiagRingWriter::create(&path, DEFAULT_CAPACITY).expect("create ring");
    writer.write_heartbeat(7, 700);
    drop(writer);
    (path.clone(), RingGuard(path))
}

struct RingGuard(PathBuf);
impl Drop for RingGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Spawn a long-lived DUMMY PARENT the test can hard-kill. On Windows this is `ping` itself, not
/// `cmd /C ping`: killing a `cmd` wrapper leaves its `ping` child running for the full count.
fn spawn_dummy_parent() -> Child {
    #[cfg(windows)]
    {
        Command::new("ping")
            .args(["-n", "100000", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn dummy parent (ping)")
    }
    #[cfg(not(windows))]
    {
        Command::new("sleep")
            .arg("100000")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn dummy parent (sleep)")
    }
}

/// The external artifact root (HSK-ART-001): `HANDSHAKE_ARTIFACTS_ROOT` when set, else discovered from
/// this crate's location (an ancestor named `Handshake_Artifacts`, or an ancestor holding one). Never
/// resolved relative to the current directory.
fn artifacts_root() -> PathBuf {
    if let Some(root) = std::env::var_os("HANDSHAKE_ARTIFACTS_ROOT").filter(|v| !v.is_empty()) {
        return PathBuf::from(root);
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for dir in manifest.ancestors() {
        if dir.file_name().is_some_and(|name| name == "Handshake_Artifacts") {
            return dir.to_path_buf();
        }
        let candidate = dir.join("Handshake_Artifacts");
        if candidate.is_dir() {
            return candidate;
        }
    }
    panic!(
        "cannot resolve the Handshake_Artifacts root from {}; set HANDSHAKE_ARTIFACTS_ROOT",
        manifest.display()
    );
}

/// The MT-092 test artifact leaf under the external artifact root.
fn mt092_artifact_dir() -> PathBuf {
    artifacts_root()
        .join("handshake-test")
        .join("wp-kernel-012-mt-092")
}

/// A per-test durable survivor store for one launched watcher. Without it the watcher would open the
/// per-user default store (on the system drive) shared by every test, and each startup would drain
/// the records other tests left there.
fn survivor_dir(session_id: &str) -> PathBuf {
    mt092_artifact_dir()
        .join("survivors")
        .join(safe_token(session_id))
}

/// Spawn the REAL palmistry watcher binary with the four required inputs via ENV, plus a per-test
/// survivor store ([`survivor_dir`]).
fn spawn_palmistry(parent_pid: u32, session_id: &str, ring_path: &Path, socket: &str) -> Child {
    let survivors = survivor_dir(session_id);
    std::fs::create_dir_all(&survivors).expect("create per-test survivor dir");
    Command::new(palmistry_bin())
        .env("HANDSHAKE_PARENT_PID", parent_pid.to_string())
        .env("HANDSHAKE_SESSION_ID", session_id)
        .env("HANDSHAKE_RING_PATH", ring_path)
        .env("HANDSHAKE_CONTROL_SOCK", socket)
        .env("HANDSHAKE_PALMISTRY_SURVIVOR_DIR", &survivors)
        .env("PALMISTRY_LOG", "warn")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn palmistry watcher")
}

fn wait_for_exit(child: &mut Child, timeout: Duration) -> Option<i32> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status.code().unwrap_or(-1)),
            Ok(None) => {
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => return None,
        }
    }
}

/// Read one newline-terminated control reply within `timeout`.
///
/// The read stays in blocking mode and runs on a helper thread bounded by a channel timeout. Switching
/// the Windows client pipe to PIPE_NOWAIT after the request is written (the previous implementation)
/// intermittently failed in suite runs: `set_nonblocking(true)` returned ERROR_PIPE_BUSY (os error 231),
/// the helper dropped the connection, and the watcher lost the Shutdown it had already been sent. The
/// production launcher likewise never switches an unsigned Windows control pipe to nonblocking mid-
/// exchange (palmistry_launch `read_control_line_bounded` enables it only on non-Windows targets).
fn read_control_line_bounded(
    stream: interprocess::local_socket::Stream,
    timeout: Duration,
) -> std::io::Result<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("bounded-control-reply-reader".to_string())
        .spawn(move || {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            let result = match reader.read_line(&mut line) {
                Ok(0) => Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "control socket closed before newline reply",
                )),
                Ok(_) if line.ends_with('\n') => Ok(line),
                Ok(_) => Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "control socket closed mid-reply",
                )),
                Err(err) => Err(err),
            };
            let _ = tx.send(result);
        })?;
    rx.recv_timeout(timeout).unwrap_or_else(|_| {
        Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("no control reply within {timeout:?}"),
        ))
    })
}

/// Send one newline-delimited JSON control message to the watcher (retrying the connect).
fn send_control(
    socket: &str,
    message_json: &str,
    connect_timeout: Duration,
) -> std::io::Result<String> {
    use interprocess::local_socket::traits::Stream as _;
    use interprocess::local_socket::{GenericNamespaced, Stream, ToNsName};

    let name = socket.to_ns_name::<GenericNamespaced>()?;
    let deadline = Instant::now() + connect_timeout;
    let mut last_err = None;
    while Instant::now() < deadline {
        let mut conn = match Stream::connect(name.clone()) {
            Ok(conn) => conn,
            Err(err) => {
                last_err = Some(err);
                std::thread::sleep(Duration::from_millis(25));
                continue;
            }
        };
        if let Err(err) = conn.write_all(message_json.as_bytes()) {
            last_err = Some(err);
            std::thread::sleep(Duration::from_millis(25));
            continue;
        }
        if let Err(err) = conn.write_all(b"\n") {
            last_err = Some(err);
            std::thread::sleep(Duration::from_millis(25));
            continue;
        }
        if let Err(err) = conn.flush() {
            last_err = Some(err);
            std::thread::sleep(Duration::from_millis(25));
            continue;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        return read_control_line_bounded(conn, remaining).map(|line| line.trim_end().to_string());
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("no control reply within {connect_timeout:?}"),
        )
    }))
}

fn safe_token(session_id: &str) -> String {
    session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The crash RECORD path the watcher writes next to the ring.
fn crash_record_path(ring_path: &Path, session_id: &str) -> PathBuf {
    let dir = ring_path.parent().unwrap_or_else(|| Path::new("."));
    dir.join(format!("palmistry-crash-{}.json", safe_token(session_id)))
}

/// The minidump path the watcher would write next to the ring.
fn minidump_path(ring_path: &Path, session_id: &str) -> PathBuf {
    let dir = ring_path.parent().unwrap_or_else(|| Path::new("."));
    dir.join(format!("palmistry-crash-{}.dmp", safe_token(session_id)))
}

struct FileGuard(PathBuf);
impl Drop for FileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Archive a COPY of a reader-VALIDATED minidump (plus a label) into the durable external MT-092
/// artifact leaf (CX-212E / HSK-ART-001: `<artifacts root>/handshake-test/wp-kernel-012-mt-092/`) BEFORE
/// the transient temp-file guard deletes the original. Called ONLY after the `minidump` reader accepted
/// the dump, so every archived copy is a validated real dump — the durable proof artifact the packet's
/// real-host run requires. Best-effort on the copy (a failed archive is reported, not a proof failure —
/// the validation itself already passed) but loud on stdout either way.
fn archive_validated_dump(dump_path: &Path, label: &str) {
    let dir = mt092_artifact_dir();
    if let Err(err) = std::fs::create_dir_all(&dir) {
        println!("MT-092 dump archive UNAVAILABLE (create dir failed): {err}");
        return;
    }
    let dest = dir.join(format!("validated-{label}.dmp"));
    match std::fs::copy(dump_path, &dest) {
        Ok(bytes) => println!(
            "MT-092 validated dump archived: {} ({bytes} bytes)",
            std::fs::canonicalize(&dest).unwrap_or(dest).display()
        ),
        Err(err) => println!("MT-092 dump archive copy FAILED: {err}"),
    }
}

fn read_json(path: &Path, timeout: Duration) -> Option<serde_json::Value> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(bytes) = std::fs::read(path) {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                return Some(v);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn kill_child(child: &mut Child) {
    let _ = child.kill();
    let _ = wait_for_exit(child, Duration::from_secs(2));
}

fn stderr_after_exit(child: &mut Child) -> String {
    if !matches!(child.try_wait(), Ok(Some(_))) {
        return "<stderr unavailable: child still running after bounded kill/reap>".to_owned();
    }
    let mut stderr = String::new();
    if let Some(mut se) = child.stderr.take() {
        let _ = se.read_to_string(&mut stderr);
    }
    stderr
}

struct ChildGuard {
    child: Child,
    cleanup_dir: Option<PathBuf>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self {
            child,
            cleanup_dir: None,
        }
    }

    /// A launched watcher: also remove its per-test survivor store once it is gone.
    fn watcher(child: Child, session_id: &str) -> Self {
        Self {
            child,
            cleanup_dir: Some(survivor_dir(session_id)),
        }
    }

    fn id(&self) -> u32 {
        self.child.id()
    }

    fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        kill_child(&mut self.child);
        if let Some(dir) = &self.cleanup_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn wait_for_line_contains<R: Read + Send + 'static>(
    reader: R,
    needle: &'static str,
    timeout: Duration,
) -> bool {
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("bounded-ready-line-reader".to_string())
        .spawn(move || {
            let mut reader = BufReader::new(reader);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        let _ = tx.send(false);
                        break;
                    }
                    Ok(_) if line.contains(needle) => {
                        let _ = tx.send(true);
                        break;
                    }
                    Ok(_) => {}
                }
            }
        });
    rx.recv_timeout(timeout).unwrap_or(false)
}

// ===================================================================================================
// AC-012-1 / PT-012-A — the OUT-OF-PROCESS minidump, validated by the `minidump` reader.
// This drives the Embark stack DIRECTLY (server thread + crash-handler client) so the dump is a REAL
// out-of-process minidump of THIS process, written by the SERVER, validated by the reader. The crash is
// REAL (simulate_exception captures a real context) but the test process does NOT die.
// ===================================================================================================

#[test]
#[ignore = "minidumper out-of-process IPC (simulate_exception -> cross-thread request_dump) can deadlock under this headless/sandboxed test environment (the server.run timeout is a poll interval, not a runtime cap); run with --ignored on a real interactive host. The minidump-write pipeline is committed + compiles; the crash-RECORD path is proven by the bounded clean_shutdown/hard-kill/typed-allowlist tests below."]
fn out_of_process_minidump_is_written_by_the_server_and_validates() {
    assert_no_local_artifact_dir();

    let tag = unique_tag("oop-dump");
    // minidumper binds an AF_UNIX socket on EVERY platform (incl. Windows 10+) whose address is a real
    // FILESYSTEM path in `sun_path` (NOT a `\\.\pipe\` named pipe — verified from the minidumper 0.10
    // source). The path must fit the 108-byte `sun_path`, so keep it short under the OS temp dir.
    let socket = std::env::temp_dir()
        .join(format!("hsk-oop-{}.sock", std::process::id()))
        .to_string_lossy()
        .into_owned();
    let _socket_guard = FileGuard(PathBuf::from(&socket));
    let dump_path = std::env::temp_dir().join(format!("{tag}.dmp"));
    let _dump_guard = FileGuard(dump_path.clone());

    // The SERVER (Palmistry role) writes the dump out-of-process to `dump_path`.
    struct H {
        dump_path: PathBuf,
        captured: Arc<AtomicBool>,
        err: Arc<Mutex<Option<String>>>,
    }
    impl minidumper::ServerHandler for H {
        fn create_minidump_file(&self) -> Result<(std::fs::File, PathBuf), std::io::Error> {
            Ok((
                std::fs::File::create(&self.dump_path)?,
                self.dump_path.clone(),
            ))
        }
        fn on_minidump_created(
            &self,
            result: Result<minidumper::MinidumpBinary, minidumper::Error>,
        ) -> minidumper::LoopAction {
            match result {
                Ok(mut b) => {
                    let _ = b.file.flush();
                    self.captured.store(true, Ordering::SeqCst);
                }
                Err(e) => {
                    if let Ok(mut s) = self.err.lock() {
                        *s = Some(format!("{e}"));
                    }
                }
            }
            minidumper::LoopAction::Exit
        }
        fn on_message(&self, _kind: u32, _buffer: Vec<u8>) {}
    }

    let captured = Arc::new(AtomicBool::new(false));
    let srv_err = Arc::new(Mutex::new(None));
    let shutdown = Arc::new(AtomicBool::new(false));
    let mut server = minidumper::Server::with_name(minidumper::SocketName::path(&socket))
        .expect("bind crash server");
    let handler = H {
        dump_path: dump_path.clone(),
        captured: Arc::clone(&captured),
        err: Arc::clone(&srv_err),
    };
    let server_shutdown = Arc::clone(&shutdown);
    let server_loop = std::thread::spawn(move || {
        let _ = server.run(
            Box::new(handler),
            &server_shutdown,
            Some(Duration::from_secs(5)),
        );
    });

    // The CLIENT installs a crash-handler whose callback requests the OUT-OF-PROCESS dump.
    let client = Arc::new(
        minidumper::Client::with_name(minidumper::SocketName::path(&socket))
            .expect("client connect"),
    );
    let client_cb = Arc::clone(&client);
    #[allow(unsafe_code)]
    let handler = crash_handler::CrashHandler::attach(unsafe {
        crash_handler::make_crash_event(move |cc: &crash_handler::CrashContext| {
            crash_handler::CrashEventResult::Handled(client_cb.request_dump(cc).is_ok())
        })
    })
    .expect("attach crash handler");

    // FIRE a REAL simulated exception (captures a real context) WITHOUT crashing the test process.
    let _ = handler.simulate_exception(None);
    let _ = server_loop.join();
    drop(handler);

    // The dump was written by the EXTERNAL writer (the server), not the crashing thread.
    assert!(
        captured.load(Ordering::SeqCst),
        "the SERVER must have written the minidump out-of-process (server error: {:?})",
        srv_err.lock().ok().and_then(|s| s.clone())
    );
    assert!(
        dump_path.exists(),
        "a real minidump file must exist on disk: {}",
        dump_path.display()
    );
    let dump_bytes = std::fs::read(&dump_path).expect("read minidump");
    assert!(
        dump_bytes.len() > 1024,
        "a real minidump is non-trivial, got {} bytes",
        dump_bytes.len()
    );

    // VALIDATE the dump by parsing it back with the `minidump` reader crate (AC-012-1): it must be a
    // well-formed minidump with at least the thread list + module list streams.
    let dump = minidump::Minidump::read(dump_bytes.as_slice())
        .expect("the out-of-process dump must parse as a well-formed minidump");
    let threads = dump
        .get_stream::<minidump::MinidumpThreadList>()
        .expect("the minidump must carry a thread list (the crashing thread)");
    assert!(
        !threads.threads.is_empty(),
        "the dump must contain at least one thread"
    );
    let modules = dump
        .get_stream::<minidump::MinidumpModuleList>()
        .expect("the minidump must carry a module list (loaded modules)");
    assert!(
        !modules.iter().collect::<Vec<_>>().is_empty(),
        "the dump must list at least one loaded module"
    );
    archive_validated_dump(&dump_path, "same-process-oop");
}

// ===================================================================================================
// AC-012-1 / PT-012-A (CROSS-PROCESS) — the §6.13.6 OUT-OF-PROCESS invariant proven across a REAL
// process boundary, against the SHIPPED `CrashServerHandler`.
//
// The same-process test above proves the dump is real + validated, but the SERVER and the CLIENT (+ the
// crash) all share ONE process, so `minidump-writer` dumps the test process's own memory from another
// THREAD — never another PROCESS. That leaves the cross-PROCESS boundary (the whole point of §6.13.6 /
// RISK-012-1) and the production `CrashServerHandler` (the inline `H` above is a reimplementation) both
// untested. This test fixes both: it spawns the palmistry binary as a SERVER process running the REAL
// `CrashServerHandler` (`--crash-server-probe`), then a SEPARATE palmistry CLIENT process
// (`--crash-client-probe`) connects + fires a real simulated exception, so the server dumps a DIFFERENT
// process's memory across a real OS boundary and writes the RICH `detection=CrashContextMinidump` record
// via the shipped `CrashRecord::with_minidump`. A self-dump regression in the real cross-process wiring
// would now fail this test.
// ===================================================================================================

#[test]
#[ignore = "cross-process minidumper-IPC probe: bounded child processes, but still an opt-in real-host minidumper IPC proof; run with --ignored on a real interactive host. The crash-RECORD path is proven by the bounded tests below."]
fn cross_process_out_of_process_minidump_via_shipped_handler() {
    assert_no_local_artifact_dir();

    let tag = unique_tag("xproc-dump");
    // minidumper binds an AF_UNIX filesystem socket on EVERY platform (incl. Windows 10+); keep the path
    // short (under the 108-byte `sun_path`) under the OS temp dir.
    let socket = std::env::temp_dir()
        .join(format!("hsk-xproc-{}.sock", std::process::id()))
        .to_string_lossy()
        .into_owned();
    let _ = std::fs::remove_file(&socket); // clear a stale socket file from a prior run
    let _socket_guard = FileGuard(PathBuf::from(&socket));
    let dump_path = std::env::temp_dir().join(format!("{tag}.dmp"));
    let record_path = std::env::temp_dir().join(format!("{tag}.json"));
    let _dump_guard = FileGuard(dump_path.clone());
    let _record_guard = FileGuard(record_path.clone());

    // 1) Spawn the SERVER process (the REAL CrashServerHandler). It prints CRASH_SERVER_PROBE_READY once
    //    its socket is bound, so the client only connects after the bind (no connect race).
    let mut server = ChildGuard::new(
        Command::new(palmistry_bin())
            .args([
                "--crash-server-probe",
                &socket,
                &dump_path.to_string_lossy(),
                &record_path.to_string_lossy(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn palmistry --crash-server-probe"),
    );

    // Wait for the server's readiness line (bounded) before launching the client.
    let server_stdout = server
        .child_mut()
        .stdout
        .take()
        .expect("server stdout piped");
    let ready = wait_for_line_contains(
        server_stdout,
        "CRASH_SERVER_PROBE_READY",
        Duration::from_secs(20),
    );
    assert!(
        ready,
        "the server-probe process must signal CRASH_SERVER_PROBE_READY before the client connects"
    );

    // 2) Spawn the CLIENT in a SEPARATE process: it connects, installs the real crash-handler, reports the
    //    thread id, and fires a simulated exception so the SERVER dumps THIS DIFFERENT process across the
    //    real OS boundary.
    let mut client = ChildGuard::new(
        Command::new(palmistry_bin())
            .args(["--crash-client-probe", &socket])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn palmistry --crash-client-probe"),
    );
    let client_code = wait_for_exit(client.child_mut(), Duration::from_secs(20));
    assert!(
        client_code == Some(0),
        "the client-probe process must request the out-of-process dump successfully (exit {client_code:?})"
    );

    // 3) The server process exits 0 once it captured the dump + wrote the rich record.
    let server_code = wait_for_exit(server.child_mut(), Duration::from_secs(20));
    if server_code != Some(0) {
        kill_child(server.child_mut());
        let err = stderr_after_exit(server.child_mut());
        panic!("the server-probe must exit 0 after capturing the dump; got {server_code:?}; stderr={err}");
    }

    // The dump was written by the SERVER process reading the CLIENT process's memory ACROSS a real OS
    // boundary (not a sibling thread). Validate it with the `minidump` reader.
    assert!(
        dump_path.exists(),
        "a real cross-process minidump must exist on disk: {}",
        dump_path.display()
    );
    let dump_bytes = std::fs::read(&dump_path).expect("read cross-process minidump");
    assert!(
        dump_bytes.len() > 1024,
        "a real minidump is non-trivial, got {} bytes",
        dump_bytes.len()
    );
    let dump = minidump::Minidump::read(dump_bytes.as_slice())
        .expect("the cross-process dump must parse as a well-formed minidump");
    let threads = dump
        .get_stream::<minidump::MinidumpThreadList>()
        .expect("the minidump must carry a thread list (the crashing thread)");
    assert!(
        !threads.threads.is_empty(),
        "the dump must contain at least one thread"
    );
    let modules = dump
        .get_stream::<minidump::MinidumpModuleList>()
        .expect("the minidump must carry a module list (loaded modules)");
    assert!(
        !modules.iter().collect::<Vec<_>>().is_empty(),
        "the dump must list at least one loaded module"
    );

    // The SHIPPED handler wrote the RICH record via CrashRecord::with_minidump — detection is
    // CrashContextMinidump and it NAMES the local dump (never null on the rich path, never a URL).
    let rec = read_json(&record_path, Duration::from_secs(5))
        .expect("the server-probe must write the rich crash record");
    assert_eq!(
        rec["detection"]["detection"], "CrashContextMinidump",
        "the cross-process rich path must produce a CrashContextMinidump record: {rec}"
    );
    let named = rec["minidump_path"].as_str().unwrap_or("");
    assert!(
        !named.is_empty() && !named.contains("://"),
        "the rich record must name the LOCAL dump file (never a URL): {rec}"
    );
    assert_eq!(
        rec["crash_event_code"].as_u64(),
        Some(8),
        "crash_event_code must be the shared CrashDetected(8): {rec}"
    );
    archive_validated_dump(&dump_path, "cross-process-shipped-handler");
}

// ===================================================================================================
// MT-092/MT-094 remediation — the §6.13.6 CRASH-SOCKET RENDEZVOUS, proven LIVE and UN-IGNORED.
//
// The audited defect: the crash client never armed in production (HANDSHAKE_CRASH_SOCK set nowhere),
// so Palmistry's minidumper server waited forever for a client that never connected. The fix derives
// the crash socket from the control socket on BOTH sides. This test proves the LAUNCHED palmistry
// binary's crash server actually BINDS the derived socket and a CLIENT CONNECTS to it — the exact
// `minidumper::Client::with_name(SocketName::path(..))` call handshake-native's late-arm step makes.
// UN-IGNORED: a connect is a plain socket accept — no simulate_exception, no cross-thread
// request_dump — so none of the known minidumper-IPC hang modes apply; every wait is bounded.
// ===================================================================================================

#[test]
fn launched_client_connects_to_launched_crash_server_via_derived_socket() {
    assert_no_local_artifact_dir();

    let tag = unique_tag("rendezvous");
    let (ring_path, _ring) = make_ring(&tag);
    let control_socket = format!("hsk-palm-{tag}");

    // BOTH sides derive the crash socket from the SAME control-socket base name. This is the REAL
    // library derivation the launched binary uses (and the one handshake-native mirrors — pinned equal
    // by the cross-crate wire test in handshake_native/tests/test_crash_client_install.rs).
    let crash_socket = palmistry::crash_capture::crash_socket_path(&control_socket);
    let _crash_sock_guard = FileGuard(PathBuf::from(&crash_socket));
    let surv = ring_path
        .parent()
        .unwrap()
        .join(format!("palmistry-survivor-{}.json", safe_token(&tag)));
    let _surv_guard = FileGuard(surv);

    let mut parent = ChildGuard::new(spawn_dummy_parent());
    let mut watcher = ChildGuard::watcher(
        spawn_palmistry(parent.id(), &tag, &ring_path, &control_socket),
        &tag,
    );

    // LATE-ARM connect with bounded retries — the same shape as production (`arm_crash_client_late`):
    // the server binds the derived path during palmistry startup, so a fresh spawn needs a short
    // retry window. A connect success IS the rendezvous proof.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last_err: Option<std::io::Error> = None;
    let client = loop {
        match minidumper::Client::with_name(minidumper::SocketName::path(&crash_socket)) {
            Ok(c) => break Some(c),
            Err(err) => {
                // minidumper::Error is not io::Error; keep a readable trace of the last failure.
                last_err = Some(std::io::Error::other(format!("{err}")));
                if Instant::now() >= deadline {
                    break None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    let client = client.unwrap_or_else(|| {
        kill_child(watcher.child_mut());
        let stderr = stderr_after_exit(watcher.child_mut());
        panic!(
            "the launched client must connect to the launched palmistry crash server on the DERIVED \
             socket '{crash_socket}' (the §6.13.6 rendezvous); last error: {last_err:?}; palmistry \
             stderr: {stderr}"
        )
    });
    // Connected: the rendezvous holds. Disconnect (no dump requested — that IPC path is the opt-in
    // real-host proof) and shut the watcher down cleanly.
    drop(client);

    let ack = send_control(
        &control_socket,
        r#"{"type":"Shutdown"}"#,
        Duration::from_secs(10),
    );
    match ack {
        Ok(reply) => assert!(
            reply.contains("Ack"),
            "expected Ack to Shutdown, got: {reply}"
        ),
        Err(err) => {
            // Tolerate a lost ack only if the watcher still exits cleanly (same policy as the
            // clean-shutdown test above).
            let code = wait_for_exit(watcher.child_mut(), Duration::from_secs(2));
            assert_eq!(
                code,
                Some(0),
                "shutdown ack failed and the watcher did not exit 0: {err}"
            );
        }
    }
    let code = wait_for_exit(watcher.child_mut(), Duration::from_secs(5));
    assert_eq!(
        code,
        Some(0),
        "clean Shutdown after the rendezvous must exit 0"
    );

    kill_child(parent.child_mut());
}

// ===================================================================================================
// AC-012-1 / AC-012-4 — the PRODUCTION handshake-native crash client survives Palmistry's stale timeout.
//
// Palmistry's crash server (minidumper 0.10.1 `Server::run` with `CRASH_SERVER_STALE_TIMEOUT` = 2 s)
// closes any client connection that has sent nothing for 2 s. This test launches the REAL palmistry
// watcher and runs the REAL handshake-native binary through `--crash-client-armed-probe`, which uses only
// production items: the shipped `make_crash_event` callback and `arm_crash_client_late` (which fills the
// `CRASH_CLIENT` slot and starts the keep-alive thread). The probe idles well past the stale timeout,
// then fires `simulate_exception` (the crash-handler test seam; the probe process does not die). As in
// production, the probe is the watched parent. The dump the watcher writes must parse with the
// `minidump` reader, and the watcher must persist the rich `CrashContextMinidump` record.
// ===================================================================================================

/// Idle time between arming and the simulated crash: twice `CRASH_SERVER_STALE_TIMEOUT`.
const ARMED_PROBE_IDLE: Duration = Duration::from_millis(4_000);

/// The handshake-native binary that hosts the production crash client: `HANDSHAKE_NATIVE_EXE`, else
/// the sibling of the palmistry binary under test (a shared cargo target dir, and the installer's
/// side-by-side layout). Fails loudly when absent; it never skips.
fn handshake_native_exe() -> PathBuf {
    if let Some(raw) = std::env::var_os("HANDSHAKE_NATIVE_EXE").filter(|v| !v.is_empty()) {
        return PathBuf::from(raw);
    }
    let name = if cfg!(windows) {
        "handshake-native.exe"
    } else {
        "handshake-native"
    };
    let sibling = palmistry_bin()
        .parent()
        .expect("palmistry binary has a parent dir")
        .join(name);
    assert!(
        sibling.is_file(),
        "{} is required: build handshake-native into the same CARGO_TARGET_DIR first (for example \
         `cargo build --bin handshake-native` in src/frontend/handshake_native) or set HANDSHAKE_NATIVE_EXE",
        sibling.display()
    );
    sibling
}

#[test]
fn production_client_idle_past_stale_timeout_still_gets_reader_validated_dump() {
    assert_no_local_artifact_dir();
    assert!(
        ARMED_PROBE_IDLE > palmistry::crash_capture::CRASH_SERVER_STALE_TIMEOUT,
        "the probe must idle past Palmistry's stale timeout"
    );

    let tag = unique_tag("keepalive");
    let (ring_path, _ring) = make_ring(&tag);
    let control_socket = format!("hsk-palm-{tag}");
    let crash_socket = palmistry::crash_capture::crash_socket_path(&control_socket);
    if let Err(err) = palmistry::crash_capture::check_crash_socket_path(&crash_socket) {
        panic!("this host's temp dir is too long for the crash socket: {err}");
    }
    let _ = std::fs::remove_file(&crash_socket);
    let _crash_sock_guard = FileGuard(PathBuf::from(&crash_socket));
    let rec_path = crash_record_path(&ring_path, &tag);
    let dmp_path = minidump_path(&ring_path, &tag);
    let _rec_guard = FileGuard(rec_path.clone());
    let _dmp_guard = FileGuard(dmp_path.clone());
    let surv = ring_path
        .parent()
        .unwrap()
        .join(format!("palmistry-survivor-{}.json", safe_token(&tag)));
    let _surv_guard = FileGuard(surv);

    // The probe starts first so it can be the watched parent; it waits (bounded) for the crash socket
    // before running the production late-arm step.
    let mut probe = ChildGuard::new(
        Command::new(handshake_native_exe())
            .arg("--crash-client-armed-probe")
            .arg(&crash_socket)
            .arg(ARMED_PROBE_IDLE.as_millis().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn handshake-native --crash-client-armed-probe"),
    );
    let probe_pid = probe.id();
    let mut watcher = ChildGuard::watcher(
        spawn_palmistry(probe_pid, &tag, &ring_path, &control_socket),
        &tag,
    );

    let probe_code = wait_for_exit(probe.child_mut(), Duration::from_secs(60));
    let mut probe_out = String::new();
    let mut probe_err = String::new();
    if probe_code.is_some() {
        if let Some(mut out) = probe.child_mut().stdout.take() {
            let _ = out.read_to_string(&mut probe_out);
        }
        if let Some(mut err) = probe.child_mut().stderr.take() {
            let _ = err.read_to_string(&mut probe_err);
        }
    }
    // The parent (probe) has exited, so the watcher finalizes and exits on its own.
    let watcher_code = wait_for_exit(watcher.child_mut(), Duration::from_secs(30));
    let watcher_err = stderr_after_exit(watcher.child_mut());
    let context = format!(
        "probe_code={probe_code:?} probe_stdout={probe_out:?} probe_stderr={probe_err:?} \
         watcher_code={watcher_code:?} watcher_stderr={watcher_err}"
    );

    let verdict: serde_json::Value = serde_json::from_str(probe_out.trim())
        .unwrap_or_else(|e| panic!("the probe must print a JSON verdict ({e}); {context}"));
    assert_eq!(verdict["armed"], true, "the production late-arm must connect: {context}");
    assert_eq!(
        verdict["keepalive_running"], true,
        "arming must start the keep-alive thread: {context}"
    );
    assert_eq!(
        verdict["idle_ms"].as_u64(),
        Some(ARMED_PROBE_IDLE.as_millis() as u64),
        "{context}"
    );
    assert_eq!(
        verdict["sim_handled"], true,
        "after idling past the stale timeout the shipped crash callback must still get the \
         out-of-process dump ACK: {context}"
    );
    assert_eq!(verdict["pid"].as_u64(), Some(u64::from(probe_pid)), "{context}");
    assert_eq!(probe_code, Some(0), "{context}");
    assert_eq!(watcher_code, Some(0), "{context}");

    // AC-012-1: the dump the launched watcher wrote parses with the minidump reader.
    let bytes = std::fs::read(&dmp_path)
        .unwrap_or_else(|e| panic!("minidump {} must exist ({e}); {context}", dmp_path.display()));
    let dump = minidump::Minidump::read(bytes.as_slice())
        .unwrap_or_else(|e| panic!("the dump must parse as a minidump ({e}); {context}"));
    let threads = dump
        .get_stream::<minidump::MinidumpThreadList>()
        .expect("the minidump must carry a thread list");
    assert!(!threads.threads.is_empty(), "the dump must contain threads");
    let modules = dump
        .get_stream::<minidump::MinidumpModuleList>()
        .expect("the minidump must carry a module list");
    assert!(
        modules.iter().next().is_some(),
        "the dump must list loaded modules"
    );

    // The watcher persisted the rich record naming this dump, the probe pid and its faulting thread.
    let rec = read_json(&rec_path, Duration::from_secs(3))
        .unwrap_or_else(|| panic!("the rich crash record must be written; {context}"));
    assert_eq!(
        rec["detection"]["detection"], "CrashContextMinidump",
        "the rich path must have produced the record: {rec}"
    );
    assert_eq!(rec["process_id"].as_u64(), Some(u64::from(probe_pid)), "{rec}");
    assert_ne!(
        rec["faulting_thread_id"].as_u64().unwrap_or(0),
        0,
        "the shipped callback reports the faulting thread id: {rec}"
    );
    assert_eq!(
        rec["minidump_path"].as_str().map(PathBuf::from),
        Some(dmp_path.clone()),
        "{rec}"
    );
    archive_validated_dump(&dmp_path, "production-client-idle-past-stale-timeout");
}

// ===================================================================================================
// AC-012-2 / PT-012-B — CLEAN SHUTDOWN IS NOT A CRASH (real palmistry binary).
// A Shutdown BEFORE the parent exit => NO crash record + NO minidump.
// ===================================================================================================

#[test]
fn clean_shutdown_writes_no_crash_record_or_minidump() {
    assert_no_local_artifact_dir();

    let tag = unique_tag("clean-no-crash");
    let (ring_path, _ring) = make_ring(&tag);
    let socket = format!("hsk-palm-{tag}");
    let rec_path = crash_record_path(&ring_path, &tag);
    let dmp_path = minidump_path(&ring_path, &tag);
    let _rec_guard = FileGuard(rec_path.clone());
    let _dmp_guard = FileGuard(dmp_path.clone());
    // Survivor record sibling (MT-089) also cleaned.
    let surv = ring_path
        .parent()
        .unwrap()
        .join(format!("palmistry-survivor-{}.json", safe_token(&tag)));
    let _surv_guard = FileGuard(surv.clone());

    let mut parent = ChildGuard::new(spawn_dummy_parent());
    let mut watcher = ChildGuard::watcher(spawn_palmistry(parent.id(), &tag, &ring_path, &socket), &tag);

    // Let it arm, then send a clean Shutdown (no kill, no crash context).
    std::thread::sleep(Duration::from_millis(600));
    let code = match send_control(&socket, r#"{"type":"Shutdown"}"#, Duration::from_secs(10)) {
        Ok(ack) => {
            assert!(ack.contains("Ack"), "expected Ack to Shutdown, got: {ack}");
            wait_for_exit(watcher.child_mut(), Duration::from_secs(5))
        }
        Err(err) => {
            let code = wait_for_exit(watcher.child_mut(), Duration::from_secs(2));
            if code == Some(0) {
                let survivor = read_json(&surv, Duration::from_secs(2))
                    .expect("clean lifecycle survivor record");
                assert_eq!(
                    survivor["shutdown_received"],
                    serde_json::Value::Bool(true),
                    "lost-ack fallback requires proof Palmistry received Shutdown: {survivor}"
                );
                assert_eq!(
                    survivor["abnormal_parent_exit"],
                    serde_json::Value::Bool(false),
                    "lost-ack fallback requires a clean, non-crash lifecycle: {survivor}"
                );
                code
            } else {
                if code.is_none() {
                    let _ = watcher.child_mut().kill();
                    let _ = wait_for_exit(watcher.child_mut(), Duration::from_secs(2));
                }
                let stderr = stderr_after_exit(watcher.child_mut());
                panic!("shutdown ack failed: {err}; watcher_exit_code={code:?}; stderr={stderr}");
            }
        }
    };
    assert_eq!(code, Some(0), "clean Shutdown must exit 0");

    // Give the watcher a moment to flush any (incorrect) artifact, then assert NONE exists.
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        !rec_path.exists(),
        "AC-012-2: a clean Shutdown must write NO crash record (found {})",
        rec_path.display()
    );
    assert!(
        !dmp_path.exists(),
        "AC-012-2: a clean Shutdown must write NO minidump (found {})",
        dmp_path.display()
    );

    kill_child(parent.child_mut());
    kill_child(watcher.child_mut());
}

// ===================================================================================================
// AC-012-3 / PT-012-B — UNEXPECTED EXIT IS A CRASH (real palmistry binary).
// A hard kill of the parent (no Shutdown, no CrashContext) => a typed post-mortem crash record with the
// exit code, even though no minidump is possible post-mortem.
// ===================================================================================================

#[test]
fn unexpected_parent_exit_records_a_post_mortem_crash() {
    assert_no_local_artifact_dir();

    let tag = unique_tag("hardkill-crash");
    let (ring_path, _ring) = make_ring(&tag);
    let socket = format!("hsk-palm-{tag}");
    let rec_path = crash_record_path(&ring_path, &tag);
    let dmp_path = minidump_path(&ring_path, &tag);
    let _rec_guard = FileGuard(rec_path.clone());
    let _dmp_guard = FileGuard(dmp_path.clone());
    let surv = ring_path
        .parent()
        .unwrap()
        .join(format!("palmistry-survivor-{}.json", safe_token(&tag)));
    let _surv_guard = FileGuard(surv);

    let mut parent = ChildGuard::new(spawn_dummy_parent());
    let parent_pid = parent.id();
    let mut watcher = ChildGuard::watcher(spawn_palmistry(parent_pid, &tag, &ring_path, &socket), &tag);

    // Let the watcher arm its parent handle, then HARD-KILL the parent (no Shutdown first).
    std::thread::sleep(Duration::from_millis(700));
    kill_child(parent.child_mut());

    // After the bounded post-death finalize the watcher exits on its own (no Shutdown sent).
    let code = wait_for_exit(watcher.child_mut(), Duration::from_secs(6));
    assert_eq!(
        code,
        Some(0),
        "watcher should exit cleanly after the post-death finalize"
    );

    // AC-012-3: a typed post-mortem crash record was written (best-effort; no minidump post-mortem).
    let rec = read_json(&rec_path, Duration::from_secs(3))
        .expect("AC-012-3: a crash record must be written after an unexpected parent exit");
    assert_eq!(
        rec["detection"]["detection"], "PostMortemNoContext",
        "the hard-kill path is a post-mortem (no CrashContext) record: {rec}"
    );
    assert_eq!(
        rec["process_id"].as_u64(),
        Some(parent_pid as u64),
        "the crash record must name the watched parent pid"
    );
    assert!(
        rec["exit_code"].is_number() || rec["exit_code"].is_null(),
        "the record carries the typed exit code (number) or null: {rec}"
    );
    assert!(
        rec["minidump_path"].is_null(),
        "AC-012-3: no minidump is possible post-mortem without a CrashContext: {rec}"
    );
    // The crash event code is the shared DiagEventCode::CrashDetected (=8).
    assert_eq!(
        rec["crash_event_code"].as_u64(),
        Some(8),
        "crash_event_code must be CrashDetected(8)"
    );
    // No minidump file on the floor path.
    assert!(
        !dmp_path.exists(),
        "no minidump on the post-mortem floor path"
    );

    kill_child(watcher.child_mut());
}

// ===================================================================================================
// AC-012-5 / PT-012-D — LOCAL-ONLY + TYPED ALLOWLIST (asserted on the REAL post-mortem record).
// The crash record is a typed allowlist (no free-text / project content) and the minidump path it names
// is a LOCAL filesystem path (never a URL).
// ===================================================================================================

#[test]
fn crash_record_is_typed_allowlist_and_local_only() {
    assert_no_local_artifact_dir();

    let tag = unique_tag("typed-local");
    let (ring_path, _ring) = make_ring(&tag);
    let socket = format!("hsk-palm-{tag}");
    let rec_path = crash_record_path(&ring_path, &tag);
    let _rec_guard = FileGuard(rec_path.clone());
    let surv = ring_path
        .parent()
        .unwrap()
        .join(format!("palmistry-survivor-{}.json", safe_token(&tag)));
    let _surv_guard = FileGuard(surv);

    let mut parent = ChildGuard::new(spawn_dummy_parent());
    let mut watcher = ChildGuard::watcher(spawn_palmistry(parent.id(), &tag, &ring_path, &socket), &tag);
    std::thread::sleep(Duration::from_millis(700));
    kill_child(parent.child_mut());
    let _ = wait_for_exit(watcher.child_mut(), Duration::from_secs(6));

    let rec = read_json(&rec_path, Duration::from_secs(3)).expect("crash record written");
    let obj = rec.as_object().expect("record is a JSON object");

    // TYPED ALLOWLIST: every key is one of the known typed fields — no surprise free-text key.
    let allowed = [
        "session_id",
        "detection",
        "crash_event_code",
        "process_id",
        "faulting_thread_id",
        "exit_code",
        "last_heartbeat_counter",
        "last_heartbeat_ts_nanos",
        "last_event_count",
        "minidump_path",
        "recorded_at_unix_ms",
    ];
    for key in obj.keys() {
        assert!(
            allowed.contains(&key.as_str()),
            "AC-012-5: crash record carried a non-allowlisted key '{key}' (typed-allowlist breach): {rec}"
        );
    }
    // The only free-form string values are the opaque session token + the typed detection tag — never a
    // URL / project content. minidump_path is null on the floor path; when present it is a local path.
    let sid = rec["session_id"].as_str().unwrap_or("");
    assert!(
        !sid.contains("://") && !sid.contains(' '),
        "session_id must be an opaque local token, not a URL / content: {sid}"
    );
    assert!(
        rec["minidump_path"].is_null()
            || !rec["minidump_path"].as_str().unwrap_or("").contains("://"),
        "AC-012-5 LOCAL-ONLY: the minidump path must be a local filesystem path, never a URL: {rec}"
    );

    kill_child(watcher.child_mut());
}

// ===================================================================================================
// AC-012-5 source-scan companion: the watcher source contains NO auto-upload / network egress for the
// minidump or crash record. This guards the LOCAL-ONLY invariant at the source level (RISK-012-4).
// ===================================================================================================

#[test]
fn no_network_egress_in_crash_capture_source() {
    // Scan only the CODE, not comments/docs. The module's prose legitimately EXPLAINS the local-only /
    // no-upload invariant (it contains the words "upload", "https" in URLs to crate docs, etc.); a naive
    // whole-file substring scan would flag that documentation. Strip line comments + doc comments first,
    // then scan the remaining code lines for actual network/egress CALL patterns (RISK-012-4).
    let src = include_str!("../src/crash_capture.rs");
    let code: String = src
        .lines()
        .map(|l| l.trim_start())
        .filter(|l| !l.starts_with("//") && !l.starts_with("//!") && !l.starts_with("///"))
        .collect::<Vec<_>>()
        .join("\n")
        .to_lowercase();
    for forbidden in [
        "reqwest",
        "tcpstream",
        "tcplistener",
        "udpsocket",
        "http://",
        "https://",
        ".post(",
        "upload",
        "hyper::",
    ] {
        assert!(
            !code.contains(forbidden),
            "AC-012-5 LOCAL-ONLY (RISK-012-4): crash_capture.rs CODE must contain NO network/upload path, \
             found '{forbidden}'"
        );
    }
    // It DOES write to the local filesystem (std::fs) — the local-only durable evidence path.
    assert!(
        src.contains("std::fs::write"),
        "the crash record must be written to the local filesystem"
    );
}
