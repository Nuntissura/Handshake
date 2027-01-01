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
