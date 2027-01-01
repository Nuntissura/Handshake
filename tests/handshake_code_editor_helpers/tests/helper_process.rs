use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use handshake_code_editor_helper_process::*;

struct Trusted;

impl FolderTrust for Trusted {
    fn is_trusted(&self, _folder: &Path) -> bool {
        true
    }
}

fn stub(behaviour: &str, project: &Path) -> Program {
    Program::for_project(env!("CARGO_BIN_EXE_helper_stub"), project).args([behaviour])
}

fn lines() -> Limits {
    Limits { framing: Framing::Lines, ..Limits::default() }
}

#[cfg(windows)]
async fn is_gone(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    // SAFETY: the handle is checked, used and closed here.
    tokio::task::spawn_blocking(move || unsafe {
        let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if process.is_null() {
            return true;
        }
        let gone = WaitForSingleObject(process, 5000) == WAIT_OBJECT_0;
        CloseHandle(process);
        gone
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_of_a_project_starts_before_the_folder_is_trusted() {
    let project = tempfile::tempdir().unwrap();
    let program = stub("echo", project.path());
    let refused = Helper::start(&program, &lines(), &NoFolderTrusted);
    assert!(matches!(refused, Err(StartError::NotTrusted(_))));
    let refused = run_to_end(&program, b"", &RunLimits::default(), &NoFolderTrusted).await;
    assert!(matches!(refused, Err(RunError::Start(StartError::NotTrusted(_)))));
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn what_a_program_started_ends_with_it() {
    let project = tempfile::tempdir().unwrap();
    for stop in [true, false] {
        let (helper, mut messages) = Helper::start(&stub("parent", project.path()), &lines(), &Trusted).unwrap();
        let child: u32 = String::from_utf8(messages.next().await.unwrap()).unwrap().parse().unwrap();
        let parent = helper.pid();
        if stop {
            let end = helper.stop(Duration::from_millis(100)).await;
            assert_eq!(end.reason, EndReason::Asked);
        } else {
            drop(helper);
        }
        assert!(is_gone(parent).await && is_gone(child).await);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn messages_arrive_whole_and_in_order_before_a_stop() {
    let project = tempfile::tempdir().unwrap();
    let (helper, mut messages) = Helper::start(&stub("echo", project.path()), &lines(), &Trusted).unwrap();
    for number in 0..500 {
        helper.send(number.to_string().into_bytes()).unwrap();
    }
    let read = async {
        for number in 0..500 {
            assert_eq!(messages.next().await.unwrap(), number.to_string().into_bytes());
        }
        assert!(messages.next().await.is_none());
    };
    let (end, ()) = tokio::join!(helper.stop(Duration::from_secs(10)), read);
    assert_eq!(end.code, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_that_hangs_or_breaks_off_is_ended() {
    let project = tempfile::tempdir().unwrap();
    let limits = Limits { write: Duration::from_millis(200), ..lines() };
    let (helper, _messages) = Helper::start(&stub("sleep", project.path()), &limits, &Trusted).unwrap();
    helper.send(vec![b'x'; 1024 * 1024]).unwrap();
    assert_eq!(helper.ended().await.reason, EndReason::NotReading);

    let (helper, mut messages) =
        Helper::start(&stub("half", project.path()), &Limits::default(), &Trusted).unwrap();
    assert!(messages.next().await.is_none());
    assert_ne!(helper.ended().await.reason, EndReason::Asked);

    let limits = RunLimits { time: Duration::from_millis(200), ..RunLimits::default() };
    let run = run_to_end(&stub("sleep", project.path()), b"", &limits, &Trusted).await;
    assert!(matches!(run, Err(RunError::TooLong)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_that_keeps_crashing_is_not_started_without_end() {
    let project = tempfile::tempdir().unwrap();
    let policy = RestartPolicy { crashes: 2, first_pause: Duration::from_millis(300), ..RestartPolicy::default() };
    let supervisor = Supervisor::new(stub("crash", project.path()), lines(), policy, Arc::new(Trusted));
    let (helper, _messages) = supervisor.start().unwrap();
    assert_eq!(helper.ended().await.code, Some(7));
    assert!(matches!(supervisor.start(), Err(StartError::Waiting(_))));
    tokio::time::sleep(Duration::from_millis(350)).await;
    supervisor.start().unwrap().0.ended().await;
    match supervisor.start() {
        Err(StartError::TooManyCrashes { stderr }) => assert!(stderr.contains("broken on purpose")),
        other => panic!("started again: {}", other.is_ok()),
    }
    supervisor.allow_again();
    assert!(supervisor.start().is_ok());
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_command_line_needs_trust_and_arrives_as_written() {
    let folder = tempfile::tempdir().unwrap();
    let cmd = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/cmd.exe");
    let mut program = Program::without_project(cmd)
        .args(["/d", "/s", "/c"])
        .unquoted(r#""echo "a  b"& echo "c  d"1>&2""#);
    program.folder = folder.path().to_path_buf();
    let limits = Limits { live_stderr: true, ..lines() };
    let refused = Helper::start(&program, &limits, &NoFolderTrusted);
    assert!(matches!(refused, Err(StartError::NotTrusted(_))));

    let (_helper, mut messages) = Helper::start(&program, &limits, &Trusted).unwrap();
    let mut heard = Vec::new();
    while let Some((stream, line)) = messages.next_marked().await {
        heard.push((stream == Stream::Stderr, String::from_utf8(line).unwrap()));
    }
    heard.sort();
    assert_eq!(heard, [(false, r#""a  b""#.to_owned()), (true, r#""c  d""#.to_owned())]);
}

/// Only where the PowerShell of the Microsoft Store is installed.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_program_of_the_store_does_not_start() {
    let link = Path::new(&std::env::var_os("LOCALAPPDATA").unwrap()).join("Microsoft/WindowsApps/pwsh.exe");
    if link.symlink_metadata().is_err() {
        println!("not checked: {} is not there", link.display());
        return;
    }
    let project = tempfile::tempdir().unwrap();
    let mark = project.path().join("ran");
    let program = Program::for_project(&link, project.path()).args(["-NoProfile", "-Command", "New-Item ran"]);
    let refused = Helper::start(&program, &lines(), &Trusted);
    assert!(matches!(refused, Err(StartError::FromStore(_))));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!mark.exists());
}
