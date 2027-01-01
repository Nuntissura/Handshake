//! The watcher beside the shell: it outlives a crash, records it, proves who it is and keeps its records.

use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;

use ed25519_dalek::{Signer, SigningKey};
use palmistry::crash_capture::{CrashServerHandler, MSG_KIND_FAULTING_THREAD_ID};
use palmistry::survivor_store::{assert_typed_allowlist, SurvivorRecord, SurvivorRecordKind, SurvivorStore};
use palmistry_launch::{signed_watcher_challenge_bytes, verify_signed_watcher_reply, SignedWatcherIdentity};
use serde_json::{json, Value};

use crate::host::{holds, root, Ended, Host, SECRET};

/// Every record in the store of a run, read back by a store opened afresh, as after a restart of the watcher.
fn reopened(run: &Ended) -> Vec<SurvivorRecord> {
    let store = SurvivorStore::open(run.dir.join("survivors")).expect("the records open again");
    store.records().iter().map(|stored| stored.record.clone()).collect()
}

/// PROT-041, 042: the freeze of this run is kept, and holds numbers and fixed names only.
pub fn freeze_record_is_kept(run: &Ended) -> Vec<String> {
    let records = reopened(run);
    let mut wrong = Vec::new();
    match records.iter().find(|record| record.kind == SurvivorRecordKind::Freeze) {
        Some(freeze) if freeze.process_id == run.id && freeze.stale_ms >= 5_000 && freeze.last_heartbeat_counter > 0 => {}
        other => wrong.push(format!("the freeze was not kept: {other:?}")),
    }
    wrong.extend(records.iter().filter_map(|record| assert_typed_allowlist(record).err()));
    wrong
}

/// PROT-038, 045, 080, 042: a shell that is killed, or crashes, leaves a watcher that records it and ends by itself. The
/// text of the crash is in no record.
#[test]
fn the_watcher_outlives_a_killed_and_a_crashed_shell() {
    let mut wrong = Vec::new();
    for (run, code) in [("hold", 1), ("panic", 101)] {
        let host = Host::start(run, &[]);
        let started = host.until("HSK_SHELL_PALMISTRY state=launched");
        let Some(watcher) = host.watcher() else {
            wrong.push(format!("{run}: no watcher (started: {started}): {}", host.output()));
            continue;
        };
        if run == "hold" {
            if !host.until("READY") {
                wrong.push(format!("{run}: not ready: {}", host.output()));
            }
            host.kill();
        }
        let ended = host.finish(40);
        if ended.code != Some(code) {
            wrong.push(format!("{run}: ended with {:?}: {}", ended.code, ended.output));
        }
        if watcher.exit(20) != Some(0) {
            wrong.push(format!("{run}: the watcher did not end by itself"));
        }
        let records = ended.records();
        let has = |name: &str, wanted: &[(&str, Value)]| {
            records.iter().any(|(path, record)| {
                path.contains(name) && wanted.iter().all(|(field, value)| record[*field] == *value)
            })
        };
        let end = [("abnormal_parent_exit", json!(true)), ("shutdown_received", json!(false)), ("parent_pid", json!(ended.id))];
        let crash = [("process_id", json!(ended.id)), ("exit_code", json!(code))];
        if !has("palmistry-survivor-", &end) || !has("palmistry-crash-", &crash) {
            wrong.push(format!("{run}: not recorded: {records:?}"));
        }
        let kept = reopened(&ended);
        if !kept.iter().any(|record| record.kind == SurvivorRecordKind::Crash && record.process_id == ended.id) {
            wrong.push(format!("{run}: no lasting crash record: {kept:?}"));
        }
        wrong.extend(kept.iter().filter_map(|record| assert_typed_allowlist(record).err()));
        for (place, bytes) in ended.everything_written() {
            if !place.ends_with("output.txt") && holds(&bytes, SECRET) {
                wrong.push(format!("the crash text is in {place}"));
            }
        }
        // The shell leaves the handlers of its program alone: the one the program set ran.
        if run == "panic" && !(ended.output.contains("HOOK") && ended.output.contains(SECRET)) {
            wrong.push(format!("the program's own crash handler did not run: {}", ended.output));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// PROT-039: a program that answers in the watcher's place, without its key or for another start, is refused. (Every
/// other check here starts with the real watcher proving itself.)
#[test]
fn another_program_cannot_pose_as_the_watcher() {
    let id = uuid::Uuid::now_v7();
    let identity = SignedWatcherIdentity {
        protocol_version: 1,
        session_id: id,
        process_instance_id: uuid::Uuid::now_v7(),
        parent_pid: 10,
        watcher_pid: 11,
        ring_version: 2,
        record_size: 120,
        launch_nonce: [3; 16],
        runtime_instance_schema_id: "schema".into(),
        runtime_instance_id: id,
        runtime_host_scope_id: "scope".into(),
        runtime_lease_protocol: "lease".into(),
        runtime_lease_address: [127, 0, 0, 1].into(),
        runtime_lease_port: 1,
        parent_os_creation_time_100ns: 5,
    };
    let (real, impostor) = (SigningKey::from_bytes(&[1; 32]), SigningKey::from_bytes(&[2; 32]));
    let (challenge, transport) = ([8; 32], [9; 32]);
    let accepted = |signer: &SigningKey, claimed: &SigningKey, named: &SignedWatcherIdentity, answered: [u8; 32]| {
        let signed = signed_watcher_challenge_bytes(named, answered, transport).expect("the signed bytes");
        let reply = json!({
            "type": "ProvenanceReadyV1", "identity": named, "challenge": answered, "transport_public_key": transport,
            "public_verifier": claimed.verifying_key().to_bytes(), "signature": signer.sign(&signed).to_bytes().to_vec(),
        });
        let reply = reply.to_string();
        verify_signed_watcher_reply(reply.as_bytes(), &identity, real.verifying_key().to_bytes(), challenge, transport)
            .is_ok()
    };
    let mut other = identity.clone();
    other.watcher_pid = 12;
    let got = [
        accepted(&real, &real, &identity, challenge),
        accepted(&impostor, &real, &identity, challenge),
        accepted(&impostor, &impostor, &identity, challenge),
        accepted(&real, &real, &other, challenge),
        accepted(&real, &real, &identity, [7; 32]),
    ];
    assert_eq!(got, [true, false, false, false, false], "the real one, two forgeries, another watcher, an old answer");
}

/// PROT-040: a crash leaves a crash file that a reader can open, with the threads and the loaded modules.
#[test]
fn a_crash_leaves_a_crash_file_that_can_be_read() {
    let (finished, done) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = finished.send(std::panic::catch_unwind(crash));
    });
    let crashed = done.recv_timeout(Duration::from_secs(30)).expect("the crash file was not finished in time");
    crashed.expect("the crash was captured");
    let bytes = std::fs::read(root().join("crash.dmp")).expect("the crash file");
    let dump = minidump::Minidump::read(bytes.as_slice()).expect("a well-formed crash file");
    let threads = dump.get_stream::<minidump::MinidumpThreadList>().expect("its threads");
    let modules = dump.get_stream::<minidump::MinidumpModuleList>().expect("its modules");
    assert!(!threads.threads.is_empty() && modules.iter().next().is_some());
}

/// A program reports a crash to the watcher's own crash server, which writes the file from outside. Nothing really fails.
fn crash() {
    const THREAD: u64 = 0x00C0_FFEE_1234_5678;
    // Not in the user's Temp folder: there connect was seen to fail with error 10022, depending on what started the checks.
    let socket = root().join("c.s").display().to_string();
    let handler = CrashServerHandler::new(root().join("crash.dmp"));
    let (captured, thread) = (handler.captured_flag(), handler.faulting_thread_id_handle());
    let mut server = minidumper::Server::with_name(minidumper::SocketName::path(&socket)).expect("the crash server");
    let client = Arc::new(minidumper::Client::with_name(minidumper::SocketName::path(&socket)).expect("the program"));
    let serving = std::thread::spawn(move || {
        let _ = server.run(Box::new(handler), &AtomicBool::new(false), Some(Duration::from_secs(5)));
    });
    // SAFETY: the callback only talks to the crash server.
    let event = unsafe {
        crash_handler::make_crash_event(move |context: &crash_handler::CrashContext| {
            let _ = client.send_message(MSG_KIND_FAULTING_THREAD_ID, THREAD.to_le_bytes());
            crash_handler::CrashEventResult::Handled(client.request_dump(context).is_ok())
        })
    };
    let attached = crash_handler::CrashHandler::attach(event).expect("the crash handler");
    let _ = attached.simulate_exception(None);
    serving.join().expect("the crash server ended");
    let _ = std::fs::remove_file(&socket);
    assert!(captured.load(SeqCst), "no crash file was captured");
    assert_eq!(thread.load(SeqCst), THREAD, "the crashed thread");
}
