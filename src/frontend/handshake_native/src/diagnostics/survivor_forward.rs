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
