use std::path::Path;
use std::sync::Arc;
#[cfg(windows)]
use std::time::Duration;

use handshake_code_editor_run_tasks::*;
use tokio::runtime::Handle;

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

/// A project with a tasks.json. `outer` needs `stub`, which never ends.
fn project() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir(project.path().join(".vscode")).unwrap();
    let stub = env!("CARGO_BIN_EXE_stub").replace('\\', "/");
    let tasks = format!(
        r#"{{ "version": "2.0.0", "tasks": [
            {{ "label": "stub", "type": "process", "command": "{stub}" }},
            {{ "label": "shell", "type": "shell", "command": "{stub}" }},
            {{ "label": "outer", "dependsOn": "stub", "runOptions": {{ "runOn": "folderOpen" }} }},
        ] }}"#
    );
    std::fs::write(project.path().join(".vscode/tasks.json"), tasks).unwrap();
    project
}

fn start(runner: &TaskRunner, label: &str, project: &Path) -> Arc<TaskRun> {
    let file = TasksFile::read(project).unwrap();
    assert!(file.problems.is_empty(), "{:?}", file.problems);
    runner.start(Plan::new(label, &file.tasks).unwrap(), project)
}

#[tokio::test(flavor = "multi_thread")]
async fn no_task_starts_for_a_folder_that_is_not_trusted() {
    let project = project();
    let runner = TaskRunner::new(Arc::new(Trust(false)), None, Handle::current());
    for label in ["stub", "shell", "outer"] {
        let run = start(&runner, label, project.path());
        assert!(run.ready().await.is_err());
        assert!(matches!(run.read(|state| state.end.clone()), Some(TaskEnd::NotTrusted(_))));
    }
    assert!(!project.path().join("started").exists());
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_task_ends_with_all_it_started() {
    for (label, stop) in [("stub", true), ("shell", true), ("outer", true), ("outer", false)] {
        let project = project();
        let runner = TaskRunner::new(Arc::new(Trust(true)), None, Handle::current());
        let run = start(&runner, label, project.path());
        let processes = started(project.path()).await;
        if stop {
            run.stop();
        } else {
            drop(runner);
        }
        assert!(all_gone(processes).await, "{label}");
    }
}
