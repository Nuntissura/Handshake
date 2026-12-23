//! WP-KERNEL-009 MT-067 CRDTAndConcurrencyCore-067-TiptapYjsBridgeContract.
//!
//! Master Spec anchor: 02-system-architecture.md section 2.3.13.11 — rich
//! document edits MAY use CRDT state for drafting, but PostgreSQL plus
//! EventLedger is the only durable authority; browser state is never
//! authority. This module is the typed bridge between frontend Yjs binary
//! updates (yjs 13.x / @tiptap/extension-collaboration) and the kernel CRDT
//! update log (`kernel_crdt_updates`, migration 0020).
//!
//! Contract shape:
//!   * [`YjsUpdateEnvelopeV1`] — one Yjs update as it crosses the HTTP
//!     boundary: ids, typed actor/site attribution, base64 update bytes,
//!     sha256, typed state vectors before/after.
//!   * [`push_yjs_update`] — server-side ingest: validates the envelope,
//!     enforces the linear draft log (stale base => typed denial, never a
//!     silent overwrite), stores the EventLedger receipt and the update row
//!     in one transaction. Idempotent on `update_id`.
//!   * [`pull_yjs_updates`] — replay feed for reconnecting editors: returns
//!     envelopes (bytes re-encoded from Postgres) strictly ordered by
//!     `update_seq`, plus the head sequence and head state vector.
//!
//! The backend decodes every pushed update once to refuse bytes that are no
//! Yjs update and content of another client; it then orders, attributes,
//! hashes, persists, and replays the unchanged bytes. Merging is the Yjs
//! client's job. That keeps the backend free of any external
//! CRDT service while staying byte-compatible with the bundled frontend
//! stack (MT-078 proves the no-external-relay posture).
//!
//! What a client must do (the manual page `crdt-collaboration-surface` has the
//! whole order with a complete request):
//!   * Set `doc.clientID` to its derived id (`yjs_client_id`) before the first
//!     edit and again after every applied update. When a client applies its own
//!     earlier updates, for example after a reload, Yjs 13.6.27 takes a new
//!     random id (`src/utils/Transaction.js`, lines 353 to 355). Edits made
//!     under that id are refused, and they cannot be renamed afterwards.
//!   * Advance its own site in the state vector by exactly one step with each
//!     push, however many edits the update holds.
//!
//! Also refused: an update that neither inserts nor deletes anything, and an
//! XML hook (`Y.XmlHook`), which the decoder cannot read.

use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};

use base64::Engine;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use yrs::{updates::decoder::Decode, Update};

use crate::kernel::{KernelEventType, NewKernelEvent};
use crate::storage::Database;

use super::actor_site::{
    derive_knowledge_site_id, knowledge_crdt_identity, KnowledgeActorIdError, KnowledgeActorIdV1,
};
use super::persistence::{
    new_crdt_update_record, sha256_hex, CrdtReplayMetadataV1, CrdtUpdateRecordInputV1,
    CrdtUpdateRecordV1,
};
use super::state_vector::{
    KnowledgeStateVectorOrdering, KnowledgeStateVectorParseError, KnowledgeStateVectorV1,
};

pub const YJS_UPDATE_ENVELOPE_SCHEMA_ID: &str = "hsk.kernel.knowledge_yjs_update_envelope@1";
pub const YJS_UPDATE_ENCODING_V1: &str = "yjs-update-v1";
pub const YJS_PUSH_DENIAL_SCHEMA_ID: &str = "hsk.kernel.knowledge_yjs_push_denial@1";

/// Largest accepted update, a multiple of 3 so that its base64 length is exact. The HTTP routes
/// stop earlier, at the default body limit of axum (2 MB).
pub const MAX_YJS_UPDATE_BYTES: usize = 3 * 1024 * 1024;
/// Yjs client ids are integers of at most 53 bits.
const MAX_YJS_CLIENT_ID: u64 = (1 << 53) - 1;
/// Nesting of a value inside an update, the same limit that serde_json has for JSON text.
const MAX_YJS_VALUE_DEPTH: usize = 128;
/// The decoder builds a whole document for each subdocument.
const MAX_YJS_SUBDOCUMENTS: usize = 1024;
/// The decoder keeps clients in a map without a hash, where chosen ids can collide.
const MAX_YJS_DELETE_SET_CLIENTS: usize = 4096;

fn b64() -> base64::engine::general_purpose::GeneralPurpose {
    base64::engine::general_purpose::STANDARD
}

type DocumentPushLocks = Mutex<HashMap<String, Arc<Mutex<()>>>>;

fn document_push_locks() -> &'static DocumentPushLocks {
    static LOCKS: OnceLock<DocumentPushLocks> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

// The Handshake backend is the loopback CRDT ingress point. Serializing one
// document inside the process answers same-base pushes with the current head
// instead of a refusal by the sequence index. The DB uniqueness constraint
// remains the cross-process backstop.
async fn push_lock_for_document(envelope: &YjsUpdateEnvelopeV1) -> Arc<Mutex<()>> {
    let key = format!(
        "{}\u{0}{}\u{0}{}",
        envelope.workspace_id, envelope.document_id, envelope.crdt_document_id
    );
    let mut locks = document_push_locks().lock().await;
    locks
        .entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// One Yjs update crossing the frontend/backend boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct YjsUpdateEnvelopeV1 {
    pub schema_id: String,
    pub workspace_id: String,
    pub document_id: String,
    pub crdt_document_id: String,
    /// Client-generated stable id for this update (idempotency token).
    pub update_id: String,
    /// Canonical typed actor id (`kind:ident`, MT-065).
    pub actor_id: String,
    /// Stable CRDT site id; MUST equal the MT-065 derivation for
    /// (workspace, crdt document, actor).
    pub site_id: String,
    pub session_id: String,
    pub trace_id: String,
    pub document_schema_id: String,
    /// Yjs binary update, base64 (standard alphabet, padded).
    pub update_b64: String,
    /// sha256 hex of the decoded update bytes.
    pub update_sha256: String,
    /// Typed state vector the client had applied before this update.
    pub state_vector_before: String,
    /// Typed state vector after this update (must strictly dominate before).
    pub state_vector_after: String,
    pub encoding: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum YjsEnvelopeValidationError {
    EmptyField {
        field: &'static str,
    },
    WrongSchemaId {
        found: String,
    },
    WrongEncoding {
        found: String,
    },
    ActorIdInvalid {
        error: KnowledgeActorIdError,
    },
    SiteIdMismatch {
        expected: String,
        found: String,
    },
    UpdateBytesNotBase64 {
        message: String,
    },
    UpdateBytesEmpty,
    UpdateBytesTooLarge,
    UpdateHashMismatch {
        expected: String,
        found: String,
    },
    UpdateBytesNotYjsV1 {
        message: String,
    },
    UpdateForeignClientId {
        expected: u64,
        found: u64,
    },
    UpdateChangesNothing,
    StateVectorInvalid {
        field: &'static str,
        error: KnowledgeStateVectorParseError,
    },
    AfterDoesNotDominateBefore {
        ordering: KnowledgeStateVectorOrdering,
    },
    AfterDoesNotAdvanceOwnSite {
        site_id: String,
    },
}

impl std::fmt::Display for YjsEnvelopeValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyField { field } => write!(f, "envelope field {field} must not be empty"),
            Self::WrongSchemaId { found } => write!(
                f,
                "envelope schema id '{found}' is not {YJS_UPDATE_ENVELOPE_SCHEMA_ID}"
            ),
            Self::WrongEncoding { found } => {
                write!(
                    f,
                    "envelope encoding '{found}' is not {YJS_UPDATE_ENCODING_V1}"
                )
            }
            Self::ActorIdInvalid { error } => write!(f, "actor id invalid: {error}"),
            Self::SiteIdMismatch { expected, found } => write!(
                f,
                "site id '{found}' does not match the deterministic derivation '{expected}' for this actor/document"
            ),
            Self::UpdateBytesNotBase64 { message } => {
                write!(f, "update_b64 does not decode: {message}")
            }
            Self::UpdateBytesEmpty => write!(f, "update bytes must not be empty"),
            Self::UpdateBytesTooLarge => write!(
                f,
                "update bytes must not exceed {MAX_YJS_UPDATE_BYTES} bytes"
            ),
            Self::UpdateHashMismatch { expected, found } => write!(
                f,
                "update bytes hash to {found} but envelope claims {expected}"
            ),
            Self::UpdateBytesNotYjsV1 { message } => {
                write!(f, "update bytes are not a Yjs v1 update: {message}")
            }
            Self::UpdateForeignClientId { expected, found } => write!(
                f,
                "update carries content of Yjs client {found}, but this actor must send as client {expected}"
            ),
            Self::UpdateChangesNothing => {
                write!(f, "update neither inserts nor deletes anything")
            }
            Self::StateVectorInvalid { field, error } => {
                write!(f, "{field} is not a typed state vector: {error}")
            }
            Self::AfterDoesNotDominateBefore { ordering } => write!(
                f,
                "state_vector_after must strictly dominate state_vector_before (got {ordering:?})"
            ),
            Self::AfterDoesNotAdvanceOwnSite { site_id } => write!(
                f,
                "state_vector_after must advance the sender's own site '{site_id}'"
            ),
        }
    }
}

impl std::error::Error for YjsEnvelopeValidationError {}

type UpdateCheck<T> = Result<T, YjsEnvelopeValidationError>;

fn not_yjs_v1(message: impl Into<String>) -> YjsEnvelopeValidationError {
    YjsEnvelopeValidationError::UpdateBytesNotYjsV1 {
        message: message.into(),
    }
}

/// Refuse bytes that the Yjs decoder does not read, content of another client, and an update
/// without any change. An update that only deletes has no content of its own and may name any
/// client in its delete set.
fn check_update_bytes(bytes: &[u8], client_id: u32) -> UpdateCheck<()> {
    let mut reader = YjsUpdateReader {
        rest: bytes,
        subdocuments: 0,
    };
    if !reader.update(u64::from(client_id))? {
        return Err(YjsEnvelopeValidationError::UpdateChangesNothing);
    }
    Update::decode_v1(bytes).map_err(|error| not_yjs_v1(error.to_string()))?;
    Ok(())
}

/// Walks an update before [`Update::decode_v1`] reads it, because that decoder trusts its input:
/// it reserves memory for every count it reads, nests without a limit, takes strings as UTF-8
/// unchecked and adds clocks without an overflow check. After this walk every count is backed by
/// bytes that are present, so time and memory of the decoder follow the size of the update.
struct YjsUpdateReader<'a> {
    rest: &'a [u8],
    subdocuments: usize,
}

impl<'a> YjsUpdateReader<'a> {
    fn take(&mut self, len: usize) -> UpdateCheck<&'a [u8]> {
        if len > self.rest.len() {
            return Err(not_yjs_v1("the bytes end inside the update"));
        }
        let (taken, rest) = self.rest.split_at(len);
        self.rest = rest;
        Ok(taken)
    }

    fn byte(&mut self) -> UpdateCheck<u8> {
        Ok(self.take(1)?[0])
    }

    /// A variable-length number up to `max`, which is one less than a power of two.
    fn number(&mut self, max: u64) -> UpdateCheck<u64> {
        let mut value = 0;
        for shift in (0..u64::BITS).step_by(7) {
            let byte = self.byte()?;
            let bits = u64::from(byte & 0x7f);
            if bits > max >> shift {
                return Err(not_yjs_v1("a number is out of range"));
            }
            value |= bits << shift;
            if byte < 0x80 {
                return Ok(value);
            }
        }
        Err(not_yjs_v1("a number does not end"))
    }

    fn number_u32(&mut self) -> UpdateCheck<u64> {
        self.number(u64::from(u32::MAX))
    }

    /// The count of entries that take at least `entry_bytes` each.
    fn count(&mut self, entry_bytes: usize) -> UpdateCheck<usize> {
        let count = self.number_u32()? as usize;
        if count > self.rest.len() / entry_bytes {
            return Err(not_yjs_v1("a count exceeds the bytes that follow"));
        }
        Ok(count)
    }

    /// A signed number of at most 62 bits; the decoder overflows on longer ones.
    fn signed_number(&mut self) -> UpdateCheck<()> {
        for _ in 0..9 {
            if self.byte()? < 0x80 {
                return Ok(());
            }
        }
        Err(not_yjs_v1("a signed number is out of range"))
    }

    fn buffer(&mut self) -> UpdateCheck<&'a [u8]> {
        let len = self.number_u32()? as usize;
        self.take(len)
    }

    fn text(&mut self) -> UpdateCheck<&'a str> {
        std::str::from_utf8(self.buffer()?).map_err(|_| not_yjs_v1("a text is not UTF-8"))
    }

    fn block_id(&mut self) -> UpdateCheck<()> {
        self.number(MAX_YJS_CLIENT_ID)?;
        self.number_u32()?;
        Ok(())
    }

    fn value(&mut self, depth: usize) -> UpdateCheck<()> {
        if depth > MAX_YJS_VALUE_DEPTH {
            return Err(not_yjs_v1("a value is nested too deeply"));
        }
        match self.byte()? {
            // undefined, null, false, true
            127 | 126 | 121 | 120 => {}
            125 => self.signed_number()?,
            124 => {
                self.take(4)?;
            }
            123 | 122 => {
                self.take(8)?;
            }
            119 => {
                self.text()?;
            }
            118 => {
                for _ in 0..self.count(2)? {
                    self.text()?;
                    self.value(depth + 1)?;
                }
            }
            117 => {
                for _ in 0..self.count(1)? {
                    self.value(depth + 1)?;
                }
            }
            116 => {
                self.buffer()?;
            }
            _ => return Err(not_yjs_v1("a value has an unknown type")),
        }
        Ok(())
    }

    /// One item after its info byte; returns its length in clock steps.
    fn item(&mut self, info: u8) -> UpdateCheck<u64> {
        let has_origin = info & 0x80 != 0;
        let has_right_origin = info & 0x40 != 0;
        if has_origin {
            self.block_id()?;
        }
        if has_right_origin {
            self.block_id()?;
        }
        if !has_origin && !has_right_origin {
            if self.number_u32()? == 1 {
                self.text()?;
            } else {
                self.block_id()?;
            }
            if info & 0x20 != 0 {
                self.text()?;
            }
        }
        match info & 0x0f {
            // deleted content
            1 => return self.number_u32(),
            // binary
            3 => {
                self.buffer()?;
            }
            4 => return Ok(self.text()?.encode_utf16().count() as u64),
            // embed: JSON text
            5 => {
                self.text()?;
            }
            // format: key and JSON text
            6 => {
                self.text()?;
                self.text()?;
            }
            7 => match self.byte()? {
                // array, map, text, XML fragment, XML text
                0 | 1 | 2 | 4 | 6 => {}
                // XML element with its name
                3 => {
                    self.text()?;
                }
                // The decoder does not read the name of an XML hook (5); Yjs 13 has no others.
                _ => return Err(not_yjs_v1("a shared type is not supported")),
            },
            8 => {
                let values = self.count(1)?;
                for _ in 0..values {
                    self.value(0)?;
                }
                return Ok(values as u64);
            }
            // subdocument: id and options
            9 => {
                self.subdocuments += 1;
                if self.subdocuments > MAX_YJS_SUBDOCUMENTS {
                    return Err(not_yjs_v1("the update has too many subdocuments"));
                }
                self.text()?;
                self.value(0)?;
            }
            // The decoder misreads the old JSON content (2); Yjs 13 clients cannot read a move (11).
            _ => return Err(not_yjs_v1("a content type is not supported")),
        }
        Ok(1)
    }

    /// The whole update; returns whether it inserts or deletes anything.
    fn update(&mut self, client_id: u64) -> UpdateCheck<bool> {
        let clock_end = u64::from(u32::MAX);
        let mut changes = false;
        for _ in 0..self.count(3)? {
            let blocks = self.count(2)?;
            let found = self.number(MAX_YJS_CLIENT_ID)?;
            if found != client_id {
                return Err(YjsEnvelopeValidationError::UpdateForeignClientId {
                    expected: client_id,
                    found,
                });
            }
            let mut clock = self.number_u32()?;
            for _ in 0..blocks {
                let info = self.byte()?;
                let len = match info {
                    // removed content, or a gap
                    0 | 10 => self.number_u32()?,
                    _ => self.item(info)?,
                };
                changes |= info != 10 && len > 0;
                clock += len;
                if clock > clock_end {
                    return Err(not_yjs_v1("a clock is out of range"));
                }
            }
        }
        let clients = self.count(2)?;
        if clients > MAX_YJS_DELETE_SET_CLIENTS {
            return Err(not_yjs_v1("the delete set names too many clients"));
        }
        for _ in 0..clients {
            self.number(MAX_YJS_CLIENT_ID)?;
            for _ in 0..self.count(2)? {
                let start = self.number_u32()?;
                let len = self.number_u32()?;
                if start + len > clock_end {
                    return Err(not_yjs_v1("a deleted range is out of range"));
                }
                changes |= len > 0;
            }
        }
        if !self.rest.is_empty() {
            return Err(not_yjs_v1("bytes follow the end of the update"));
        }
        Ok(changes)
    }
}

/// Validated view of an envelope: decoded bytes + typed vectors + actor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedYjsUpdate {
    pub update_bytes: Vec<u8>,
    pub actor: KnowledgeActorIdV1,
    pub before: KnowledgeStateVectorV1,
    pub after: KnowledgeStateVectorV1,
}

/// Full structural validation of an incoming envelope. Returns the decoded
/// update bytes and typed metadata so callers never re-parse.
pub fn validate_yjs_update_envelope(
    envelope: &YjsUpdateEnvelopeV1,
) -> Result<ValidatedYjsUpdate, Vec<YjsEnvelopeValidationError>> {
    let mut errors = Vec::new();

    for (field, value) in [
        ("workspace_id", &envelope.workspace_id),
        ("document_id", &envelope.document_id),
        ("crdt_document_id", &envelope.crdt_document_id),
        ("update_id", &envelope.update_id),
        ("actor_id", &envelope.actor_id),
        ("site_id", &envelope.site_id),
        ("session_id", &envelope.session_id),
        ("trace_id", &envelope.trace_id),
        ("document_schema_id", &envelope.document_schema_id),
        ("update_b64", &envelope.update_b64),
        ("update_sha256", &envelope.update_sha256),
    ] {
        if value.trim().is_empty() {
            errors.push(YjsEnvelopeValidationError::EmptyField { field });
        }
    }
    if envelope.schema_id != YJS_UPDATE_ENVELOPE_SCHEMA_ID {
        errors.push(YjsEnvelopeValidationError::WrongSchemaId {
            found: envelope.schema_id.clone(),
        });
    }
    if envelope.encoding != YJS_UPDATE_ENCODING_V1 {
        errors.push(YjsEnvelopeValidationError::WrongEncoding {
            found: envelope.encoding.clone(),
        });
    }

    let actor = match KnowledgeActorIdV1::parse(&envelope.actor_id) {
        Ok(actor) => Some(actor),
        Err(error) => {
            errors.push(YjsEnvelopeValidationError::ActorIdInvalid { error });
            None
        }
    };
    let mut yjs_client_id = None;
    if let Some(actor) = &actor {
        let derived =
            derive_knowledge_site_id(&envelope.workspace_id, &envelope.crdt_document_id, actor);
        yjs_client_id = Some(derived.yjs_client_id);
        if derived.site_id != envelope.site_id {
            errors.push(YjsEnvelopeValidationError::SiteIdMismatch {
                expected: derived.site_id,
                found: envelope.site_id.clone(),
            });
        }
    }

    let update_bytes = if envelope.update_b64.len() > MAX_YJS_UPDATE_BYTES / 3 * 4 {
        errors.push(YjsEnvelopeValidationError::UpdateBytesTooLarge);
        None
    } else {
        match b64().decode(envelope.update_b64.as_bytes()) {
            Ok(bytes) => {
                if bytes.is_empty() {
                    errors.push(YjsEnvelopeValidationError::UpdateBytesEmpty);
                    None
                } else {
                    let found = sha256_hex(&bytes);
                    if found != envelope.update_sha256 {
                        errors.push(YjsEnvelopeValidationError::UpdateHashMismatch {
                            expected: envelope.update_sha256.clone(),
                            found,
                        });
                        None
                    } else {
                        // Without a valid actor the envelope is refused already.
                        if let Some(client_id) = yjs_client_id {
                            errors.extend(check_update_bytes(&bytes, client_id).err());
                        }
                        Some(bytes)
                    }
                }
            }
            Err(error) => {
                errors.push(YjsEnvelopeValidationError::UpdateBytesNotBase64 {
                    message: error.to_string(),
                });
                None
            }
        }
    };

    let before = match KnowledgeStateVectorV1::parse(&envelope.state_vector_before) {
        Ok(vector) => Some(vector),
        Err(error) => {
            errors.push(YjsEnvelopeValidationError::StateVectorInvalid {
                field: "state_vector_before",
                error,
            });
            None
        }
    };
    let after = match KnowledgeStateVectorV1::parse(&envelope.state_vector_after) {
        Ok(vector) => Some(vector),
        Err(error) => {
            errors.push(YjsEnvelopeValidationError::StateVectorInvalid {
                field: "state_vector_after",
                error,
            });
            None
        }
    };
    if let (Some(before), Some(after)) = (&before, &after) {
        let ordering = after.compare(before);
        if ordering != KnowledgeStateVectorOrdering::Dominates {
            errors.push(YjsEnvelopeValidationError::AfterDoesNotDominateBefore { ordering });
        } else if after.clock(&envelope.site_id) <= before.clock(&envelope.site_id) {
            errors.push(YjsEnvelopeValidationError::AfterDoesNotAdvanceOwnSite {
                site_id: envelope.site_id.clone(),
            });
        }
    }

    match (update_bytes, actor, before, after) {
        (Some(update_bytes), Some(actor), Some(before), Some(after)) if errors.is_empty() => {
            Ok(ValidatedYjsUpdate {
                update_bytes,
                actor,
                before,
                after,
            })
        }
        _ => Err(errors),
    }
}

/// Build the persistable update record for a validated envelope at the
/// server-assigned `update_seq`.
pub fn envelope_to_update_record(
    envelope: &YjsUpdateEnvelopeV1,
    validated: &ValidatedYjsUpdate,
    update_seq: u64,
    event_ledger_event_id: &str,
) -> CrdtUpdateRecordV1 {
    let identity = knowledge_crdt_identity(
        &envelope.workspace_id,
        &envelope.document_id,
        &envelope.crdt_document_id,
        &envelope.document_schema_id,
        &validated.actor,
        &envelope.trace_id,
    );
    new_crdt_update_record(CrdtUpdateRecordInputV1 {
        identity: &identity,
        update_id: &envelope.update_id,
        update_seq,
        update_bytes: &validated.update_bytes,
        update_bytes_ref: &format!(
            "surreal://kernel_crdt_updates/{}/{}/update_bytes",
            envelope.crdt_document_id, envelope.update_id
        ),
        session_id: &envelope.session_id,
        trace_id: &envelope.trace_id,
        state_vector_before: &envelope.state_vector_before,
        state_vector_after: &envelope.state_vector_after,
        replay_metadata: CrdtReplayMetadataV1 {
            replay_order_key: format!(
                "{}/{}/{update_seq:020}",
                envelope.workspace_id, envelope.document_id
            ),
            dependency_update_ids: Vec::new(),
            encoding: YJS_UPDATE_ENCODING_V1.to_string(),
            schema_version: "kernel-crdt-update-v1".to_string(),
        },
        event_ledger_event_id,
    })
}

/// Reconstruct the wire envelope for a persisted update (pull path).
pub fn update_record_to_envelope(
    record: &CrdtUpdateRecordV1,
    update_bytes: &[u8],
    document_schema_id: &str,
) -> YjsUpdateEnvelopeV1 {
    YjsUpdateEnvelopeV1 {
        schema_id: YJS_UPDATE_ENVELOPE_SCHEMA_ID.to_string(),
        workspace_id: record.workspace_id.clone(),
        document_id: record.document_id.clone(),
        crdt_document_id: record.crdt_document_id.clone(),
        update_id: record.update_id.clone(),
        actor_id: record.actor_id.clone(),
        site_id: site_id_for_record(record),
        session_id: record.session_id.clone(),
        trace_id: record.trace_id.clone(),
        document_schema_id: document_schema_id.to_string(),
        update_b64: b64().encode(update_bytes),
        update_sha256: record.update_sha256.clone(),
        state_vector_before: record.state_vector_before.clone(),
        state_vector_after: record.state_vector_after.clone(),
        encoding: record.replay_metadata.encoding.clone(),
    }
}

fn site_id_for_record(record: &CrdtUpdateRecordV1) -> String {
    match KnowledgeActorIdV1::parse(&record.actor_id) {
        Ok(actor) => {
            derive_knowledge_site_id(&record.workspace_id, &record.crdt_document_id, &actor).site_id
        }
        // Legacy records (pre-MT-065 actor ids) cannot re-derive a site;
        // surface the actor id so attribution is still visible.
        Err(_) => format!("site-legacy-{}", record.actor_id),
    }
}

/// Typed reasons a push is refused. Always a typed result — a stale or
/// conflicting push NEVER silently overwrites the draft log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum YjsPushDenialReasonV1 {
    /// Envelope failed structural validation.
    EnvelopeInvalid { messages: Vec<String> },
    /// The envelope's `state_vector_before` does not match the current head:
    /// the client must pull, merge locally (Yjs), and resubmit.
    StaleBase {
        head_update_seq: u64,
        head_state_vector: String,
        ordering: String,
    },
    /// Same `update_id` was stored before with different content.
    UpdateIdContentMismatch { update_id: String },
    /// Two writers raced for the same sequence slot; retry after refresh.
    SequenceSlotRace { attempted_seq: u64 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct YjsPushDenialV1 {
    pub schema_id: String,
    pub crdt_document_id: String,
    pub update_id: String,
    pub actor_id: String,
    pub reason: YjsPushDenialReasonV1,
}

/// Outcome of a push: stored, replayed (idempotent), or denied (typed).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum YjsPushOutcomeV1 {
    Stored {
        update_seq: u64,
        update_id: String,
        event_ledger_event_id: String,
        head_state_vector: String,
    },
    AlreadyStored {
        update_seq: u64,
        update_id: String,
        event_ledger_event_id: String,
        head_state_vector: String,
    },
    Denied {
        denial: YjsPushDenialV1,
    },
}

#[derive(Debug)]
pub enum KnowledgeCrdtFlowError {
    Storage(String),
    Event(String),
}

impl std::fmt::Display for KnowledgeCrdtFlowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Storage(message) => write!(f, "knowledge CRDT storage failure: {message}"),
            Self::Event(message) => write!(f, "knowledge CRDT event failure: {message}"),
        }
    }
}

impl std::error::Error for KnowledgeCrdtFlowError {}

/// Current head of a draft log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeDraftHeadV1 {
    pub head_update_seq: u64,
    pub head_state_vector: String,
}

/// Read the draft head from the persisted update log (seq 0 + empty vector
/// for a fresh document).
pub async fn read_draft_head(
    db: &(dyn Database + '_),
    workspace_id: &str,
    document_id: &str,
    crdt_document_id: &str,
) -> Result<KnowledgeDraftHeadV1, KnowledgeCrdtFlowError> {
    let newest = db
        .head_kernel_crdt_update(workspace_id, document_id, crdt_document_id)
        .await
        .map_err(|error| KnowledgeCrdtFlowError::Storage(error.to_string()))?;
    Ok(match newest {
        Some(record) => head_at(&record),
        None => KnowledgeDraftHeadV1 {
            head_update_seq: 0,
            head_state_vector: KnowledgeStateVectorV1::new().encode(),
        },
    })
}

fn head_at(record: &CrdtUpdateRecordV1) -> KnowledgeDraftHeadV1 {
    KnowledgeDraftHeadV1 {
        head_update_seq: record.update_seq,
        head_state_vector: record.state_vector_after.clone(),
    }
}

/// Server-side ingest of one Yjs update envelope.
///
/// Linear draft-log rule: `state_vector_before` must equal the current head
/// state vector. A stale or concurrent base yields a typed
/// [`YjsPushDenialReasonV1::StaleBase`] — the Yjs client pulls, merges
/// locally, and resubmits a rebased envelope. Identical resubmission of an
/// already-stored update returns `AlreadyStored` (idempotent replay).
/// `state_vector_after` must be the head advanced by this one update.
pub async fn push_yjs_update(
    db: &(dyn Database + '_),
    envelope: &YjsUpdateEnvelopeV1,
) -> Result<YjsPushOutcomeV1, KnowledgeCrdtFlowError> {
    let validated = match validate_yjs_update_envelope(envelope) {
        Ok(validated) => validated,
        Err(errors) => {
            return Ok(YjsPushOutcomeV1::Denied {
                denial: denial(
                    envelope,
                    YjsPushDenialReasonV1::EnvelopeInvalid {
                        messages: errors.iter().map(|error| error.to_string()).collect(),
                    },
                ),
            });
        }
    };
    let document_push_lock = push_lock_for_document(envelope).await;
    let _document_push_guard = document_push_lock.lock().await;

    let existing = db
        .find_kernel_crdt_update(
            &envelope.workspace_id,
            &envelope.document_id,
            &envelope.crdt_document_id,
            &envelope.update_id,
        )
        .await
        .map_err(|error| KnowledgeCrdtFlowError::Storage(error.to_string()))?;
    let head = read_draft_head(
        db,
        &envelope.workspace_id,
        &envelope.document_id,
        &envelope.crdt_document_id,
    )
    .await?;

    // Idempotent replay of an already-stored update.
    if let Some(existing) = existing {
        if existing.update_sha256 == envelope.update_sha256
            && existing.state_vector_before == envelope.state_vector_before
            && existing.state_vector_after == envelope.state_vector_after
        {
            return Ok(YjsPushOutcomeV1::AlreadyStored {
                update_seq: existing.update_seq,
                update_id: existing.update_id,
                event_ledger_event_id: existing.event_ledger_event_id,
                head_state_vector: head.head_state_vector,
            });
        }
        return Ok(YjsPushOutcomeV1::Denied {
            denial: denial(
                envelope,
                YjsPushDenialReasonV1::UpdateIdContentMismatch {
                    update_id: envelope.update_id.clone(),
                },
            ),
        });
    }

    let head_vector = KnowledgeStateVectorV1::parse(&head.head_state_vector)
        .map_err(|error| KnowledgeCrdtFlowError::Storage(error.to_string()))?;
    if validated.before != head_vector {
        let ordering = head_vector.compare(&validated.before);
        return Ok(YjsPushOutcomeV1::Denied {
            denial: denial(
                envelope,
                YjsPushDenialReasonV1::StaleBase {
                    head_update_seq: head.head_update_seq,
                    head_state_vector: head.head_state_vector,
                    ordering: format!("{ordering:?}"),
                },
            ),
        });
    }

    // One push is one step of its own site. The clock cannot overflow: `before` is the head, and
    // the validated `after` is already past the own clock in it.
    let mut next_vector = head_vector;
    next_vector.increment(&envelope.site_id);
    if validated.after != next_vector {
        return Ok(YjsPushOutcomeV1::Denied {
            denial: denial(
                envelope,
                YjsPushDenialReasonV1::EnvelopeInvalid {
                    messages: vec![format!(
                        "state_vector_after must equal the server-derived next vector '{}'",
                        next_vector.encode()
                    )],
                },
            ),
        });
    }

    let attempted_seq = head.head_update_seq + 1;
    let event = NewKernelEvent::builder(
        format!("KTR-KNOWLEDGE-CRDT-{}", envelope.crdt_document_id),
        envelope.session_id.clone(),
        KernelEventType::KnowledgeCrdtUpdateRecorded,
        validated.actor.to_kernel_actor(),
    )
    .aggregate("knowledge_crdt_document", envelope.crdt_document_id.clone())
    .idempotency_key(format!(
        "knowledge-crdt-update:{}:{}",
        envelope.crdt_document_id, envelope.update_id
    ))
    .correlation_id(envelope.trace_id.clone())
    .source_component("knowledge_crdt_yjs_bridge")
    // MT-154: the receipt names its workspace so an account-scoped push appends it as a record
    // user (`fn::mt154_workspace_receipt` binds payload.workspace_id to the receipt wsids).
    .payload(serde_json::json!({
        "workspace_id": envelope.workspace_id,
        "update_id": envelope.update_id,
        "update_seq": attempted_seq,
        "actor_id": envelope.actor_id,
        "site_id": envelope.site_id,
        "update_sha256": envelope.update_sha256,
        "state_vector_before": envelope.state_vector_before,
        "state_vector_after": envelope.state_vector_after,
    }))
    .build()
    .map_err(|error| KnowledgeCrdtFlowError::Event(error.to_string()))?;

    // The store sets the event id: event and update are one transaction.
    let record = envelope_to_update_record(envelope, &validated, attempted_seq, "");
    match db
        .append_kernel_crdt_update_with_event(record, validated.update_bytes.clone(), event)
        .await
    {
        Ok(stored) => Ok(YjsPushOutcomeV1::Stored {
            update_seq: stored.update_seq,
            update_id: stored.update_id,
            event_ledger_event_id: stored.event_ledger_event_id,
            head_state_vector: envelope.state_vector_after.clone(),
        }),
        Err(error) => {
            let message = error.to_string();
            // Unique sequence-slot index (idx_kernel_crdt_updates_seq) turns
            // a concurrent race into a typed retryable denial.
            if message.contains("idx_kernel_crdt_updates_seq") {
                Ok(YjsPushOutcomeV1::Denied {
                    denial: denial(
                        envelope,
                        YjsPushDenialReasonV1::SequenceSlotRace { attempted_seq },
                    ),
                })
            } else {
                Err(KnowledgeCrdtFlowError::Storage(message))
            }
        }
    }
}

fn denial(envelope: &YjsUpdateEnvelopeV1, reason: YjsPushDenialReasonV1) -> YjsPushDenialV1 {
    YjsPushDenialV1 {
        schema_id: YJS_PUSH_DENIAL_SCHEMA_ID.to_string(),
        crdt_document_id: envelope.crdt_document_id.clone(),
        update_id: envelope.update_id.clone(),
        actor_id: envelope.actor_id.clone(),
        reason,
    }
}

/// Pull response: ordered envelopes after `since_update_seq` plus the head.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct YjsUpdatePullResponseV1 {
    pub workspace_id: String,
    pub document_id: String,
    pub crdt_document_id: String,
    pub since_update_seq: u64,
    pub updates: Vec<YjsUpdateEnvelopeV1>,
    pub head_update_seq: u64,
    pub head_state_vector: String,
}

/// Replay feed for reconnecting editors: every persisted update with
/// `update_seq > since_update_seq`, bytes re-encoded from PostgreSQL,
/// strictly ordered.
pub async fn pull_yjs_updates(
    db: &(dyn Database + '_),
    workspace_id: &str,
    document_id: &str,
    crdt_document_id: &str,
    since_update_seq: u64,
    document_schema_id: &str,
) -> Result<YjsUpdatePullResponseV1, KnowledgeCrdtFlowError> {
    let mut head = read_draft_head(db, workspace_id, document_id, crdt_document_id).await?;
    let mut updates = Vec::new();
    if head.head_update_seq > since_update_seq {
        let stored = db
            .list_kernel_crdt_updates_after(
                workspace_id,
                document_id,
                crdt_document_id,
                since_update_seq,
            )
            .await
            .map_err(|error| KnowledgeCrdtFlowError::Storage(error.to_string()))?;
        // An update stored after the read of the head is in the list: the last one is the head.
        if let Some((newest, _)) = stored.last() {
            head = head_at(newest);
        }
        updates.extend(
            stored.iter().map(|(record, bytes)| {
                update_record_to_envelope(record, bytes, document_schema_id)
            }),
        );
    }

    Ok(YjsUpdatePullResponseV1 {
        workspace_id: workspace_id.to_string(),
        document_id: document_id.to_string(),
        crdt_document_id: crdt_document_id.to_string(),
        since_update_seq,
        updates,
        head_update_seq: head.head_update_seq,
        head_state_vector: head.head_state_vector,
    })
}

#[cfg(all(test, feature = "duckdb-flight-recorder"))]
mod tests {
    use super::*;
    use crate::api::knowledge_crdt::{is_record_user_denial, routes, KnowledgeAccount};
    use crate::api::workspaces::tests::{
        create_owned_test_workspace, owned_route_json, post_owned_rich_document, setup_state,
        workspace_test_principal, WorkspaceBindingFixture,
    };
    use crate::kernel::crdt::actor_site::KnowledgeActorKind;
    use crate::storage::surreal::resource_authority::{ResourceAction, ResourceKind};
    use axum::http::StatusCode;
    use serde_json::json;
    use std::time::Duration;
    use yrs::{Doc, ReadTxn, Text, Transact};

    const PUSH: &str = "/knowledge/crdt/updates/push";

    /// The first update of a new draft of `document`.
    fn first_update(workspace: &str, document: &str, label: &str) -> YjsUpdateEnvelopeV1 {
        let actor =
            KnowledgeActorIdV1::new(KnowledgeActorKind::Operator, "op-withdrawn").expect("actor");
        let crdt_document = format!("crdt-{label}-{}", uuid::Uuid::now_v7().simple());
        let site = derive_knowledge_site_id(workspace, &crdt_document, &actor);
        let before = KnowledgeStateVectorV1::new();
        let mut after = before.clone();
        after.increment(&site.site_id);
        let draft = Doc::with_client_id(u64::from(site.yjs_client_id));
        let empty = draft.transact().state_vector();
        draft
            .get_or_insert_text("body")
            .push(&mut draft.transact_mut(), label);
        let update = draft.transact().encode_diff_v1(&empty);
        YjsUpdateEnvelopeV1 {
            schema_id: YJS_UPDATE_ENVELOPE_SCHEMA_ID.to_owned(),
            workspace_id: workspace.to_owned(),
            document_id: document.to_owned(),
            crdt_document_id: crdt_document,
            update_id: "u-1".to_owned(),
            actor_id: actor.canonical(),
            site_id: site.site_id,
            session_id: "sr-withdrawn".to_owned(),
            trace_id: format!("trace-{label}"),
            document_schema_id: "hsk.doc.rich_document@1".to_owned(),
            update_b64: b64().encode(&update),
            update_sha256: sha256_hex(&update),
            state_vector_before: before.encode(),
            state_vector_after: after.encode(),
            encoding: YJS_UPDATE_ENCODING_V1.to_owned(),
        }
    }

    /// The event needs the right on the workspace, the update also the right on the document. The
    /// document right is withdrawn after the route has checked it and before the push writes: the
    /// answer is the 403, and neither row stays.
    #[tokio::test]
    async fn a_document_right_withdrawn_during_a_push_leaves_no_event_and_no_update(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let binding = WorkspaceBindingFixture::new()?;
        let (state, store) = setup_state().await?;
        let (_owner, headers) =
            workspace_test_principal(&state, &binding, "crdt-push-withdrawn").await?;
        let workspace = create_owned_test_workspace(&state, &headers).await?.id;
        let (status, created) =
            post_owned_rich_document(&state, &headers, &workspace, "withdrawn").await?;
        assert!(status.is_success(), "{created}");
        let document = created["document"]["rich_document_id"]
            .as_str()
            .ok_or("the created document has no id")?
            .to_owned();
        let document_grant = crate::api::authority::authorize_request(
            &state,
            &headers,
            "fs.write",
            ResourceKind::RichDocument,
            &document,
            ResourceAction::Update,
        )
        .await
        .map_err(|_| "the owner has no right on the document")?
        .record_user_scope
        .grant_id
        .ok_or("the right on the document has no grant")?;

        // With the document right the same request is stored.
        let allowed = first_update(&workspace, &document, "allowed");
        let body = json!({ "envelope": allowed });
        let (status, answer) =
            owned_route_json(routes(state.clone()), "POST", PUSH, &headers, Some(body)).await?;
        assert_eq!(status, StatusCode::OK, "{answer}");

        // The push passes the check of the route and waits for the lock of its draft.
        let refused = first_update(&workspace, &document, "refused");
        let lock = push_lock_for_document(&refused).await;
        let held = lock.lock().await;
        let body = json!({ "envelope": refused });
        let push = owned_route_json(routes(state.clone()), "POST", PUSH, &headers, Some(body));
        let withdraw = async {
            // Owners of the lock: the table of locks, this test and the waiting push.
            let waiting = async {
                while Arc::strong_count(&lock) < 3 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(30), waiting)
                .await
                .expect("the push reaches the lock of its draft");
            let withdrawn = state.surreal.revoke_grant(&document_grant).await;
            drop(held);
            withdrawn
        };
        let (answer, withdrawn) = tokio::join!(push, withdraw);
        withdrawn?;
        let (status, answer) = answer?;
        assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
        assert_eq!(answer, crate::api::authority::constant_denial().1 .0);

        let events = state
            .storage
            .list_kernel_events_for_aggregate("knowledge_crdt_document", &refused.crdt_document_id)
            .await?;
        assert!(
            events.is_empty(),
            "the denied push left an event: {events:?}"
        );
        let updates = state
            .storage
            .list_kernel_crdt_updates(&workspace, &document, &refused.crdt_document_id)
            .await?;
        assert!(
            updates.is_empty(),
            "the denied push left an update: {updates:?}"
        );

        // It was the update that the store denied: without the document right the same account
        // still stores such an event, but not an update that names it.
        let account = KnowledgeAccount::workspace(
            &state,
            &headers,
            &workspace,
            ResourceAction::Update,
            "fs.write",
        )
        .await
        .map_err(|_| "the owner keeps the right on the workspace")?;
        let alone = first_update(&workspace, &document, "alone");
        let validated = validate_yjs_update_envelope(&alone).expect("valid envelope");
        let event = NewKernelEvent::builder(
            "KTR-CRDT-WITHDRAWN",
            "sr-withdrawn",
            KernelEventType::KnowledgeCrdtUpdateRecorded,
            validated.actor.to_kernel_actor(),
        )
        .aggregate("knowledge_crdt_document", alone.crdt_document_id.clone())
        .idempotency_key(format!("crdt-withdrawn:{}", alone.crdt_document_id))
        .source_component("knowledge_crdt_yjs_bridge")
        .payload(json!({ "workspace_id": workspace, "update_id": alone.update_id }))
        .build()?;
        let event = account
            .run(&state, state.storage.append_kernel_event(event))
            .await?;
        let record = envelope_to_update_record(&alone, &validated, 1, &event.event_id);
        let write = state
            .storage
            .append_kernel_crdt_update(record, validated.update_bytes.clone());
        let denied = account
            .run(&state, write)
            .await
            .expect_err("the document right is withdrawn")
            .to_string();
        assert!(is_record_user_denial(&denied), "{denied}");

        drop(account);
        drop(state);
        store
            .close_and_remove()
            .await
            .expect("close and remove the embedded store");
        Ok(())
    }
}
