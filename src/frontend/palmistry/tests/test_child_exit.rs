//! WP-KERNEL-012 MT-205: what Palmistry records of a registered child that ends, and of the registered children
//! when the host fails. Both tests drive the real `palmistry` binary against a host that they hard-kill.

#![cfg(windows)]

use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use handshake_diag_ring::ring::DEFAULT_CAPACITY;
use handshake_diag_ring::DiagRingWriter;
use serde_json::{json, Value};
use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::Threading::GetProcessTimes;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// A process of this test, ended when the test is done with it.
struct OwnedChild(Child);

impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn(program: &str, args: &[&str]) -> OwnedChild {
    OwnedChild(
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn a test process"),
    )
}

/// Runs for about a minute, so a process that a failed test leaves behind ends by itself.
fn spawn_sleeper() -> OwnedChild {
    spawn("ping", &["-n", "60", "127.0.0.1"])
}

/// Ends at once with exit code 7. The handle held here keeps the pid from being used again.
fn spawn_ending_child() -> OwnedChild {
    spawn("cmd", &["/C", "exit", "7"])
}

fn creation_time_100ns(child: &Child) -> u64 {
    let [mut created, mut exited, mut kernel, mut user] = [FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    }; 4];
    // SAFETY: the handle of a child that this test holds, and four valid out-pointers.
    #[allow(unsafe_code)]
    let read = unsafe {
        GetProcessTimes(
            child.as_raw_handle(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    };
    assert_ne!(read, 0, "read the creation time of a test child");
    (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime)
}

/// The watcher under test with its host and its private folder.
struct Watched {
    directory: PathBuf,
    socket: String,
    host: OwnedChild,
    watcher: OwnedChild,
}

impl Watched {
    fn start(label: &str) -> Self {
        let session = format!(
            "{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let directory = std::env::temp_dir().join(format!("hsk-child-exit-{session}"));
        std::fs::create_dir_all(&directory).expect("create the test folder");
        let ring = directory.join("host.ring");
        DiagRingWriter::create(&ring, DEFAULT_CAPACITY)
            .expect("create ring")
            .write_heartbeat(1, 1);
        let socket = format!("hsk-palm-{session}");
        let host = spawn_sleeper();
        let watcher = OwnedChild(
            Command::new(env!("CARGO_BIN_EXE_palmistry"))
                .env("HANDSHAKE_PARENT_PID", host.0.id().to_string())
                .env("HANDSHAKE_SESSION_ID", &session)
                .env("HANDSHAKE_RING_PATH", &ring)
                .env("HANDSHAKE_CONTROL_SOCK", &socket)
                .env(
                    "HANDSHAKE_PALMISTRY_SURVIVOR_DIR",
                    directory.join("survivors"),
                )
                .env("PALMISTRY_LOG", "warn")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .expect("spawn palmistry watcher"),
        );
        Self {
            directory,
            socket,
            host,
            watcher,
        }
    }

    /// Sends one control message and returns the reply line.
    fn send(&self, message: &Value) -> String {
        use interprocess::local_socket::traits::Stream as _;
        use interprocess::local_socket::{GenericNamespaced, Stream, ToNsName};

        let name = self
            .socket
            .as_str()
            .to_ns_name::<GenericNamespaced>()
            .expect("socket name");
        let deadline = Instant::now() + Duration::from_secs(5);
        let connection = loop {
            match Stream::connect(name.clone()) {
                Ok(connection) => break connection,
                Err(error) => {
                    assert!(Instant::now() < deadline, "connect to the watcher: {error}");
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        };
        let mut reader = BufReader::new(connection);
        writeln!(reader.get_mut(), "{message}").expect("send a control message");
        reader.get_mut().flush().expect("flush");
        let mut reply = String::new();
        reader.read_line(&mut reply).expect("read the reply");
        reply
    }

    fn register(&self, child: &Child, child_session_id: u64, creation_time_100ns: u64) -> String {
        self.register_kind(child, child_session_id, creation_time_100ns, false)
    }

    fn register_kind(
        &self,
        child: &Child,
        child_session_id: u64,
        creation_time_100ns: u64,
        mcp_server: bool,
    ) -> String {
        self.send(&json!({
            "type": "RegisterChild",
            "pid": child.id(),
            "child_session_id": child_session_id,
            "liveness_kind": "FileCounter",
            "liveness_ref": self.directory.join("never-written"),
            "threshold_ms": 60_000,
            "creation_time_100ns": creation_time_100ns,
            "mcp_server": mcp_server,
        }))
    }

    /// The survivor records whose file name starts with `prefix`.
    fn records(&self, prefix: &str) -> Vec<Value> {
        let Ok(entries) = std::fs::read_dir(self.directory.join("survivors")) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with(prefix) && name.ends_with(".json")
            })
            .filter_map(|entry| serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok())
            .collect()
    }

    fn wait_for_records(&self, prefix: &str) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let records = self.records(prefix);
            if !records.is_empty() || Instant::now() >= deadline {
                return records;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        let _ = self.watcher.0.kill();
        let _ = self.watcher.0.wait();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

#[test]
fn an_ended_child_leaves_one_record_with_its_exit_code() {
    let watched = Watched::start("child-end");
    let child = spawn_ending_child();
    let created = creation_time_100ns(&child.0);

    // The same pid with another creation time is another process, and is not taken for the child.
    let refused = watched.register(&child.0, 1, created + 1);
    assert!(refused.contains("ChildRegisterFailed"), "{refused}");
    let registered = watched.register(&child.0, 2, created);
    assert!(registered.contains("Ack"), "{registered}");

    let records = watched.wait_for_records("survivor-child-exit-");
    // The watcher polls every 300 ms: a second report of the same end would be there by now.
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(watched.records("survivor-child-exit-").len(), 1);
    assert_eq!(records.len(), 1, "one record for the ended child");
    let record = &records[0];
    assert_eq!(record["exit_code"], 7, "{record}");
    assert_eq!(record["unexpected_end"], true, "{record}");
    assert_eq!(record["child_process_id"], child.0.id(), "{record}");
    assert_eq!(record["child_session_id"], 2, "{record}");
    assert_eq!(record["child_creation_time_100ns"], created, "{record}");
}

#[test]
fn the_end_of_an_mcp_server_is_unexpected_only_on_the_word_of_the_app() {
    let watched = Watched::start("server-end");
    let child = spawn_ending_child();
    let registered = watched.register_kind(&child.0, 3, creation_time_100ns(&child.0), true);
    assert!(registered.contains("Ack"), "{registered}");

    let records = watched.wait_for_records("survivor-child-exit-");
    assert_eq!(records.len(), 1, "one record for the ended server");
    assert_eq!(records[0]["child_kind"], "McpServer");
    assert_eq!(records[0]["unexpected_end"], false, "{}", records[0]);

    let reply = watched.send(&json!({
        "type": "DeregisterChild",
        "pid": child.0.id(),
        "child_session_id": 3,
        "unexpected_end": true,
    }));
    assert!(reply.contains("Ack"), "{reply}");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let records = watched.records("survivor-child-exit-");
        assert!(records.len() <= 1, "the record is corrected, not repeated");
        if records
            .first()
            .is_some_and(|record| record["unexpected_end"] == true)
        {
            break;
        }
        assert!(Instant::now() < deadline, "the record was not corrected");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_record_of_a_failed_host_lists_its_children_and_which_still_run() {
    let mut watched = Watched::start("host-failure");
    let running = spawn_sleeper();
    let ended = spawn_ending_child();
    for (child, child_session_id) in [(&running, 10), (&ended, 11)] {
        let reply = watched.register(&child.0, child_session_id, creation_time_100ns(&child.0));
        assert!(reply.contains("Ack"), "{reply}");
    }
    assert!(!watched.wait_for_records("survivor-child-exit-").is_empty());

    watched.host.0.kill().expect("hard-kill the host");
    watched.host.0.wait().expect("reap the host");

    let records = watched.wait_for_records("survivor-crash-");
    assert_eq!(records.len(), 1, "one crash record");
    let children = records[0]["children"].as_array().expect("children listed");
    assert_eq!(children.len(), 2, "{children:?}");
    assert_eq!(children[0]["child_process_id"], running.0.id());
    assert_eq!(children[0]["state"], "Alive");
    assert_eq!(children[1]["child_process_id"], ended.0.id());
    assert_eq!(children[1]["state"], "Exited");
    assert_eq!(children[1]["exit_code"], 7);
}
