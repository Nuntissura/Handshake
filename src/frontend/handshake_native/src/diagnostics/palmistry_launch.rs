//! WP-KERNEL-012 MT-094 (§6.13.3) Palmistry launcher, as the egui host sees it.
//!
//! The launcher itself (resolve, spawn, v2 ring nonce and runtime-instance lease binding, signed ready handshake,
//! child liveness, shutdown with acknowledgement) moved unchanged to the toolkit-free crate
//! `src/frontend/handshake_host_ports/palmistry_launch` (MT-215 S8, AC215-11), so both desktop hosts start the one
//! watcher through the one code path. This module keeps every previous path alive:
//!
//! - `pub use ::palmistry_launch::*` re-exports the whole launcher API under the old module path;
//! - [`DiagSession`] implements the launcher's [`PalmistryLaunchSession`] port and records the launcher markers
//!   through this host's recorder;
//! - the preinstalled-session slot (`main()` to `HandshakeApp::new`) stays here, because it holds a [`DiagSession`];
//! - the connection with the backend stays here ([`advance_watcher_connection`]), because it uses
//!   `crate::internal_diagnostics` and `crate::local_account`; its state lives in the handle's host slot.
//!
//! HBR-QUIET, launch order, wire, signing, timing, ring layout and watcher behaviour are the launcher crate's and
//! are covered by its tests plus the source scans in `tests/test_palmistry_launch.rs`.

pub use ::palmistry_launch::*;

use std::sync::Mutex;

use super::DiagSession;
use crate::internal_diagnostics::{AdoptedDiagnosticProvenance, OwnedPalmistryAdoption, WatcherLine};

impl PalmistryLaunchSession for DiagSession {
    fn session_id(&self) -> &str {
        &self.session_id
    }

    fn ring_path(&self) -> &std::path::Path {
        &self.ring_path
    }

    fn marker_sink(&self) -> Option<LaunchMarkerSink> {
        Some(record_launch_marker)
    }

    /// The own folder of the app, which is the only one where the backend reads signed reports. A folder that the
    /// environment names wins; the watcher inherits it.
    fn survivor_dir(&self) -> Option<std::path::PathBuf> {
        if std::env::var_os(super::ENV_PALMISTRY_SURVIVOR_DIR).is_some() {
            return None;
        }
        crate::internal_diagnostics::prepare_own_survivor_dir()
            .map_err(|error| {
                tracing::warn!(%error, "the folder for crash reports is unavailable; the watcher uses its default folder")
            })
            .ok()
    }
}

/// The egui host's marker sink: the nine-field typed event the launcher always recorded here.
fn record_launch_marker(marker: LaunchMarker) {
    crate::diagnostics::record_with(
        marker.code,
        marker.phase,
        marker.severity,
        marker.thread_id,
        marker.sequence_id,
        marker.counter_a,
        marker.counter_b,
        marker.metric_micros,
        marker.timestamp_nanos,
    );
}

/// `main()`'s settlement of the signed watcher start (AC-014-5, §5.8.6). A start that failed before or at the
/// launcher (ring or recorder install, native lease, provenance, missing `palmistry.exe`, refused signed bootstrap,
/// failed spawn) is logged, records the typed `PalmistryHandshake` `Degraded` marker through this host's recorder (the
/// internal_diagnostics ring and panel) and returns `None`: Handshake runs without the watcher and receipt signing stays
/// disabled. A launched watcher's handshake outcome (`Start` on verified signed readiness, `Degraded` on a failed signed
/// handshake) is recorded by the launcher through [`DiagSession`]'s marker sink, so `Ok` records nothing here.
pub fn watcher_start_or_degrade<T>(startup: std::io::Result<T>) -> Option<T> {
    match startup {
        Ok(started) => Some(started),
        Err(error) => {
            tracing::warn!(
                %error,
                "signed Palmistry startup unavailable; Handshake continues without the watcher and receipt \
                 signing remains disabled"
            );
            record_degraded_marker(Some(record_launch_marker));
            None
        }
    }
}

/// The backend connection of the owned signed watcher for one login. It lives in the handle's host slot
/// ([`PalmistryHandle::host_slot_mut`]); the launcher never reads or clears it.
struct WatcherSlot {
    account: std::sync::Arc<crate::local_account::AuthenticatedContext>,
    workspace_id: String,
    /// `None` when this watcher cannot be connected at all, so that it is not tried again with every frame.
    connection: Option<OwnedPalmistryAdoption>,
}

/// Registers and adopts the owned watcher for the login that has an open Workspace, and keeps the connection. The app
/// calls it once per frame; it never waits. Another login starts anew. Another Workspace of the same login starts
/// anew only while nothing is registered, because a registered watcher belongs to its Workspace.
pub(crate) fn advance_watcher_connection(
    handle: &mut PalmistryHandle,
    runtime: &tokio::runtime::Handle,
    provenance: &AdoptedDiagnosticProvenance,
    admitted: Option<(&std::sync::Arc<crate::local_account::AuthenticatedContext>, &str)>,
    backend_base_url: &str,
) {
    let slot = handle.host_slot_mut().as_ref().and_then(|slot| slot.downcast_ref::<WatcherSlot>());
    let keep = slot.is_some_and(|slot| match admitted {
        Some((account, workspace_id)) => std::sync::Arc::ptr_eq(&slot.account, account)
            && (slot.workspace_id == workspace_id
                || slot.connection.as_ref().is_some_and(|connection| !connection.refused_for_its_workspace())),
        None => slot.account.is_active()
            && !slot.connection.as_ref().is_some_and(OwnedPalmistryAdoption::refused_for_its_workspace),
    });
    if !keep {
        if handle.host_slot_mut().take().is_some() {
            provenance.invalidate();
        }
        let Some((account, workspace_id)) = admitted else {
            return;
        };
        let connection = watcher_connection(handle, provenance, account, workspace_id, backend_base_url)
            .map_err(|error| {
                tracing::warn!(%error, "the crash watcher cannot be connected");
                provenance.show_watcher_line(WatcherLine::RestartHandshake);
            })
            .ok();
        *handle.host_slot_mut() = Some(Box::new(WatcherSlot {
            account: std::sync::Arc::clone(account),
            workspace_id: workspace_id.to_owned(),
            connection,
        }));
    }
    let (slot, mut child) = handle.host_slot_and_child_probe();
    let Some(connection) = slot
        .as_mut()
        .and_then(|slot| slot.downcast_mut::<WatcherSlot>())
        .and_then(|slot| slot.connection.as_mut())
    else {
        return;
    };
    if child.has_exited().unwrap_or(true) {
        connection.stop(WatcherLine::RestartHandshake);
        return;
    }
    let now = std::time::Instant::now();
    connection.advance(runtime, now);
    connection.import_reports(runtime, now);
}

fn watcher_connection(
    handle: &mut PalmistryHandle,
    provenance: &AdoptedDiagnosticProvenance,
    account: &std::sync::Arc<crate::local_account::AuthenticatedContext>,
    workspace_id: &str,
    backend_base_url: &str,
) -> Result<OwnedPalmistryAdoption, String> {
    let text = |path: &std::path::Path| {
        path.to_str().map(str::to_owned).ok_or("a path of the crash watcher cannot be sent")
    };
    let (ready, creation_time) = handle
        .registration_ready()
        .map(|(ready, creation_time)| (ready.clone(), creation_time))
        .map_err(|error| error.to_string())?;
    let operation_id = handle.adoption_operation_id();
    let control_socket = handle.socket_name().to_owned();
    let process = handle.retained_watcher_process().ok_or("Missing retained Palmistry child image")?;
    let identity = &ready.identity;
    let paths = crate::internal_diagnostics::InternalDiagnosticsPaths::resolve(identity.session_id)
        .map_err(|error| error.to_string())?;
    let request = serde_json::json!({
        "session_id": identity.session_id,
        "launch_nonce": uuid::Uuid::from_bytes(identity.launch_nonce),
        "parent_pid": identity.parent_pid,
        "ring": text(&canonical_spelling(process.ring_path).map_err(|error| error.to_string())?)?,
        "survivor_dir": text(&paths.survivor_dir)?,
        "panic_signal": text(&paths.panic_signal)?,
        "panic_ack": text(&paths.panic_ack)?,
        "shutdown_signal": text(&paths.shutdown_signal)?,
        "ready_signal": text(&paths.ready_signal)?,
        "transport_public_key": hex::encode(ready.transport_public_key),
        "adopt_existing": {
            "process_uuid": identity.process_instance_id,
            "watcher_pid": identity.watcher_pid,
            "os_creation_time_100ns": creation_time.get(),
            "watcher_executable": text(process.executable)?,
            "watcher_executable_sha256": process.executable_sha256,
            "control_socket": control_socket,
            "expected_public_verifier": hex::encode(ready.public_verifier),
            "ring_version": identity.ring_version,
            "record_size": identity.record_size,
            "original_challenge": hex::encode(ready.challenge),
            "original_signature": hex::encode(ready.signature),
            "original_scope": {
                "owner_account_id": account.account_id,
                "actor_principal_id": account.principal_id,
                "authenticated_session_id": account.session_id,
                "access_space_id": account.access_space_id,
                "workspace_id": workspace_id,
            },
            "runtime_instance_schema_id": identity.runtime_instance_schema_id,
            "runtime_instance_id": identity.runtime_instance_id,
            "runtime_host_scope_id": identity.runtime_host_scope_id,
            "runtime_lease_protocol": identity.runtime_lease_protocol,
            "runtime_lease_address": identity.runtime_lease_address,
            "runtime_lease_port": identity.runtime_lease_port,
            "parent_os_creation_time_100ns": identity.parent_os_creation_time_100ns,
        },
    });
    OwnedPalmistryAdoption::new(
        operation_id, ready, provenance.clone(), std::sync::Arc::clone(account), backend_base_url, request, paths,
    )
}

/// The backend accepts only the canonical spelling of the ring path, but Windows can name the folder for temporary
/// files in the short one (`LONGNA~1`).
fn canonical_spelling(path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    let full = std::fs::canonicalize(path)?;
    let drive = full
        .to_str()
        .and_then(|text| text.strip_prefix(r"\\?\"))
        .filter(|text| text.as_bytes().get(1) == Some(&b':'))
        .map(std::path::PathBuf::from);
    Ok(drive.unwrap_or(full))
}

// ----------------------------------------------------------------------------------------------------
// Preinstalled-session handoff (main() -> HandshakeApp::new).
//
// MT-094 creates the MT-081 ring + launches Palmistry in `main()` BEFORE `eframe::run_native` (so the
// whole kittest suite, which builds `HandshakeApp` directly, never spawns a palmistry child — the
// anti-leak rule). `HandshakeApp::new` then REUSES that already-created ring via this process-global slot
// instead of creating a SECOND ring. The kittest path (no `main()`) leaves the slot empty and `new`
// creates its own ring exactly as before.
// ----------------------------------------------------------------------------------------------------

static PREINSTALLED_DIAG_SESSION: Mutex<Option<DiagSession>> = Mutex::new(None);

/// Record the [`DiagSession`] `main()` already created + installed, so [`HandshakeApp::new`] reuses it
/// instead of creating a second ring.
///
/// [`HandshakeApp::new`]: crate::app::HandshakeApp::new
pub fn set_preinstalled_diag_session(session: DiagSession) {
    let mut slot = match PREINSTALLED_DIAG_SESSION.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    *slot = Some(session);
}

/// Take the preinstalled [`DiagSession`] (consuming it) if `main()` set one. Returns `None` in the
/// kittest path (no `main()`), so the caller creates its own ring.
pub fn take_preinstalled_diag_session() -> Option<DiagSession> {
    let mut slot = match PREINSTALLED_DIAG_SESSION.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    slot.take()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn preinstalled_session_round_trips_then_empties() {
        let session = DiagSession {
            session_id: "preinstall-test".to_string(),
            ring_path: PathBuf::from("/tmp/r.ring"),
        };
        set_preinstalled_diag_session(session.clone());
        assert_eq!(take_preinstalled_diag_session(), Some(session));
        assert_eq!(take_preinstalled_diag_session(), None, "taken once only");
    }

    /// The handle keeps the original handle's auto traits: `Send`, not `Sync`. The host adoption state it stores in
    /// the slot is `Send` and not `Sync` (its retained HTTP attempt is a `dyn Future + Send`).
    #[test]
    fn adoption_state_and_handle_auto_traits_are_send_not_sync() {
        trait AmbiguousIfSync<A> {
            fn some_item() {}
        }
        impl<T: ?Sized> AmbiguousIfSync<()> for T {}
        impl<T: ?Sized + Sync> AmbiguousIfSync<u8> for T {}
        fn is_send<T: Send + 'static>() {}
        is_send::<PalmistryHandle>();
        is_send::<crate::internal_diagnostics::OwnedPalmistryAdoption>();
        let _ = <PalmistryHandle as AmbiguousIfSync<_>>::some_item;
        let _ = <crate::internal_diagnostics::OwnedPalmistryAdoption as AmbiguousIfSync<_>>::some_item;
    }

    /// The marker sink this host hands the launcher records through the host recorder (the nine fields unchanged).
    #[test]
    fn diag_session_hands_the_launcher_its_recorder_sink() {
        let session = DiagSession {
            session_id: uuid::Uuid::from_u128(1).to_string(),
            ring_path: PathBuf::from("/tmp/r.ring"),
        };
        assert!(PalmistryLaunchSession::marker_sink(&session).is_some());
        assert_eq!(PalmistryLaunchSession::session_id(&session), session.session_id);
        assert_eq!(PalmistryLaunchSession::ring_path(&session), session.ring_path.as_path());
    }

    /// S8 conformance (AC215-11): the shell adapter (`LaunchSession`) and this host (`DiagSession`) reach the one
    /// `launch_palmistry_signed_at` validation and command builder, and build the identical watcher argv, including
    /// the v2 `--ring-nonce`, the `--runtime-instance-*` lease and `--signing-process-instance`. Nothing is launched.
    #[test]
    fn shell_adapter_and_egui_host_build_the_same_signed_watcher_argv() {
        let dir = std::env::temp_dir().join(format!(
            "hsk-mt215-s8-egui-conformance-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let session_uuid = uuid::Uuid::now_v7();
        let process_instance = uuid::Uuid::now_v7();
        let nonce = [0x66u8; 16];
        let ring = dir.join("conformance.ring");
        let writer = handshake_diag_ring::ring::DiagRingWriterV2::create(
            &ring,
            handshake_diag_ring::DEFAULT_CAPACITY,
            nonce,
        )
        .unwrap();
        writer.write_heartbeat(1, 2);
        let lease = handshake_runtime_instance::acquire_embedded_runtime_instance_lease(
            session_uuid,
            "mt215-s8-egui-conformance",
        )
        .unwrap();
        let control_socket = control_socket_name(&session_uuid.to_string());
        let exe = std::path::Path::new("palmistry-conformance-never-launched.exe");

        let shell = LaunchSession {
            session_id: session_uuid.to_string(),
            ring_path: ring.clone(),
            marker_sink: None,
        };
        let host = DiagSession {
            session_id: session_uuid.to_string(),
            ring_path: ring.clone(),
        };
        let build = |session: &dyn PalmistryLaunchSession| {
            signed_watcher_argv_without_spawn(
                exe,
                session,
                &ring,
                &control_socket,
                &lease,
                process_instance,
                nonce,
                zeroize::Zeroizing::new(vec![0x77; 32]),
                [0x88; 32],
            )
            .unwrap()
        };
        let shell_argv = build(&shell);
        let host_argv = build(&host);
        assert_eq!(shell_argv, host_argv, "the shell adapter and the egui host must build the identical argv");

        let value_of = |flag: &str| -> std::ffi::OsString {
            let at = host_argv
                .iter()
                .position(|arg| arg == flag)
                .unwrap_or_else(|| panic!("{flag} missing from {host_argv:?}"));
            host_argv[at + 1].clone()
        };
        assert_eq!(value_of("--ring-version"), std::ffi::OsString::from("2"));
        assert_eq!(value_of("--ring-nonce"), std::ffi::OsString::from("66".repeat(16)));
        assert_eq!(
            value_of("--signing-process-instance"),
            std::ffi::OsString::from(process_instance.to_string())
        );
        assert_eq!(
            value_of("--runtime-instance-id"),
            std::ffi::OsString::from(lease.descriptor().instance_id.to_string())
        );
        for flag in [
            "--runtime-instance-schema-id",
            "--runtime-host-scope-id",
            "--runtime-lease-protocol",
            "--runtime-lease-address",
            "--runtime-lease-port",
            "--parent-os-creation-time-100ns",
        ] {
            let _ = value_of(flag);
        }

        // The egui host's real launch goes through the one signed entry point (source scans of the call site and
        // of the launcher crate).
        let main_rs = include_str!("../main.rs");
        assert!(
            main_rs.contains("diagnostics::palmistry_launch::launch_palmistry_signed_at("),
            "the egui host's real launch must go through launch_palmistry_signed_at"
        );
        let launcher = include_str!("../../../handshake_host_ports/palmistry_launch/src/lib.rs");
        assert_eq!(
            launcher.matches("pub fn launch_palmistry_signed_at<").count(),
            1,
            "there is exactly one signed launch entry point"
        );

        drop(writer);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod signed_launch_evidence_tests {
    use ::palmistry_launch::{
        signed_watcher_challenge_bytes, verify_signed_watcher_reply, SignedWatcherIdentity,
    };
    use handshake_runtime_instance::{
        EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID, EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL,
    };

    #[test]
    fn signed_launch_verifier_rejects_forgery_replay_and_legacy_ack() {
        use ed25519_dalek::Signer;
        let identity = SignedWatcherIdentity {
            protocol_version: 1,
            session_id: uuid::Uuid::from_u128(1),
            process_instance_id: uuid::Uuid::from_u128(2),
            parent_pid: 3,
            watcher_pid: 4,
            ring_version: 2,
            record_size: 120,
            launch_nonce: [5; 16],
            runtime_instance_schema_id: EMBEDDED_RUNTIME_INSTANCE_SCHEMA_ID.to_string(),
            runtime_instance_id: uuid::Uuid::from_u128(1),
            runtime_host_scope_id: "signed-wire-unit-test".to_string(),
            runtime_lease_protocol: EMBEDDED_RUNTIME_LOOPBACK_UDP_PROTOCOL.to_string(),
            runtime_lease_address: std::net::Ipv4Addr::LOCALHOST.into(),
            runtime_lease_port: 43210,
            parent_os_creation_time_100ns: 17,
        };
        let seed = zeroize::Zeroizing::new([7; 32]);
        let signer = ed25519_dalek::SigningKey::from_bytes(&seed);
        let verifier = signer.verifying_key().to_bytes();
        let challenge = [8; 32];
        let transport = [9; 32];
        let expected_identity = br#"{"protocol_version":1,"session_id":"00000000-0000-0000-0000-000000000001","process_instance_id":"00000000-0000-0000-0000-000000000002","parent_pid":3,"watcher_pid":4,"ring_version":2,"record_size":120,"launch_nonce":[5,5,5,5,5,5,5,5,5,5,5,5,5,5,5,5],"runtime_instance_schema_id":"hsk.embedded_runtime.instance@2","runtime_instance_id":"00000000-0000-0000-0000-000000000001","runtime_host_scope_id":"signed-wire-unit-test","runtime_lease_protocol":"hsk.embedded_runtime.loopback_udp_exclusive@1","runtime_lease_address":"127.0.0.1","runtime_lease_port":43210,"parent_os_creation_time_100ns":17}"#;
        let mut expected = b"handshake-current-watcher-provenance-v1\0".to_vec();
        expected.extend_from_slice(&(expected_identity.len() as u64).to_le_bytes());
        expected.extend_from_slice(expected_identity);
        expected.extend_from_slice(&[8; 32]);
        expected.extend_from_slice(&[9; 32]);
        assert_eq!(
            signed_watcher_challenge_bytes(&identity, challenge, transport).unwrap(),
            expected,
        );
        let signature = signer
            .sign(&signed_watcher_challenge_bytes(&identity, challenge, transport).unwrap())
            .to_bytes();
        let reply = serde_json::json!({"type":"ProvenanceReadyV1","identity":identity,"challenge":challenge,"transport_public_key":transport,"public_verifier":verifier,"signature":signature.to_vec()});
        let bytes = serde_json::to_vec(&reply).unwrap();
        assert_eq!(
            verify_signed_watcher_reply(&bytes, &identity, verifier, challenge, transport)
                .unwrap()
                .identity,
            identity
        );
        assert!(
            verify_signed_watcher_reply(&bytes, &identity, verifier, [10; 32], transport).is_err()
        );
        assert!(
            verify_signed_watcher_reply(&bytes, &identity, [11; 32], challenge, transport).is_err()
        );
        assert!(
            verify_signed_watcher_reply(&bytes, &identity, verifier, challenge, [12; 32]).is_err()
        );
        for field in ["parent_pid", "watcher_pid", "ring_version", "record_size"] {
            let mut forged = reply.clone();
            forged["identity"][field] = serde_json::json!(99);
            assert!(verify_signed_watcher_reply(
                &serde_json::to_vec(&forged).unwrap(),
                &identity,
                verifier,
                challenge,
                transport
            )
            .is_err());
        }
        for (field, changed) in [
            ("runtime_instance_schema_id", serde_json::json!("wrong-schema")),
            ("runtime_instance_id", serde_json::json!(uuid::Uuid::from_u128(99))),
            ("runtime_host_scope_id", serde_json::json!("wrong-host")),
            ("runtime_lease_protocol", serde_json::json!("wrong-protocol")),
            ("runtime_lease_address", serde_json::json!("127.0.0.2")),
            ("runtime_lease_port", serde_json::json!(43211)),
            ("parent_os_creation_time_100ns", serde_json::json!(18)),
        ] {
            let mut forged = reply.clone();
            forged["identity"][field] = changed;
            assert!(verify_signed_watcher_reply(
                &serde_json::to_vec(&forged).unwrap(),
                &identity,
                verifier,
                challenge,
                transport,
            )
            .is_err());
            let mut missing = reply.clone();
            missing["identity"].as_object_mut().unwrap().remove(field);
            assert!(verify_signed_watcher_reply(
                &serde_json::to_vec(&missing).unwrap(),
                &identity,
                verifier,
                challenge,
                transport,
            )
            .is_err());
        }
        let mut unknown = reply.clone();
        unknown["identity"]["unrecognized_runtime_identity"] = serde_json::json!(true);
        assert!(verify_signed_watcher_reply(
            &serde_json::to_vec(&unknown).unwrap(),
            &identity,
            verifier,
            challenge,
            transport,
        )
        .is_err());
        let mut forged = reply.clone();
        forged["signature"] = serde_json::json!(vec![0; 64]);
        assert!(verify_signed_watcher_reply(
            &serde_json::to_vec(&forged).unwrap(),
            &identity,
            verifier,
            challenge,
            transport
        )
        .is_err());
        forged["signature"] = serde_json::json!(vec![0; 63]);
        assert!(verify_signed_watcher_reply(
            &serde_json::to_vec(&forged).unwrap(),
            &identity,
            verifier,
            challenge,
            transport
        )
        .is_err());
        assert!(verify_signed_watcher_reply(
            br#"{"type":"Ack"}"#,
            &identity,
            verifier,
            challenge,
            transport
        )
        .is_err());
    }
}
