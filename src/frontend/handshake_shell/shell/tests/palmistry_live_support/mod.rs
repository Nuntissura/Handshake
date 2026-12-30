use std::path::{Path, PathBuf};

use handshake_diag_ring::ring::DiagRingReaderV2;
use handshake_diag_ring::schema::DiagEventV2;
use handshake_diag_ring::{DiagEventCode, DiagPhase, DiagSeverity};

pub fn proof_root(watcher_variable: &str) -> PathBuf {
    let variable = |name: &str| {
        PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("{name} is required")))
    };
    let owner = variable("HANDSHAKE_ARTIFACTS_ROOT")
        .join("WP-KERNEL-012/MT-214/eval-agent")
        .canonicalize()
        .expect("verified MT-214 eval artifact owner");
    let root = variable("HSK_MT214_P8_PROOF_DIR")
        .canonicalize()
        .expect("fresh proof directory created by the eval runner");
    assert!(root != owner && root.starts_with(&owner), "{root:?}");
    let survivor = variable("HANDSHAKE_PALMISTRY_SURVIVOR_DIR")
        .canonicalize()
        .expect("fresh survivor store created by the eval runner");
    assert_eq!(survivor, root.join("survivors"));
    assert!(
        std::fs::read_dir(&survivor)
            .expect("survivor store")
            .next()
            .is_none(),
        "each case needs an empty survivor store"
    );
    let watcher = variable(watcher_variable)
        .canonicalize()
        .expect("pinned and built palmistry.exe");
    assert!(
        watcher.is_file() && watcher.starts_with(&owner),
        "{watcher:?}"
    );
    root
}

pub fn proof_dir(case: &str, watcher_variable: &str) -> PathBuf {
    let directory = proof_root(watcher_variable).join(case);
    if case == "p8b" {
        assert!(
            std::fs::read_dir(&directory)
                .expect("the evaluator prepared and retained the P8b case")
                .next()
                .is_none(),
            "P8b must start in a fresh case"
        );
    } else {
        std::fs::create_dir(&directory).expect("one fresh directory per proof case");
    }
    directory
}

#[allow(dead_code)]
pub(super) fn publish_identity(
    directory: &Path,
    (session, instance, nonce): (&str, uuid::Uuid, [u8; 16]),
    id: &palmistry_launch::SignedWatcherIdentity,
    public_verifier: [u8; 32],
    birth: std::num::NonZeroU64,
) {
    use serde_json::json;

    assert_eq!(id.parent_pid, std::process::id());
    assert_eq!(id.session_id.to_string(), session);
    assert_eq!(id.process_instance_id, instance);
    assert_eq!(id.launch_nonce, nonce);
    assert_eq!((id.ring_version, id.record_size), (2, 120));
    // Let the independent observer bind both live processes and verify the later survivor.
    let receipt = json!({
        "session_id": id.session_id.to_string(),
        "process_instance_id": id.process_instance_id.to_string(),
        "parent_pid": id.parent_pid,
        "parent_os_creation_time_100ns": id.parent_os_creation_time_100ns,
        "watcher_pid": id.watcher_pid,
        "watcher_os_creation_time_100ns": birth.get(),
        "launch_nonce": id.launch_nonce,
        "public_verifier": public_verifier,
    });
    let temporary = directory.join("ready.tmp");
    std::fs::write(&temporary, receipt.to_string()).expect("write observer identity");
    std::fs::rename(temporary, directory.join("ready.json")).expect("publish observer identity");
}

#[allow(dead_code)]
pub(super) fn event_fields(event: handshake_diag_ring::DiagEvent) -> serde_json::Value {
    serde_json::json!({
        "event_code": event.event_code, "phase_marker": event.phase_marker,
        "severity": event.severity, "_reserved": event._reserved,
        "thread_id": event.thread_id, "sequence_id": event.sequence_id,
        "counter_a": event.counter_a, "counter_b": event.counter_b,
        "metric_micros": event.metric_micros, "timestamp_nanos": event.timestamp_nanos,
    })
}

pub fn lifecycle(directory: &Path, session: &str, parent: u32, shutdown: bool) {
    let path = directory.join(format!("palmistry-survivor-{session}.json"));
    let record = std::fs::read_to_string(&path).expect("watcher's lifecycle record");
    let reason = if shutdown {
        "CleanShutdown"
    } else {
        "ParentDiedAbnormally"
    };
    let abnormal = !shutdown;
    assert_fields(
        &record,
        &[
            format!(r#""session_id": "{session}""#),
            format!(r#""parent_pid": {parent}"#),
            format!(r#""abnormal_parent_exit": {abnormal}"#),
            format!(r#""shutdown_received": {shutdown}"#),
            format!(r#""reason": "{reason}""#),
        ],
    );
    eprintln!("HSK_MT214_P8 lifecycle={}", path.display());
}

pub fn assert_fields(record: &str, fields: &[String]) {
    for field in fields {
        assert!(
            record
                .lines()
                .any(|line| line.trim().trim_end_matches(',') == field),
            "missing {field} in {record}"
        );
    }
}

pub fn ring_markers(path: &Path, nonce: [u8; 16], shutdown: bool) -> Vec<DiagEventV2> {
    let reader = DiagRingReaderV2::open(path, nonce).expect("live session's version 2 ring");
    let events = reader.read_last_n(32);
    let count = |code: DiagEventCode, phase: DiagPhase| {
        events
            .iter()
            .filter(|item| {
                item.event.event_code == code.as_u16()
                    && item.event.phase_marker == phase as u8
                    && item.event.severity == DiagSeverity::Info as u8
            })
            .count()
    };
    assert_eq!(
        count(DiagEventCode::PalmistryHandshake, DiagPhase::Start),
        1
    );
    assert_eq!(
        count(DiagEventCode::Shutdown, DiagPhase::End),
        if shutdown { 1 } else { 0 }
    );
    eprintln!("HSK_MT214_P8 ring={}", path.display());
    events
}
