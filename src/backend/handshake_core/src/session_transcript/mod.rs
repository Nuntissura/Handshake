//! Unified per-session transcript: pure merge/order/types.
//!
//! GOAL (governance glue): give the operator ONE ordered, durable, reviewable
//! timeline per session — "go back and look when things go wrong or I forget".
//! The per-session activity that today lives in THREE separate streams (chat
//! turns, Flight Recorder events incl. terminal capture + inference, and the
//! swarm/process lifecycle) is *derived on read* into one timestamp-ordered
//! typed timeline. Nothing is stored twice: this module joins the existing
//! durable sources.
//!
//! This file is the SHARED, Tauri-free piece: it owns the typed
//! [`SessionTranscriptEntry`] enum + the deterministic merge algorithm so it is
//! unit-testable in `cargo test -p handshake_core` without a Tauri runtime. The
//! IPC surface + source wiring lives in the app's
//! `commands/session_transcript.rs`.
//!
//! ## Session identity (the central problem)
//!
//! The three streams do NOT share one session id:
//!   * Chat: a fresh `Uuid::now_v7()` per app launch, keyed on disk by the chat
//!     UUID (`<app_data_root>/sessions/<session_id>/chat.jsonl`).
//!   * Swarm lifecycle FR events: carry the composite `instance_id`
//!     (`<model_id>#<instance>`) ONLY inside `payload.instance_id`; the top-level
//!     `model_session_id` column is NOT set.
//!   * Terminal capture FR events: key on `session_span_id` (a terminal UUID) and
//!     `job_id` (swarm_id); the swarm composite `instance_id` is in
//!     `payload.instance_id` (the capture binding sets it at spawn).
//!   * LLM inference FR events: set only `model_id` + `trace_id`; no session
//!     linkage unless a caller adds `model_session_id` downstream.
//!
//! The canonical transcript `session_id` is therefore the swarm composite
//! `instance_id` for swarm/agent sessions, and the chat UUID for the operator
//! chat session. Because no single FR column holds the composite, the aggregator
//! queries FR through TWO seams (documented `EventFilter` + a scoped raw SELECT)
//! and unions the result, deduped by `event_id`. This module is agnostic to how
//! the events were fetched: it merges whatever chat rows + FR events it is given.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::flight_recorder::{FlightRecorderEvent, FlightRecorderEventType};

/// ROI #5 EXPORT: pure markdown+json render + redaction pass + safe-filename
/// helper for the per-session export. Tauri-free; the IO glue lives in the app
/// crate's `commands/session_transcript.rs`.
pub mod export;

pub use export::{
    safe_session_stem, ExportCounts, ExportFormat, ExportHeader, RenderedExport,
    EXPORT_SCHEMA_VERSION,
};

/// Coarse kind of a transcript entry — the UI filter vocabulary + the IPC
/// `kinds` argument map onto this 1:1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptKind {
    ChatTurn,
    FrEvent,
    /// Structured agent activity (tool call / thinking / text / other) parsed
    /// from a JSON-stream CLI bridge run. Surfaced from `FR-EVT-AGENT-*` events.
    AgentActivity,
    TerminalChunk,
    Process,
}

impl TranscriptKind {
    /// Parse the IPC string form (`"chat_turn"`, `"fr_event"`, …). Unknown
    /// strings yield `None` so the caller can reject honestly rather than
    /// silently widening the filter.
    pub fn from_ipc(raw: &str) -> Option<Self> {
        match raw.trim() {
            "chat_turn" => Some(Self::ChatTurn),
            "fr_event" => Some(Self::FrEvent),
            "agent_activity" => Some(Self::AgentActivity),
            "terminal_chunk" => Some(Self::TerminalChunk),
            "process" => Some(Self::Process),
            _ => None,
        }
    }
}

/// One row in the unified per-session timeline. Every variant carries a common
/// `ts` (the merge key) + a `seq` (assigned post-merge for stable scroll/test
/// anchoring).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionTranscriptEntry {
    /// A chat turn from `chat.jsonl`.
    ///
    /// Variant TAG stays snake_case (`"chat_turn"`, the `kind` discriminant the
    /// frontend union keys on); inner FIELDS are camelCase to match the repo-wide
    /// Tauri IPC convention (see `commands/terminal.rs`, `caa.rs`,
    /// `cli_bridge_config.rs`). Per-variant `rename_all` overrides the
    /// container-level snake_case for the fields only.
    #[serde(rename_all = "camelCase")]
    ChatTurn {
        ts: DateTime<Utc>,
        seq: u64,
        role: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        model_role: Option<String>,
        content: String,
        message_id: String,
    },
    /// A generic Flight Recorder event (lifecycle / inference / system / etc.).
    #[serde(rename_all = "camelCase")]
    FrEvent {
        ts: DateTime<Utc>,
        seq: u64,
        event_type: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        fr_event: Option<String>,
        actor: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        model_id: Option<String>,
        payload: Value,
        event_id: String,
    },
    /// A structured agent-activity row, derived from an `FR-EVT-AGENT-*` event
    /// emitted by the official-CLI bridge when run in a JSON-stream output mode.
    /// Captures the operator's "all toolcalls, visible thought processes" as
    /// typed records. NOTE: the raw CLI stdout still streams to the terminal lane
    /// byte-faithfully; these rows are the TYPED projection of the SAME run, so a
    /// viewer showing both lanes may see content twice — the kind filter lets the
    /// operator pick. `activity_kind` is one of `tool_call|thinking|text|other`.
    #[serde(rename_all = "camelCase")]
    AgentActivity {
        ts: DateTime<Utc>,
        seq: u64,
        /// `tool_call` | `thinking` | `text` | `other`.
        activity_kind: String,
        /// Tool name (only for `tool_call`).
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Redacted tool input object (only for `tool_call`).
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<Value>,
        /// Body text for `thinking` / `text` / `other` (redacted).
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        event_id: String,
    },
    /// A terminal capture event (session open/close/command exec). The raw
    /// captured stdout stream — when a live terminal session is still attached —
    /// is appended by the aggregator as a `TerminalChunk` with `text` set.
    #[serde(rename_all = "camelCase")]
    TerminalChunk {
        ts: DateTime<Utc>,
        seq: u64,
        terminal_session_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        fr_event: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// A process-lifecycle row, derived from FR events carrying
    /// `payload.process_uuid` (swarm `SessionSpawned`/`SessionCompleted`). The
    /// Postgres process ledger is write-only + off-app-data-root, so the honest
    /// portable process signal is these FR-derived rows.
    #[serde(rename_all = "camelCase")]
    Process {
        ts: DateTime<Utc>,
        seq: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        process_uuid: Option<String>,
        phase: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        model_id: Option<String>,
        payload: Value,
    },
}

impl SessionTranscriptEntry {
    /// The merge-key timestamp.
    pub fn timestamp(&self) -> DateTime<Utc> {
        match self {
            Self::ChatTurn { ts, .. }
            | Self::FrEvent { ts, .. }
            | Self::AgentActivity { ts, .. }
            | Self::TerminalChunk { ts, .. }
            | Self::Process { ts, .. } => *ts,
        }
    }

    /// The coarse kind (for the UI filter).
    pub fn kind(&self) -> TranscriptKind {
        match self {
            Self::ChatTurn { .. } => TranscriptKind::ChatTurn,
            Self::FrEvent { .. } => TranscriptKind::FrEvent,
            Self::AgentActivity { .. } => TranscriptKind::AgentActivity,
            Self::TerminalChunk { .. } => TranscriptKind::TerminalChunk,
            Self::Process { .. } => TranscriptKind::Process,
        }
    }

    /// The post-merge sequence number (0-based, stable).
    pub fn seq(&self) -> u64 {
        match self {
            Self::ChatTurn { seq, .. }
            | Self::FrEvent { seq, .. }
            | Self::AgentActivity { seq, .. }
            | Self::TerminalChunk { seq, .. }
            | Self::Process { seq, .. } => *seq,
        }
    }

    fn set_seq(&mut self, value: u64) {
        match self {
            Self::ChatTurn { seq, .. }
            | Self::FrEvent { seq, .. }
            | Self::AgentActivity { seq, .. }
            | Self::TerminalChunk { seq, .. }
            | Self::Process { seq, .. } => *seq = value,
        }
    }
}

/// A minimal, Tauri-free mirror of a chat row used by the merge. The app maps
/// its `SessionChatLogEntryV0_1` into this shape (so the pure lib does not
/// depend on the Tauri crate). `created_at_utc` is the RFC3339 string straight
/// from the chat log; `turn_index` is the stable native-order tiebreak.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatTurnInput {
    pub created_at_utc: String,
    pub turn_index: u64,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_role: Option<String>,
    pub content: String,
    pub message_id: String,
}

/// FR `event_type` strings that indicate a terminal capture event. Terminal
/// session lifecycle + command-exec events are emitted as
/// `FlightRecorderEventType::TerminalCommand` with `payload.fr_event` starting
/// `FR-EVT-TERMINAL-`.
const FR_EVT_TERMINAL_PREFIX: &str = "FR-EVT-TERMINAL";

/// Read `payload.fr_event` (string) if present.
fn payload_fr_event(payload: &Value) -> Option<String> {
    payload
        .get("fr_event")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Read `payload.event_id` (string) if present. The INFER and AGENT events write
/// the stable id under `event_id` (NOT `fr_event`), so the agent classify reads
/// this key. Mirrors `events_agent_activity::agent_activity_event`.
fn payload_event_id(payload: &Value) -> Option<String> {
    payload
        .get("event_id")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// The four stable `FR-EVT-AGENT-*` ids (kept local so this pure module does not
/// depend on the flight_recorder events module). Mapped to the `activity_kind`
/// string the frontend keys on.
fn agent_activity_kind_for(event_id: &str) -> Option<&'static str> {
    match event_id {
        "FR-EVT-AGENT-TOOLCALL" => Some("tool_call"),
        "FR-EVT-AGENT-THINKING" => Some("thinking"),
        "FR-EVT-AGENT-TEXT" => Some("text"),
        "FR-EVT-AGENT-OTHER" => Some("other"),
        _ => None,
    }
}

/// Build an `AgentActivity` row from an `FR-EVT-AGENT-*` event payload, copying
/// `name` / `detail` / `text` straight from the payload the runtime wrote.
fn agent_activity_entry(
    event: &FlightRecorderEvent,
    activity_kind: &str,
) -> SessionTranscriptEntry {
    let payload = &event.payload;
    SessionTranscriptEntry::AgentActivity {
        ts: event.timestamp,
        seq: 0,
        activity_kind: activity_kind.to_string(),
        name: payload
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string),
        detail: payload.get("detail").cloned(),
        text: payload
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string),
        event_id: event.event_id.to_string(),
    }
}

/// Read `payload.process_uuid` (string) if present and non-empty.
fn payload_process_uuid(payload: &Value) -> Option<String> {
    payload
        .get("process_uuid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Classify a swarm-lifecycle FR event into a process phase string. Derived from
/// the `fr_event_id`/`fr_event` marker when present, else the event_type.
fn process_phase(payload: &Value, event: &FlightRecorderEvent) -> String {
    if let Some(marker) = payload
        .get("fr_event_id")
        .or_else(|| payload.get("fr_event"))
        .and_then(Value::as_str)
    {
        return marker.to_string();
    }
    event.event_type.to_string()
}

fn is_terminal_event(event: &FlightRecorderEvent, fr_event: &Option<String>) -> bool {
    matches!(event.event_type, FlightRecorderEventType::TerminalCommand)
        && fr_event
            .as_deref()
            .map(|s| s.starts_with(FR_EVT_TERMINAL_PREFIX))
            .unwrap_or(false)
}

/// Build the transcript entries that a single FR event contributes. A swarm
/// lifecycle event carrying `payload.process_uuid` yields BOTH an `FrEvent`
/// (the raw lifecycle line) AND a synthesized `Process` row (the honest process
/// signal). A terminal capture event yields a single `TerminalChunk`. Everything
/// else yields a single `FrEvent`.
///
/// `pub` so the cross-session search (the app crate's
/// `commands/session_transcript.rs`) can re-derive the SAME typed rows from the
/// SAME correlation seam — a search hit always corresponds to a row the
/// transcript would show, never a second parallel correlation.
pub fn entries_from_fr_event(event: &FlightRecorderEvent) -> Vec<SessionTranscriptEntry> {
    let ts = event.timestamp;
    let fr_event = payload_fr_event(&event.payload);

    // Structured agent-activity: an `FR-EVT-AGENT-*` event (id under
    // `payload.event_id`) classifies to a typed `AgentActivity` row INSTEAD of a
    // bare `FrEvent`. This is the single point of change for agent capture — the
    // raw-seam fetch, union/dedup, and merge sort are all reused unchanged.
    if let Some(event_id) = payload_event_id(&event.payload) {
        if let Some(activity_kind) = agent_activity_kind_for(&event_id) {
            return vec![agent_activity_entry(event, activity_kind)];
        }
    }

    if is_terminal_event(event, &fr_event) {
        let terminal_session_id = event
            .session_span_id
            .clone()
            .or_else(|| {
                event
                    .payload
                    .get("session_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_default();
        let command = event
            .payload
            .get("command")
            .and_then(Value::as_str)
            .map(str::to_string);
        return vec![SessionTranscriptEntry::TerminalChunk {
            ts,
            seq: 0,
            terminal_session_id,
            fr_event,
            command,
            text: None,
        }];
    }

    let mut out = Vec::with_capacity(2);
    out.push(SessionTranscriptEntry::FrEvent {
        ts,
        seq: 0,
        event_type: event.event_type.to_string(),
        fr_event: fr_event.clone(),
        actor: event.actor.to_string(),
        model_id: event.model_id.clone(),
        payload: event.payload.clone(),
        event_id: event.event_id.to_string(),
    });

    if let Some(process_uuid) = payload_process_uuid(&event.payload) {
        out.push(SessionTranscriptEntry::Process {
            ts,
            seq: 0,
            process_uuid: Some(process_uuid),
            phase: process_phase(&event.payload, event),
            model_id: event.model_id.clone(),
            payload: event.payload.clone(),
        });
    }

    out
}

/// Parse an RFC3339 timestamp; on failure fall back to the Unix epoch so a
/// malformed row sorts first and is still surfaced (honest — never dropped).
fn parse_ts(raw: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(raw.trim())
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| DateTime::<Utc>::from_timestamp(0, 0).unwrap())
}

/// Source rank for the stable tiebreak when two entries share a `ts`. Chat
/// before FR before terminal before process keeps the timeline deterministic.
fn source_rank(entry: &SessionTranscriptEntry) -> u8 {
    match entry {
        SessionTranscriptEntry::ChatTurn { .. } => 0,
        SessionTranscriptEntry::FrEvent { .. } => 1,
        SessionTranscriptEntry::AgentActivity { .. } => 2,
        SessionTranscriptEntry::TerminalChunk { .. } => 3,
        SessionTranscriptEntry::Process { .. } => 4,
    }
}

/// A stable native-order key within a source (chat uses `turn_index`, FR uses
/// the time-monotonic `event_id` UUIDv7 string). Carried alongside each entry
/// only during the sort so equal-`ts` rows order deterministically.
struct Ordered {
    entry: SessionTranscriptEntry,
    native_order: String,
}

/// Merge chat rows + FR events into one timestamp-ordered, typed transcript.
///
/// Determinism: a STABLE sort on `(ts, source_rank, native_order)` guarantees a
/// reproducible order even when multiple entries share a `ts` — required for the
/// merge unit tests and for stable UI scroll anchoring.
///
/// Honesty: an empty `chat` and/or `fr` slice simply contributes no rows; this
/// function NEVER fabricates entries. Dedup of FR events fetched via two seams
/// is the caller's responsibility (union by `event_id` before calling).
pub fn merge_transcript(
    chat: Vec<ChatTurnInput>,
    fr: Vec<FlightRecorderEvent>,
) -> Vec<SessionTranscriptEntry> {
    let mut staged: Vec<Ordered> = Vec::with_capacity(chat.len() + fr.len());

    for row in chat {
        let ts = parse_ts(&row.created_at_utc);
        // Zero-pad the turn index so lexical compare matches numeric order.
        let native_order = format!("{:020}", row.turn_index);
        staged.push(Ordered {
            entry: SessionTranscriptEntry::ChatTurn {
                ts,
                seq: 0,
                role: row.role,
                model_role: row.model_role,
                content: row.content,
                message_id: row.message_id,
            },
            native_order,
        });
    }

    for event in &fr {
        let native_order = event.event_id.to_string();
        for entry in entries_from_fr_event(event) {
            staged.push(Ordered {
                entry,
                native_order: native_order.clone(),
            });
        }
    }

    staged.sort_by(|a, b| {
        let ta = a.entry.timestamp();
        let tb = b.entry.timestamp();
        ta.cmp(&tb)
            .then_with(|| source_rank(&a.entry).cmp(&source_rank(&b.entry)))
            .then_with(|| a.native_order.cmp(&b.native_order))
    });

    let mut out: Vec<SessionTranscriptEntry> = staged.into_iter().map(|o| o.entry).collect();
    for (idx, entry) in out.iter_mut().enumerate() {
        entry.set_seq(idx as u64);
    }
    out
}

/// Append a live terminal-scrollback enrichment entry. The durable terminal
/// record is the FR `TerminalChunk` events; this is an *enrichment* for a
/// still-open session (closed capture sessions are reaped from the live runtime,
/// so their raw stdout is gone from memory). Re-numbers `seq` after appending so
/// the timeline stays contiguous. The chunk is placed at `ts` (the snapshot
/// time) and merged in order.
pub fn append_terminal_scrollback(
    mut entries: Vec<SessionTranscriptEntry>,
    terminal_session_id: String,
    text: String,
    ts: DateTime<Utc>,
) -> Vec<SessionTranscriptEntry> {
    entries.push(SessionTranscriptEntry::TerminalChunk {
        ts,
        seq: 0,
        terminal_session_id,
        fr_event: None,
        command: None,
        text: Some(text),
    });
    // Stable re-sort by ts + kind so the enrichment lands in chronological order
    // without disturbing equal-ts ordering of the existing rows.
    entries.sort_by(|a, b| {
        a.timestamp()
            .cmp(&b.timestamp())
            .then_with(|| source_rank(a).cmp(&source_rank(b)))
            .then_with(|| a.seq().cmp(&b.seq()))
    });
    for (idx, entry) in entries.iter_mut().enumerate() {
        entry.set_seq(idx as u64);
    }
    entries
}

/// Filter a merged transcript to the requested kinds. An empty/`None` kinds set
/// is a no-op (all kinds pass). Re-numbering is NOT applied — `seq` remains the
/// stable anchor from the full merge so the UI can correlate a filtered row back
/// to its position in the complete timeline.
pub fn filter_by_kinds(
    entries: Vec<SessionTranscriptEntry>,
    kinds: Option<&[TranscriptKind]>,
) -> Vec<SessionTranscriptEntry> {
    match kinds {
        None => entries,
        Some(allowed) if allowed.is_empty() => entries,
        Some(allowed) => entries
            .into_iter()
            .filter(|e| allowed.contains(&e.kind()))
            .collect(),
    }
}

/// The searchable text fields a single transcript entry contributes to the
/// cross-session search corpus, paired with the entry's coarse [`TranscriptKind`]
/// and merge-key timestamp.
///
/// This is the SINGLE place that knows which fields of each typed row are
/// human-searchable, so the search command never re-implements the per-variant
/// field extraction (and never searches text the transcript can't display). Each
/// returned `String` is RAW (un-redacted) — redaction is applied by the caller on
/// the final windowed snippet, AFTER the match offset is computed, so a secret
/// adjacent to the match is masked before it leaves the backend.
///
/// `FrEvent`/`Process` payloads are compact-stringified so a match inside the raw
/// JSON payload is searchable (and the same compact string is what the caller
/// windows + redacts).
pub fn searchable_text(entry: &SessionTranscriptEntry) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    match entry {
        SessionTranscriptEntry::ChatTurn { content, .. } => {
            if !content.is_empty() {
                out.push(content.clone());
            }
        }
        SessionTranscriptEntry::AgentActivity {
            name, detail, text, ..
        } => {
            if let Some(n) = name {
                if !n.is_empty() {
                    out.push(n.clone());
                }
            }
            if let Some(t) = text {
                if !t.is_empty() {
                    out.push(t.clone());
                }
            }
            if let Some(d) = detail {
                // Skip `null`/empty objects to avoid noise hits on "null"/"{}".
                if !d.is_null() {
                    let s = compact_json(d);
                    if s != "{}" && s != "[]" && !s.is_empty() {
                        out.push(s);
                    }
                }
            }
        }
        SessionTranscriptEntry::TerminalChunk { command, text, .. } => {
            if let Some(c) = command {
                if !c.is_empty() {
                    out.push(c.clone());
                }
            }
            if let Some(t) = text {
                if !t.is_empty() {
                    out.push(t.clone());
                }
            }
        }
        SessionTranscriptEntry::FrEvent { payload, .. }
        | SessionTranscriptEntry::Process { payload, .. } => {
            let s = compact_json(payload);
            if !s.is_empty() && s != "{}" && s != "null" {
                out.push(s);
            }
        }
    }
    out
}

/// Compact (no-whitespace) JSON stringification used to make a payload object
/// searchable as one string. Falls back to an empty string on the (practically
/// impossible) serialize error so the caller simply contributes no payload text.
fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}
