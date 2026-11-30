//! MT-214 S7 P8a and P8c use the built, standalone watcher. Run each ignored case with its own scoped evidence directory.
#![cfg(windows)]

#[path = "palmistry_live_support/mod.rs"]
mod live;

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use handshake_diag_ring::DiagEventCode;
use handshake_shell::palmistry::{self, LaunchState, PalmistryWatcher, Seams};
use handshake_shell::{ShutdownWatcher, WatcherAck};
use windows_sys::Win32::Foundation::{FILETIME, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, WaitForSingleObject, CREATE_NO_WINDOW,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};

const HEAD_START: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const FINALIZE_BOUND_MS: u32 = 5_000;
const FILETIME_TICKS_PER_MS: u64 = 10_000;
const CHILD_DIRECTORY: &str = "HSK_MT214_P8_PANIC_CHILD_DIR";
const PLANNED_PANIC: &str = "P8c intentional panic after the signed watcher handshake";

#[test]
#[ignore = "P8a: standalone signed watcher, run by the eval agent on the named x64 host"]
fn signed_adapter_acknowledges_and_reaps_on_explicit_shutdown() {
    let directory = live::proof_dir("p8a", "HANDSHAKE_PALMISTRY_EXE");
    let ring = directory.join("watcher.ring");
    let started = palmistry::start(Some(&ring));
    let session = started.inputs.session.session_id.clone();
    assert_eq!(
        started.state,
        LaunchState::Launched,
        "{}",
        started.state_line()
    );
    assert!(started.watcher.confirmed(), "signed handshake was not confirmed");
    assert_eq!(
        started.watcher.acknowledge_shutdown(),
        WatcherAck::Acknowledged
    );
    assert!(
        !started.watcher.holds_watcher(),
        "adapter consumed the owned watcher"
    );

    // The adapter does not write the program's Shutdown marker. P8b observes that marker from the real loop ending.
    let _ = live::ring_markers(&ring, started.inputs.launch_nonce, false);
    live::lifecycle(&directory, &session, std::process::id(), true);
    assert!(!directory
        .join(format!("palmistry-crash-{session}.json"))
        .exists());
    assert!(!directory
        .join(format!("palmistry-crash-{session}.dmp"))
        .exists());
}

#[test]
#[ignore = "P8c: owned panic and standalone watcher finalization, run only by the eval agent"]
fn unasked_watcher_survives_parent_panic_records_and_exits() {
    if let Some(child_directory) = std::env::var_os(CHILD_DIRECTORY) {
        let expected = live::proof_root("HANDSHAKE_PALMISTRY_EXE").join("p8c");
        let directory = PathBuf::from(child_directory);
        assert_eq!(
            directory.canonicalize().expect("proof case directory"),
            expected
        );
        let ring_path = directory.join("watcher.ring");
        let seams = Seams::production();
        let prepared = palmistry::prepare(Some(&ring_path), &seams);
        assert_eq!(prepared.degrade, None);
        let ring = prepared.ring.expect("version 2 ring");
        let lease = prepared.lease.expect("the parent owns its runtime lease");
        let inputs = prepared.inputs;
        let mut handle = palmistry_launch::launch_palmistry_signed_at(
            &palmistry_launch::resolve_palmistry_exe().expect("built watcher"),
            &inputs.session,
            &ring_path,
            &inputs.control_socket,
            &lease,
            inputs.process_instance_id,
            inputs.launch_nonce,
            inputs.signing_seed(),
            inputs.transport_public_key,
        )
        .expect("real signed watcher");
        let (ready, watcher_birth) = handle
            .registration_ready()
            .expect("signed live watcher identity");
        let identity = &ready.identity;
        assert_eq!(identity.parent_pid, std::process::id());
        assert_eq!(identity.session_id.to_string(), inputs.session.session_id);
        assert_eq!(identity.launch_nonce, inputs.launch_nonce);
        let receipt = format!(
            "{} {} {} {}",
            identity.session_id,
            identity.parent_os_creation_time_100ns,
            identity.watcher_pid,
            watcher_birth
        );
        let watcher = PalmistryWatcher::from_handle(handle);
        assert!(watcher.holds_watcher() && watcher.confirmed());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("current time")
            .as_nanos();
        ring.write_heartbeat(1, u64::try_from(now).expect("heartbeat time fits"));
        std::fs::write(directory.join("ready.tmp"), receipt).expect("child identity");
        std::fs::rename(directory.join("ready.tmp"), directory.join("ready"))
            .expect("publish child identity");
        let deadline = Instant::now() + HEAD_START;
        while !directory.join("panic-now").is_file() {
            assert!(Instant::now() < deadline, "parent never released its child");
            std::thread::sleep(POLL_INTERVAL);
        }
        assert!(watcher.holds_watcher(), "still unasked at the panic");
        panic!("{PLANNED_PANIC}");
    }

    let directory = live::proof_dir("p8c", "HANDSHAKE_PALMISTRY_EXE");
    let log = directory.join("panic-child.log");
    let child_log = std::fs::File::create(&log).expect("owned child log");
    // The outer evaluator owns the Job and retains unresolved process evidence on failure.
    let mut child = Command::new(std::env::current_exe().expect("this test executable"))
        .args([
            "--ignored",
            "--exact",
            "--nocapture",
            "--test-threads=1",
            "unasked_watcher_survives_parent_panic_records_and_exits",
        ])
        .env(CHILD_DIRECTORY, &directory)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(child_log.try_clone().expect("child log stdout"))
        .stderr(child_log)
        .spawn()
        .expect("start the owned headless panic child");
    let parent_pid = child.id();
    let start = Instant::now();
    let receipt = loop {
        match std::fs::read_to_string(directory.join("ready")) {
            Ok(receipt) => break receipt,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => panic!("child identity could not be read: {error}"),
        }
        assert!(
            child.try_wait().expect("owned child").is_none(),
            "child exited before readiness: {log:?}"
        );
        assert!(
            start.elapsed() < HEAD_START,
            "TIMEOUT waiting for signed watcher readiness: {log:?}"
        );
        std::thread::sleep(POLL_INTERVAL);
    };
    let [session, parent_birth, watcher_pid, watcher_birth]: [&str; 4] = receipt
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .try_into()
        .expect("four identity fields");
    let session: uuid::Uuid = session.parse().expect("session UUID");
    let (parent_created, _) = process_times(child.as_raw_handle() as HANDLE);
    assert_eq!(
        parent_created,
        parent_birth.parse::<u64>().expect("parent birth")
    );
    let watcher_pid = watcher_pid.parse::<u32>().expect("watcher PID");
    let watcher = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            watcher_pid,
        )
    };
    assert_ne!(
        watcher,
        0,
        "signed watcher PID unavailable: {}",
        io::Error::last_os_error()
    );
    let watcher_handle = unsafe { OwnedHandle::from_raw_handle(watcher as _) };
    let watcher = watcher_handle.as_raw_handle() as HANDLE;
    let (watcher_created, _) = process_times(watcher);
    assert_eq!(
        watcher_created,
        watcher_birth.parse::<u64>().expect("watcher birth")
    );
    assert_eq!(
        unsafe { WaitForSingleObject(watcher, 0) },
        WAIT_TIMEOUT,
        "signed watcher {watcher_pid} was not live before parent panic"
    );
    eprintln!(
        "HSK_MT214_P8C_READY session={session} parent_pid={parent_pid} \
         parent_creation_100ns={parent_created} watcher_pid={watcher_pid} \
         watcher_creation_100ns={watcher_created}"
    );

    std::fs::write(directory.join("panic-now"), []).expect("release owned child");
    assert_eq!(
        unsafe { WaitForSingleObject(child.as_raw_handle() as HANDLE, 10_000) },
        WAIT_OBJECT_0,
        "TIMEOUT waiting for owned parent {parent_pid} birth {parent_created} to exit"
    );
    let (_, parent_exited) = process_times(child.as_raw_handle() as HANDLE);
    assert_eq!(
        child.wait().expect("owned parent reaped").code(),
        Some(101)
    );
    assert!(std::fs::read_to_string(&log)
        .expect("child log")
        .contains(PLANNED_PANIC));
    assert_ne!(parent_exited, 0, "parent must have exited");
    assert_eq!(
        unsafe { WaitForSingleObject(watcher, FINALIZE_BOUND_MS) },
        WAIT_OBJECT_0,
        "TIMEOUT waiting for signed watcher {watcher_pid} birth {watcher_created} without a Shutdown request"
    );
    let (_, watcher_exited) = process_times(watcher);
    let elapsed_100ns = watcher_exited
        .checked_sub(parent_exited)
        .filter(|ticks| *ticks != 0)
        .expect("the watcher must outlive its parent");
    assert!(
        elapsed_100ns <= u64::from(FINALIZE_BOUND_MS) * FILETIME_TICKS_PER_MS,
        "watcher {watcher_pid} exited after the finalize bound: {elapsed_100ns} FILETIME ticks"
    );
    let mut exit = u32::MAX;
    assert_ne!(unsafe { GetExitCodeProcess(watcher, &mut exit) }, 0);
    assert_eq!(exit, 0, "the watcher finalized itself");

    let session = session.to_string();
    live::lifecycle(&directory, &session, parent_pid, false);
    let crash_path = directory.join(format!("palmistry-crash-{session}.json"));
    let crash = std::fs::read_to_string(&crash_path).expect("watcher's post-mortem crash record");
    live::assert_fields(
        &crash,
        &[
            format!(r#""session_id": "{session}""#),
            format!(r#""process_id": {parent_pid}"#),
            format!(
                r#""crash_event_code": {}"#,
                DiagEventCode::CrashDetected.as_u16()
            ),
            r#""detection": "PostMortemNoContext""#.to_owned(),
            r#""exit_code": 101"#.to_owned(),
            r#""last_heartbeat_counter": 1"#.to_owned(),
            r#""minidump_path": null"#.to_owned(),
        ],
    );
    let durable = directory
        .parent()
        .expect("proof root")
        .join("survivors")
        .join(format!("survivor-crash-{session}.json"));
    let survivor = std::fs::read_to_string(&durable).expect("watcher's durable crash survivor");
    live::assert_fields(
        &survivor,
        &[
            r#""kind": "Crash""#.to_owned(),
            format!(r#""session_id": "{session}""#),
            format!(r#""process_id": {parent_pid}"#),
            format!(r#""event_code": {}"#, DiagEventCode::CrashDetected.as_u16()),
            r#""detection": "PostMortemNoContext""#.to_owned(),
            r#""exit_code": 101"#.to_owned(),
            r#""last_heartbeat_counter": 1"#.to_owned(),
            r#""minidump_path": null"#.to_owned(),
        ],
    );
    assert!(!directory
        .join(format!("palmistry-crash-{session}.dmp"))
        .exists());
    eprintln!(
        "HSK_MT214_P8 parent_pid={parent_pid} parent_creation_100ns={parent_created} watcher_pid={watcher_pid} \
         watcher_creation_100ns={watcher_created} watcher_exit={exit} finalize_100ns={elapsed_100ns} \
         post_mortem={} durable_survivor={}",
        crash_path.display(), durable.display()
    );
}

fn process_times(handle: HANDLE) -> (u64, u64) {
    const EMPTY: FILETIME = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut creation, mut exit, mut kernel, mut user) = (EMPTY, EMPTY, EMPTY, EMPTY);
    assert_ne!(
        unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) },
        0,
        "could not read process birth/exit: {}",
        io::Error::last_os_error()
    );
    let ticks =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    (ticks(creation), ticks(exit))
}
