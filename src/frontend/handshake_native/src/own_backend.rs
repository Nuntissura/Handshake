//! The app starts the backend that lies beside it, and that backend ends when the app does (MT-227).
//!
//! The app never ends a backend itself. It gives the one it starts `--stop-with-process <app pid>`, and that
//! backend shuts down in the normal way when the app's process is gone. A backend that already runs is used
//! and stays. A backend that stopped is shown, and only the person starts it again.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// A backend of an earlier run drains its store before it ends (30, 75 and 35 seconds at most).
const CLOSING_LIMIT: Duration = Duration::from_secs(150);
const STEP: Duration = Duration::from_millis(200);
/// How an automated start ends when another Handshake window is open.
pub const ALREADY_OPEN_EXIT_CODE: i32 = 3;

static APP_BACKEND: OnceLock<OwnBackend> = OnceLock::new();

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackendState {
    Starting,
    /// The backend of an earlier run has not ended yet.
    Closing,
    /// Started by this app and answering.
    Running {
        process_id: u32,
    },
    /// It was running already. It does not end with this app.
    FoundRunning,
    /// What the person is told.
    Stopped(String),
}

#[derive(Clone, Debug)]
pub struct BackendLaunch {
    pub program: PathBuf,
    pub address: SocketAddr,
    pub data_dir: PathBuf,
    pub host_scope: String,
    /// The backend ends when this process does.
    pub owner_pid: u32,
}

#[derive(Clone)]
pub struct OwnBackend {
    launch: Arc<BackendLaunch>,
    state: Arc<Mutex<BackendState>>,
    /// A backend has answered in this run.
    used: Arc<AtomicBool>,
    /// Another one has answered since, and the app has not heard of it.
    restarted: Arc<AtomicBool>,
}

impl OwnBackend {
    pub fn start(launch: BackendLaunch) -> Self {
        let backend = Self {
            launch: Arc::new(launch),
            state: Arc::new(Mutex::new(BackendState::Stopped(String::new()))),
            used: Arc::default(),
            restarted: Arc::default(),
        };
        backend.start_again();
        backend
    }

    pub fn state(&self) -> BackendState {
        self.lock().clone()
    }

    pub fn is_starting(&self) -> bool {
        matches!(*self.lock(), BackendState::Starting | BackendState::Closing)
    }

    /// Does nothing while a start is under way or the started backend runs.
    pub fn start_again(&self) {
        {
            let mut state = self.lock();
            if matches!(
                *state,
                BackendState::Starting | BackendState::Closing | BackendState::Running { .. }
            ) {
                return;
            }
            *state = BackendState::Starting;
        }
        let backend = self.clone();
        std::thread::spawn(move || backend.run());
    }

    /// `true` once after a backend has come up in place of one that answered before. It has no workspace open.
    pub fn take_restarted(&self) -> bool {
        self.restarted.swap(false, Ordering::AcqRel)
    }

    /// What the status line says, and whether it offers to start the backend. `unreachable` is the app's own
    /// finding that the backend does not answer.
    pub fn notice(&self, unreachable: bool) -> Option<(String, bool)> {
        match self.state() {
            BackendState::Starting => Some(("Starting the backend...".to_owned(), false)),
            BackendState::Closing => Some(("Handshake is still closing...".to_owned(), false)),
            BackendState::Running { .. } => None,
            BackendState::FoundRunning if unreachable => {
                Some(("The backend stopped.".to_owned(), true))
            }
            BackendState::FoundRunning => {
                Some(("The backend was already running".to_owned(), false))
            }
            BackendState::Stopped(message) => Some((message, true)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, BackendState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn set(&self, state: BackendState) {
        tracing::info!(?state, "own backend");
        if matches!(
            state,
            BackendState::Running { .. } | BackendState::FoundRunning
        ) && self.used.swap(true, Ordering::AcqRel)
        {
            self.restarted.store(true, Ordering::Release);
        }
        *self.lock() = state;
    }

    fn run(&self) {
        let address = self.launch.address;
        let since = Instant::now();
        while earlier_backend_lives(address) && since.elapsed() < CLOSING_LIMIT {
            self.set(BackendState::Closing);
            std::thread::sleep(STEP);
        }
        if answers(address) {
            self.set(BackendState::FoundRunning);
            return;
        }
        self.set(BackendState::Starting);
        let logs = self.launch.data_dir.join("logs");
        let mut child = match self.spawn() {
            Ok(child) => child,
            Err(error) => {
                self.set(BackendState::Stopped(format!(
                    "The backend could not be started: {error}"
                )));
                return;
            }
        };
        loop {
            let ended = match child.try_wait() {
                Ok(None) => None,
                Ok(Some(status)) => Some(status.to_string()),
                Err(error) => Some(error.to_string()),
            };
            if let Some(ended) = ended {
                // Another backend can have taken the store and the port first.
                self.set(if answers(address) {
                    BackendState::FoundRunning
                } else {
                    BackendState::Stopped(format!(
                        "The backend stopped ({ended}). Logs: {}",
                        logs.display()
                    ))
                });
                return;
            }
            if self.state() == BackendState::Starting && answers(address) {
                self.set(BackendState::Running {
                    process_id: child.id(),
                });
            }
            std::thread::sleep(STEP);
        }
    }

    fn spawn(&self) -> io::Result<Child> {
        let launch = &self.launch;
        let logs = launch.data_dir.join("logs");
        std::fs::create_dir_all(&logs)?;
        // What the backend says before its own log exists, and a panic.
        let errors = File::create(logs.join("handshake_core-start.log"))?;
        let mut command = Command::new(&launch.program);
        command
            .arg("--stop-with-process")
            .arg(launch.owner_pid.to_string())
            .env("HANDSHAKE_BACKEND_LISTEN_ADDR", launch.address.to_string())
            .env("HANDSHAKE_DATA_DIR", &launch.data_dir)
            .env(
                handshake_runtime_instance::HANDSHAKE_HOST_SCOPE_ID_ENV,
                &launch.host_scope,
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(errors);
        // Without a value the backend takes these from its working folder, which a double click chooses.
        for (name, folder) in [
            ("HANDSHAKE_WORKSPACE_ROOT", "workspace"),
            ("HANDSHAKE_ARTIFACTS_ROOT", "artifacts"),
        ] {
            if std::env::var_os(name)
                .map_or(true, |value| value.to_string_lossy().trim().is_empty())
            {
                let folder = launch.data_dir.join(folder);
                std::fs::create_dir_all(&folder)?;
                command.env(name, folder);
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        command.spawn()
    }
}

/// The backend of this app, if a backend lies beside it.
pub fn current() -> Option<&'static OwnBackend> {
    APP_BACKEND.get()
}

/// Called by `main` before anything reads the environment. `Some`: another Handshake window is open and this
/// start ends here with that exit code; a `quiet_launch` (an automated run) gets no dialog. Without a backend
/// program beside the app, nothing happens.
pub fn start_beside_app(quiet_launch: bool) -> Option<i32> {
    if !cfg!(windows) {
        return None;
    }
    let Some(program) = std::env::current_exe()
        .ok()
        .and_then(|app| Some(app.parent()?.join(crate::installer::CORE_BINARY_NAME)))
        .filter(|program| program.is_file())
    else {
        return None;
    };
    let Ok(address) = crate::backend_client::BACKEND_BASE_URL
        .trim_start_matches("http://")
        .parse::<SocketAddr>()
    else {
        return None;
    };
    // Closing one of two windows would end the backend under the other.
    if !first_app(address) {
        if quiet_launch {
            eprintln!("handshake-native: Handshake is already open.");
            return Some(ALREADY_OPEN_EXIT_CODE);
        }
        rfd::MessageDialog::new()
            .set_title("Handshake")
            .set_description("Handshake is already open.")
            .show();
        return Some(0);
    }
    match folders() {
        Ok((data_dir, host_scope)) => {
            // The app and its crash watcher need the same value as the backend.
            std::env::set_var(
                handshake_runtime_instance::HANDSHAKE_HOST_SCOPE_ID_ENV,
                &host_scope,
            );
            APP_BACKEND.get_or_init(|| {
                OwnBackend::start(BackendLaunch {
                    program,
                    address,
                    data_dir,
                    host_scope,
                    owner_pid: std::process::id(),
                })
            });
        }
        Err(error) => eprintln!("handshake-native: the backend was not started: {error}"),
    }
    None
}

/// The data folder and this computer's name for itself. A value in the environment wins. Else the folder is
/// the one the store has without any setting (on Windows `%LOCALAPPDATA%\handshake`), and the name is made
/// once and kept in the data folder. An existing store is neither touched nor moved.
fn folders() -> io::Result<(PathBuf, String)> {
    let data_dir = match std::env::var_os("HANDSHAKE_DATA_DIR").filter(|value| !value.is_empty()) {
        Some(value) => PathBuf::from(value),
        None => dirs::data_local_dir()
            .ok_or_else(|| io::Error::other("there is no local application data folder"))?
            .join("handshake"),
    };
    if let Some(value) = std::env::var(handshake_runtime_instance::HANDSHAKE_HOST_SCOPE_ID_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
    {
        return Ok((data_dir, value));
    }
    std::fs::create_dir_all(&data_dir)?;
    // One file for each computer, so that a copied data folder does not carry the name to another one.
    let computer = std::env::var("COMPUTERNAME").unwrap_or_default();
    let file = data_dir.join(format!("host-scope-{computer}.txt"));
    let kept = std::fs::read_to_string(&file).unwrap_or_default();
    if !kept.trim().is_empty() {
        return Ok((data_dir, kept.trim().to_owned()));
    }
    let made = uuid::Uuid::new_v4().to_string();
    std::fs::write(&file, &made)?;
    Ok((data_dir, made))
}

/// Whether the answer on this address is the health answer of Handshake's backend.
fn answers(address: SocketAddr) -> bool {
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_millis(500)) else {
        return false;
    };
    let limit = Some(Duration::from_secs(2));
    if stream.set_read_timeout(limit).is_err()
        || stream.set_write_timeout(limit).is_err()
        || stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .is_err()
    {
        return false;
    }
    let mut answer = Vec::new();
    // A timeout still leaves what arrived.
    let _ = stream.take(16 * 1024).read_to_end(&mut answer);
    String::from_utf8_lossy(&answer).contains(r#""component":"handshake_core""#)
}

/// A name in the Windows session, as the UTF-16 text the system calls take.
#[cfg(windows)]
fn session_name(what: &str, address: SocketAddr) -> Vec<u16> {
    format!("Local\\{what}-{address}\0")
        .encode_utf16()
        .collect()
}

/// Claims the name of the one app for this backend address; the claim lasts as long as the process.
#[cfg(windows)]
fn first_app(address: SocketAddr) -> bool {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    let name = session_name("HandshakeApp", address);
    let claim = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    claim.is_null() || unsafe { GetLastError() } != ERROR_ALREADY_EXISTS
}

/// A backend that an app started holds this name until it ends (handshake_core/src/main.rs).
#[cfg(windows)]
fn earlier_backend_lives(address: SocketAddr) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
    let name = session_name("HandshakeOwnedBackend", address);
    let found = unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) };
    if found.is_null() {
        return false;
    }
    unsafe { CloseHandle(found) };
    true
}

#[cfg(not(windows))]
fn first_app(_address: SocketAddr) -> bool {
    true
}

#[cfg(not(windows))]
fn earlier_backend_lives(_address: SocketAddr) -> bool {
    false
}
