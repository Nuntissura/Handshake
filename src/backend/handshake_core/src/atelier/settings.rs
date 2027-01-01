//! General settings / preferences domain (MT-200).
//!
//! Translates the legacy source "Global Settings" surface
//! (`src/ui/views/SettingsView.tsx`, `app/main.js` JSON config blob with
//! `libraryRoot` and runtime settings, saved via `saveConfig`) into a typed,
//! scoped preference store in Handshake's embedded SurrealDB. The legacy source
//! stored an untyped JSON file on
//! the local filesystem; Handshake forbids that (no SQLite, no localhost
//! authority). Here every preference is a typed record with an explicit value
//! type, an explicit scope (global vs per-character, mirroring the legacy source split
//! "application-wide paths and runtime settings ... character-specific options
//! stay on the character"), scoped namespace validation, portable path
//! identifiers, and server-side type validation. This store is not secret
//! authority; secret-bearing keys and redaction-only values are rejected before
//! storage.
//!
//! This is the *general* preferences domain and is intentionally distinct from
//! LLM/provider configuration, which is governed separately.
//!
//! Source: legacy source `src/ui/views/SettingsView.tsx`, `app/main.js`
//! (saveConfig/getConfigInfo). Microtasks: MT-200 (settings/preferences),
//! MT-005 (event coverage).

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use surrealdb::types::{Datetime, RecordId, SurrealValue, Uuid as SurrealUuid};
use uuid::Uuid;

use super::{atelier_event_sql, AtelierError, AtelierResult, AtelierStore};

/// Event families emitted by the settings/preferences domain (MT-200, MT-005).
///
/// Defined here so the parent can fold these into `event_family::ALL` and the
/// MT-005 coverage check picks up settings mutations.
pub mod settings_event_family {
    pub const PREFERENCE_SET: &str = "atelier.preference.set";
    pub const PREFERENCE_RESET_TO_DEFAULT: &str = "atelier.preference.reset_to_default";
}

const RETENTION_DEFAULT_POLICY_KEY: &str = "retention.default-policy";

// WP-CKC MT-042: operator-facing Atelier/CKC/PoseKit/Ingest default preference keys.
// These surface the runtime defaults the `atelier_panel` "Settings / Defaults" region
// edits, persisted as typed preferences (embedded SurrealDB + EventLedger) exactly like
// the general settings above. Enumerated keys are constrained to a known token
// vocabulary so a corrupt value can never masquerade as a valid default.
const CKC_BOOK_MODE_KEY: &str = "ckc.book-mode";
const POSEKIT_FRAMING_PRESET_KEY: &str = "posekit.framing-preset";
const INGEST_DEFAULT_POLICY_KEY: &str = "ingest.default-policy";
const ATELIER_LANDING_TAB_KEY: &str = "atelier-ui.landing-tab";

const CKC_BOOK_MODE_TOKENS: &[&str] = &["sheet", "notes"];
const POSEKIT_FRAMING_PRESET_TOKENS: &[&str] =
    &["standard", "full_body_with_feet", "portrait", "custom"];
const INGEST_DEFAULT_POLICY_TOKENS: &[&str] = &["pass", "reject", "unsure"];
const ATELIER_LANDING_TAB_TOKENS: &[&str] = &["castkit-codex", "posekit", "ingest"];

/// Declared type of a preference value. Drives server-side validation so a
/// `Bool` preference cannot silently hold `"maybe"`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PreferenceType {
    String,
    Bool,
    Integer,
    Float,
    Json,
    Path,
}

impl PreferenceType {
    /// Stable string token persisted in the `value_type` column.
    pub fn as_str(self) -> &'static str {
        match self {
            PreferenceType::String => "string",
            PreferenceType::Bool => "bool",
            PreferenceType::Integer => "integer",
            PreferenceType::Float => "float",
            PreferenceType::Json => "json",
            PreferenceType::Path => "path",
        }
    }

    fn from_str(raw: &str) -> AtelierResult<PreferenceType> {
        match raw {
            "string" => Ok(PreferenceType::String),
            "bool" => Ok(PreferenceType::Bool),
            "integer" => Ok(PreferenceType::Integer),
            "float" => Ok(PreferenceType::Float),
            "json" => Ok(PreferenceType::Json),
            "path" => Ok(PreferenceType::Path),
            other => Err(AtelierError::Validation(format!(
                "unknown preference value_type: {other}"
            ))),
        }
    }

    /// Validate a raw string value against the declared type. Values are stored
    /// as text (JSON values as serialized JSON) and validated on the way in.
    fn validate(self, value: &str) -> AtelierResult<()> {
        match self {
            PreferenceType::String => Ok(()),
            PreferenceType::Path => validate_portable_path_identifier(value),
            PreferenceType::Bool => match value {
                "true" | "false" => Ok(()),
                other => Err(AtelierError::Validation(format!(
                    "bool preference must be 'true' or 'false', got {other:?}"
                ))),
            },
            PreferenceType::Integer => value.parse::<i64>().map(|_| ()).map_err(|_| {
                AtelierError::Validation(format!("integer preference invalid: {value:?}"))
            }),
            PreferenceType::Float => value.parse::<f64>().map(|_| ()).map_err(|_| {
                AtelierError::Validation(format!("float preference invalid: {value:?}"))
            }),
            PreferenceType::Json => serde_json::from_str::<serde_json::Value>(value)
                .map(|_| ())
                .map_err(|e| AtelierError::Validation(format!("json preference invalid: {e}"))),
        }
    }
}

/// Scope a preference applies to. `Global` mirrors legacy source application-wide
/// settings; `Character` mirrors "character-specific options stay on the
/// character" and links to `atelier_character(internal_id)`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PreferenceScope {
    Global,
    Character(Uuid),
}

impl PreferenceScope {
    fn kind(&self) -> &'static str {
        match self {
            PreferenceScope::Global => "global",
            PreferenceScope::Character(_) => "character",
        }
    }

    fn character_id(&self) -> Option<Uuid> {
        match self {
            PreferenceScope::Global => None,
            PreferenceScope::Character(id) => Some(*id),
        }
    }

    fn from_parts(kind: &str, character_id: Option<Uuid>) -> AtelierResult<PreferenceScope> {
        match kind {
            "global" => Ok(PreferenceScope::Global),
            "character" => {
                let id = character_id.ok_or_else(|| {
                    AtelierError::Validation(
                        "character-scoped preference missing character_internal_id".into(),
                    )
                })?;
                Ok(PreferenceScope::Character(id))
            }
            other => Err(AtelierError::Validation(format!(
                "unknown preference scope kind: {other}"
            ))),
        }
    }
}

/// Where the effective value came from. `Default` means a registry default is
/// active; it may be projected without creating an authority row.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PreferenceValueSource {
    Operator,
    Default,
}

impl PreferenceValueSource {
    pub fn as_str(self) -> &'static str {
        match self {
            PreferenceValueSource::Operator => "operator",
            PreferenceValueSource::Default => "default",
        }
    }

    fn from_str(raw: &str) -> AtelierResult<PreferenceValueSource> {
        match raw {
            "operator" => Ok(PreferenceValueSource::Operator),
            "default" => Ok(PreferenceValueSource::Default),
            other => Err(AtelierError::Validation(format!(
                "unknown preference source: {other}"
            ))),
        }
    }
}

/// A typed preference record as stored.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Preference {
    pub preference_id: Uuid,
    pub scope: PreferenceScope,
    pub key: String,
    pub namespace: String,
    pub name: String,
    pub value_type: PreferenceType,
    /// Raw stored value (text; JSON values are serialized JSON text).
    pub value: String,
    pub default_value: Option<String>,
    pub source: PreferenceValueSource,
    /// Whether the value is a secret. Redacted projections never expose it.
    pub redacted: bool,
    pub updated_by: Option<String>,
    pub revision: i64,
    pub redaction_class: String,
    pub created_at_utc: DateTime<Utc>,
    pub updated_at_utc: DateTime<Utc>,
}

const REDACTED_PLACEHOLDER: &str = "[REDACTED]";

impl Preference {
    /// A projection safe to show on operator surfaces and logs: secret values
    /// are replaced with a placeholder, non-secret values pass through.
    pub fn redacted_value(&self) -> &str {
        if self.redacted {
            REDACTED_PLACEHOLDER
        } else {
            &self.value
        }
    }

    /// A clone of this preference with any secret value replaced by the
    /// redaction placeholder. Use this for serialization to untrusted sinks.
    pub fn redacted_projection(&self) -> Preference {
        let mut projected = self.clone();
        if projected.redacted {
            projected.value = REDACTED_PLACEHOLDER.to_string();
        }
        projected
    }
}

/// Input for setting (create-or-update) a preference.
#[derive(Clone, Debug)]
pub struct SetPreference {
    pub scope: PreferenceScope,
    pub key: String,
    pub value_type: PreferenceType,
    pub value: String,
    pub redacted: bool,
}

/// Effective operator-safe projection for a setting. Defined defaults produce
/// this shape even when no `atelier_preference` row exists.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct EffectivePreference {
    pub preference_id: Option<Uuid>,
    pub scope: PreferenceScope,
    pub key: String,
    pub namespace: String,
    pub name: String,
    pub value_type: PreferenceType,
    pub value: String,
    pub default_value: Option<String>,
    pub source: PreferenceValueSource,
    pub redacted: bool,
    pub revision: i64,
    pub redaction_class: String,
    pub updated_at_utc: Option<DateTime<Utc>>,
}

/// Recoverable receipt for setting mutations. It carries before/after revision
/// and value/source state so a later model can reason about reset/replay without
/// parsing event text.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PreferenceChangeReceipt {
    pub receipt_id: Uuid,
    pub event_family: String,
    pub preference: Preference,
    pub revision_before: Option<i64>,
    pub revision_after: i64,
    pub value_before: Option<String>,
    pub value_after: String,
    pub source_before: Option<PreferenceValueSource>,
    pub source_after: PreferenceValueSource,
}

/// Governed vocabulary for atelier retention behavior. Settings may bind one
/// of these policies, but they never perform deletion by themselves.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum RetentionDefaultPolicy {
    Retain,
    ReviewBeforePrune,
    PruneAfter30Days,
}

impl RetentionDefaultPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            RetentionDefaultPolicy::Retain => "retain",
            RetentionDefaultPolicy::ReviewBeforePrune => "review-before-prune",
            RetentionDefaultPolicy::PruneAfter30Days => "prune-after-30d",
        }
    }

    fn from_str(raw: &str) -> AtelierResult<Self> {
        match raw {
            "retain" => Ok(RetentionDefaultPolicy::Retain),
            "review-before-prune" => Ok(RetentionDefaultPolicy::ReviewBeforePrune),
            "prune-after-30d" => Ok(RetentionDefaultPolicy::PruneAfter30Days),
            other => Err(AtelierError::Validation(format!(
                "retention.default-policy value {other:?} is not allowed; use retain, review-before-prune, or prune-after-30d"
            ))),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct PreferenceDefinition {
    key: &'static str,
    namespace: &'static str,
    name: &'static str,
    value_type: PreferenceType,
    default_value: &'static str,
}

const PREFERENCE_DEFINITIONS: &[PreferenceDefinition] = &[
    PreferenceDefinition {
        key: "data-roots.library-root",
        namespace: "data-roots",
        name: "library-root",
        value_type: PreferenceType::Path,
        default_value: "data-root:library",
    },
    PreferenceDefinition {
        key: "view-defaults.asset-grid-density",
        namespace: "view-defaults",
        name: "asset-grid-density",
        value_type: PreferenceType::String,
        default_value: "comfortable",
    },
    PreferenceDefinition {
        key: RETENTION_DEFAULT_POLICY_KEY,
        namespace: "retention",
        name: "default-policy",
        value_type: PreferenceType::String,
        default_value: "retain",
    },
    PreferenceDefinition {
        key: "feature-toggles.atelier-diagnostics",
        namespace: "feature-toggles",
        name: "atelier-diagnostics",
        value_type: PreferenceType::Bool,
        default_value: "true",
    },
    // ---- WP-CKC MT-042: Atelier/CKC/PoseKit/Ingest operator defaults ----
    // Atelier default landing tab (mirrors `AtelierPanelState.active_tab`).
    PreferenceDefinition {
        key: ATELIER_LANDING_TAB_KEY,
        namespace: "atelier-ui",
        name: "landing-tab",
        value_type: PreferenceType::String,
        default_value: "castkit-codex",
    },
    // CKC default book-layout mode (mirrors `AtelierPanelState.ckc_book_mode` / `CkcBookMode`).
    PreferenceDefinition {
        key: CKC_BOOK_MODE_KEY,
        namespace: "ckc",
        name: "book-mode",
        value_type: PreferenceType::String,
        default_value: "sheet",
    },
    // PoseKit default framing preset + lens + padding (mirrors the `pose_framing_*` fields).
    PreferenceDefinition {
        key: POSEKIT_FRAMING_PRESET_KEY,
        namespace: "posekit",
        name: "framing-preset",
        value_type: PreferenceType::String,
        default_value: "standard",
    },
    PreferenceDefinition {
        key: "posekit.framing-lens-mm",
        namespace: "posekit",
        name: "framing-lens-mm",
        value_type: PreferenceType::Integer,
        default_value: "50",
    },
    PreferenceDefinition {
        key: "posekit.framing-padding-top-px",
        namespace: "posekit",
        name: "framing-padding-top-px",
        value_type: PreferenceType::Integer,
        default_value: "0",
    },
    PreferenceDefinition {
        key: "posekit.framing-padding-right-px",
        namespace: "posekit",
        name: "framing-padding-right-px",
        value_type: PreferenceType::Integer,
        default_value: "0",
    },
    PreferenceDefinition {
        key: "posekit.framing-padding-bottom-px",
        namespace: "posekit",
        name: "framing-padding-bottom-px",
        value_type: PreferenceType::Integer,
        default_value: "0",
    },
    PreferenceDefinition {
        key: "posekit.framing-padding-left-px",
        namespace: "posekit",
        name: "framing-padding-left-px",
        value_type: PreferenceType::Integer,
        default_value: "0",
    },
    // PoseKit default marker-layer toggles (mirrors `pose_face` / `pose_body` / `pose_hands`).
    PreferenceDefinition {
        key: "posekit.marker-face",
        namespace: "posekit",
        name: "marker-face",
        value_type: PreferenceType::Bool,
        default_value: "true",
    },
    PreferenceDefinition {
        key: "posekit.marker-body",
        namespace: "posekit",
        name: "marker-body",
        value_type: PreferenceType::Bool,
        default_value: "true",
    },
    PreferenceDefinition {
        key: "posekit.marker-hands",
        namespace: "posekit",
        name: "marker-hands",
        value_type: PreferenceType::Bool,
        default_value: "false",
    },
    // Ingest default batch tags + pass/reject/unsure policy (mirrors the `ingest_*` fields).
    PreferenceDefinition {
        key: "ingest.batch-tags",
        namespace: "ingest",
        name: "batch-tags",
        value_type: PreferenceType::String,
        default_value: "event, outfit, source",
    },
    PreferenceDefinition {
        key: INGEST_DEFAULT_POLICY_KEY,
        namespace: "ingest",
        name: "default-policy",
        value_type: PreferenceType::String,
        default_value: "unsure",
    },
];

const ALLOWED_PREFERENCE_NAMESPACES: &[&str] = &[
    "data-roots",
    "view-defaults",
    "retention",
    "feature-toggles",
    // WP-CKC MT-042 dedicated namespaces for operator-facing Atelier defaults.
    "atelier-ui",
    "ckc",
    "posekit",
    "ingest",
];
const SECRET_KEY_MARKERS: &[&str] = &[
    "secret",
    "token",
    "password",
    "credential",
    "api-key",
    "api_key",
    "apikey",
];

fn preference_definition(key: &str) -> Option<&'static PreferenceDefinition> {
    PREFERENCE_DEFINITIONS
        .iter()
        .find(|definition| definition.key == key)
}

fn validate_preference_input(input: &SetPreference) -> AtelierResult<()> {
    validate_preference_key(&input.key)?;
    if input.redacted {
        return Err(AtelierError::Validation(
            "settings preferences must not store redacted or secret-bearing values".into(),
        ));
    }

    let key_lc = input.key.to_ascii_lowercase();
    if SECRET_KEY_MARKERS
        .iter()
        .any(|marker| key_lc.contains(marker))
    {
        return Err(AtelierError::Validation(format!(
            "settings preference key {:?} looks secret-bearing; use the configured secret authority",
            input.key
        )));
    }

    Ok(())
}

fn validate_defined_preference_value(key: &str, value: &str) -> AtelierResult<()> {
    if key == RETENTION_DEFAULT_POLICY_KEY {
        RetentionDefaultPolicy::from_str(value)?;
    }
    // WP-CKC MT-042: enumerated Atelier defaults are constrained to a known token set so a
    // corrupt value can never masquerade as a valid default.
    validate_enumerated_preference_value(key, value, CKC_BOOK_MODE_KEY, CKC_BOOK_MODE_TOKENS)?;
    validate_enumerated_preference_value(
        key,
        value,
        POSEKIT_FRAMING_PRESET_KEY,
        POSEKIT_FRAMING_PRESET_TOKENS,
    )?;
    validate_enumerated_preference_value(
        key,
        value,
        INGEST_DEFAULT_POLICY_KEY,
        INGEST_DEFAULT_POLICY_TOKENS,
    )?;
    validate_enumerated_preference_value(
        key,
        value,
        ATELIER_LANDING_TAB_KEY,
        ATELIER_LANDING_TAB_TOKENS,
    )?;
    Ok(())
}

/// Reject a value for `expected_key` that is not one of the allowed tokens. A no-op for any
/// other key so this composes cleanly per enumerated definition.
fn validate_enumerated_preference_value(
    key: &str,
    value: &str,
    expected_key: &str,
    allowed: &[&str],
) -> AtelierResult<()> {
    if key == expected_key && !allowed.contains(&value) {
        return Err(AtelierError::Validation(format!(
            "preference {expected_key:?} value {value:?} is not allowed; use one of {allowed:?}"
        )));
    }
    Ok(())
}

fn split_preference_key(key: &str) -> AtelierResult<(&str, &str)> {
    if key.trim().is_empty() {
        return Err(AtelierError::Validation(
            "preference key must not be empty".into(),
        ));
    }
    if key.trim() != key {
        return Err(AtelierError::Validation(
            "preference key must not contain leading or trailing whitespace".into(),
        ));
    }

    let (namespace, name) = key.split_once('.').ok_or_else(|| {
        AtelierError::Validation(
            "preference key must use a dotted namespace such as data-roots.library-root".into(),
        )
    })?;
    if name.is_empty() {
        return Err(AtelierError::Validation(
            "preference key must include a name after the namespace".into(),
        ));
    }
    if !ALLOWED_PREFERENCE_NAMESPACES.contains(&namespace) {
        return Err(AtelierError::Validation(format!(
            "preference namespace {namespace:?} is not allowed"
        )));
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(AtelierError::Validation(format!(
            "preference name {name:?} contains unsupported characters"
        )));
    }
    Ok((namespace, name))
}

fn validate_preference_key(key: &str) -> AtelierResult<()> {
    split_preference_key(key)?;
    Ok(())
}

fn validate_portable_path_identifier(value: &str) -> AtelierResult<()> {
    if value.trim().is_empty() {
        return Err(AtelierError::Validation(
            "path preference must not be empty".into(),
        ));
    }
    if value.trim() != value {
        return Err(AtelierError::Validation(
            "path preference must not contain leading or trailing whitespace".into(),
        ));
    }

    let lower = value.to_ascii_lowercase();
    let looks_machine_local = value.contains('\\')
        || value.starts_with('/')
        || value.starts_with('~')
        || value.starts_with("//")
        || lower.starts_with("file:")
        || lower.starts_with("http://localhost")
        || lower.starts_with("https://localhost")
        || lower.starts_with("http://127.0.0.1")
        || lower.starts_with("https://127.0.0.1")
        || matches!(value.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic());

    if looks_machine_local {
        return Err(AtelierError::Validation(format!(
            "path preference {value:?} must be a portable logical identifier"
        )));
    }

    let (scheme, identifier) = value.split_once(':').ok_or_else(|| {
        AtelierError::Validation(
            "path preference must be a portable logical identifier such as data-root:library"
                .into(),
        )
    })?;
    if scheme.is_empty() || identifier.is_empty() {
        return Err(AtelierError::Validation(
            "path preference logical identifier must include a non-empty scheme and value".into(),
        ));
    }
    if !scheme
        .chars()
        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
    {
        return Err(AtelierError::Validation(format!(
            "path preference scheme {scheme:?} contains unsupported characters"
        )));
    }
    if !identifier
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':'))
    {
        return Err(AtelierError::Validation(format!(
            "path preference identifier {identifier:?} contains unsupported characters"
        )));
    }
    if identifier.contains("..") {
        return Err(AtelierError::Validation(
            "path preference identifier must not contain parent traversal".into(),
        ));
    }
    Ok(())
}

#[derive(SurrealValue)]
struct PreferenceRow {
    preference_id: SurrealUuid,
    scope_kind: String,
    character_internal_id: Option<SurrealUuid>,
    key: String,
    value_type: String,
    value: String,
    redacted: bool,
    namespace: String,
    name: String,
    default_value: Option<String>,
    source: String,
    updated_by: Option<String>,
    revision: i64,
    redaction_class: String,
    created_at_utc: Datetime,
    updated_at_utc: Datetime,
}

fn preference_from_row(row: PreferenceRow) -> AtelierResult<Preference> {
    Ok(Preference {
        preference_id: row.preference_id.into(),
        scope: PreferenceScope::from_parts(
            &row.scope_kind,
            row.character_internal_id.map(Into::into),
        )?,
        key: row.key,
        namespace: row.namespace,
        name: row.name,
        value_type: PreferenceType::from_str(&row.value_type)?,
        value: row.value,
        default_value: row.default_value,
        source: PreferenceValueSource::from_str(&row.source)?,
        redacted: row.redacted,
        updated_by: row.updated_by,
        revision: row.revision,
        redaction_class: row.redaction_class,
        created_at_utc: row.created_at_utc.into(),
        updated_at_utc: row.updated_at_utc.into(),
    })
}

const GET_PREFERENCE_STATEMENT: &str = "SELECT preference_id, scope_kind, IF character_internal_id = NONE { NONE } ELSE { record::id(character_internal_id) } AS character_internal_id, key, value_type, value, redacted, namespace, name, default_value, source, updated_by, revision, redaction_class, created_at_utc, updated_at_utc FROM atelier_preference WHERE scope_kind = $scope_kind AND character_internal_id = $character_internal_id AND key = $key LIMIT 1;";
const LIST_PREFERENCES_STATEMENT: &str = "SELECT preference_id, scope_kind, IF character_internal_id = NONE { NONE } ELSE { record::id(character_internal_id) } AS character_internal_id, key, value_type, value, redacted, namespace, name, default_value, source, updated_by, revision, redaction_class, created_at_utc, updated_at_utc FROM atelier_preference WHERE scope_kind = $scope_kind AND character_internal_id = $character_internal_id ORDER BY key ASC;";

#[derive(Clone, SurrealValue)]
struct PreferenceScopeKeyBindings {
    scope_kind: String,
    character_internal_id: Option<RecordId>,
    key: String,
}

#[derive(Clone, SurrealValue)]
struct PreferenceScopeBindings {
    scope_kind: String,
    character_internal_id: Option<RecordId>,
}

#[derive(Clone, SurrealValue)]
struct PreferenceWriteBindings {
    record_id: RecordId,
    preference_id: SurrealUuid,
    scope_kind: String,
    character_internal_id: Option<RecordId>,
    key: String,
    namespace: String,
    name: String,
    value_type: String,
    value: String,
    redacted: bool,
    default_value: Option<String>,
    source: String,
    revision: i64,
    updated_by: Option<String>,
}

fn character_record(scope: PreferenceScope) -> Option<RecordId> {
    scope
        .character_id()
        .map(|id| RecordId::new("atelier_character", SurrealUuid::from(id)))
}

const WRITE_PREFERENCE_STATEMENT: &str = concat!(
    "RETURN { LET $existing = (SELECT VALUE id FROM atelier_preference WHERE scope_kind = $domain.scope_kind AND character_internal_id = $domain.character_internal_id AND key = $domain.key LIMIT 1)[0]; \
     LET $target = IF $existing = NONE { $domain.record_id } ELSE { $existing }; \
     IF $existing = NONE { CREATE $target CONTENT { preference_id: $domain.preference_id, scope_kind: $domain.scope_kind, character_internal_id: $domain.character_internal_id, key: $domain.key, namespace: $domain.namespace, name: $domain.name, value_type: $domain.value_type, value: $domain.value, redacted: $domain.redacted, default_value: $domain.default_value, source: $domain.source, updated_by: $domain.updated_by, revision: $domain.revision, redaction_class: 'public' } RETURN NONE; } ELSE { UPDATE $target SET namespace = $domain.namespace, name = $domain.name, value_type = $domain.value_type, value = $domain.value, redacted = $domain.redacted, default_value = $domain.default_value, source = $domain.source, updated_by = $domain.updated_by, revision = $domain.revision, redaction_class = 'public', updated_at_utc = time::now() RETURN NONE; }; ",
    atelier_event_sql!(),
    " RETURN (SELECT preference_id, scope_kind, IF character_internal_id = NONE { NONE } ELSE { record::id(character_internal_id) } AS character_internal_id, key, value_type, value, redacted, namespace, name, default_value, source, updated_by, revision, redaction_class, created_at_utc, updated_at_utc FROM $target)[0]; };"
);

fn effective_from_preference(preference: Preference, redact: bool) -> EffectivePreference {
    let value = if redact {
        preference.redacted_value().to_string()
    } else {
        preference.value.clone()
    };
    EffectivePreference {
        preference_id: Some(preference.preference_id),
        scope: preference.scope,
        key: preference.key,
        namespace: preference.namespace,
        name: preference.name,
        value_type: preference.value_type,
        value,
        default_value: preference.default_value,
        source: preference.source,
        redacted: preference.redacted,
        revision: preference.revision,
        redaction_class: preference.redaction_class,
        updated_at_utc: Some(preference.updated_at_utc),
    }
}

fn effective_from_definition(
    scope: PreferenceScope,
    definition: &PreferenceDefinition,
) -> EffectivePreference {
    EffectivePreference {
        preference_id: None,
        scope,
        key: definition.key.to_string(),
        namespace: definition.namespace.to_string(),
        name: definition.name.to_string(),
        value_type: definition.value_type,
        value: definition.default_value.to_string(),
        default_value: Some(definition.default_value.to_string()),
        source: PreferenceValueSource::Default,
        redacted: false,
        revision: 0,
        redaction_class: "public".to_string(),
        updated_at_utc: None,
    }
}

impl AtelierStore {
    /// WP-CKC MT-042 (F4): set a preference and record WHO changed the default.
    /// `updated_by` is persisted on the row (`updated_by` field) and echoed into
    /// the `atelier.preference.set` EventLedger payload so the default change is
    /// attributable. `None` keeps the legacy NONE attribution.
    pub async fn set_preference_with_receipt_as(
        &self,
        input: &SetPreference,
        updated_by: Option<&str>,
    ) -> AtelierResult<PreferenceChangeReceipt> {
        validate_preference_input(input)?;
        input.value_type.validate(&input.value)?;
        let (namespace, name) = split_preference_key(&input.key)?;
        let definition = preference_definition(&input.key);
        if let Some(definition) = definition {
            if definition.value_type != input.value_type {
                return Err(AtelierError::Validation(format!(
                    "preference {:?} must use value_type {:?}",
                    input.key, definition.value_type
                )));
            }
        }
        validate_defined_preference_value(&input.key, &input.value)?;
        let default_value = definition.map(|definition| definition.default_value.to_string());
        let before = self.get_preference(input.scope, &input.key).await?;
        let preference_id = before
            .as_ref()
            .map(|preference| preference.preference_id)
            .unwrap_or_else(Uuid::now_v7);
        let revision = before
            .as_ref()
            .map_or(1, |preference| preference.revision + 1);
        let receipt_id = Uuid::now_v7();
        let row: Option<PreferenceRow> = self
            .write_with_event(
                WRITE_PREFERENCE_STATEMENT,
                PreferenceWriteBindings {
                    record_id: RecordId::new(
                        "atelier_preference",
                        SurrealUuid::from(preference_id),
                    ),
                    preference_id: preference_id.into(),
                    scope_kind: input.scope.kind().to_owned(),
                    character_internal_id: character_record(input.scope),
                    key: input.key.clone(),
                    namespace: namespace.to_owned(),
                    name: name.to_owned(),
                    value_type: input.value_type.as_str().to_owned(),
                    value: input.value.clone(),
                    redacted: input.redacted,
                    default_value: default_value.clone(),
                    source: PreferenceValueSource::Operator.as_str().to_owned(),
                    revision,
                    updated_by: updated_by.map(ToOwned::to_owned),
                },
                settings_event_family::PREFERENCE_SET,
                "atelier_preference",
                &preference_id.to_string(),
                serde_json::json!({
                    "preference_id": preference_id,
                    "receipt_id": receipt_id,
                    "scope_kind": input.scope.kind(),
                    "character_scoped": input.scope.character_id().is_some(),
                    "key": input.key,
                    "namespace": namespace,
                    "name": name,
                    "value_type": input.value_type.as_str(),
                    "redacted": input.redacted,
                    "source": PreferenceValueSource::Operator.as_str(),
                    // WP-CKC MT-042 (F4): who changed the default (attribution).
                    "updated_by": updated_by,
                    "revision_before": before.as_ref().map(|p| p.revision),
                    "revision_after": revision,
                    "value_before": before.as_ref().map(|p| p.value.clone()),
                    "value_after": input.value,
                    "source_before": before.as_ref().map(|p| p.source.as_str()),
                    "source_after": PreferenceValueSource::Operator.as_str(),
                    "default_value": default_value,
                    "value": if input.redacted { REDACTED_PLACEHOLDER } else { input.value.as_str() },
                }),
            )
            .await?;
        let preference = preference_from_row(row.ok_or_else(|| {
            AtelierError::Internal("writing preference returned no row".to_owned())
        })?)?;
        let receipt = PreferenceChangeReceipt {
            receipt_id,
            event_family: settings_event_family::PREFERENCE_SET.to_string(),
            revision_before: before.as_ref().map(|preference| preference.revision),
            revision_after: preference.revision,
            value_before: before.as_ref().map(|preference| preference.value.clone()),
            value_after: preference.value.clone(),
            source_before: before.as_ref().map(|preference| preference.source),
            source_after: preference.source,
            preference: preference.clone(),
        };
        Ok(receipt)
    }

    /// Fetch a single preference by scope + key.
    pub async fn get_preference(
        &self,
        scope: PreferenceScope,
        key: &str,
    ) -> AtelierResult<Option<Preference>> {
        let bindings = PreferenceScopeKeyBindings {
            scope_kind: scope.kind().to_owned(),
            character_internal_id: character_record(scope),
            key: key.to_owned(),
        };
        let row: Option<PreferenceRow> = self
            .with_data(move |ctx| {
                Box::pin(async move { ctx.query_first(GET_PREFERENCE_STATEMENT, bindings).await })
            })
            .await?;
        row.map(preference_from_row).transpose()
    }

    /// Fetch an effective preference. If a defined preference is unset, returns
    /// its registry default without creating an authority row.
    pub async fn get_effective_preference(
        &self,
        scope: PreferenceScope,
        key: &str,
    ) -> AtelierResult<EffectivePreference> {
        validate_preference_key(key)?;
        if let Some(preference) = self.get_preference(scope, key).await? {
            return Ok(effective_from_preference(preference, false));
        }
        let definition = preference_definition(key).ok_or_else(|| {
            AtelierError::Validation(format!(
                "preference {key:?} is unset and has no registered default"
            ))
        })?;
        definition.value_type.validate(definition.default_value)?;
        Ok(effective_from_definition(scope, definition))
    }

    /// List all preferences in a scope, ordered by key. Pass `redact = true`
    /// for an operator-safe projection where secret values are masked.
    pub async fn list_preferences(
        &self,
        scope: PreferenceScope,
        redact: bool,
    ) -> AtelierResult<Vec<Preference>> {
        let bindings = PreferenceScopeBindings {
            scope_kind: scope.kind().to_owned(),
            character_internal_id: character_record(scope),
        };
        let rows: Vec<PreferenceRow> = self
            .with_data(move |ctx| {
                Box::pin(
                    async move { ctx.query_values(LIST_PREFERENCES_STATEMENT, bindings).await },
                )
            })
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let pref = preference_from_row(row)?;
            out.push(if redact {
                pref.redacted_projection()
            } else {
                pref
            });
        }
        Ok(out)
    }

    /// List the operator/model projection for a scope, including registry
    /// defaults for unset preferences. Pass `redact = true` for operator-safe
    /// values.
    pub async fn list_preference_projection(
        &self,
        scope: PreferenceScope,
        redact: bool,
    ) -> AtelierResult<Vec<EffectivePreference>> {
        let preferences = self.list_preferences(scope, false).await?;
        let mut seen_keys = HashSet::with_capacity(preferences.len());
        let mut out = Vec::with_capacity(preferences.len() + PREFERENCE_DEFINITIONS.len());

        for preference in preferences {
            seen_keys.insert(preference.key.clone());
            out.push(effective_from_preference(preference, redact));
        }

        for definition in PREFERENCE_DEFINITIONS {
            if !seen_keys.contains(definition.key) {
                definition.value_type.validate(definition.default_value)?;
                out.push(effective_from_definition(scope, definition));
            }
        }

        out.sort_by(|left, right| left.key.cmp(&right.key));
        Ok(out)
    }

    /// WP-CKC MT-042 (F4): reset a preference to its default and record WHO
    /// performed the reset in the `atelier.preference.reset_to_default` event
    /// payload (`reset_by`). The row's `updated_by` returns to NONE because the
    /// value is back to the registry default (no operator override remains).
    pub async fn reset_preference_to_default_as(
        &self,
        scope: PreferenceScope,
        key: &str,
        reset_by: Option<&str>,
    ) -> AtelierResult<PreferenceChangeReceipt> {
        validate_preference_key(key)?;
        let definition = preference_definition(key).ok_or_else(|| {
            AtelierError::Validation(format!(
                "preference {key:?} cannot be reset because it has no registered default"
            ))
        })?;
        definition.value_type.validate(definition.default_value)?;
        let before = self.get_preference(scope, key).await?;
        let preference_id = before
            .as_ref()
            .map(|preference| preference.preference_id)
            .unwrap_or_else(Uuid::now_v7);
        let revision = before
            .as_ref()
            .map_or(1, |preference| preference.revision + 1);
        let receipt_id = Uuid::now_v7();
        let row: Option<PreferenceRow> = self
            .write_with_event(
                WRITE_PREFERENCE_STATEMENT,
                PreferenceWriteBindings {
                    record_id: RecordId::new(
                        "atelier_preference",
                        SurrealUuid::from(preference_id),
                    ),
                    preference_id: preference_id.into(),
                    scope_kind: scope.kind().to_owned(),
                    character_internal_id: character_record(scope),
                    key: definition.key.to_owned(),
                    namespace: definition.namespace.to_owned(),
                    name: definition.name.to_owned(),
                    value_type: definition.value_type.as_str().to_owned(),
                    value: definition.default_value.to_owned(),
                    redacted: false,
                    default_value: Some(definition.default_value.to_owned()),
                    source: PreferenceValueSource::Default.as_str().to_owned(),
                    revision,
                    updated_by: None,
                },
                settings_event_family::PREFERENCE_RESET_TO_DEFAULT,
                "atelier_preference",
                &preference_id.to_string(),
                serde_json::json!({
                    "preference_id": preference_id,
                    "receipt_id": receipt_id,
                    "scope_kind": scope.kind(),
                    "character_scoped": scope.character_id().is_some(),
                    "key": definition.key,
                    "namespace": definition.namespace,
                    "name": definition.name,
                    "value_type": definition.value_type.as_str(),
                    // WP-CKC MT-042 (F4): who performed the reset (attribution).
                    "reset_by": reset_by,
                    "revision_before": before.as_ref().map(|p| p.revision),
                    "revision_after": revision,
                    "value_before": before.as_ref().map(|p| p.value.clone()),
                    "value_after": definition.default_value,
                    "source_before": before.as_ref().map(|p| p.source.as_str()),
                    "source_after": PreferenceValueSource::Default.as_str(),
                    "default_value": definition.default_value,
                }),
            )
            .await?;
        let preference = preference_from_row(row.ok_or_else(|| {
            AtelierError::Internal("resetting preference returned no row".to_owned())
        })?)?;
        let receipt = PreferenceChangeReceipt {
            receipt_id,
            event_family: settings_event_family::PREFERENCE_RESET_TO_DEFAULT.to_string(),
            revision_before: before.as_ref().map(|preference| preference.revision),
            revision_after: preference.revision,
            value_before: before.as_ref().map(|preference| preference.value.clone()),
            value_after: preference.value.clone(),
            source_before: before.as_ref().map(|preference| preference.source),
            source_after: preference.source,
            preference: preference.clone(),
        };
        Ok(receipt)
    }
}
