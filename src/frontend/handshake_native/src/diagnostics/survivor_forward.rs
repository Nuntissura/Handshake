//! Handshake-side SURVIVOR-FORWARD READER (WP-KERNEL-012 MT-093, Master Spec v02.196 §6.13.7 + §10.12.5).
//!
//! This is the HANDSHAKE-side seam that lets the in-app Diagnostics Panel (MT-087) Tier-3 section show the
//! freeze/crash records the external Palmistry watcher persisted to its DURABLE survivor store. It is the
//! READ side of the §6.13.7 recovery forwarding: Palmistry writes the durable survivor records
//! out-of-process (the `palmistry` crate's `survivor_store`); when Handshake recovers, it can READ those
//! records from the SAME portable per-user data dir and project them into the Tier-3 panel section — so
//! the §10.12.5 Tier-3 surface that MT-087 left as an honest empty-state becomes populated post-recovery
//! (AC-013-6).
//!
//! # Why a SEPARATE reader (not a dependency on the palmistry crate)
//!
//! handshake-native and `palmistry` are SIBLING crates with NO dependency edge between them (the only
//! shared crates are `handshake-diag-ring`, the ring substrate, and `palmistry-control-protocol`). The durable
//! survivor records are a cross-process FILE contract (JSON in the folders of `survivor_dirs`), so the
//! Handshake side reads them as files with a typed-allowlist deserializer that mirrors the survivor record
//! shape. This keeps the two binaries decoupled (the §6.13 lifecycle-inversion stance) while letting the
//! panel project the forwarded evidence.
//!
//! # TYPED ALLOWLIST (HARD, §6.13.8)
//!
//! The view this module exposes ([`PalmistrySurvivorView`]) carries ONLY typed integers / enum tags /
//! numeric timestamps / an opaque session token / a LOCAL minidump path reference — NO project content /
//! free text. A reader that found a record with an unexpected free-text field would be a typed-allowlist
//! breach; the deserializer only reads the known typed fields, so an unknown extra field is ignored (it is
//! never surfaced as content).

use std::path::{Path, PathBuf};

use handshake_diag_ring::DiagEvent;
use serde::de::{SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};

/// The kind of survived event a forwarded record captures (mirrors the palmistry-side
/// `SurvivorRecordKind`). A small closed enum so the panel renders a typed kind, never a parsed string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PalmistrySurvivorKind {
    /// A confirmed FREEZE (§6.13.5).
    Freeze,
    /// A detected CRASH (§6.13.6).
    Crash,
    /// A child process that stayed alive while passive progress stopped advancing (MT-106).
    ChildStall,
    /// A helper program that Palmistry watched ended without the app asking it to.
    ChildExit { mcp_server: bool },
    /// The app drew no first frame within the watcher's start limit; `stale_ms` is how long it waited.
    StartStall,
    /// An unrecognized kind tag (forward-compat: a future palmistry kind this Handshake build does not
    /// know). Rendered as "other" rather than dropped, so nothing is silently lost.
    Other,
}

impl PalmistrySurvivorKind {
    /// A short stable display label for the panel.
    pub fn label(self) -> &'static str {
        match self {
            PalmistrySurvivorKind::Freeze => "Freeze",
            PalmistrySurvivorKind::Crash => "Crash",
            PalmistrySurvivorKind::ChildStall => "ChildStall",
            PalmistrySurvivorKind::ChildExit { .. } => "ChildExit",
            PalmistrySurvivorKind::StartStall => "StartStall",
            PalmistrySurvivorKind::Other => "Other",
        }
    }

    fn from_tag(tag: &str) -> Self {
        match tag {
            "Freeze" => PalmistrySurvivorKind::Freeze,
            "Crash" => PalmistrySurvivorKind::Crash,
            "ChildStall" => PalmistrySurvivorKind::ChildStall,
            "ChildExit" => PalmistrySurvivorKind::ChildExit { mcp_server: false },
            "StartStall" => PalmistrySurvivorKind::StartStall,
            _ => PalmistrySurvivorKind::Other,
        }
    }
}

/// The typed-allowlist view of one forwarded survivor record the panel renders (§10.12.5 Tier-3). EVERY
/// field is a number, a typed kind, an opaque session token, a numeric timestamp, or a LOCAL path string
/// — NO project content / free text (§6.13.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PalmistrySurvivorView {
    /// Freeze or Crash (typed kind).
    pub kind: PalmistrySurvivorKind,
    /// The opaque diagnostic session id (a correlation token — NOT content).
    pub session_id: String,
    /// The watched parent process id (a number).
    pub process_id: u32,
    /// The typed ring event code (FreezeSuspected/CrashDetected as a u16).
    pub event_code: u16,
    /// Bounded ordinary mechanical events in their durable snapshot order.
    pub last_events: Vec<DiagEvent>,
    /// FREEZE only: how long the heartbeat was stale (ms); 0 for a crash.
    pub stale_ms: u64,
    /// The parent OS exit code, if a crash resolved one (`None` otherwise).
    pub exit_code: Option<u32>,
    /// The LOCAL minidump path string, if a crash wrote one (a local reference — never the bytes).
    pub minidump_path: Option<String>,
    /// CHILD records only: OS pid of the stalled or ended child process.
    pub child_process_id: Option<u32>,
    /// CHILD-STALL only: opaque child-session token.
    pub child_session_id: Option<u64>,
    /// CHILD-STALL only: last progress counter before no-progress.
    pub last_progress_counter: Option<u64>,
    /// CHILD-STALL only: passive source timestamp for the last progress counter.
    pub last_progress_ts_nanos: Option<u64>,
    /// CHILD-STALL only: stable numeric reason code.
    pub child_stall_reason_code: Option<u16>,
    /// Wall-clock millis since the UNIX epoch when the record was captured.
    pub captured_at_unix_ms: u128,
    /// Whether the record has been forwarded to the Flight Recorder (the idempotent flag).
    pub forwarded: bool,
}

/// The typed-allowlist deserializer for a durable survivor record FILE (the palmistry-side JSON). Only the
/// known typed fields are read. Palmistry's writer serializes the typed enum field as either a flat
/// `"kind":"Freeze"` style tag in older fixtures or as an object with its own `"kind"` tag in the live
/// serde shape; both decode to the same closed vocabulary. An unknown extra field on disk is IGNORED
/// (never surfaced) — the read side cannot become a content channel.
#[derive(Debug, Deserialize)]
struct SurvivorRecordOnDisk {
    /// The serde tag for the kind enum (`"Freeze"` / `"Crash"` / `"ChildStall"`).
    #[serde(default)]
    kind: SurvivorKindOnDisk,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    process_id: u32,
    #[serde(default)]
    event_code: u16,
    #[serde(default, deserialize_with = "deserialize_last_events")]
    last_events: Vec<DiagEvent>,
    #[serde(default)]
    stale_ms: u64,
    #[serde(default)]
    exit_code: Option<u32>,
    #[serde(default)]
    minidump_path: Option<String>,
    #[serde(default)]
    child_process_id: Option<u32>,
    #[serde(default)]
    child_session_id: Option<u64>,
    #[serde(default)]
    last_progress_counter: Option<u64>,
    #[serde(default)]
    last_progress_ts_nanos: Option<u64>,
    #[serde(default)]
    child_stall_reason_code: Option<u16>,
    #[serde(default)]
    captured_at_unix_ms: u128,
    #[serde(default)]
    forwarded: bool,
    /// CHILD-EXIT only: what the ended process was (`"McpServer"` or `"Other"`).
    #[serde(default)]
    child_kind: String,
    /// CHILD-EXIT only: whether the app did not ask for the end.
    #[serde(default)]
    unexpected_end: bool,
}

fn deserialize_last_events<'de, D>(deserializer: D) -> Result<Vec<DiagEvent>, D::Error>
where
    D: Deserializer<'de>,
{
    struct OrdinaryEvents;

    impl<'de> Visitor<'de> for OrdinaryEvents {
        type Value = Vec<DiagEvent>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("the ordinary Palmistry diagnostic event snapshot")
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            // Match Palmistry's durable-file allowlist; v2 provenance is not an ordinary event.
            const MAX_SURVIVOR_EVENTS: usize = 64;
            let mut events = Vec::new();
            while let Some(event) = sequence.next_element::<DiagEvent>()? {
                if events.len() < MAX_SURVIVOR_EVENTS && event.is_survivable_ordinary() {
                    events.push(event);
                }
            }
            Ok(events)
        }
    }

    deserializer.deserialize_seq(OrdinaryEvents)
}

#[derive(Debug, Default, Deserialize)]
#[serde(untagged)]
enum SurvivorKindOnDisk {
    #[default]
    Missing,
    Flat(String),
    Tagged {
        kind: String,
    },
}

impl SurvivorKindOnDisk {
    fn tag(&self) -> &str {
        match self {
            SurvivorKindOnDisk::Flat(tag) | SurvivorKindOnDisk::Tagged { kind: tag } => tag,
            SurvivorKindOnDisk::Missing => "",
        }
    }
}

impl SurvivorRecordOnDisk {
    /// The row of the record; `None` for a stop that the app asked for, which stays in the store only.
    fn into_view(self) -> Option<PalmistrySurvivorView> {
        let mut kind = PalmistrySurvivorKind::from_tag(self.kind.tag());
        if let PalmistrySurvivorKind::ChildExit { mcp_server } = &mut kind {
            if !self.unexpected_end {
                return None;
            }
            *mcp_server = self.child_kind == "McpServer";
        }
        Some(PalmistrySurvivorView {
            kind,
            session_id: self.session_id,
            process_id: self.process_id,
            event_code: self.event_code,
            last_events: self.last_events,
            stale_ms: self.stale_ms,
            exit_code: self.exit_code,
            // Defensive §6.13.8: a path that looks like a URL is dropped (never surface a non-local ref).
            minidump_path: self.minidump_path.filter(|p| !p.contains("://")),
            child_process_id: self.child_process_id,
            child_session_id: self.child_session_id,
            last_progress_counter: self.last_progress_counter,
            last_progress_ts_nanos: self.last_progress_ts_nanos,
            child_stall_reason_code: self.child_stall_reason_code,
            captured_at_unix_ms: self.captured_at_unix_ms,
            forwarded: self.forwarded,
        })
    }
}

/// The default Palmistry survivor-store directory on the Handshake side — the SAME portable per-user data
/// dir that a watcher uses to which no app gave a folder (`dirs::data_local_dir()/handshake/palmistry/survivors/`, the
/// MT-083 convention). `None` when the platform has no data-local dir.
pub const ENV_PALMISTRY_SURVIVOR_DIR: &str = "HANDSHAKE_PALMISTRY_SURVIVOR_DIR";

pub fn default_survivor_dir() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os(ENV_PALMISTRY_SURVIVOR_DIR) {
        return Some(PathBuf::from(raw));
    }
    dirs::data_local_dir().map(|d| d.join("handshake").join("palmistry").join("survivors"))
}

/// The folders with the records of this computer: only the one that the environment names, else the own folder of the
/// app, where its watcher writes, and the default folder with the records of earlier versions.
fn survivor_dirs(named: Option<std::ffi::OsString>) -> Vec<PathBuf> {
    match named {
        Some(named) => vec![PathBuf::from(named)],
        None => std::iter::once(crate::internal_diagnostics::own_survivor_dir())
            .chain(default_survivor_dir())
            .collect(),
    }
}

/// Read all durable survivor records from `dir`, returning the typed-allowlist views NEWEST-FIRST (by
/// capture time). A record file that fails to parse is SKIPPED (a corrupt sidecar must not break the
/// panel). Returns an empty vec if the dir does not exist (the honest empty-state). This is the READ path
/// the Diagnostics Panel Tier-3 section projects (AC-013-6).
pub fn read_survivor_records(dir: &Path) -> Vec<PalmistrySurvivorView> {
    let mut views = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return views; // no dir yet => honest empty-state.
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_record = path.extension().and_then(|e| e.to_str()) == Some("json")
            && path
                .file_name()
                .and_then(|n| n.to_str())
                // A signed report tells of an event whose local record is in the same folder.
                .map(|n| n.starts_with("survivor-") && !palmistry_control_protocol::is_survivor_report_name(n))
                .unwrap_or(false);
        if !is_record {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&path) {
            if let Ok(rec) = serde_json::from_slice::<SurvivorRecordOnDisk>(&bytes) {
                views.extend(rec.into_view());
            }
        }
    }
    newest_first(&mut views);
    views
}

/// Newest-first so the panel shows the most recent freeze/crash at the top.
fn newest_first(views: &mut [PalmistrySurvivorView]) {
    views.sort_by_key(|view| std::cmp::Reverse(view.captured_at_unix_ms));
}

/// Read the forwarded/known survivor records from the folders of `survivor_dirs`. A
/// convenience for the shell to build the panel's Tier-3 view each frame; returns empty when the
/// folders are empty (the honest empty-state MT-087 already renders).
pub fn read_default_survivor_records() -> Vec<PalmistrySurvivorView> {
    read_survivor_records_of(&survivor_dirs(std::env::var_os(ENV_PALMISTRY_SURVIVOR_DIR)))
}

/// The signed reports in the own folder of the app, the only ones that the backend imports: the session and the kind of
/// the event, and whether it was imported. A record without one cannot be checked and stays as it is.
pub(crate) fn signed_reports() -> Vec<(uuid::Uuid, PalmistrySurvivorKind, bool)> {
    use palmistry_control_protocol::{is_survivor_report_name, SurvivorReport, SurvivorReportKind};
    let Ok(entries) = std::fs::read_dir(crate::internal_diagnostics::own_survivor_dir()) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_name().to_str().is_some_and(is_survivor_report_name))
        .filter_map(|entry| serde_json::from_slice::<SurvivorReport>(&std::fs::read(entry.path()).ok()?).ok())
        .map(|report| {
            let kind = match report.kind {
                SurvivorReportKind::UnexpectedExit => PalmistrySurvivorKind::Crash,
                SurvivorReportKind::GuiFreeze => PalmistrySurvivorKind::Freeze,
            };
            (report.session_id, kind, crate::internal_diagnostics::report_was_imported(report.record_id))
        })
        .collect()
}

fn read_survivor_records_of(dirs: &[PathBuf]) -> Vec<PalmistrySurvivorView> {
    let mut views: Vec<_> = dirs.iter().flat_map(|dir| read_survivor_records(dir)).collect();
    newest_first(&mut views);
    views
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn only_an_end_that_nobody_asked_for_gives_a_row() {
        let dir = temp_dir("child-exit");
        for (name, unexpected) in [("asked", false), ("unasked", true)] {
            write_record(
                &dir,
                &format!("survivor-child-exit-{name}.json"),
                &format!(
                    r#"{{"kind":"ChildExit","session_id":"{name}","child_process_id":9,"exit_code":1,
                        "child_kind":"McpServer","unexpected_end":{unexpected}}}"#
                ),
            );
        }

        let views = read_survivor_records(&dir);

        assert_eq!(views.len(), 1, "{views:?}");
        assert_eq!(views[0].session_id, "unasked");
        assert_eq!(
            views[0].kind,
            PalmistrySurvivorKind::ChildExit { mcp_server: true }
        );
        assert_eq!(views[0].exit_code, Some(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "hsk-mt093-hsk-{label}-{}-{nanos}",
            std::process::id()
        ))
    }

    /// Write a survivor record JSON in the palmistry-side shape (the cross-process file contract).
    fn write_record(dir: &Path, file: &str, json: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(file), json).unwrap();
    }

    #[test]
    fn reads_freeze_and_crash_records_typed() {
        let dir = temp_dir("read");
        write_record(
            &dir,
            "survivor-freeze-sess-a.json",
            r#"{"schema_version":"hsk.palmistry.survivor@0.1","kind":"Freeze","session_id":"sess-a",
                "process_id":4242,"event_code":7,"stale_ms":6000,"last_heartbeat_counter":42,
                "last_heartbeat_ts_nanos":123,"last_event_count":3,"probe":"NotResponding",
                "crash_detection":null,"faulting_thread_id":null,"exit_code":null,"minidump_path":null,
                "captured_at_unix_ms":1000,"forwarded":true}"#,
        );
        write_record(
            &dir,
            "survivor-crash-sess-b.json",
            r#"{"schema_version":"hsk.palmistry.survivor@0.1","kind":"Crash","session_id":"sess-b",
                "process_id":7,"event_code":8,"stale_ms":0,"last_heartbeat_counter":9,
                "last_heartbeat_ts_nanos":99,"last_event_count":1,"probe":"NotApplicable",
                "detection":"PostMortemNoContext","faulting_thread_id":0,"exit_code":3221225477,
                "minidump_path":"C:/data/palmistry-crash-sess-b.dmp","captured_at_unix_ms":2000,
                "forwarded":false}"#,
        );
        write_record(
            &dir,
            "survivor-child-stall-sess-c-child-90.json",
            r#"{"schema_version":"hsk.palmistry.survivor@0.1","kind":"ChildStall","session_id":"sess-c",
                "process_id":11,"event_code":12,"stale_ms":6100,"last_heartbeat_counter":0,
                "last_heartbeat_ts_nanos":0,"last_event_count":2,"probe":"NotApplicable",
                "crash_detection":null,"faulting_thread_id":null,"exit_code":null,"minidump_path":null,
                "child_process_id":333,"child_session_id":90,"last_progress_counter":5,
                "last_progress_ts_nanos":777,"child_stall_reason_code":1,
                "captured_at_unix_ms":3000,"forwarded":false}"#,
        );
        let _g = scopeguard(dir.clone());

        let views = read_survivor_records(&dir);
        assert_eq!(views.len(), 3, "all records read");
        // Newest-first: the child stall (captured_at 3000) is first.
        assert_eq!(views[0].kind, PalmistrySurvivorKind::ChildStall);
        assert_eq!(views[0].session_id, "sess-c");
        assert_eq!(views[0].child_process_id, Some(333));
        assert_eq!(views[0].child_session_id, Some(90));
        assert_eq!(views[0].last_progress_counter, Some(5));
        assert_eq!(views[0].last_progress_ts_nanos, Some(777));
        assert_eq!(views[0].child_stall_reason_code, Some(1));
        assert_eq!(views[1].kind, PalmistrySurvivorKind::Crash);
        assert_eq!(views[1].session_id, "sess-b");
        assert_eq!(views[1].exit_code, Some(3221225477));
        assert_eq!(
            views[1].minidump_path.as_deref(),
            Some("C:/data/palmistry-crash-sess-b.dmp")
        );
        assert!(!views[1].forwarded);
        assert_eq!(views[2].kind, PalmistrySurvivorKind::Freeze);
        assert_eq!(views[2].stale_ms, 6000);
        assert!(views[2].forwarded);
    }

    #[test]
    fn reads_live_palmistry_nested_kind_shape() {
        let dir = temp_dir("nested-kind");
        write_record(
            &dir,
            "survivor-child-stall-sess-live-child-1060001.json",
            r#"{"schema_version":"hsk.palmistry.survivor@0.1","kind":{"kind":"ChildStall"},
                "session_id":"sess-live","process_id":11,"event_code":12,"stale_ms":900,
                "last_heartbeat_counter":0,"last_heartbeat_ts_nanos":0,"last_event_count":2,
                "probe":"NotApplicable","crash_detection":null,"faulting_thread_id":null,
                "exit_code":null,"minidump_path":null,"child_process_id":333,
                "child_session_id":1060001,"last_progress_counter":1,
                "last_progress_ts_nanos":777,"child_stall_reason_code":1,
                "captured_at_unix_ms":3000,"forwarded":false}"#,
        );
        let _g = scopeguard(dir.clone());

        let views = read_survivor_records(&dir);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].kind, PalmistrySurvivorKind::ChildStall);
        assert_eq!(views[0].child_session_id, Some(1_060_001));
        assert_eq!(views[0].last_progress_counter, Some(1));
        assert_eq!(views[0].last_progress_ts_nanos, Some(777));
        assert_eq!(views[0].child_stall_reason_code, Some(1));
    }

    #[test]
    fn missing_dir_is_empty_state_not_error() {
        let dir = temp_dir("missing");
        // Never created.
        assert!(
            read_survivor_records(&dir).is_empty(),
            "a missing dir is the honest empty-state"
        );
    }

    #[test]
    fn the_panel_shows_the_records_of_the_own_folder_and_of_earlier_versions() {
        let dirs = survivor_dirs(None);
        assert_eq!(dirs[0], crate::internal_diagnostics::own_survivor_dir());
        assert_eq!(dirs.len(), 2, "the folder of earlier versions is read too");
        assert_eq!(survivor_dirs(Some("named".into())), [PathBuf::from("named")]);

        let (own, earlier) = (temp_dir("own"), temp_dir("earlier"));
        let _guards = (scopeguard(own.clone()), scopeguard(earlier.clone()));
        write_record(&earlier, "survivor-crash-a.json", r#"{"kind":"Crash","session_id":"a","captured_at_unix_ms":1}"#);
        write_record(&own, "survivor-freeze-b.json", r#"{"kind":"Freeze","session_id":"b","captured_at_unix_ms":2}"#);
        // The signed report of the same freeze is no second event.
        write_record(&own, "survivor-2-00000000-0000-0000-0000-000000000003.json", r#"{"kind":"gui_freeze"}"#);
        let views = read_survivor_records_of(&[own, earlier]);
        assert_eq!(views.iter().map(|view| view.session_id.as_str()).collect::<Vec<_>>(), ["b", "a"]);
    }

    #[test]
    fn default_survivor_dir_honors_override_env() {
        let dir = temp_dir("override");
        let prev = std::env::var_os(ENV_PALMISTRY_SURVIVOR_DIR);
        std::env::set_var(ENV_PALMISTRY_SURVIVOR_DIR, &dir);
        assert_eq!(default_survivor_dir(), Some(dir));
        match prev {
            Some(v) => std::env::set_var(ENV_PALMISTRY_SURVIVOR_DIR, v),
            None => std::env::remove_var(ENV_PALMISTRY_SURVIVOR_DIR),
        }
    }

    #[test]
    fn url_minidump_path_is_dropped_local_only() {
        // §6.13.8: a non-local (URL) minidump path is never surfaced.
        let dir = temp_dir("urlpath");
        write_record(
            &dir,
            "survivor-crash-sess-u.json",
            r#"{"kind":"Crash","session_id":"sess-u","process_id":1,"event_code":8,"stale_ms":0,
                "minidump_path":"https://evil.example/dump","captured_at_unix_ms":5,"forwarded":false}"#,
        );
        let _g = scopeguard(dir.clone());
        let views = read_survivor_records(&dir);
        assert_eq!(views.len(), 1);
        assert!(
            views[0].minidump_path.is_none(),
            "a URL minidump path must be dropped (local-only)"
        );
    }

    #[test]
    fn corrupt_record_is_skipped_not_fatal() {
        let dir = temp_dir("corrupt");
        write_record(
            &dir,
            "survivor-freeze-good.json",
            r#"{"kind":"Freeze","session_id":"g","captured_at_unix_ms":1}"#,
        );
        write_record(&dir, "survivor-crash-bad.json", "not json at all {{{");
        let _g = scopeguard(dir.clone());
        let views = read_survivor_records(&dir);
        assert_eq!(
            views.len(),
            1,
            "the good record is read; the corrupt one is skipped"
        );
        assert_eq!(views[0].session_id, "g");
    }

    #[test]
    fn survivor_snapshot_projects_only_ordinary_events() {
        let ordinary = DiagEvent {
            event_code: 0, phase_marker: 4, severity: 2, _reserved: [0; 4],
            thread_id: 1, sequence_id: 2, counter_a: 3, counter_b: 4,
            metric_micros: 5, timestamp_nanos: 6,
        };
        let mut code_11 = ordinary;
        code_11.event_code = 11;
        let mut unknown = ordinary;
        unknown.event_code = 65535;
        let expected = vec![ordinary, code_11, unknown];
        let mut rejected_code = ordinary;
        rejected_code.event_code = 12;
        let mut rejected_unknown_code = ordinary;
        rejected_unknown_code.event_code = 31337;
        let mut rejected_phase = ordinary;
        rejected_phase.phase_marker = 5;
        let mut rejected_severity = ordinary;
        rejected_severity.severity = 3;
        let mut rejected_reserved = ordinary;
        rejected_reserved._reserved[0] = 1;
        let mut events = vec![rejected_code, rejected_unknown_code, rejected_phase,
            rejected_severity, rejected_reserved];
        events.extend(expected.iter().copied());
        let record: SurvivorRecordOnDisk = serde_json::from_value(
            serde_json::json!({"last_events": events}),
        ).unwrap();
        assert_eq!(record.into_view().expect("a shown record").last_events, expected);
    }

    #[test]
    fn survivor_snapshot_filters_before_limit_preserving_order_and_u64() {
        let boundary = DiagEvent {
            event_code: 65535, phase_marker: 4, severity: 2, _reserved: [0; 4],
            thread_id: u64::MAX, sequence_id: u64::MAX,
            counter_a: u64::MAX, counter_b: u64::MAX,
            metric_micros: u64::MAX, timestamp_nanos: u64::MAX,
        };
        let mut accepted = vec![boundary];
        accepted.extend((1..70_u64).map(|index| DiagEvent {
            sequence_id: u64::MAX - (index * 13 % 71), ..boundary
        }));
        let mut excluded = boundary;
        excluded.event_code = 12;
        let mut events = vec![excluded; 5];
        events.extend(accepted.iter().copied());
        let bytes = serde_json::to_vec(&serde_json::json!({"last_events": events})).unwrap();
        let record: SurvivorRecordOnDisk = serde_json::from_slice(&bytes).unwrap();
        let projected = record.into_view().expect("a shown record").last_events;
        assert_eq!(projected, accepted[..64]);
        assert_eq!(projected[0], boundary);
    }

    struct ScopeGuard(PathBuf);
    impl Drop for ScopeGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn scopeguard(dir: PathBuf) -> ScopeGuard {
        ScopeGuard(dir)
    }
}
