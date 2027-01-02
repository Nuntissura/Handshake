//! At a crash of this process the crash watcher (Palmistry) writes its memory to a file, from outside. [`attach`] comes
//! first in the program; [`connect`] follows when the watcher runs, because only then there is somebody to ask.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crash_handler::{make_crash_event, CrashContext, CrashEventResult, CrashHandler};
use minidumper::{Client, SocketName};

/// The kinds of message that `palmistry::crash_capture` knows.
const FAULTING_THREAD: u32 = 1;
const STILL_HERE: u32 = 2;
/// The watcher drops a connection that is silent for two seconds.
const SAY_SO_EVERY: Duration = Duration::from_millis(500);
/// The watcher answers a moment before its crash socket is there.
const CONNECT_FOR: Duration = Duration::from_secs(3);
const CONNECT_EVERY: Duration = Duration::from_millis(100);
/// What fits into the address of a local socket.
const LONGEST_PATH: usize = 107;

/// Read at the crash, so without a lock that a stopped thread could hold.
static CLIENT: OnceLock<Client> = OnceLock::new();
static READY: AtomicBool = AtomicBool::new(false);

/// Whether a crash now leaves the memory of this process in a file.
pub fn is_ready() -> bool {
    READY.load(Ordering::Acquire)
}

/// Handles the crashes of this process for as long as the answer is kept.
pub fn attach() -> Option<CrashHandler> {
    // SAFETY: it runs in a process that has crashed, so it only reads a cell that is never changed again and sends two
    // short messages; the watcher does the work.
    let event = unsafe {
        make_crash_event(|crash: &CrashContext| {
            let written = CLIENT.get().is_some_and(|client| {
                #[cfg(windows)]
                let _ = client.send_message(FAULTING_THREAD, (crash.thread_id as u64).to_le_bytes());
                client.request_dump(crash).is_ok()
            });
            CrashEventResult::Handled(written)
        })
    };
    CrashHandler::attach(event).inspect_err(|error| tracing::warn!(%error, "crashes of this process cannot be handled")).ok()
}

/// Connects with the crash socket of the watcher, on a thread of its own, and keeps the connection.
pub fn connect(socket: &str) {
    if socket.len() > LONGEST_PATH {
        tracing::warn!(socket, "the path of the crash socket is too long; a crash leaves no memory dump");
        return;
    }
    let socket = socket.to_owned();
    let thread = std::thread::Builder::new().name("crash-dumps".to_owned()).spawn(move || keep_connected(&socket));
    if let Err(error) = thread {
        tracing::warn!(%error, "no thread for the connection with the crash watcher; a crash leaves no memory dump");
    }
}

fn keep_connected(socket: &str) {
    let until = Instant::now() + CONNECT_FOR;
    let client = loop {
        match Client::with_name(SocketName::path(socket)) {
            Ok(client) => break client,
            Err(error) if Instant::now() >= until => {
                tracing::warn!(%error, "no connection with the crash watcher; a crash leaves no memory dump");
                return;
            }
            Err(_) => std::thread::sleep(CONNECT_EVERY),
        }
    };
    if CLIENT.set(client).is_err() {
        return;
    }
    let Some(client) = CLIENT.get() else { return };
    READY.store(true, Ordering::Release);
    // Not `ping`: that waits for an answer on the same connection on which a crash waits for its own.
    while client.send_message(STILL_HERE, []).is_ok() {
        std::thread::sleep(SAY_SO_EVERY);
    }
    READY.store(false, Ordering::Release);
}
