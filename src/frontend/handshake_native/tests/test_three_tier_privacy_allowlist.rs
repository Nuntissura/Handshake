//! WP-KERNEL-012 MT-096 (G2 end-to-end capstone) — SCENARIO 4: the SYSTEM-WIDE typed-allowlist privacy
//! scan (Master Spec v02.196 §5.8.3 + §6.13.8; AC-016-4 / RISK-016-4).
//!
//! Each tier asserts its OWN typed-allowlist per-MT. The capstone asserts the invariant holds SYSTEM-WIDE:
//! across EVERY telemetry artifact the three-tier system produces — the MT-081 ring records (the
//! heartbeat + last-N `DiagEvent`s), the durable survivor-store records, the lifecycle records, the typed
//! crash-record METADATA (the typed record, NOT the minidump's OS-image bytes), and the FR-forward body —
//! NO project content / sensitive data / free text appears: only typed event codes, ids, counters, phase
//! markers, thread ids, resource metrics, timestamps, and LOCAL path references.
//!
//! # Where the allowed keys come from
//!
//! The allowed object keys are DERIVED from the production record types (validation_v2_20261216 B4):
//! each set is the union of the keys of fully populated instances of the palmistry types (every field
//! set, every enum variant), serialized with their production serde attributes. A field added to a
//! production type either fails to compile here (struct literals) or shows up in the derived set; it is
//! never silently rejected by a stale hand list, and no key is allowlisted that the production type does
//! not have. The string-VALUE rule is independent of the keys and is never relaxed.
//!
//! # What is scanned
//!
//! - Scanner unit tests over production-serialized samples (default suite).
//! - `real_emitted_three_tier_telemetry_is_typed_allowlist` (`#[ignore]`d, mandatory in the MT-096 proof):
//!   a recursive scan of EVERYTHING the live real-binary capstone runs emitted (ring files, survivor-store
//!   records, lifecycle records, crash records, minidumps) plus the FR-forward bodies the production
//!   builder makes from those real survivor records. It fails on zero files, on any missing artifact
//!   class, and on any file it cannot classify.
//!
//! Build-time GOVERNANCE artifacts (verdicts, the proof manifest, the three-tier evidence file) carry
//! developer-authored identifiers and reasons by design and are not telemetry; they are not scanned.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[path = "native_gui_support/source_provenance.rs"]
mod source_provenance;

use handshake_diag_ring::ring::DiagRingReaderV2;
use handshake_diag_ring::{DiagEvent, DiagRingReader, DiagRingWriter, DEFAULT_CAPACITY};
use handshake_native::diagnostics::read_survivor_records;
use palmistry::crash_capture::{CrashDetection, CrashRecord};
use palmistry::fr_forward::build_survivor_forward_body;
use palmistry::lifecycle::{ExitReason, SurvivorRecord as LifecycleRecord};
use palmistry::survivor_store::{
    assert_typed_allowlist, SurvivorChild, SurvivorChildKind, SurvivorChildState,
    SurvivorProbeResult, SurvivorRecord, SurvivorRecordKind,
};
use palmistry_control_protocol::{is_survivor_report_name, SurvivorReport, SURVIVOR_INDEX_FILE_NAME};
use serde_json::Value;

// ── artifact root + hygiene (HSK-ART-001 / CX-212E) ─────────────────────────────────────────────────────

/// The configured test-artifact root, never a `..` path relative to the working directory (HSK-ART-001;
/// the same resolution as tests/test_find_in_files.rs): `HANDSHAKE_TEST_ARTIFACTS_ROOT` when set, else
/// `HANDSHAKE_ARTIFACTS_ROOT/handshake-test`, else discovered from this crate's location.
fn external_artifact_root() -> PathBuf {
    let configured = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if let Some(owner_root) = configured("HANDSHAKE_TEST_ARTIFACTS_ROOT") {
        return owner_root;
    }
    if let Some(root) = configured("HANDSHAKE_ARTIFACTS_ROOT") {
        return root.join("handshake-test");
    }
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let inside = crate_dir
        .ancestors()
        .find(|ancestor| {
            ancestor
                .file_name()
                .is_some_and(|name| name == "Handshake_Artifacts")
        })
        .map(Path::to_path_buf);
    let beside = || {
        crate_dir
            .ancestors()
            .map(|ancestor| ancestor.join("Handshake_Artifacts"))
            .find(|candidate| candidate.is_dir())
    };
    inside
        .or_else(beside)
        .map(|root| root.join("handshake-test"))
        .unwrap_or_else(|| {
            panic!(
                "no Handshake_Artifacts root found above {}; set HANDSHAKE_ARTIFACTS_ROOT",
                crate_dir.display()
            )
        })
}

fn assert_no_local_artifact_dir() {
    for local in ["test_output", "tests/screenshots"] {
        let p = Path::new(local);
        assert!(
            !p.exists(),
            "CX-212E: no repo-local '{local}' dir may exist — artifacts go external only (found {})",
            p.display()
        );
    }
}

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "hsk-mt096-priv-{label}-{}-{nanos}",
        std::process::id()
    ))
}

struct DirGuard(PathBuf);
impl Drop for DirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
struct FileGuard(PathBuf);
impl Drop for FileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

// ── the system-wide value scanner ───────────────────────────────────────────────────────────────────────

/// The local roots a telemetry path may point into by default: the artifact roots and the temp roots the
/// representative samples use.
const DEFAULT_PATH_ROOT_MARKERS: &[&str] = &[
    "/handshake_artifacts/",
    "/handshake-test/",
    "/hsk-mt096-priv-",
    "/appdata/local/temp/",
    "/tmp/",
];

/// Whether a STRING value found in a telemetry artifact is a typed-allowlist shape (§6.13.8): a token
/// (opaque session id / fixed schema vocabulary / typed enum tag / wire marker — all space-free) or a
/// LOCAL filesystem path under one of the expected evidence roots. A URL (`scheme://`) is REJECTED
/// (local-only, never auto-upload), and free prose (whitespace that is not part of a path) is REJECTED
/// (project content). This is what makes the scan a real content check and not just a key check.
fn is_allowlisted_telemetry_string(s: &str) -> bool {
    is_allowlisted_telemetry_string_under(s, &[])
}

/// [`is_allowlisted_telemetry_string`] with extra allowed path roots (a live run's private temp dir,
/// where the app's ring and Palmistry's ring-sibling records and minidump are written).
fn is_allowlisted_telemetry_string_under(s: &str, extra_roots: &[String]) -> bool {
    if s.is_empty() {
        return true;
    }
    // A network URL reference is never allowed in telemetry (§6.13.8 local-only, RISK-013-6).
    if s.contains("://") {
        return false;
    }
    // A LOCAL path is allowed only when it is under the expected artifact/temp evidence roots. A bare
    // slash-containing string is not enough; otherwise `C:/private document body.txt` would evade the
    // free-text guard just by looking path-shaped.
    let looks_like_path = s.contains('/') || s.contains('\\');
    if looks_like_path {
        let normalized = s.replace('\\', "/").to_ascii_lowercase();
        let allowed_root = DEFAULT_PATH_ROOT_MARKERS
            .iter()
            .any(|marker| normalized.contains(marker))
            || extra_roots.iter().any(|root| {
                let root = root.replace('\\', "/").to_ascii_lowercase();
                let root = root.trim_end_matches('/');
                !root.is_empty() && normalized.starts_with(&format!("{root}/"))
            });
        if !allowed_root {
            return false;
        }
        let basename = normalized.rsplit('/').next().unwrap_or("");
        return !basename.is_empty()
            && !basename.chars().any(char::is_whitespace)
            && basename
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@' | '+'));
    }
    // Otherwise it must be a TOKEN: a space-free run of the typed-vocabulary charset (alphanumerics + the
    // punctuation used by session ids, schema versions `hsk.x@0.1`, wire markers `a:b:c`, ISO timestamps
    // `2026-06-28T00:00:00Z`). Any whitespace here means free prose -> reject.
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '@' | '+'))
}

/// Recursively assert NO string value anywhere in `value` is free-text/project-content/URL.
fn assert_no_free_text(value: &Value, ctx: &str) {
    assert_no_free_text_under(value, ctx, &[]);
}

fn assert_no_free_text_under(value: &Value, ctx: &str, extra_roots: &[String]) {
    match value {
        Value::String(s) => assert!(
            is_allowlisted_telemetry_string_under(s, extra_roots),
            "AC-016-4: {ctx} carried a non-allowlisted string value {s:?} (free text / URL / project \
             content is forbidden in telemetry — only typed tokens / enum tags / timestamps / LOCAL paths)"
        ),
        Value::Array(items) => items
            .iter()
            .for_each(|v| assert_no_free_text_under(v, ctx, extra_roots)),
        Value::Object(map) => map
            .iter()
            .for_each(|(_, v)| assert_no_free_text_under(v, ctx, extra_roots)),
        // numbers / bools / null carry no content.
        _ => {}
    }
}

fn assert_allowed_keys_recursive(value: &Value, allowed: &BTreeSet<String>, ctx: &str) {
    match value {
        Value::Object(map) => {
            for (key, nested) in map {
                assert!(
                    allowed.contains(key),
                    "AC-016-4: {ctx} carried a key '{key}' its production record type does not have \
                     (allowed, derived from the type: {allowed:?})"
                );
                assert_allowed_keys_recursive(nested, allowed, ctx);
            }
        }
        Value::Array(items) => items
            .iter()
            .for_each(|nested| assert_allowed_keys_recursive(nested, allowed, ctx)),
        _ => {}
    }
}

/// Assert every object KEY in `value` belongs to its production type AND no string value is free text.
fn assert_keys_and_values_under(
    value: &Value,
    allowed: &BTreeSet<String>,
    ctx: &str,
    extra_roots: &[String],
) {
    value
        .as_object()
        .unwrap_or_else(|| panic!("{ctx}: expected a JSON object"));
    assert_allowed_keys_recursive(value, allowed, ctx);
    assert_no_free_text_under(value, ctx, extra_roots);
}

fn assert_keys_and_values(value: &Value, allowed: &BTreeSet<String>, ctx: &str) {
    assert_keys_and_values_under(value, allowed, ctx, &[]);
}

/// Assert a serialized value is ENTIRELY numeric (numbers, or arrays/objects of numbers). The ring record
/// has no string field by construction (`bytemuck::Pod`); this proves it at runtime — a string anywhere
/// would be a privacy regression that bypassed the type system.
fn assert_all_numeric(value: &Value, ctx: &str) {
    match value {
        Value::Number(_) | Value::Null | Value::Bool(_) => {}
        Value::Array(items) => items.iter().for_each(|v| assert_all_numeric(v, ctx)),
        Value::Object(map) => map.iter().for_each(|(_, v)| assert_all_numeric(v, ctx)),
        Value::String(s) => panic!(
            "AC-016-4: {ctx} serialized a STRING value {s:?} — the MT-081 ring record is a typed-integer \
             POD and must carry NO string field (a privacy regression that bypassed bytemuck::Pod)"
        ),
    }
}

// ── allowed keys DERIVED from the production record types ───────────────────────────────────────────────

fn collect_keys(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            for (key, nested) in map {
                out.insert(key.clone());
                collect_keys(nested, out);
            }
        }
        Value::Array(items) => items.iter().for_each(|nested| collect_keys(nested, out)),
        _ => {}
    }
}

fn keys_of<T: serde::Serialize>(samples: &[T]) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for sample in samples {
        collect_keys(
            &serde_json::to_value(sample).expect("serialize a production sample"),
            &mut keys,
        );
    }
    keys
}

fn sample_event() -> DiagEvent {
    DiagEvent::heartbeat(1, 2, 3, 4)
}

/// Fully populated production survivor-store records: every field set, every kind/probe/detection variant.
fn survivor_store_samples() -> Vec<SurvivorRecord> {
    let mut samples = Vec::new();
    for kind in [
        SurvivorRecordKind::Freeze,
        SurvivorRecordKind::Crash,
        SurvivorRecordKind::ChildStall,
        SurvivorRecordKind::ChildExit,
        SurvivorRecordKind::StartStall,
    ] {
        for probe_result in [
            SurvivorProbeResult::NotResponding,
            SurvivorProbeResult::Responding,
            SurvivorProbeResult::WindowNotFound,
            SurvivorProbeResult::NotApplicable,
        ] {
            for detection in [
                CrashDetection::CrashContextMinidump,
                CrashDetection::PostMortemNoContext,
            ] {
                samples.push(SurvivorRecord {
                    schema_version: palmistry::survivor_store::SURVIVOR_SCHEMA_VERSION.to_owned(),
                    kind,
                    session_id: "019eb067-947f-7603-856d-03e2d1047692".to_owned(),
                    process_id: 4242,
                    event_code: kind.diag_event_code().as_u16(),
                    stale_ms: 6000,
                    last_heartbeat_counter: 42,
                    last_heartbeat_ts_nanos: 123_456,
                    last_event_count: 1,
                    last_events: vec![sample_event()],
                    probe_result,
                    crash_detection: Some(detection),
                    faulting_thread_id: Some(7),
                    exit_code: Some(3_221_225_477),
                    minidump_path: Some(PathBuf::from(
                        "C:/Handshake_Artifacts/handshake-test/palmistry-crash-sample.dmp",
                    )),
                    child_process_id: Some(9),
                    child_session_id: Some(10),
                    last_progress_counter: Some(11),
                    last_progress_ts_nanos: Some(12),
                    child_stall_reason_code: Some(13),
                    child_creation_time_100ns: Some(14),
                    child_kind: SurvivorChildKind::McpServer,
                    unexpected_end: true,
                    children: vec![SurvivorChild {
                        child_process_id: 9,
                        child_session_id: 10,
                        creation_time_100ns: Some(14),
                        state: SurvivorChildState::Alive,
                        exit_code: Some(0),
                    }],
                    captured_at_unix_ms: 1_717_000_000_000,
                    forwarded: false,
                });
            }
        }
    }
    samples
}

fn lifecycle_samples() -> Vec<LifecycleRecord> {
    [
        ExitReason::CleanShutdown,
        ExitReason::ParentDiedAbnormally {
            parent_exit_code: Some(3_221_225_477),
        },
        ExitReason::ShutdownAfterParentDeath {
            parent_exit_code: Some(1),
        },
    ]
    .into_iter()
    .map(|exit_reason| LifecycleRecord {
        session_id: "019eb067-947f-7603-856d-03e2d1047692".to_owned(),
        parent_pid: 4242,
        abnormal_parent_exit: true,
        parent_exit_code: Some(1),
        shutdown_received: true,
        exit_reason,
        recorded_at_unix_ms: 1_717_000_000_002,
    })
    .collect()
}

fn crash_record_samples() -> Vec<CrashRecord> {
    [
        CrashDetection::CrashContextMinidump,
        CrashDetection::PostMortemNoContext,
    ]
    .into_iter()
    .map(|detection| CrashRecord {
        session_id: "019eb067-947f-7603-856d-03e2d1047692".to_owned(),
        detection,
        crash_event_code: handshake_diag_ring::DiagEventCode::CrashDetected.as_u16(),
        process_id: 4242,
        faulting_thread_id: 12_648_430,
        exit_code: Some(3_221_225_477),
        last_heartbeat_counter: 42,
        last_heartbeat_ts_nanos: 123_456,
        last_event_count: 2,
        minidump_path: Some(PathBuf::from(
            "C:/Handshake_Artifacts/handshake-test/wp-kernel-012-mt-096/palmistry-crash-sample.dmp",
        )),
        recorded_at_unix_ms: 1_717_000_000_002,
    })
    .collect()
}

fn survivor_store_keys() -> BTreeSet<String> {
    keys_of(&survivor_store_samples())
}

fn lifecycle_keys() -> BTreeSet<String> {
    keys_of(&lifecycle_samples())
}

fn crash_record_keys() -> BTreeSet<String> {
    keys_of(&crash_record_samples())
}

fn fr_forward_keys() -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for record in survivor_store_samples() {
        collect_keys(&build_survivor_forward_body(&record), &mut keys);
    }
    keys
}

#[test]
fn allowed_keys_are_derived_from_the_production_record_types() {
    // The derived survivor-store key set must contain the production type's own declared allowlist and
    // the fields the real survivor record carries (validation_v2_20261216 B4 listed them as rejected by
    // the former hand list), and nothing the type does not serialize.
    let derived = survivor_store_keys();
    let declared: BTreeSet<String> = SurvivorRecord::allowlisted_keys()
        .iter()
        .map(|k| (*k).to_owned())
        .collect();
    let event_keys = keys_of(&[sample_event()]);
    for key in &declared {
        assert!(
            derived.contains(key),
            "derived survivor keys miss declared '{key}'"
        );
    }
    for key in [
        "last_events",
        "child_process_id",
        "child_session_id",
        "last_progress_counter",
        "last_progress_ts_nanos",
        "child_stall_reason_code",
    ] {
        assert!(derived.contains(key), "derived survivor keys miss '{key}'");
    }
    for key in &derived {
        assert!(
            declared.contains(key) || event_keys.contains(key),
            "a serialized survivor key '{key}' is neither in the type's declared allowlist nor a \
             DiagEvent field"
        );
    }
    // The production guard accepts every fully populated sample (no field is outside its own allowlist).
    for record in survivor_store_samples() {
        assert_typed_allowlist(&record).expect("production guard accepts the production sample");
    }
    assert!(lifecycle_keys().contains("exit_reason") && lifecycle_keys().contains("reason"));
    assert!(
        crash_record_keys().contains("detection") && crash_record_keys().contains("minidump_path")
    );
    assert!(fr_forward_keys().contains("child_stall_reason_code"));
    assert_no_local_artifact_dir();
}

// ── AC-016-4: scan the ring records (the strongest guarantee — pure POD integers, no string at all) ─────

#[test]
fn ring_records_carry_no_text_only_typed_integers() {
    let path = temp_dir("ring").with_extension("ring");
    let _g = FileGuard(path.clone());
    let writer = DiagRingWriter::create(&path, DEFAULT_CAPACITY).expect("create ring");
    // A representative spread of EVERY ring record kind the three-tier system emits.
    writer.write_heartbeat(7, 12_345);
    writer.write(DiagEvent::heartbeat(1, 1, 7, 12_345));
    writer.write(DiagEvent::resource_sample(1, 2, 500, 1024, 0, 99));
    writer.write(DiagEvent::slow_frame(1, 3, 60, 33_000, 100));
    writer.write(DiagEvent::backend_unreachable(1, 4, 37501, 200));
    writer.write(DiagEvent::backend_recovered(1, 5, 37501, 300));

    let reader = DiagRingReader::open(&path).expect("open ring reader");
    let hb = reader.read_heartbeat().expect("heartbeat readable");
    assert!(hb.counter == 7 && hb.timestamp_nanos == 12_345);

    let events = reader.read_last_n(16);
    assert!(events.len() >= 5, "the written records are all readable");
    for ev in &events {
        let value = serde_json::to_value(ev).expect("serialize DiagEvent");
        assert_all_numeric(&value, "DiagEvent ring record");
        assert_no_free_text(&value, "DiagEvent ring record");
    }

    drop(reader);
    assert_no_local_artifact_dir();
}

// ── AC-016-4: production-serialized survivor / lifecycle / crash / FR-forward samples ───────────────────

#[test]
fn survivor_store_records_are_typed_allowlist_system_wide() {
    // Survivor + lifecycle records serialized by the production types, written as the watcher writes them,
    // read back by the SHIPPED handshake-side reader and scanned as raw JSON.
    let dir = temp_dir("survivors");
    let _g = DirGuard(dir.clone());
    std::fs::create_dir_all(&dir).unwrap();
    let freeze = survivor_store_samples()
        .into_iter()
        .find(|r| r.kind == SurvivorRecordKind::Freeze)
        .unwrap();
    let crash = survivor_store_samples()
        .into_iter()
        .find(|r| r.kind == SurvivorRecordKind::Crash)
        .unwrap();
    let lifecycle = lifecycle_samples().remove(0);
    let write = |name: &str, value: Value| {
        std::fs::write(dir.join(name), serde_json::to_vec(&value).unwrap()).unwrap();
        value
    };
    let freeze = write(
        "survivor-freeze-a.json",
        serde_json::to_value(&freeze).unwrap(),
    );
    let crash = write(
        "survivor-crash-b.json",
        serde_json::to_value(&crash).unwrap(),
    );
    let lifecycle = write(
        "palmistry-survivor-lifecycle.json",
        serde_json::to_value(&lifecycle).unwrap(),
    );
    assert_keys_and_values(&freeze, &survivor_store_keys(), "survivor freeze record");
    assert_keys_and_values(&crash, &survivor_store_keys(), "survivor crash record");
    assert_keys_and_values(&lifecycle, &lifecycle_keys(), "lifecycle record");

    let views = read_survivor_records(&dir);
    assert_eq!(
        views.len(),
        2,
        "both survivor-store records read by the shipped reader"
    );
    for v in &views {
        assert!(is_allowlisted_telemetry_string(&v.session_id));
        if let Some(p) = &v.minidump_path {
            assert!(is_allowlisted_telemetry_string(p), "LOCAL path, got {p:?}");
        }
    }
    assert_no_local_artifact_dir();
}

#[test]
fn crash_record_metadata_is_typed_allowlist_no_dump_bytes() {
    // The typed crash-record METADATA names the LOCAL minidump PATH — never the dump bytes, never a URL.
    for record in crash_record_samples() {
        let value = serde_json::to_value(&record).unwrap();
        assert_keys_and_values(&value, &crash_record_keys(), "crash record metadata");
        let path = value["minidump_path"].as_str().unwrap();
        assert!(!path.contains("://") && path.ends_with(".dmp"));
    }
    assert_no_local_artifact_dir();
}

#[test]
fn fr_forward_body_is_typed_allowlist() {
    // The survivor-faithful FR-forward body made by the PRODUCTION builder from production records.
    for record in survivor_store_samples() {
        let body = build_survivor_forward_body(&record);
        assert_keys_and_values(&body, &fr_forward_keys(), "FR-forward body");
        assert!(body.get("message").is_none() && body.get("text").is_none());
    }
    assert_no_local_artifact_dir();
}

// ── AC-016-4: the scanner itself is honest (it would CATCH a planted content leak) ──────────────────────

#[test]
fn scanner_rejects_planted_free_text_and_urls() {
    assert!(!is_allowlisted_telemetry_string(
        "the user's secret document body"
    ));
    assert!(!is_allowlisted_telemetry_string(
        "https://evil.example/upload"
    ));
    assert!(!is_allowlisted_telemetry_string(
        "C:/private/customer note.txt"
    ));
    assert!(!is_allowlisted_telemetry_string(
        "C:/Users/Ilja/AppData/Local/Temp/customer note.txt"
    ));
    assert!(!is_allowlisted_telemetry_string(
        "D:/hv96/r3/f1/palmistry-crash-x.dmp"
    ));
    assert!(is_allowlisted_telemetry_string_under(
        "D:\\hv96\\r3\\f1\\palmistry-crash-x.dmp",
        &["D:\\hv96\\r3\\f1".to_owned()]
    ));
    assert!(
        !is_allowlisted_telemetry_string_under(
            "D:\\hv96\\r3\\f12\\palmistry-crash-x.dmp",
            &["D:\\hv96\\r3\\f1".to_owned()]
        ),
        "a sibling dir sharing a name prefix is not under the run root"
    );
    assert!(is_allowlisted_telemetry_string(
        "hsk.palmistry.survivor@0.1"
    ));
    assert!(is_allowlisted_telemetry_string(
        "019eb067-947f-7603-856d-03e2d1047692"
    ));
    assert!(is_allowlisted_telemetry_string(
        "C:/Handshake_Artifacts/x.dmp"
    ));
    assert!(is_allowlisted_telemetry_string(
        "D:/Projects/Handshake Worktrees/Handshake_Artifacts/x.dmp"
    ));
    assert!(is_allowlisted_telemetry_string("Freeze"));
    assert!(is_allowlisted_telemetry_string("2026-06-28T00:00:00Z"));

    let leaky =
        serde_json::json!({"session_id":"ok-token","note":"this is the user's private note"});
    assert!(std::panic::catch_unwind(|| assert_no_free_text(&leaky, "planted-leak")).is_err());
    let leaky_url = serde_json::json!({"minidump_path":"https://evil.example/dump"});
    assert!(std::panic::catch_unwind(|| assert_no_free_text(&leaky_url, "planted-url")).is_err());
    let unexpected_key = serde_json::json!({"session_id": "ok-token", "secret_note": "ok-token"});
    let allowed: BTreeSet<String> = ["session_id".to_owned()].into_iter().collect();
    assert!(std::panic::catch_unwind(|| {
        assert_keys_and_values(&unexpected_key, &allowed, "planted-token-key")
    })
    .is_err());
    // The real-output classifier refuses a file it does not know.
    assert!(classify(Path::new("emitted/tmp/notes.txt")).is_none());
    assert_no_local_artifact_dir();
}

// ── AC-016-4: the MANDATORY scan of the REAL emitted output of the live real-binary capstone ────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ArtifactClass {
    Ring,
    SurvivorStoreRecord,
    SignedSurvivorReport,
    SurvivorIndex,
    LifecycleRecord,
    CrashRecord,
    Minidump,
}

/// Classify an emitted file by the names the producers give it. `None` = unknown (a failure).
fn classify(path: &Path) -> Option<ArtifactClass> {
    let name = path.file_name()?.to_str()?;
    let parent_is_survivors = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == "survivors" || n.starts_with("survivors-"));
    if name.ends_with(".ring") {
        Some(ArtifactClass::Ring)
    } else if name.ends_with(".dmp") && name.starts_with("palmistry-crash-") {
        Some(ArtifactClass::Minidump)
    } else if name.ends_with(".json") && name.starts_with("palmistry-crash-") {
        Some(ArtifactClass::CrashRecord)
    } else if name.ends_with(".json") && name.starts_with("palmistry-survivor-") {
        Some(ArtifactClass::LifecycleRecord)
    } else if name == SURVIVOR_INDEX_FILE_NAME && parent_is_survivors {
        Some(ArtifactClass::SurvivorIndex)
    } else if is_survivor_report_name(name) && parent_is_survivors {
        Some(ArtifactClass::SignedSurvivorReport)
    } else if name.ends_with(".json") && name.starts_with("survivor-") && parent_is_survivors {
        Some(ArtifactClass::SurvivorStoreRecord)
    } else {
        None
    }
}

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            walk_files(&path, out);
        } else {
            out.push(path);
        }
    }
}

/// Scan every record of a real ring file (V2 rings: nonce read from the header like any observer; V1
/// rings: the V1 reader). Returns the number of records scanned.
fn scan_ring(path: &Path) -> usize {
    let bytes = std::fs::read(path).expect("read ring");
    let nonce: [u8; 16] = bytes[48..64].try_into().expect("ring header");
    let events: Vec<DiagEvent> = match DiagRingReaderV2::open(path, nonce) {
        // The V2 extension (heartbeat counter, unix ms, nonce, HMAC) is integers and byte arrays by
        // type (`bytemuck::Pod`); the reader returns only records whose layout matches the nonce.
        Ok(reader) => reader
            .read_last_n(reader.capacity())
            .iter()
            .map(|record| record.event)
            .collect(),
        Err(_) => {
            let reader = DiagRingReader::open(path).unwrap_or_else(|e| {
                panic!("{} is neither a V2 nor a V1 ring: {e}", path.display())
            });
            reader.read_last_n(reader.capacity())
        }
    };
    for event in &events {
        let value = serde_json::to_value(event).expect("serialize DiagEvent");
        assert_all_numeric(&value, &format!("ring record in {}", path.display()));
    }
    events.len()
}

/// The run's private temp dir (where the app's ring and Palmistry's ring-sibling files were written), from
/// the run's own verdict; paths in its records must point there or into the artifact root.
fn run_roots(run_dir: &Path) -> Vec<String> {
    let mut roots = Vec::new();
    for name in [
        "native_freeze_live_verdict.json",
        "native_crash_live_verdict.json",
    ] {
        if let Ok(bytes) = std::fs::read(run_dir.join(name)) {
            let verdict: Value = serde_json::from_slice(&bytes).expect("run verdict parses");
            if let Some(tmp) = verdict["child_temp_dir"].as_str() {
                roots.push(tmp.trim_start_matches(r"\\?\").to_owned());
            }
        }
    }
    roots
}

#[test]
#[ignore = "MANDATORY in the MT-096 proof (AC-016-4, B4): scans the REAL output of the live real-binary \
            capstone runs (test_three_tier_end_to_end live_real_binary_*); run with --ignored after them. \
            Fails on zero files, a missing artifact class, or an unclassified file."]
fn real_emitted_three_tier_telemetry_is_typed_allowlist() {
    let mt_root = external_artifact_root().join("wp-kernel-012-mt-096");
    let live_native = mt_root.join("live-native");
    let latest_runs: Vec<String> = [
        "native_freeze_live_verdict.json",
        "native_crash_live_verdict.json",
    ]
    .iter()
    .map(|name| {
        let path = live_native.join(name);
        let bytes = std::fs::read(&path).unwrap_or_else(|e| {
            panic!(
                "AC-016-4: the live run verdict {} is required: {e}",
                path.display()
            )
        });
        let verdict: Value = serde_json::from_slice(&bytes).expect("verdict parses");
        assert_eq!(verdict["pass"], true, "{} passed", path.display());
        verdict["run_tag"].as_str().expect("run tag").to_owned()
    })
    .collect();

    let survivor_keys = survivor_store_keys();
    let lifecycle_keys = lifecycle_keys();
    let crash_keys = crash_record_keys();
    let forward_keys = fr_forward_keys();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut files: Vec<Value> = Vec::new();
    let mut scanned_runs: Vec<String> = Vec::new();
    let mut ring_records = 0usize;
    let mut minidumps_named_by_records: HashSet<String> = HashSet::new();
    let mut minidump_files: Vec<PathBuf> = Vec::new();

    let runs_dir = live_native.join("runs");
    let mut runs: Vec<PathBuf> = std::fs::read_dir(&runs_dir)
        .unwrap_or_else(|e| panic!("AC-016-4: no live runs at {}: {e}", runs_dir.display()))
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    runs.sort();
    for run_dir in runs {
        let emitted = run_dir.join("emitted");
        if !emitted.is_dir() {
            continue;
        }
        let tag = run_dir.file_name().unwrap().to_string_lossy().into_owned();
        let roots = run_roots(&run_dir);
        let mut run_files = Vec::new();
        walk_files(&emitted, &mut run_files);
        for path in run_files {
            let class = classify(&path).unwrap_or_else(|| {
                panic!("AC-016-4: unclassified emitted artifact {}", path.display())
            });
            let ctx = format!("{:?} {}", class, path.display());
            match class {
                ArtifactClass::Ring => ring_records += scan_ring(&path),
                ArtifactClass::Minidump => minidump_files.push(path.clone()),
                ArtifactClass::SurvivorStoreRecord => {
                    let value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap())
                        .unwrap_or_else(|e| panic!("{ctx}: {e}"));
                    assert_keys_and_values_under(&value, &survivor_keys, &ctx, &roots);
                    let record: SurvivorRecord =
                        serde_json::from_value(value).unwrap_or_else(|e| {
                            panic!("{ctx} is not a production SurvivorRecord: {e}")
                        });
                    assert_typed_allowlist(&record).unwrap_or_else(|e| panic!("{ctx}: {e}"));
                    if let Some(dump) = &record.minidump_path {
                        minidumps_named_by_records
                            .insert(dump.file_name().unwrap().to_string_lossy().into_owned());
                    }
                    let body = build_survivor_forward_body(&record);
                    assert_keys_and_values_under(
                        &body,
                        &forward_keys,
                        &format!("FR-forward body of {ctx}"),
                        &roots,
                    );
                    *counts.entry("fr_forward_body".to_owned()).or_default() += 1;
                    *counts
                        .entry(format!("survivor_store_{:?}", record.kind).to_ascii_lowercase())
                        .or_default() += 1;
                }
                // The type refuses unknown fields. It holds numbers, ids, fixed words, the host id and the signature.
                ArtifactClass::SignedSurvivorReport => {
                    let report: SurvivorReport = serde_json::from_slice(&std::fs::read(&path).unwrap())
                        .unwrap_or_else(|e| panic!("{ctx} is not a production SurvivorReport: {e}"));
                    assert_eq!(path.file_name().unwrap().to_str(), Some(report.file_name().as_str()), "{ctx}");
                }
                ArtifactClass::SurvivorIndex => {
                    let index = std::fs::read_to_string(&path).unwrap();
                    assert!(index.lines().all(is_survivor_report_name), "{ctx} holds more than file names");
                }
                ArtifactClass::LifecycleRecord => {
                    let value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap())
                        .unwrap_or_else(|e| panic!("{ctx}: {e}"));
                    assert_keys_and_values_under(&value, &lifecycle_keys, &ctx, &roots);
                    let _: LifecycleRecord = serde_json::from_value(value).unwrap_or_else(|e| {
                        panic!("{ctx} is not a production lifecycle record: {e}")
                    });
                }
                ArtifactClass::CrashRecord => {
                    let value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap())
                        .unwrap_or_else(|e| panic!("{ctx}: {e}"));
                    assert_keys_and_values_under(&value, &crash_keys, &ctx, &roots);
                    let record: CrashRecord = serde_json::from_value(value)
                        .unwrap_or_else(|e| panic!("{ctx} is not a production CrashRecord: {e}"));
                    if let Some(dump) = &record.minidump_path {
                        minidumps_named_by_records
                            .insert(dump.file_name().unwrap().to_string_lossy().into_owned());
                    }
                }
            }
            *counts.entry(format!("{class:?}")).or_default() += 1;
            files.push(serde_json::json!({
                "path": path.display().to_string(),
                "class": format!("{class:?}"),
                "sha256": source_provenance::sha256_file(&path),
            }));
        }
        scanned_runs.push(tag);
    }

    // The minidump is the OS image of the crashed process (§6.13.8 local-only); it is not telemetry and is
    // not content-scanned. Its METADATA is: every dump present must be one a typed crash record names.
    for dump in &minidump_files {
        let name = dump.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            minidumps_named_by_records.contains(&name),
            "AC-016-4: minidump {} is not named by any typed crash record",
            dump.display()
        );
    }
    for tag in &latest_runs {
        assert!(
            scanned_runs.contains(tag),
            "AC-016-4: the latest live run {tag} was not scanned"
        );
    }
    let count = |key: &str| counts.get(key).copied().unwrap_or(0);
    for (key, minimum) in [
        ("Ring", 2),
        ("LifecycleRecord", 2),
        ("CrashRecord", 1),
        ("Minidump", 1),
        ("survivor_store_freeze", 1),
        ("survivor_store_crash", 1),
        ("fr_forward_body", 2),
    ] {
        assert!(
            count(key) >= minimum,
            "AC-016-4: the real emitted output has {} {key} artifact(s), at least {minimum} required \
             (counts {counts:?})",
            count(key)
        );
    }
    assert!(
        ring_records > 0,
        "AC-016-4: the real rings carried no records"
    );
    assert!(
        !files.is_empty(),
        "AC-016-4: zero real emitted files scanned"
    );

    let verdict = serde_json::json!({
        "schema_version": "hsk.mt096.privacy_real_output_verdict@1",
        "scenario": "AC-016-4",
        "gate": "privacy_real_output_scan",
        "pass": true,
        "source_sha": source_provenance::source_sha(),
        "scanned_runs": scanned_runs,
        "latest_runs": latest_runs,
        "counts": counts,
        "ring_records_scanned": ring_records,
        "minidumps_metadata_only": minidump_files.len(),
        "files": files,
        "generated_at": handshake_diag_ring::run_at_now(),
    });
    let out = mt_root.join("privacy_real_output_scan_verdict.json");
    std::fs::write(
        &out,
        format!("{}\n", serde_json::to_string_pretty(&verdict).unwrap()),
    )
    .expect("write the privacy scan verdict");
    println!("AC-016-4 real-output privacy verdict: {}", out.display());
    assert_no_local_artifact_dir();
}
