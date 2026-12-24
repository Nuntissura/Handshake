//! MT-227: the backend the app starts ends with the app, and a backend that already ran stays.
//!
//! Needs `HSK_TEST_BACKEND_BIN` (a `handshake_core` built from this source) and `HANDSHAKE_ARTIFACTS_ROOT`.
//! Each test has its own data folder and port. A `ping` process stands for the app: ending it is Quit.
#![cfg(windows)]

#[path = "../../../backend/handshake_core/src/storage/owned_vault_test_support.rs"]
mod owned_vault;

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use handshake_native::own_backend::{BackendLaunch, BackendState, OwnBackend};

const LIMIT: Duration = Duration::from_secs(240);

struct Run {
    launch: BackendLaunch,
    /// A backend writes keys into the Windows password storage when it starts; this removes them.
    vault: owned_vault::FreshVault,
    app: Child,
}

impl Run {
    fn new() -> Self {
        let program = PathBuf::from(
            std::env::var_os("HSK_TEST_BACKEND_BIN").expect("set HSK_TEST_BACKEND_BIN"),
        );
        let data_dir = PathBuf::from(
            std::env::var_os("HANDSHAKE_ARTIFACTS_ROOT").expect("set HANDSHAKE_ARTIFACTS_ROOT"),
        )
        .join("handshake-test")
        .join("own-backend")
        .join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&data_dir).expect("data folder");
        let installation =
            owned_vault::OwnedVaultInstallation::of_data_dir(&data_dir).expect("vault names");
        let vault =
            owned_vault::FreshVault::before_open(&data_dir.join("handshake-surreal"), installation)
                .expect("a new installation has no vault entries");
        let address = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("a free port");
        let app = app_stand_in();
        Self {
            launch: BackendLaunch {
                program,
                address,
                data_dir,
                host_scope: uuid::Uuid::new_v4().to_string(),
                owner_pid: app.id(),
            },
            vault,
            app,
        }
    }

    fn quit_app(&mut self) {
        self.app.kill().expect("end the app stand-in");
        self.app.wait().expect("app stand-in ended");
    }
}

fn app_stand_in() -> Child {
    Command::new("ping")
        .args(["-n", "900", "127.0.0.1"])
        .stdout(Stdio::null())
        .spawn()
        .expect("start the app stand-in")
}

fn wait_for(backend: &OwnBackend, wanted: impl Fn(&BackendState) -> bool) -> BackendState {
    let since = Instant::now();
    loop {
        let state = backend.state();
        if wanted(&state) {
            return state;
        }
        assert!(since.elapsed() < LIMIT, "still {state:?}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn running(backend: &OwnBackend) -> u32 {
    let state = wait_for(backend, |state| {
        !matches!(state, BackendState::Starting | BackendState::Closing)
    });
    match state {
        BackendState::Running { process_id } => process_id,
        other => panic!("the backend did not start: {other:?}"),
    }
}

fn accepts(address: SocketAddr) -> bool {
    TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_ok()
}

#[test]
fn own_backend_starts_again_only_when_asked_and_ends_with_the_app() {
    let mut run = Run::new();
    let backend = OwnBackend::start(run.launch.clone());
    let first = running(&backend);

    // Ended from outside: the app says so and starts nothing by itself.
    assert!(Command::new("taskkill")
        .args(["/F", "/PID", &first.to_string()])
        .status()
        .expect("taskkill")
        .success());
    let stopped = wait_for(&backend, |state| matches!(state, BackendState::Stopped(_)));
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(backend.state(), stopped);
    assert_eq!(backend.notice(true).map(|notice| notice.1), Some(true));

    backend.start_again();
    assert_ne!(running(&backend), first);

    // Quit: the backend ends by itself, after its drain and with success.
    run.quit_app();
    let ended = wait_for(&backend, |state| matches!(state, BackendState::Stopped(_)));
    assert!(
        matches!(&ended, BackendState::Stopped(text) if text.contains("exit code: 0")),
        "{ended:?}"
    );
    assert!(!accepts(run.launch.address));

    run.vault
        .finish_after_close()
        .expect("vault entries removed");
    std::fs::remove_dir_all(&run.launch.data_dir).expect("remove the test data");
}

#[test]
fn backend_that_already_ran_is_used_and_stays() {
    let mut run = Run::new();
    // As a person starts it: without an app behind it.
    let mut other = Command::new(&run.launch.program)
        .env(
            "HANDSHAKE_BACKEND_LISTEN_ADDR",
            run.launch.address.to_string(),
        )
        .env("HANDSHAKE_DATA_DIR", &run.launch.data_dir)
        .env("HANDSHAKE_HOST_SCOPE_ID", &run.launch.host_scope)
        .current_dir(&run.launch.data_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the other backend");
    let since = Instant::now();
    while !accepts(run.launch.address) {
        assert!(since.elapsed() < LIMIT, "the other backend does not answer");
        std::thread::sleep(Duration::from_millis(200));
    }

    let backend = OwnBackend::start(run.launch.clone());
    wait_for(&backend, |state| *state == BackendState::FoundRunning);
    run.quit_app();
    std::thread::sleep(Duration::from_secs(5));
    assert!(other.try_wait().expect("poll").is_none(), "it was ended");
    assert!(accepts(run.launch.address));

    // The test's own process, so the test ends it.
    other.kill().expect("end the other backend");
    other.wait().expect("the other backend ended");
    run.vault
        .finish_after_close()
        .expect("vault entries removed");
    std::fs::remove_dir_all(&run.launch.data_dir).expect("remove the test data");
}
