pub use mcp_wire::binding::*;

#[cfg(test)]
use std::path::PathBuf;
#[cfg(test)]
include!("../../../handshake_host_ports/mcp_wire/src/binding_private.rs");

#[cfg(test)]
mod tests {
    use super::*;

    static BINDING_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn test_birth(label: &str) -> ProcessBirthIdentity {
        ProcessBirthIdentity::Linux {
            boot_id: label.to_owned(),
            start_time_ticks: 1,
        }
    }

    #[test]
    fn current_process_binding_carries_stable_birth_identity() {
        let first = McpBinding::for_current_process("127.0.0.1:1".to_owned(), None, "a".repeat(64))
            .expect("first current-process binding");
        let second =
            McpBinding::for_current_process("127.0.0.1:2".to_owned(), None, "b".repeat(64))
                .expect("second current-process binding");
        assert_eq!(first.pid, std::process::id());
        assert_eq!(first.process_birth, second.process_birth);
    }

    #[test]
    fn binding_round_trips_through_json_with_pipe() {
        let b = McpBinding {
            tcp_addr: "127.0.0.1:54321".to_owned(),
            pipe_name: Some(r"\\.\pipe\handshake_swarm_4242".to_owned()),
            token: "a".repeat(64),
            pid: 4242,
            process_birth: test_birth("server-4242"),
        };
        let json = b.to_json_string().expect("serialize");
        let back: McpBinding = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(b, back);
        assert!(json.contains("tcp_addr"));
        assert!(json.contains("pipe_name"));
        assert!(json.contains("token"));
        assert!(json.contains("process_birth"));
    }

    #[test]
    fn pipe_name_omitted_when_none() {
        let b = McpBinding {
            tcp_addr: "127.0.0.1:1".to_owned(),
            pipe_name: None,
            token: "t".to_owned(),
            pid: 1,
            process_birth: test_birth("server-1"),
        };
        let json = b.to_json_string().expect("serialize");
        assert!(
            !json.contains("pipe_name"),
            "None pipe_name is skipped: {json}"
        );
    }

    #[test]
    fn binding_path_ends_with_expected_components() {
        let _guard = BINDING_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let p = binding_path();
        let s = p.to_string_lossy().replace('\\', "/");
        assert!(
            s.ends_with(&format!("handshake/{BINDING_FILE_NAME}")),
            "path was {s}"
        );
    }

    #[test]
    fn unpublished_binding_temp_is_removed_during_unwind() {
        let tmp = std::env::temp_dir().join(format!(
            "hsk_mcp_binding_unwind_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).expect("create unpublished binding test root");
        let unpublished_path = tmp.join("swarm_mcp_binding.unpublished.tmp");

        let unwind = std::panic::catch_unwind(|| {
            std::fs::write(&unpublished_path, b"secret-session-token")
                .expect("write unpublished binding token");
            let _unpublished = UnpublishedBindingTemp::new(unpublished_path.clone());
            panic!("exercise unpublished binding unwind cleanup");
        });

        assert!(unwind.is_err(), "test must exercise the unwinding path");
        assert!(
            !unpublished_path.exists(),
            "unwinding must not leave an unpublished token file"
        );
        let residue = std::fs::read_dir(&tmp)
            .expect("read unpublished binding test root")
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "tmp"))
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        assert!(residue.is_empty(), "unpublished temp residue: {residue:?}");
        std::fs::remove_dir_all(&tmp).expect("remove unpublished binding test root");
    }

    #[test]
    fn write_then_remove_is_idempotent() {
        let _guard = BINDING_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Point the resolver at a temp dir via the platform env var so the test never touches the real
        // user app-data location. We restore the var after.
        let tmp = std::env::temp_dir().join(format!("hsk_mcp_binding_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).expect("mk tmp");

        #[cfg(target_os = "windows")]
        let var = "LOCALAPPDATA";
        #[cfg(not(target_os = "windows"))]
        let var = "XDG_DATA_HOME";
        let prev = std::env::var_os(var);
        std::env::set_var(var, &tmp);

        let b = McpBinding {
            tcp_addr: "127.0.0.1:9".to_owned(),
            pipe_name: None,
            token: "z".repeat(64),
            pid: std::process::id(),
            process_birth: process_birth_identity(std::process::id())
                .expect("current test process birth identity"),
        };
        let written = write_binding(&b).expect("write");
        assert!(written.exists(), "binding file exists after write");
        let read_back: McpBinding =
            serde_json::from_str(&std::fs::read_to_string(&written).unwrap()).unwrap();
        assert_eq!(read_back, b);

        remove_binding(&b).expect("remove");
        assert!(!written.exists(), "binding file gone after remove");
        // Second remove is a no-op (idempotent).
        remove_binding(&b).expect("remove idempotent");

        // restore env + clean up
        match prev {
            Some(v) => std::env::set_var(var, v),
            None => std::env::remove_var(var),
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn older_server_shutdown_never_removes_newer_server_binding() {
        let _guard = BINDING_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp =
            std::env::temp_dir().join(format!("hsk_mcp_binding_owner_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).expect("mk tmp");

        #[cfg(target_os = "windows")]
        let var = "LOCALAPPDATA";
        #[cfg(not(target_os = "windows"))]
        let var = "XDG_DATA_HOME";
        let prev = std::env::var_os(var);
        std::env::set_var(var, &tmp);

        let server_a = McpBinding {
            tcp_addr: "127.0.0.1:41001".to_owned(),
            pipe_name: None,
            token: "a".repeat(64),
            pid: 41001,
            process_birth: test_birth("server-a"),
        };
        let server_b = McpBinding {
            tcp_addr: "127.0.0.1:41002".to_owned(),
            pipe_name: None,
            token: "b".repeat(64),
            pid: 41002,
            process_birth: test_birth("server-b"),
        };
        let path = write_binding(&server_a).expect("server A publishes");
        write_binding(&server_b).expect("server B replaces active discovery");

        remove_binding(&server_a).expect("server A shutdown is ownership checked");
        let still_current: McpBinding = serde_json::from_str(
            &std::fs::read_to_string(&path).expect("server B binding remains discoverable"),
        )
        .expect("parse server B binding");
        assert_eq!(still_current, server_b);

        remove_binding(&server_b).expect("current owner removes its own binding");
        assert!(!path.exists());

        match prev {
            Some(value) => std::env::set_var(var, value),
            None => std::env::remove_var(var),
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn concurrent_stale_teardown_cannot_remove_newer_live_binding() {
        let _guard = BINDING_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = std::env::temp_dir().join(format!(
            "hsk_mcp_binding_concurrent_owner_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).expect("mk tmp");

        #[cfg(target_os = "windows")]
        let var = "LOCALAPPDATA";
        #[cfg(not(target_os = "windows"))]
        let var = "XDG_DATA_HOME";
        let prev = std::env::var_os(var);
        std::env::set_var(var, &tmp);

        let stale = McpBinding {
            tcp_addr: "127.0.0.1:42001".to_owned(),
            pipe_name: None,
            token: "a".repeat(64),
            pid: 42001,
            process_birth: test_birth("stale-server"),
        };
        let live = McpBinding {
            tcp_addr: "127.0.0.1:42002".to_owned(),
            pipe_name: None,
            token: "b".repeat(64),
            pid: 42002,
            process_birth: test_birth("live-server"),
        };
        let path = write_binding(&stale).expect("stale server publishes first");

        // Hold the exact OS lock used by production, then release a stale teardown and replacement
        // writer together. Both production operations must block here; after release, either legal
        // serialization order leaves the newer binding discoverable.
        let held_lock = acquire_binding_lock(&path).expect("test owns coordination lock");
        let ready = std::sync::Arc::new(std::sync::Barrier::new(3));
        let (done_tx, done_rx) = std::sync::mpsc::channel();

        let remove_ready = ready.clone();
        let remove_done = done_tx.clone();
        let stale_owner = stale.clone();
        let remover = std::thread::spawn(move || {
            remove_ready.wait();
            let result = remove_binding(&stale_owner);
            remove_done.send(("remove", result)).expect("report remove");
        });

        let write_ready = ready.clone();
        let write_done = done_tx;
        let live_owner = live.clone();
        let writer = std::thread::spawn(move || {
            write_ready.wait();
            let result = write_binding(&live_owner).map(|_| ());
            write_done.send(("write", result)).expect("report write");
        });

        ready.wait();
        assert!(
            done_rx
                .recv_timeout(std::time::Duration::from_millis(100))
                .is_err(),
            "publication and teardown must both wait for the process-shared binding lock"
        );
        drop(held_lock);

        for _ in 0..2 {
            let (operation, result) = done_rx
                .recv_timeout(std::time::Duration::from_secs(15))
                .expect("both operations complete after lock release");
            result.unwrap_or_else(|error| panic!("{operation} failed: {error}"));
        }
        remover.join().expect("remover thread");
        writer.join().expect("writer thread");

        let still_current: McpBinding = serde_json::from_str(
            &std::fs::read_to_string(&path).expect("newer binding remains discoverable"),
        )
        .expect("parse newer binding");
        assert_eq!(still_current, live);
        remove_binding(&live).expect("live owner removes its binding");

        match prev {
            Some(value) => std::env::set_var(var, value),
            None => std::env::remove_var(var),
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// WP-KERNEL-012 MT-129: publishing must survive a root long enough to cross the legacy
    /// MAX_PATH limit.
    ///
    /// RED before the fix: every other operation in `atomic_replace` goes through `std::fs`, which
    /// normalizes to the verbatim form internally, but `MoveFileExW` received raw `encode_wide()`
    /// output. The publish therefore created, hardened, wrote and fsynced its temp file and then
    /// failed the rename with ERROR_PATH_NOT_FOUND (os error 3) - a path-not-found for a directory
    /// that demonstrably existed, because the SOURCE name had crossed the limit. The temp name is
    /// `swarm_mcp_binding.{pid}.{19-digit-nanos}.tmp`, so it crosses well before the destination
    /// `.json` does.
    ///
    /// The root below is padded so the temp name lands past 260 characters on any host.
    #[test]
    fn write_binding_survives_a_root_past_the_legacy_max_path_limit() {
        let _guard = BINDING_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Build a deep-but-legal root. Each segment is short enough to be a valid file name; it is the
        // TOTAL length that matters, which is exactly the property under test.
        let mut deep = std::env::temp_dir().join(format!("hsk_mt129_{}", std::process::id()));
        while deep.as_os_str().len() < 200 {
            deep = deep.join("mt129_depth_segment");
        }
        let _ = std::fs::remove_dir_all(&deep);
        std::fs::create_dir_all(&deep).expect("create deep MT-129 root");

        #[cfg(target_os = "windows")]
        let var = "LOCALAPPDATA";
        #[cfg(not(target_os = "windows"))]
        let var = "XDG_DATA_HOME";
        let prev = std::env::var_os(var);
        std::env::set_var(var, &deep);

        let binding = McpBinding {
            tcp_addr: "127.0.0.1:9".to_owned(),
            pipe_name: None,
            token: "m".repeat(64),
            pid: std::process::id(),
            process_birth: process_birth_identity(std::process::id())
                .expect("current test process birth identity"),
        };

        // The env var stays pointed at the deep root until AFTER remove_binding, otherwise the
        // cleanup resolves against the operator REAL app-data path instead of the test root.
        let written = write_binding(&binding)
            .expect("MT-129: publishing under a >MAX_PATH root must succeed");
        assert!(
            written.exists(),
            "binding file exists after a long-path write"
        );
        let read_back: McpBinding = serde_json::from_str(
            &std::fs::read_to_string(&written).expect("read long-path binding"),
        )
        .expect("parse long-path binding");
        assert_eq!(read_back, binding);

        remove_binding(&binding).expect("remove long-path binding");

        match prev {
            Some(value) => std::env::set_var(var, value),
            None => std::env::remove_var(var),
        }
        let _ = std::fs::remove_dir_all(&deep);
    }

    #[test]
    #[cfg(windows)]
    fn verbatim_prefix_preserves_utf16_and_normalizes_drive_and_unc_forms() {
        use std::os::windows::ffi::OsStringExt as _;

        let drive =
            win32_full_verbatim_path(std::path::Path::new(r"C:\hsk\.\one\..\two"), "source")
                .expect("normalize nonexistent drive operand");
        let drive_text = std::ffi::OsString::from_wide(&drive[..drive.len() - 1]);
        assert_eq!(drive_text, std::ffi::OsString::from(r"\\?\C:\hsk\two"));

        let unc = win32_full_verbatim_path(
            std::path::Path::new(r"\\server\share\hsk\.\one\..\two"),
            "destination",
        )
        .expect("normalize nonexistent UNC operand");
        let unc_text = std::ffi::OsString::from_wide(&unc[..unc.len() - 1]);
        assert_eq!(
            unc_text,
            std::ffi::OsString::from(r"\\?\UNC\server\share\hsk\two")
        );

        let non_unicode = vec![b'C' as u16, b':' as u16, b'\\' as u16, 0xd800];
        let prefixed = win32_apply_verbatim_prefix(non_unicode, "source")
            .expect("prefixing stays entirely in UTF-16");
        assert_eq!(prefixed[prefixed.len() - 2], 0xd800);
    }

    #[test]
    #[cfg(windows)]
    fn relative_dot_mixed_separator_long_publish_normalizes_and_cleans_up() {
        let _guard = BINDING_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        struct OwnedArtifactEnv {
            key: &'static str,
            previous: Option<std::ffi::OsString>,
            path: std::path::PathBuf,
        }
        impl Drop for OwnedArtifactEnv {
            fn drop(&mut self) {
                match self.previous.take() {
                    Some(value) => std::env::set_var(self.key, value),
                    None => std::env::remove_var(self.key),
                }
                let _ = std::fs::remove_dir_all(&self.path);
            }
        }

        let artifacts_root = std::env::var_os("HANDSHAKE_ARTIFACTS_ROOT")
            .map(std::path::PathBuf::from)
            .expect("runner must supply the verified artifact root");
        assert!(
            artifacts_root.is_absolute() && artifacts_root.is_dir(),
            "the authorized external Handshake_Artifacts root must already exist: {}",
            artifacts_root.display()
        );
        let artifacts_root = artifacts_root
            .canonicalize()
            .expect("resolve artifact root");
        let mt_root = std::env::var_os("HANDSHAKE_TEST_ARTIFACTS_ROOT")
            .map(std::path::PathBuf::from)
            .expect("runner must supply the assigned artifact owner");
        assert!(mt_root.is_absolute() && mt_root.is_dir());
        let mt_root = mt_root.canonicalize().expect("resolve artifact owner");
        let relative_owner = mt_root
            .strip_prefix(&artifacts_root)
            .expect("assigned owner must be inside the verified artifact root");
        assert!(
            relative_owner.components().count() >= 3,
            "owner must include WP/MT/owner isolation"
        );

        // The governed nextest runner isolates each test in its own process. Move this test's
        // CWD to its assigned owner so a C: source export still exercises a relative D: path.
        struct RestoreCwd(std::path::PathBuf);
        impl Drop for RestoreCwd {
            fn drop(&mut self) {
                std::env::set_current_dir(&self.0).expect("restore test CWD");
            }
        }
        let _cwd = RestoreCwd(std::env::current_dir().expect("original test CWD"));
        std::env::set_current_dir(&mt_root).expect("enter assigned artifact owner");
        static NEXT_ENVELOPE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = NEXT_ENVELOPE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock remains after Unix epoch")
            .as_nanos();
        let envelope = mt_root.join(format!(
            "binding-test-{}-{timestamp}-{sequence}",
            std::process::id()
        ));
        std::fs::create_dir(&envelope)
            .expect("create collision-resistant MT-129 publication envelope");
        let envelope_name = envelope
            .file_name()
            .expect("temporary envelope has a final component");
        let relative_envelope = std::path::PathBuf::from(".").join(envelope_name);
        assert!(relative_envelope.is_relative());
        let mut deep_tail = std::path::PathBuf::from("live");
        while envelope
            .join(&deep_tail)
            .join("handshake")
            .join(BINDING_FILE_NAME)
            .as_os_str()
            .len()
            <= 260
        {
            deep_tail.push("mt129_depth_segment");
        }
        let mixed_root = format!(
            "{}/.\\discarded\\..\\{}",
            relative_envelope.to_string_lossy().replace('\\', "/"),
            deep_tail.display()
        );
        let expected_root = envelope.join(&deep_tail);
        let expected_binding = expected_root.join("handshake").join(BINDING_FILE_NAME);
        assert!(
            expected_binding.as_os_str().len() > 260,
            "the first-publish destination itself must exceed MAX_PATH"
        );
        assert!(
            !expected_binding.exists(),
            "the regression must exercise first publication to a nonexistent destination"
        );

        let var = "LOCALAPPDATA";
        let _owned_artifact = OwnedArtifactEnv {
            key: var,
            previous: std::env::var_os(var),
            path: envelope.clone(),
        };
        std::env::set_var(var, &mixed_root);
        let binding = McpBinding {
            tcp_addr: "127.0.0.1:9".to_owned(),
            pipe_name: None,
            token: "r".repeat(64),
            pid: std::process::id(),
            process_birth: process_birth_identity(std::process::id())
                .expect("current test process birth identity"),
        };

        let written = write_binding(&binding)
            .expect("publish through relative dot-segment mixed-separator long root");
        assert_eq!(
            std::fs::canonicalize(&written).expect("canonicalize published binding"),
            std::fs::canonicalize(&expected_binding).expect("canonicalize expected binding"),
            "GetFullPathNameW must resolve the nonexistent destination by the same rule as the source"
        );
        let parsed: McpBinding = serde_json::from_str(
            &std::fs::read_to_string(&expected_binding).expect("read normalized binding"),
        )
        .expect("parse normalized binding JSON");
        assert_eq!(parsed, binding);
        remove_binding(&binding).expect("remove normalized binding through the same relative root");
        assert!(!expected_binding.exists());
        let residue = std::fs::read_dir(expected_root.join("handshake"))
            .expect("inspect binding directory after cleanup")
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "tmp"))
            .map(|entry| entry.path())
            .collect::<Vec<_>>();
        assert!(residue.is_empty(), "unpublished temp residue: {residue:?}");
    }
}
