use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use handshake_code_editor_debug_adapter::*;
use handshake_code_editor_helper_process::Program;
use tokio::runtime::Handle;

struct Host;

impl DebugHost for Host {
    fn has_terminal(&self) -> bool {
        false
    }

    fn run_in_terminal(&self, _request: RunInTerminal, answer: TerminalAnswer) {
        answer.failed("there is no terminal");
    }
}

struct Trust(bool);

impl FolderTrust for Trust {
    fn is_trusted(&self, _folder: &Path) -> bool {
        self.0
    }
}

/// The process numbers of the stub and its child.
#[cfg(windows)]
async fn started(project: &Path) -> Vec<u32> {
    for _ in 0..200 {
        if let Ok(text) = std::fs::read_to_string(project.join("started")) {
            return text.split(' ').map(|number| number.parse().unwrap()).collect();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the program did not start");
}

#[cfg(windows)]
async fn all_gone(processes: Vec<u32>) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    // SAFETY: each handle is checked, used and closed here.
    let gone = |process| unsafe {
        let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, process);
        if process.is_null() {
            return true;
        }
        let gone = WaitForSingleObject(process, 20_000) == WAIT_OBJECT_0;
        CloseHandle(process);
        gone
    };
    tokio::task::spawn_blocking(move || processes.into_iter().all(gone)).await.unwrap()
}

fn debugger(trusted: bool) -> Debugger {
    Debugger::new(Arc::new(Host), Arc::new(Trust(trusted)), SavedDebug::default(), Handle::current())
}

/// The stub stands for a debugger that never answers.
fn request(project: &Path) -> StartRequest {
    StartRequest {
        name: "stub".to_owned(),
        adapter: "stub".to_owned(),
        attach: false,
        configuration: serde_json::Map::new(),
        endpoint: Endpoint::Program(Program::for_project(env!("CARGO_BIN_EXE_stub"), project)),
        project: project.to_path_buf(),
        without_debugging: false,
        end_with: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_debugger_starts_for_a_folder_that_is_not_trusted() {
    let project = tempfile::tempdir().unwrap();
    // Also when the program itself belongs to no project, or the debugger runs already.
    let endpoints = [
        Endpoint::Program(Program::for_project(env!("CARGO_BIN_EXE_stub"), project.path())),
        Endpoint::Server(Program::without_project(env!("CARGO_BIN_EXE_stub"))),
        Endpoint::Address("127.0.0.1".to_owned(), 9),
    ];
    for endpoint in endpoints {
        let debugger = debugger(false);
        let session = debugger.start(StartRequest { endpoint, ..request(project.path()) });
        for _ in 0..100 {
            if session.has_ended() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let failure = session.read(|state| state.failure.clone()).unwrap();
        assert!(session.has_ended() && failure.contains("trust"), "{failure}");
        assert!(!project.path().join("started").exists());
    }
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_debugger_that_does_not_answer_ends_with_all_it_started() {
    for stop in [true, false] {
        let project = tempfile::tempdir().unwrap();
        let debugger = debugger(true);
        let session = debugger.start(request(project.path()));
        let processes = started(project.path()).await;
        if stop {
            session.stop();
            session.stop();
        } else {
            drop((session, debugger));
        }
        assert!(all_gone(processes).await);
    }
}
