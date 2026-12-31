//! The action channel: resolve a model's `author_id`-addressed request to a stable AccessKit
//! `NodeId` and build the target-specific `accesskit::ActionRequest` the egui frame loop
//! dispatches.
//!
//! ## Resolution path (author_id -> NodeId)
//!
//! A model addresses a widget by its stable kebab-case `author_id` (the MT-025 convention). The
//! mapping from `author_id` to the live AccessKit `NodeId` already exists in the MT-026 snapshot
//! ([`UiTreeSnapshot`]), which every node — including its `node_id` and `author_id` — is projected
//! into. [`resolve_target`] looks the target up in a snapshot taken from the current frame's live
//! tree, so the channel never needs a second, drift-prone id map: the SAME tree the model READ is the
//! tree it STEERS. A request for an unknown `author_id`, or for a disabled widget, is rejected with a
//! typed [`ActionError`] rather than silently dropped (red-team: never steer a control the model
//! cannot see / must not touch).
//!
//! ## Why a bounded in-process queue with burst limiting
//!
//! [`ActionChannel`] is a bounded FIFO (capacity [`DEFAULT_ACTION_CAPACITY`]) of pending
//! `accesskit::ActionRequest`s the egui frame loop drains each frame. Bounding it implements the
//! contract's back-pressure control (queue full -> typed `ActionError::QueueFull`, mapped by the tool
//! layer to JSON-RPC `-32002`), and the per-drain burst cap [`MAX_ACTIONS_PER_BURST`] implements the
//! red-team "action flood" control (a buggy/adversarial caller cannot saturate one frame). This is the
//! in-process analog of the contract's `tokio::sync::mpsc` bounded channel; a future transport MT can
//! feed this same queue from a socket/pipe without changing the steering semantics.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use semantic_snapshot::{is_sensitive_author_id, UiTreeNode, UiTreeSnapshot};

use crate::host::{ActionEffectTicket, ActionHost};

/// Default bound on the number of queued, not-yet-dispatched actions. Matches the contract's
/// `mpsc` capacity of 64: large enough for normal multi-step steering, small enough that a flood is
/// rejected promptly rather than buffering unboundedly.
pub const DEFAULT_ACTION_CAPACITY: usize = 64;

/// The maximum number of actions a single [`ActionChannel::drain_into_events`] call will emit in one
/// frame. Implements the red-team "action flood" control: even a full queue cannot push more than this
/// many actions into a single egui frame, so one frame's input is always bounded.
pub const MAX_ACTIONS_PER_BURST: usize = 16;

/// The lowest number Settings > Swarm can set; zero would stop every agent.
pub const MIN_ACTIONS_PER_BURST: usize = 1;

/// The numbers Settings > Swarm offers.
pub const SWARM_ADMISSION_BUDGET_OPTIONS: [usize; 4] = [1, 4, 8, MAX_ACTIONS_PER_BURST];

/// A stored number can only lower the compiled-in ceiling, never raise it.
pub fn clamp_admission_budget(value: usize) -> usize {
    value.clamp(MIN_ACTIONS_PER_BURST, MAX_ACTIONS_PER_BURST)
}

/// Maximum ownership interval for a queued/dispatched target mutation. A lost frame acknowledgement
/// must not leave that target permanently busy.
#[doc(hidden)]
pub const ACTION_LEASE_TIMEOUT: Duration = Duration::from_secs(5);

/// Reserved, opt-in action-specific acknowledgement carried in an AccessKit node's raw `value`.
/// Generic controls never receive this schema and therefore retain conservative `Indeterminate`
/// click receipts.
#[doc(hidden)]
pub const CLICK_COMPLETION_SCHEMA: &str = "handshake.click-completion/v1";

/// Reserved, typed value published in place of a completion token that could NOT be composed (MT-113).
///
/// It is deliberately a DIFFERENT schema from [`CLICK_COMPLETION_SCHEMA`], so it can never be mistaken
/// for an acknowledgement: [`parse_click_completion_token`] rejects it exactly as it rejects any other
/// non-token value. The MCP boundary reads it for ONE purpose — to turn a SILENT `indeterminate` into a
/// NAMED one that says which field overran which budget.
#[doc(hidden)]
pub const CLICK_COMPLETION_UNAVAILABLE_SCHEMA: &str = "handshake.click-completion-unavailable/v1";
#[doc(hidden)]
pub const MAX_CLICK_COMPLETION_TOKEN_BYTES: usize = 4096;
#[doc(hidden)]
pub const MAX_CLICK_COMPLETION_EFFECT_BYTES: usize = 128;
/// `context` is a PRODUCT-AUTHORED scope string (it may legitimately carry more than a bare author_id,
/// e.g. `"<effect>:<scope>"`), so it is budgeted wider than an author-id-shaped field.
///
/// MT-113 / AC-113-4 — the 512 vs 256 asymmetry is INTENTIONAL and is now safe by construction: it used
/// to mean the SAME derived id was legal as `context` (synchronous same-target control) but illegal as
/// `pending_target` (asynchronous observer sibling), so a control proved fine while its sibling could
/// never terminalise. Content-derived routes are now composed against the STRICTER budget
/// ([`MAX_CLICK_COMPLETION_AUTHOR_BYTES`], re-exported as
/// `find_in_files::MAX_COMPLETION_TARGET_AUTHOR_BYTES`), so any id that fits one field fits the other
/// and the two can no longer diverge in provability. The invariant
/// `MAX_CLICK_COMPLETION_AUTHOR_BYTES <= MAX_CLICK_COMPLETION_CONTEXT_BYTES` is asserted in the unit
/// tests; widening the author budget instead would have weakened bounded-token flood control for every
/// MT that emits a token.
#[doc(hidden)]
pub const MAX_CLICK_COMPLETION_CONTEXT_BYTES: usize = 512;
/// Byte budget for every AUTHOR-ID-SHAPED token field (`observer_author_id`, `pending_target`, and the
/// SetValue token's `target`). This is the canonical bound every content-derived `author_id` in the
/// product must be composed against; see `find_in_files::compose_author_id`.
pub const MAX_CLICK_COMPLETION_AUTHOR_BYTES: usize = 256;
/// Byte budget for the pre-dispatch `semantic_value` that binds an observer acknowledgement to WHAT is
/// being acted on. Also composed from user content (a saved-search identity, for example), so it is
/// bounded at the product side exactly like an author id.
pub const MAX_CLICK_COMPLETION_SEMANTIC_BYTES: usize = 2048;
#[doc(hidden)]
pub const MAX_CLICK_COMPLETION_ERROR_BYTES: usize = 1024;
#[doc(hidden)]
pub const MAX_CLICK_COMPLETION_DETAIL_BYTES: usize = 2048;

/// Reserved opt-in acknowledgement for a SetValue target. The displayed value cannot safely carry
/// completion metadata, so a sibling Status node named `<target>.set-value-completion` publishes the
/// exact target/generation/value tuple only after the production widget consumes the AccessKit request.
#[doc(hidden)]
pub const SET_VALUE_COMPLETION_SCHEMA: &str = "handshake.set-value-completion/v1";
#[doc(hidden)]
pub const SET_VALUE_COMPLETION_SUFFIX: &str = ".set-value-completion";
#[doc(hidden)]
pub const MAX_SET_VALUE_COMPLETION_TOKEN_BYTES: usize = 8192;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[doc(hidden)]
pub struct SetValueCompletionToken {
    pub schema: String,
    pub target: String,
    pub generation: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applied_byte_len: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applied_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applied_value: Option<String>,
}

impl SetValueCompletionToken {
    #[doc(hidden)]
    pub fn valid(&self) -> bool {
        self.schema == SET_VALUE_COMPLETION_SCHEMA
            && valid_click_token_field(&self.target, MAX_CLICK_COMPLETION_AUTHOR_BYTES)
            && match (
                self.applied_byte_len,
                self.applied_sha256.as_deref(),
                self.applied_value.as_deref(),
            ) {
                (None, None, None) => true,
                (Some(byte_len), Some(sha256), inline) => {
                    valid_sha256_hex(sha256)
                        && inline.is_none_or(|value| {
                            value.len() as u64 == byte_len && set_value_sha256(value) == sha256
                        })
                }
                _ => false,
            }
    }
}

#[doc(hidden)]
pub fn valid_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[doc(hidden)]
pub fn set_value_sha256(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

#[doc(hidden)]
pub fn set_value_completion_author_id(target: &str) -> String {
    format!("{target}{SET_VALUE_COMPLETION_SUFFIX}")
}

#[doc(hidden)]
pub fn serialize_set_value_completion(
    target: &str,
    generation: u64,
    applied_value: Option<&str>,
) -> Option<String> {
    let mut token = SetValueCompletionToken {
        schema: SET_VALUE_COMPLETION_SCHEMA.to_owned(),
        target: target.to_owned(),
        generation,
        applied_byte_len: applied_value.map(|value| value.len() as u64),
        applied_sha256: applied_value.map(set_value_sha256),
        applied_value: applied_value.map(str::to_owned),
    };
    if token.target.len() > MAX_CLICK_COMPLETION_AUTHOR_BYTES {
        // Same authoring contract as the click token: an over-budget SetValue target would silently
        // strip this control's acknowledgement (MT-113).
        debug_assert!(
            false,
            "set-value-completion field `target` is {} bytes, over its {MAX_CLICK_COMPLETION_AUTHOR_BYTES}-byte budget; compose content-derived author ids through the bounded composer",
            token.target.len()
        );
        return None;
    }
    if !token.valid() {
        return None;
    }
    let mut encoded = serde_json::to_string(&token).ok()?;
    if encoded.len() > MAX_SET_VALUE_COMPLETION_TOKEN_BYTES && token.applied_value.is_some() {
        // Large and escape-heavy values retain bounded, exact evidence without expanding the
        // AccessKit tree by the full editor payload. The consumer still requires exact live-target
        // equality and the successor generation, so the digest is never accepted as proof alone.
        token.applied_value = None;
        encoded = serde_json::to_string(&token).ok()?;
    }
    (encoded.len() <= MAX_SET_VALUE_COMPLETION_TOKEN_BYTES).then_some(encoded)
}

#[doc(hidden)]
pub fn parse_set_value_completion(raw: &str) -> Option<SetValueCompletionToken> {
    if raw.len() > MAX_SET_VALUE_COMPLETION_TOKEN_BYTES {
        return None;
    }
    let token: SetValueCompletionToken = serde_json::from_str(raw).ok()?;
    token.valid().then_some(token)
}

/// State transition exposed by an opt-in click-completion token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[doc(hidden)]
pub enum ClickCompletionState {
    Ready,
    Pending,
    Applied,
    /// The exact observer-backed action reached a typed terminal failure. This is deliberately
    /// distinct from `Indeterminate`: the observer causally owns the failure and binds it to the
    /// same target/context/generation/semantic tuple declared before dispatch.
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[doc(hidden)]
pub enum ClickCompletionMode {
    SameTarget,
    Observer,
}

/// One deliberately closed token shape for both supported acknowledgement modes. Optional fields
/// are validated as an exact mode/state-specific combination after serde rejects unknown fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[doc(hidden)]
pub struct ClickCompletionToken {
    pub schema: String,
    pub mode: ClickCompletionMode,
    pub effect: String,
    pub context: String,
    pub generation: u64,
    pub state: ClickCompletionState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observer_author_id: Option<String>,
    /// Observer declarations default to transient-target semantics. A deliberately persistent row
    /// opts in explicitly and is then required to retain its exact dispatch-bound identity and raw
    /// declaration token through acknowledgement.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub persistent_target: bool,
    /// Retry-style controls may disappear on recovery or remain on a typed terminal failure. When
    /// they remain, they are held to the same exact identity/declaration-advance checks as persistent
    /// targets; absence is also permitted. This is opt-in and mutually exclusive with persistence.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub flexible_target: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub semantic_value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_detail: Option<String>,
}

impl ClickCompletionToken {
    #[doc(hidden)]
    pub fn valid_common(&self) -> bool {
        self.schema == CLICK_COMPLETION_SCHEMA
            && valid_click_token_field(&self.effect, MAX_CLICK_COMPLETION_EFFECT_BYTES)
            && valid_click_token_field(&self.context, MAX_CLICK_COMPLETION_CONTEXT_BYTES)
            && self.observer_author_id.as_deref().is_none_or(|value| {
                valid_click_token_field(value, MAX_CLICK_COMPLETION_AUTHOR_BYTES)
            })
            && self.pending_target.as_deref().is_none_or(|value| {
                valid_click_token_field(value, MAX_CLICK_COMPLETION_AUTHOR_BYTES)
            })
            && self.semantic_value.as_deref().is_none_or(|value| {
                valid_click_token_field(value, MAX_CLICK_COMPLETION_SEMANTIC_BYTES)
            })
            && self.terminal_error.as_deref().is_none_or(|value| {
                valid_click_token_field(value, MAX_CLICK_COMPLETION_ERROR_BYTES)
            })
            && self.terminal_detail.as_deref().is_none_or(|value| {
                valid_click_token_field(value, MAX_CLICK_COMPLETION_DETAIL_BYTES)
            })
    }

    fn valid_same_target(&self) -> bool {
        self.valid_common()
            && self.mode == ClickCompletionMode::SameTarget
            && self.observer_author_id.is_none()
            && !self.persistent_target
            && !self.flexible_target
            && self.pending_target.is_none()
            && self.semantic_value.is_none()
            && self.terminal_error.is_none()
            && self.terminal_detail.is_none()
            && self.state != ClickCompletionState::Failed
    }

    #[doc(hidden)]
    pub fn valid_observer_target_declaration(&self) -> bool {
        self.valid_common()
            && self.mode == ClickCompletionMode::Observer
            && self.state == ClickCompletionState::Ready
            && self.observer_author_id.is_some()
            && !(self.persistent_target && self.flexible_target)
            && self.pending_target.is_none()
            && self.semantic_value.is_some()
            && self.terminal_error.is_none()
            && self.terminal_detail.is_none()
    }

    #[doc(hidden)]
    pub fn valid_observer_state(&self) -> bool {
        self.valid_common()
            && self.mode == ClickCompletionMode::Observer
            && self.observer_author_id.is_none()
            && !self.persistent_target
            && !self.flexible_target
            && match self.state {
                ClickCompletionState::Ready => {
                    self.pending_target.is_none()
                        && self.semantic_value.is_none()
                        && self.terminal_error.is_none()
                        && self.terminal_detail.is_none()
                }
                ClickCompletionState::Pending => {
                    self.pending_target.is_some()
                        && self.semantic_value.is_some()
                        && self.terminal_error.is_none()
                        && self.terminal_detail.is_none()
                }
                ClickCompletionState::Applied => {
                    self.pending_target.is_some()
                        && self.semantic_value.is_some()
                        && self.terminal_error.is_none()
                }
                ClickCompletionState::Failed => {
                    self.pending_target.is_some()
                        && self.semantic_value.is_some()
                        && self.terminal_error.is_some()
                }
            }
    }
}

#[doc(hidden)]
pub fn valid_click_token_field(value: &str, max_bytes: usize) -> bool {
    !value.is_empty() && value.len() <= max_bytes && !value.chars().any(char::is_control)
}

/// A typed record that a completion token could NOT be composed because an AUTHOR-ID-SHAPED field
/// overran its byte budget (MT-113). Serialized onto the node in place of the missing token so the
/// failure is NAMED at the proof surface instead of being an absent value nobody can attribute.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClickCompletionUnavailable {
    pub schema: String,
    pub effect: String,
    pub context: String,
    pub generation: u64,
    /// Which token field could not be carried (`pending_target`, `observer_author_id`, `target`, ...).
    pub field: String,
    pub bytes: usize,
    pub budget: usize,
}

/// The author-id-shaped field of `token` that overruns its budget, if any. Author-id fields are singled
/// out because they are the ONLY token fields composed from unbounded user content, and because an
/// over-budget author id makes the control permanently unobservable rather than merely losing detail
/// (`terminal_error`/`terminal_detail` are clamped by the product before they reach this layer).
#[doc(hidden)]
pub fn overrun_author_field(token: &ClickCompletionToken) -> Option<(&'static str, usize)> {
    for (field, value) in [
        ("observer_author_id", token.observer_author_id.as_deref()),
        ("pending_target", token.pending_target.as_deref()),
    ] {
        if let Some(value) = value {
            if value.len() > MAX_CLICK_COMPLETION_AUTHOR_BYTES {
                return Some((field, value.len()));
            }
        }
    }
    None
}

/// Build the typed completion-unavailable value a product-side observer publishes when its token could
/// not be composed. Bounded exactly like a token: an unavailable marker can never itself overrun.
#[doc(hidden)]
pub fn click_completion_unavailable_value(
    effect: &str,
    context: &str,
    generation: u64,
    field: &str,
    bytes: usize,
    budget: usize,
) -> Option<String> {
    let marker = ClickCompletionUnavailable {
        schema: CLICK_COMPLETION_UNAVAILABLE_SCHEMA.to_owned(),
        effect: effect.to_owned(),
        context: context.to_owned(),
        generation,
        field: field.to_owned(),
        bytes,
        budget,
    };
    if !valid_click_token_field(&marker.effect, MAX_CLICK_COMPLETION_EFFECT_BYTES)
        || !valid_click_token_field(&marker.context, MAX_CLICK_COMPLETION_CONTEXT_BYTES)
        || !valid_click_token_field(&marker.field, MAX_CLICK_COMPLETION_EFFECT_BYTES)
    {
        return None;
    }
    let encoded = serde_json::to_string(&marker).ok()?;
    (encoded.len() <= MAX_CLICK_COMPLETION_TOKEN_BYTES).then_some(encoded)
}

/// Parse a typed completion-unavailable marker. Returns `None` for a real token, for junk, and for any
/// oversized value, so it can never widen what counts as an acknowledgement.
#[doc(hidden)]
pub fn parse_click_completion_unavailable(raw: &str) -> Option<ClickCompletionUnavailable> {
    if raw.len() > MAX_CLICK_COMPLETION_TOKEN_BYTES {
        return None;
    }
    let marker: ClickCompletionUnavailable = serde_json::from_str(raw).ok()?;
    (marker.schema == CLICK_COMPLETION_UNAVAILABLE_SCHEMA).then_some(marker)
}

#[doc(hidden)]
pub fn serialize_click_completion_token(token: &ClickCompletionToken) -> Option<String> {
    if !token.valid_common() {
        return None;
    }
    let encoded = serde_json::to_string(token).ok()?;
    (encoded.len() <= MAX_CLICK_COMPLETION_TOKEN_BYTES).then_some(encoded)
}

/// The single authoring entry point every `serialize_*` helper funnels through.
///
/// The author-id budget is checked BEFORE the mode-specific shape gate, because the shape gates call
/// `valid_common()` and would otherwise short-circuit an over-budget id into a silent `None` — exactly
/// the failure MT-113 exists to eliminate. An author_id this long can only come from a composition site
/// that bypassed the bounded composer, so it is an AUTHORING defect, not untrusted runtime input: it
/// fails LOUD in debug builds, and the product-side observer publishes the typed unavailable marker so
/// a release build still NAMES the failure at the proof surface instead of dropping it.
#[doc(hidden)]
pub fn serialize_click_completion_token_checked(
    token: &ClickCompletionToken,
    shape_valid: fn(&ClickCompletionToken) -> bool,
) -> Option<String> {
    if let Some((field, bytes)) = overrun_author_field(token) {
        debug_assert!(
            false,
            "click-completion field `{field}` is {bytes} bytes, over its {MAX_CLICK_COMPLETION_AUTHOR_BYTES}-byte budget; compose content-derived author ids through the bounded composer (find_in_files::compose_author_id) instead of formatting them directly"
        );
        let _ = (field, bytes);
        return None;
    }
    shape_valid(token)
        .then(|| serialize_click_completion_token(token))
        .flatten()
}

#[doc(hidden)]
pub fn parse_click_completion_token(raw: &str) -> Option<ClickCompletionToken> {
    if raw.len() > MAX_CLICK_COMPLETION_TOKEN_BYTES {
        return None;
    }
    let token: ClickCompletionToken = serde_json::from_str(raw).ok()?;
    token.valid_common().then_some(token)
}

/// Serialize the value for a same-target acknowledgement. The same author-id/node/context/effect
/// must transition a settled Ready/Applied generation to Pending/Applied at exactly generation + 1
/// after a plain Click.
#[doc(hidden)]
pub fn serialize_same_target_click_completion(
    effect: &str,
    context: &str,
    generation: u64,
    state: ClickCompletionState,
) -> Option<String> {
    let token = ClickCompletionToken {
        schema: CLICK_COMPLETION_SCHEMA.to_owned(),
        mode: ClickCompletionMode::SameTarget,
        effect: effect.to_owned(),
        context: context.to_owned(),
        generation,
        state,
        observer_author_id: None,
        persistent_target: false,
        flexible_target: false,
        pending_target: None,
        semantic_value: None,
        terminal_error: None,
        terminal_detail: None,
    };
    serialize_click_completion_token_checked(&token, ClickCompletionToken::valid_same_target)
}

/// Serialize an observer-mode target declaration. `generation` is the exact stable non-Pending
/// generation of the durable observer named by `observer_author_id`; `semantic_value` identifies
/// this target's effect so a shared observer cannot acknowledge the wrong completion row. A durable
/// terminal baseline can therefore stay observable while the next action declares its successor.
#[doc(hidden)]
pub fn serialize_observer_click_target(
    effect: &str,
    context: &str,
    generation: u64,
    observer_author_id: &str,
    semantic_value: &str,
) -> Option<String> {
    let token = ClickCompletionToken {
        schema: CLICK_COMPLETION_SCHEMA.to_owned(),
        mode: ClickCompletionMode::Observer,
        effect: effect.to_owned(),
        context: context.to_owned(),
        generation,
        state: ClickCompletionState::Ready,
        observer_author_id: Some(observer_author_id.to_owned()),
        persistent_target: false,
        flexible_target: false,
        pending_target: None,
        semantic_value: Some(semantic_value.to_owned()),
        terminal_error: None,
        terminal_detail: None,
    };
    serialize_click_completion_token_checked(
        &token,
        ClickCompletionToken::valid_observer_target_declaration,
    )
}

/// Serialize an observer-mode declaration for a control that intentionally remains mounted after
/// activation. A persistent acknowledgement is stricter than the transient form: the target must
/// retain its exact node id, role, action capability, and raw declaration value while the observer
/// makes the action-specific generation transition.
#[doc(hidden)]
pub fn serialize_persistent_observer_click_target(
    effect: &str,
    context: &str,
    generation: u64,
    observer_author_id: &str,
    semantic_value: &str,
) -> Option<String> {
    let token = ClickCompletionToken {
        schema: CLICK_COMPLETION_SCHEMA.to_owned(),
        mode: ClickCompletionMode::Observer,
        effect: effect.to_owned(),
        context: context.to_owned(),
        generation,
        state: ClickCompletionState::Ready,
        observer_author_id: Some(observer_author_id.to_owned()),
        persistent_target: true,
        flexible_target: false,
        pending_target: None,
        semantic_value: Some(semantic_value.to_owned()),
        terminal_error: None,
        terminal_detail: None,
    };
    serialize_click_completion_token_checked(
        &token,
        ClickCompletionToken::valid_observer_target_declaration,
    )
}

/// Serialize an observer-mode declaration for a Retry-style control whose success removes the
/// target while a terminal failure leaves the exact control mounted. A present post-target is held
/// to the full persistent identity/declaration transition; an absent target is allowed.
#[doc(hidden)]
pub fn serialize_flexible_observer_click_target(
    effect: &str,
    context: &str,
    generation: u64,
    observer_author_id: &str,
    semantic_value: &str,
) -> Option<String> {
    let token = ClickCompletionToken {
        schema: CLICK_COMPLETION_SCHEMA.to_owned(),
        mode: ClickCompletionMode::Observer,
        effect: effect.to_owned(),
        context: context.to_owned(),
        generation,
        state: ClickCompletionState::Ready,
        observer_author_id: Some(observer_author_id.to_owned()),
        persistent_target: false,
        flexible_target: true,
        pending_target: None,
        semantic_value: Some(semantic_value.to_owned()),
        terminal_error: None,
        terminal_detail: None,
    };
    serialize_click_completion_token_checked(
        &token,
        ClickCompletionToken::valid_observer_target_declaration,
    )
}

/// Serialize a durable observer's state. Ready observers carry no pending target/value; Pending and
/// Applied observers carry the exact clicked author-id and semantic value at `generation + 1`.
#[doc(hidden)]
pub fn serialize_observer_click_state(
    effect: &str,
    context: &str,
    generation: u64,
    state: ClickCompletionState,
    pending_target: Option<&str>,
    semantic_value: Option<&str>,
) -> Option<String> {
    let token = ClickCompletionToken {
        schema: CLICK_COMPLETION_SCHEMA.to_owned(),
        mode: ClickCompletionMode::Observer,
        effect: effect.to_owned(),
        context: context.to_owned(),
        generation,
        state,
        observer_author_id: None,
        persistent_target: false,
        flexible_target: false,
        pending_target: pending_target.map(str::to_owned),
        semantic_value: semantic_value.map(str::to_owned),
        terminal_error: None,
        terminal_detail: None,
    };
    serialize_click_completion_token_checked(&token, ClickCompletionToken::valid_observer_state)
}

/// Serialize a successful observer terminal state with bounded action-specific proof detail. The
/// pre-click `semantic_value` remains unchanged and is still the causal binding; `terminal_detail`
/// can add persisted/readback identity that was unknowable before dispatch.
#[doc(hidden)]
pub fn serialize_observer_click_applied(
    effect: &str,
    context: &str,
    generation: u64,
    pending_target: &str,
    semantic_value: &str,
    terminal_detail: &str,
) -> Option<String> {
    let token = ClickCompletionToken {
        schema: CLICK_COMPLETION_SCHEMA.to_owned(),
        mode: ClickCompletionMode::Observer,
        effect: effect.to_owned(),
        context: context.to_owned(),
        generation,
        state: ClickCompletionState::Applied,
        observer_author_id: None,
        persistent_target: false,
        flexible_target: false,
        pending_target: Some(pending_target.to_owned()),
        semantic_value: Some(semantic_value.to_owned()),
        terminal_error: None,
        terminal_detail: Some(terminal_detail.to_owned()),
    };
    serialize_click_completion_token_checked(&token, ClickCompletionToken::valid_observer_state)
}

/// Serialize a terminal failure for an exact observer-backed click. The target declaration and the
/// pending observer state already fixed the target/context/generation/semantic tuple; this function
/// adds only a bounded typed error to that same tuple. ActionChannel publishes it as terminal
/// [`ActionReceiptStatus::Rejected`], never as a transport-wide/global failure.
#[doc(hidden)]
pub fn serialize_observer_click_failure(
    effect: &str,
    context: &str,
    generation: u64,
    pending_target: &str,
    semantic_value: &str,
    terminal_error: &str,
    terminal_detail: Option<&str>,
) -> Option<String> {
    let token = ClickCompletionToken {
        schema: CLICK_COMPLETION_SCHEMA.to_owned(),
        mode: ClickCompletionMode::Observer,
        effect: effect.to_owned(),
        context: context.to_owned(),
        generation,
        state: ClickCompletionState::Failed,
        observer_author_id: None,
        persistent_target: false,
        flexible_target: false,
        pending_target: Some(pending_target.to_owned()),
        semantic_value: Some(semantic_value.to_owned()),
        terminal_error: Some(terminal_error.to_owned()),
        terminal_detail: terminal_detail.map(str::to_owned),
    };
    serialize_click_completion_token_checked(&token, ClickCompletionToken::valid_observer_state)
}

/// A model-facing UI action, addressed by a widget's stable `author_id`. This is the typed core the
/// JSON-RPC tool layer parses request params into; keeping it a closed enum (rather than a stringly
/// `op` field threaded through the dispatch) makes an invalid action impossible to represent past the
/// parse boundary.
#[derive(Clone, PartialEq, Eq)]
pub enum UiAction {
    /// Activate the widget (egui `Action::Click` — buttons, toggles, tabs).
    Click,
    ShowContextMenu,
    /// Activate the widget with a JSON payload carried as `ActionData::Value`. This is how
    /// parameterized KnowledgeActionRegistry controls such as `collection.sort` and
    /// `collection.kanban-move` are driven through the same `click_widget` transport.
    ClickWithPayload {
        payload: String,
    },
    /// Move keyboard focus to the widget (egui `Action::Focus`).
    Focus,
    /// Replace the whole widget value through one target-specific AccessKit `SetValue` request.
    /// String-valued widgets consume `ActionData::Value`; numeric widgets consume
    /// `ActionData::NumericValue`. No global keyboard/text events are injected.
    SetValue {
        text: String,
    },
    /// Set a value through a native AccessKit SetValue request on surfaces that consume it directly.
    NativeSetValue {
        text: String,
    },
    /// Replace the current text selection through the native AccessKit request.
    ReplaceSelectedText {
        text: String,
    },
    /// Scroll the widget (or its scroll container) into view (egui `Action::ScrollIntoView`).
    Scroll,
    /// Select the widget (focus is egui's selection primitive for list/tree rows).
    Select,
}

impl UiAction {
    /// The AccessKit `Action` this UI action dispatches. `Select` maps to `Focus` (egui's
    /// row-selection primitive).
    pub fn accesskit_action(&self) -> accesskit::Action {
        match self {
            UiAction::Click | UiAction::ClickWithPayload { .. } => accesskit::Action::Click,
            UiAction::ShowContextMenu => accesskit::Action::ShowContextMenu,
            UiAction::Focus | UiAction::Select => accesskit::Action::Focus,
            UiAction::SetValue { .. } | UiAction::NativeSetValue { .. } => {
                accesskit::Action::SetValue
            }
            UiAction::ReplaceSelectedText { .. } => accesskit::Action::ReplaceSelectedText,
            UiAction::Scroll => accesskit::Action::ScrollIntoView,
        }
    }

    /// AccessKit action data carried by payload-capable actions.
    pub fn accesskit_data(&self) -> Option<accesskit::ActionData> {
        match self {
            UiAction::ClickWithPayload { payload }
            | UiAction::SetValue { text: payload }
            | UiAction::NativeSetValue { text: payload }
            | UiAction::ReplaceSelectedText { text: payload } => Some(
                accesskit::ActionData::Value(payload.clone().into_boxed_str()),
            ),
            _ => None,
        }
    }
}

/// A typed failure from the action channel. Each variant maps to a specific JSON-RPC error in the
/// tool layer, so a model gets an actionable reason rather than a generic failure.
#[derive(Clone, PartialEq, Eq)]
pub enum ActionError {
    /// No live node carries the requested `author_id` (the model addressed a widget that is not on
    /// screen this frame).
    UnknownTarget { author_id: String },
    /// More than one live node claims the stable id, so selecting either would be tree-order dependent.
    AmbiguousTarget { author_id: String, count: usize },
    /// The target exists but is disabled; steering a disabled control is rejected (red-team: never
    /// drive a control the model must not touch).
    DisabledTarget { author_id: String },
    /// The target exists but does not support the requested action (e.g. `Click` on a static label).
    UnsupportedAction { author_id: String, action: String },
    /// A numeric widget was addressed with a value that cannot be parsed as a finite number.
    InvalidNumericValue { author_id: String, value: String },
    /// The target has a domain-specific value contract and the supplied value violates it.
    InvalidValue {
        author_id: String,
        value: String,
        reason: String,
    },
    /// A prior mutation for this target is still awaiting post-render observation.
    TargetBusy { author_id: String },
    /// The bounded queue is full; the caller should retry after the frame loop drains it (back-pressure).
    QueueFull,
}

impl std::fmt::Display for ActionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ActionError::UnknownTarget { author_id } => {
                write!(f, "no live widget with author_id '{author_id}'")
            }
            ActionError::AmbiguousTarget { author_id, count } => write!(
                f,
                "author_id '{author_id}' is ambiguous across {count} live widgets"
            ),
            ActionError::DisabledTarget { author_id } => {
                write!(f, "widget '{author_id}' is disabled and cannot be steered")
            }
            ActionError::UnsupportedAction { author_id, action } => {
                write!(f, "widget '{author_id}' does not support action '{action}'")
            }
            ActionError::InvalidNumericValue { author_id, value } => {
                if is_sensitive_author_id(author_id) {
                    return write!(f, "secret input target rejected numeric request");
                }
                write!(
                    f,
                    "widget '{author_id}' requires a finite numeric value, got '{value}'"
                )
            }
            ActionError::InvalidValue {
                author_id,
                value,
                reason,
            } => {
                if is_sensitive_author_id(author_id) {
                    write!(f, "secret input target rejected request")
                } else { write!(f, "widget '{author_id}' rejected value '{value}': {reason}") }
            },
            ActionError::TargetBusy { author_id } => write!(
                f,
                "widget '{author_id}' already has an unacknowledged mutation"
            ),
            ActionError::QueueFull => write!(f, "action queue full"),
        }
    }
}

impl std::fmt::Debug for ActionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { std::fmt::Display::fmt(self, f) }
}

impl std::error::Error for ActionError {}

/// The result of resolving + enqueuing one target-specific AccessKit action request.
#[derive(Clone)]
pub struct ActionOutcome {
    /// The AccessKit request enqueued for the frame loop.
    pub request: accesskit::ActionRequest,
    /// Stable id for the queued/dispatched/terminal receipt.
    pub receipt_id: u64,
}

/// Observable lifecycle of one model mutation. `Applied` is reserved for actions with an
/// action-specific causal observation. A visible requested SetValue alone is not causal proof and
/// therefore terminates as [`ActionReceiptStatus::Indeterminate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionReceiptStatus {
    Queued,
    Dispatched,
    Applied,
    /// The request was dispatched but the post-render tree exposes no action-specific predicate that
    /// can prove the requested effect occurred. This is terminal and deliberately never means success.
    Indeterminate,
    Rejected,
}

/// Bounded diagnostic/caller receipt returned by `argus.inspect` under `action_receipts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActionReceipt {
    pub receipt_id: u64,
    pub action_id: String,
    pub target: String,
    pub expected_node_id: u64,
    pub expected_role: String,
    pub expected_action: String,
    pub expected_generation: String,
    pub status: ActionReceiptStatus,
    pub observed_value: Option<String>,
    pub rejection: Option<String>,
}

#[doc(hidden)]
pub fn resolve_node<'a>(
    snapshot: &'a UiTreeSnapshot,
    author_id: &str,
    action: &UiAction,
) -> Result<&'a UiTreeNode, ActionError> {
    let match_count = snapshot.author_id_match_count(author_id);
    if matches!(author_id, "companion.pair" | "companion.copy")
        && matches!(action, UiAction::Click | UiAction::ClickWithPayload { .. })
    {
        return Err(ActionError::UnsupportedAction {
            author_id:author_id.to_owned(),
            action:"human approval required".to_owned(),
        });
    }
    let node = match match_count {
        0 => {
            return Err(ActionError::UnknownTarget {
                author_id: author_id.to_owned(),
            })
        }
        1 => snapshot
            .find_unique_by_author_id(author_id)
            .expect("one counted author-id match must resolve uniquely"),
        count => {
            return Err(ActionError::AmbiguousTarget {
                author_id: author_id.to_owned(),
                count,
            })
        }
    };

    if node.disabled {
        return Err(ActionError::DisabledTarget {
            author_id: author_id.to_owned(),
        });
    }

    let needed = format!("{:?}", action.accesskit_action());
    if !node.actions.iter().any(|a| a == &needed) {
        return Err(ActionError::UnsupportedAction {
            author_id: author_id.to_owned(),
            action: needed,
        });
    }

    Ok(node)
}

/// Look up the live `NodeId` for a stable `author_id` in a current-frame snapshot, validating the
/// widget is present, enabled, and supports the requested action.
///
/// Returns the resolved `NodeId` on success, or the specific [`ActionError`] explaining why the
/// target cannot be steered. Resolution reads the SAME snapshot the model used to choose the target,
/// so there is no second id map to drift.
pub fn resolve_target(
    snapshot: &UiTreeSnapshot,
    author_id: &str,
    action: &UiAction,
) -> Result<accesskit::NodeId, ActionError> {
    let node = resolve_node(snapshot, author_id, action)?;
    Ok(accesskit::NodeId(node.node_id))
}

/// Build the `accesskit::ActionRequest` for a resolved target + action. The
/// request targets the live snapshot's exact `NodeId`; callers take a fresh snapshot before steering,
/// so re-layout or a process restart cannot reuse a stale author-id mapping.
pub fn build_action_request(target: accesskit::NodeId, action: &UiAction) -> ActionOutcome {
    ActionOutcome {
        request: accesskit::ActionRequest {
            action: action.accesskit_action(),
            target,
            data: action.accesskit_data(),
        },
        receipt_id: 0,
    }
}

#[doc(hidden)]
pub fn build_action_request_for_node(
    node: &UiTreeNode,
    author_id: &str,
    action: &UiAction,
) -> Result<ActionOutcome, ActionError> {
    let mut outcome = build_action_request(accesskit::NodeId(node.node_id), action);
    if let UiAction::SetValue { text } = action {
        outcome.request.data = if matches!(node.role.as_str(), "SpinButton" | "Slider") {
            let number = text
                .parse::<f64>()
                .ok()
                .filter(|value| value.is_finite())
                .ok_or_else(|| ActionError::InvalidNumericValue {
                    author_id: author_id.to_owned(),
                    value: text.clone(),
                })?;
            Some(accesskit::ActionData::NumericValue(number))
        } else {
            Some(accesskit::ActionData::Value(text.clone().into_boxed_str()))
        };
    }
    Ok(outcome)
}

/// A bounded, in-process FIFO of pending AccessKit action requests the egui frame loop drains each
/// frame. This is the in-process analog of the contract's bounded `tokio::sync::mpsc` channel: the
/// MCP tool layer pushes resolved actions in; the `eframe::App::update` loop drains them out and feeds
/// them to egui. Bounding + per-drain burst limiting implement the back-pressure and flood controls.
#[derive(Debug)]
pub struct ActionChannel<H: ActionHost> {
    pub queue: VecDeque<PendingAction>,
    pub in_flight: Vec<PendingAction>,
    pub receipts: VecDeque<ActionReceipt>,
    pub capacity: usize,
    pub next_receipt_id: u64,
    pub handler_tickets: std::collections::HashMap<u64, std::sync::Arc<ActionEffectTicket<H>>>,
    /// The person's number of actions per frame; `None` is [`MAX_ACTIONS_PER_BURST`].
    burst_limit: Option<usize>,
    duplicate_ids: BTreeMap<String, usize>,
}

#[derive(Clone)]
#[doc(hidden)]
pub struct ActionAttribution {
    pub agent_id: String,
    pub agent_label: String,
}

#[derive(Clone)]
#[doc(hidden)]
pub struct PendingAction {
    pub outcome: ActionOutcome,
    pub attribution: Option<ActionAttribution>,
    pub author_id: String,
    pub expected_role: String,
    pub expected_action: String,
    pub expected_generation: String,
    pub enqueued_value: Option<String>,
    pub enqueued_at: Instant,
    pub action: UiAction,
    pub click_completion: Option<PendingClickCompletion>,
    pub set_value_completion: Option<PendingSetValueCompletion>,
}

#[derive(Debug, Clone)]
#[doc(hidden)]
pub struct PendingSetValueCompletion {
    pub baseline: SetValueCompletionToken,
    pub observer_author_id: String,
    pub observer_node_id: u64,
    pub observer_role: String,
    pub observer_raw_baseline: String,
    pub dispatch_validated: bool,
}

#[derive(Debug, Clone)]
#[doc(hidden)]
pub enum PendingClickCompletion {
    SameTarget {
        baseline: ClickCompletionToken,
    },
    Observer {
        declaration: ClickCompletionToken,
        observer_author_id: String,
        observer_node_id: u64,
        observer_role: String,
        observer_raw_baseline: String,
        dispatch_validated: bool,
    },
}

#[doc(hidden)]
pub fn wipe_action_request(request: &mut accesskit::ActionRequest) {
    if let Some(accesskit::ActionData::Value(value)) = request.data.as_mut() {
        zeroize::Zeroize::zeroize(&mut **value);
    }
}

impl std::fmt::Debug for UiAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UiAction").field("action", &self.accesskit_action()).finish_non_exhaustive()
    }
}

impl Drop for ActionOutcome {
    fn drop(&mut self) { wipe_action_request(&mut self.request); }
}

impl std::fmt::Debug for ActionOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActionOutcome").field("receipt_id", &self.receipt_id)
            .field("action", &self.request.action).field("target", &self.request.target).finish_non_exhaustive()
    }
}

impl std::fmt::Debug for PendingAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingAction").field("author_id", &self.author_id)
            .field("receipt_id", &self.outcome.receipt_id).finish_non_exhaustive()
    }
}

impl Drop for PendingAction {
    fn drop(&mut self) {
        match &mut self.action {
            UiAction::SetValue { text } | UiAction::NativeSetValue { text }
                | UiAction::ReplaceSelectedText { text } => zeroize::Zeroize::zeroize(text),
            UiAction::ClickWithPayload { payload } => zeroize::Zeroize::zeroize(payload),
            _ => {},
        }
        wipe_action_request(&mut self.outcome.request);
        if is_sensitive_author_id(&self.author_id) {
            if let Some(value) = self.enqueued_value.as_mut() { zeroize::Zeroize::zeroize(value); }
        }
    }
}

impl PendingAction {
    #[doc(hidden)]
    pub fn leases_author_id(&self, author_id: &str) -> bool {
        self.author_id == author_id
            || self
                .set_value_completion
                .as_ref()
                .is_some_and(|completion| completion.observer_author_id == author_id)
            || matches!(
                &self.click_completion,
                Some(PendingClickCompletion::Observer {
                    observer_author_id,
                    ..
                }) if observer_author_id == author_id
            )
    }
}

impl<H: ActionHost> Default for ActionChannel<H> {
    fn default() -> Self {
        Self::new()
    }
}

impl<H: ActionHost> ActionChannel<H> {
    /// A channel with the default capacity ([`DEFAULT_ACTION_CAPACITY`]).
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_ACTION_CAPACITY)
    }

    /// A channel with an explicit capacity (used by tests to force the queue-full path deterministically).
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            queue: VecDeque::new(),
            in_flight: Vec::new(),
            receipts: VecDeque::new(),
            capacity: capacity.max(1),
            next_receipt_id: 1,
            handler_tickets: std::collections::HashMap::new(),
            burst_limit: None,
            duplicate_ids: BTreeMap::new(),
        }
    }

    /// Publish under the same lock as the next snapshot. An ambiguity outside the projection
    /// invalidates an existing target or its completion observer as well as future enqueues.
    pub fn publish_duplicate_ids(&mut self, duplicates: BTreeMap<String, usize>) -> bool {
        let changed = self.duplicate_ids != duplicates;
        if changed {
            let mut rejected = Vec::new();
            let mut keep = |pending: &PendingAction| {
                if duplicates.keys().any(|id| pending.leases_author_id(id)) {
                    rejected.push(pending.outcome.receipt_id);
                    false
                } else {
                    true
                }
            };
            self.queue.retain(&mut keep);
            self.in_flight.retain(keep);
            for id in rejected {
                self.update_receipt(id, ActionReceiptStatus::Rejected, None,
                    Some("action target or observer became ambiguous".to_owned()));
            }
            self.duplicate_ids = duplicates;
        }
        changed
    }

    /// Set how many actions one frame takes (Settings > Swarm).
    pub fn set_burst_limit(&mut self, limit: usize) {
        self.burst_limit = Some(clamp_admission_budget(limit));
    }

    /// How many actions one frame takes.
    pub fn burst_limit(&self) -> usize {
        self.burst_limit.unwrap_or(MAX_ACTIONS_PER_BURST)
    }

    /// Number of pending (not-yet-drained) actions.
    pub fn pending(&self) -> usize {
        self.queue.len() + self.in_flight.len()
    }

    /// Actions that wait to be checked against the current tree and sent.
    #[doc(hidden)]
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// Read-only attribution seam for app-owned completion observers. Returns an author id only when
    /// exactly one currently in-flight plain Click has reached Dispatched. Operator input has no
    /// channel row and concurrent model clicks are deliberately ambiguous, so both return `None`.
    #[doc(hidden)]
    pub fn unique_dispatched_click_author_id(&self) -> Option<String> {
        let mut matches = self.in_flight.iter().filter(|pending| {
            matches!(pending.action, UiAction::Click)
                && self.receipts.iter().any(|receipt| {
                    receipt.receipt_id == pending.outcome.receipt_id
                        && receipt.status == ActionReceiptStatus::Dispatched
                })
        });
        let author_id = matches.next()?.author_id.clone();
        matches.next().is_none().then_some(author_id)
    }

    /// Payload-aware counterpart used by app-owned action-specific completion observers. The
    /// returned payload is `None` for a plain click and preserves the exact closed payload string for
    /// `ClickWithPayload`. As with the legacy click-only seam, concurrent activations are deliberately
    /// ambiguous and therefore return `None`.
    #[doc(hidden)]
    pub fn unique_dispatched_activation(
        &self,
    ) -> Option<(String, Option<String>, Option<String>)> {
        let mut matches = self.in_flight.iter().filter(|pending| {
            is_click_activation(&pending.action)
                && self.receipts.iter().any(|receipt| {
                    receipt.receipt_id == pending.outcome.receipt_id
                        && receipt.status == ActionReceiptStatus::Dispatched
                })
        });
        let pending = matches.next()?;
        let activation = (
            pending.author_id.clone(),
            match &pending.action {
                UiAction::Click => None,
                UiAction::ClickWithPayload { payload } => Some(payload.clone()),
                _ => return None,
            },
            match &pending.click_completion {
                Some(PendingClickCompletion::Observer { declaration, .. }) => {
                    declaration.semantic_value.clone()
                }
                _ => None,
            },
        );
        matches.next().is_none().then_some(activation)
    }

    /// True when the queue is at capacity (the next [`Self::enqueue`] would be rejected).
    pub fn is_full(&self) -> bool {
        self.pending() >= self.capacity
    }

    /// Human/OS mutation input already present in the frame wins over model steering. Reject every
    /// not-yet-dispatched action so a stale snapshot cannot authorize a model write after a same-frame
    /// keyboard, paste, or pointer mutation.
    pub fn reject_queued_for_operator_input(&mut self) {
        while let Some(pending) = self.queue.pop_front() {
            self.update_receipt(
                pending.outcome.receipt_id,
                ActionReceiptStatus::Rejected,
                None,
                Some("operator input took priority in the dispatch frame".to_owned()),
            );
        }
    }

    /// Resolve + enqueue an action addressed by `author_id` against the given current-frame snapshot.
    ///
    /// Returns the enqueued [`ActionOutcome`] so the caller can report exactly what was queued, or an
    /// [`ActionError`] when the target cannot be
    /// resolved or the queue is full. Resolution happens BEFORE the capacity check so an unknown /
    /// disabled / unsupported target is reported as such even when the queue is also full (the more
    /// actionable error wins).
    pub fn enqueue(
        &mut self,
        snapshot: &UiTreeSnapshot,
        author_id: &str,
        action: UiAction,
    ) -> Result<ActionOutcome, ActionError> {
        self.expire_stale_actions();
        if let Some(&count) = self.duplicate_ids.get(author_id) {
            return Err(ActionError::AmbiguousTarget { author_id: author_id.to_owned(), count });
        }
        let node = resolve_node(snapshot, author_id, &action)?;
        validate_target_value::<H>(author_id, node, &action)?;
        let click_completion = pending_click_completion(snapshot, node, &action);
        let set_value_completion = pending_set_value_completion(snapshot, author_id, &action);
        let observer_author_id = match &click_completion {
            Some(PendingClickCompletion::Observer {
                observer_author_id, ..
            }) => Some(observer_author_id.as_str()),
            _ => None,
        };
        let set_value_observer_author_id = set_value_completion
            .as_ref()
            .map(|completion| completion.observer_author_id.as_str());
        if let Some((id, &count)) = observer_author_id.into_iter().chain(set_value_observer_author_id)
            .find_map(|id| self.duplicate_ids.get(id).map(|count| (id, count)))
        {
            return Err(ActionError::AmbiguousTarget { author_id: id.to_owned(), count });
        }
        let conflicting_lease =
            self.queue
                .iter()
                .chain(self.in_flight.iter())
                .find_map(|pending| {
                    if pending.leases_author_id(author_id) {
                        Some(author_id)
                    } else {
                        observer_author_id
                            .or(set_value_observer_author_id)
                            .filter(|observer| pending.leases_author_id(observer))
                    }
                });
        if let Some(conflicting_author_id) = conflicting_lease {
            return Err(ActionError::TargetBusy {
                author_id: conflicting_author_id.to_owned(),
            });
        }
        if self.is_full() {
            return Err(ActionError::QueueFull);
        }
        let mut outcome = build_action_request_for_node(node, author_id, &action)?;
        let receipt_id = self.next_receipt_id;
        self.next_receipt_id = self.next_receipt_id.wrapping_add(1).max(1);
        outcome.receipt_id = receipt_id;
        let expected_action = format!("{:?}", action.accesskit_action());
        self.receipts.push_back(ActionReceipt {
            receipt_id,
            action_id: format!("argus-action-{}", uuid::Uuid::new_v4()),
            target: author_id.to_owned(),
            expected_node_id: node.node_id,
            expected_role: node.role.clone(),
            expected_action: expected_action.clone(),
            expected_generation: snapshot.captured_at_utc.clone(),
            status: ActionReceiptStatus::Queued,
            observed_value: None,
            rejection: None,
        });
        self.trim_receipts();
        self.queue.push_back(PendingAction {
            outcome: outcome.clone(),
            attribution: None,
            author_id: author_id.to_owned(),
            expected_role: node.role.clone(),
            expected_action,
            expected_generation: snapshot.captured_at_utc.clone(),
            enqueued_value: node.value.clone(),
            enqueued_at: Instant::now(),
            action,
            click_completion,
            set_value_completion,
        });
        Ok(outcome)
    }

    /// Drain up to [`MAX_ACTIONS_PER_BURST`] pending actions into target-specific AccessKit events.
    /// A set-value event carries its replacement in the request data, so concurrent values never share
    /// the global keyboard/text stream and a widget that disappeared before this frame simply consumes
    /// nothing.
    ///
    /// Returns the events in dispatch order. The frame loop calls this at the start of
    /// `eframe::App::update` (or a test feeds the events to the kittest harness). The burst cap bounds
    /// one frame's injected input regardless of how full the queue is (red-team: action flood).
    pub fn drain_revalidated_into_events(
        &mut self,
        fresh_snapshot: &UiTreeSnapshot,
    ) -> Vec<H::Event> {
        self.drain_revalidated_with_context(fresh_snapshot, None)
    }

    /// Dispatch into the frame being drawn. Only the root viewport is admitted here.
    #[doc(hidden)]
    pub fn drain_revalidated_into_live_events(
        &mut self,
        fresh_snapshot: &UiTreeSnapshot,
        frame: &H::Frame,
        viewport: H::Viewport,
    ) -> Vec<H::Event> {
        self.expire_stale_actions();
        if viewport != H::ROOT_VIEWPORT {
            return Vec::new();
        }
        self.drain_revalidated_with_context(fresh_snapshot, Some((frame, viewport, 0)))
    }

    /// Dispatch into a registered window of this registration `epoch`. The caller holds the registry and has checked
    /// that the window is live.
    #[doc(hidden)]
    pub fn drain_revalidated_into_surface_events(
        &mut self,
        snapshot: &UiTreeSnapshot,
        frame: &H::Frame,
        viewport: H::Viewport,
        epoch: u64,
    ) -> Vec<H::Event> {
        if H::current_viewport(frame) != viewport {
            return Vec::new();
        }
        self.drain_revalidated_with_context(snapshot, Some((frame, viewport, epoch)))
    }

    fn drain_revalidated_with_context(
        &mut self,
        fresh_snapshot: &UiTreeSnapshot,
        production: Option<(&H::Frame, H::Viewport, u64)>,
    ) -> Vec<H::Event> {
        self.expire_stale_actions();
        let mut events = Vec::new();
        let take = self.queue.len().min(self.burst_limit());
        for _ in 0..take {
            let Some(mut pending) = self.queue.pop_front() else {
                break;
            };
            if !self.receipts.iter().any(|receipt| receipt.receipt_id == pending.outcome.receipt_id
                && receipt.status == ActionReceiptStatus::Queued)
            {
                continue;
            }
            if let Err(reason) = revalidate_pending(&mut pending, fresh_snapshot) {
                self.update_receipt(
                    pending.outcome.receipt_id,
                    ActionReceiptStatus::Rejected,
                    None,
                    Some(reason),
                );
                continue;
            }
            if let Some((ctx, viewport, epoch)) = production {
                let Some(ticket) = crate::host::register_admitted_action_effect::<H>(
                    ctx, viewport, epoch, pending.outcome.receipt_id, &pending.author_id,
                    &pending.outcome.request, pending.enqueued_at + ACTION_LEASE_TIMEOUT,
                ) else {
                    // A different channel still owns this live target. Keep FIFO and its lease;
                    // an unsuccessful reservation never emits input.
                    self.queue.push_front(pending);
                    break;
                };
                self.handler_tickets.insert(pending.outcome.receipt_id, ticket);
            }
            // A timestamp/generation refresh is normal between frame drains. The fresh tree above is
            // authoritative for dispatch after identity, role, enabled state, and action capability
            // all revalidate. Record that actual dispatch generation for diagnostics.
            pending
                .expected_generation
                .clone_from(&fresh_snapshot.captured_at_utc);
            self.update_receipt_generation(
                pending.outcome.receipt_id,
                &fresh_snapshot.captured_at_utc,
            );
            self.update_receipt(
                pending.outcome.receipt_id,
                ActionReceiptStatus::Dispatched,
                None,
                None,
            );
            events.push(H::action_event(pending.outcome.request.clone()));
            self.in_flight.push(pending);
        }
        events
    }

    /// Legacy in-process test seam. Production uses [`Self::drain_revalidated_into_events`]. This
    /// retains source compatibility for focused widget tests that construct their own already-current
    /// snapshot and immediately inject the event.
    #[doc(hidden)]
    pub fn drain_into_events(&mut self) -> Vec<H::Event> {
        let mut events = Vec::new();
        let take = self.queue.len().min(self.burst_limit());
        for _ in 0..take {
            let Some(pending) = self.queue.pop_front() else {
                break;
            };
            self.update_receipt(
                pending.outcome.receipt_id,
                ActionReceiptStatus::Indeterminate,
                None,
                Some(
                    "legacy dispatch seam has no post-render observation; effect is unverified"
                        .to_owned(),
                ),
            );
            events.push(H::action_event(pending.outcome.request.clone()));
        }
        events
    }

    /// Complete dispatched transactions from a fresh post-render tree. A visible requested SetValue on
    /// the same target is recorded as terminal `Indeterminate` because the tree has no causal mutation
    /// token; target/action drift is rejected.
    pub fn acknowledge_after_render(&mut self, fresh_snapshot: &UiTreeSnapshot) {
        self.acknowledge_with_context(fresh_snapshot, None, None);
    }

    #[doc(hidden)]
    pub fn acknowledge_after_live_render(
        &mut self,
        fresh_snapshot: &UiTreeSnapshot,
        production: Option<&H::Frame>,
    ) {
        self.acknowledge_with_context(fresh_snapshot, production, None);
    }

    /// The same for a registered window of this registration `epoch`; the caller has checked that it is live.
    #[doc(hidden)]
    pub fn acknowledge_after_surface_render(
        &mut self,
        snapshot: &UiTreeSnapshot,
        frame: &H::Frame,
        viewport: H::Viewport,
        epoch: u64,
    ) {
        self.acknowledge_with_context(snapshot, Some(frame), Some((viewport, epoch)));
    }

    fn acknowledge_with_context(
        &mut self,
        fresh_snapshot: &UiTreeSnapshot,
        production_ctx: Option<&H::Frame>,
        window: Option<(H::Viewport, u64)>,
    ) {
        self.expire_stale_actions();
        let in_flight = std::mem::take(&mut self.in_flight);
        for pending in in_flight {
            if !self.receipts.iter().any(|receipt| receipt.receipt_id == pending.outcome.receipt_id
                && receipt.status == ActionReceiptStatus::Dispatched)
            {
                if let Some(ticket) = self.handler_tickets.remove(&pending.outcome.receipt_id) {
                    ticket.release();
                }
                continue;
            }
            if matches!(pending.action, UiAction::SetValue { .. })
                && pending.set_value_completion.is_some()
            {
                match acknowledge_set_value_completion(&pending, fresh_snapshot) {
                    SetValueCompletionAcknowledgement::StillPending { observed_value } => {
                        self.update_receipt(
                            pending.outcome.receipt_id,
                            ActionReceiptStatus::Dispatched,
                            observed_value,
                            None,
                        );
                        self.in_flight.push(pending);
                    }
                    SetValueCompletionAcknowledgement::Terminal {
                        status,
                        observed_value,
                        rejection,
                    } => self.update_receipt(
                        pending.outcome.receipt_id,
                        status,
                        observed_value,
                        rejection,
                    ),
                }
                continue;
            }
            if is_effect_activation(&pending.action) && pending.click_completion.is_some() {
                match acknowledge_click_completion(&pending, fresh_snapshot) {
                    ClickCompletionAcknowledgement::Terminal {
                        status,
                        observed_value,
                        rejection,
                    } => self.update_receipt(
                        pending.outcome.receipt_id,
                        status,
                        observed_value,
                        rejection,
                    ),
                    ClickCompletionAcknowledgement::StillPending { observed_value } => {
                        self.update_receipt(
                            pending.outcome.receipt_id,
                            ActionReceiptStatus::Dispatched,
                            observed_value,
                            None,
                        );
                        self.in_flight.push(pending);
                    }
                }
                continue;
            }
            let node = fresh_snapshot.find_unique_by_author_id(&pending.author_id);
            let secret_set_value = matches!(pending.action, UiAction::SetValue { .. })
                && is_sensitive_author_id(&pending.author_id)
                && matches!(pending.author_id.as_str(), "settings.cloud.byok.anthropic.key" | "settings.cloud.byok.openai.key" | "account.password");
            if (is_effect_activation(&pending.action) || secret_set_value)
                && self.handler_tickets.contains_key(&pending.outcome.receipt_id)
            {
                // Stronger value/click completion tokens above always win. Capture-only passes
                // never finish a handler ticket, even if they replay a matching widget.
                let acknowledged = production_ctx.is_some_and(|ctx| {
                    self.handler_tickets.get(&pending.outcome.receipt_id).is_some_and(|ticket| {
                        if secret_set_value && !ticket.secret_mutation_acknowledged() { return false; }
                        if let Some((viewport, epoch)) = window {
                            ticket.acknowledged_after_surface_frame(ctx, pending.outcome.receipt_id, viewport, epoch)
                        } else { ticket.acknowledged_after_frame(ctx, pending.outcome.receipt_id) }
                    })
                });
                let transition = is_click_activation(&pending.action)
                    && self.handler_tickets.get(&pending.outcome.receipt_id)
                        .is_some_and(|ticket| ticket.allows_target_transition())
                    && (fresh_snapshot.author_id_match_count(&pending.author_id) == 0
                        || node.is_some_and(|node| node.node_id == pending.outcome.request.target.0
                        && node.role == pending.expected_role
                        && (node.disabled || node.actions.iter().any(|action| action == &pending.expected_action))));
                let acknowledged_transition = acknowledged && transition;
                // A host can read the tree back inside the dispatch frame, after the handler ran. The transition that
                // handler opted in to is then visible before its signal counts: the receipt waits for the later frame.
                let transition_awaits_frame = transition && production_ctx.is_some_and(|ctx| {
                    self.handler_tickets.get(&pending.outcome.receipt_id).is_some_and(|ticket| {
                        ticket.signal_awaits_later_frame(ctx, pending.outcome.receipt_id, window)
                    })
                });
                // The host said it did not act, and why. That is a refusal, whatever the tree shows afterwards.
                let declined = production_ctx.and_then(|ctx| {
                    self.handler_tickets.get(&pending.outcome.receipt_id)
                        .and_then(|ticket| ticket.declined(ctx, pending.outcome.receipt_id, window))
                });
                if production_ctx.is_none() {
                    self.in_flight.push(pending);
                } else if let Some(reason) = declined {
                    self.update_receipt(pending.outcome.receipt_id, ActionReceiptStatus::Rejected,
                        node.and_then(|node| node.value.clone()), Some(format!("host declined the request: {reason}")));
                } else if acknowledged_transition {
                    self.update_receipt(pending.outcome.receipt_id, ActionReceiptStatus::Applied,
                        node.and_then(|node| node.value.clone()), None);
                } else if transition_awaits_frame {
                    self.in_flight.push(pending);
                } else if node.is_none_or(|node| !post_render_target_identity_matches(&pending, node)) {
                    // No handler signalled: nothing says whether the click took effect. A target that is gone, or is
                    // the same node only disabled, is then no refusal. A replaced or otherwise changed one still is.
                    let unsignalled = is_effect_activation(&pending.action)
                        && !self.handler_tickets.get(&pending.outcome.receipt_id)
                            .is_some_and(|ticket| ticket.signalled());
                    let (status, reason) = if unsignalled && fresh_snapshot.author_id_match_count(&pending.author_id) == 0 {
                        (ActionReceiptStatus::Indeterminate,
                            "click target disappeared before its effect could be observed; no handler acknowledgement")
                    } else if unsignalled && node.is_some_and(|node| node.node_id == pending.outcome.request.target.0
                        && node.role == pending.expected_role && node.disabled)
                    {
                        (ActionReceiptStatus::Indeterminate,
                            "click target was disabled before its effect could be observed; no handler acknowledgement")
                    } else {
                        (ActionReceiptStatus::Rejected, "handler target disappeared or changed before acknowledgement")
                    };
                    self.update_receipt(pending.outcome.receipt_id, status,
                        node.and_then(|node| node.value.clone()), Some(reason.to_owned()));
                } else if acknowledged {
                    self.update_receipt(pending.outcome.receipt_id, ActionReceiptStatus::Applied,
                        node.and_then(|node| node.value.clone()), None);
                } else {
                    self.in_flight.push(pending);
                }
                continue;
            }
            match (&pending.action, node) {
                (UiAction::SetValue { text }, Some(node))
                    if post_render_target_identity_matches(&pending, node)
                        && !observed_value_matches(
                            &pending.author_id,
                            &pending.enqueued_value,
                            text,
                        )
                        && observed_value_matches(&pending.author_id, &node.value, text) =>
                {
                    self.update_receipt(
                        pending.outcome.receipt_id,
                        ActionReceiptStatus::Indeterminate,
                        node.value.clone(),
                        Some(
                            "requested value is visible, but the snapshot carries no causal mutation token; concurrent or replacement writes cannot be attributed to Argus"
                                .to_owned(),
                        ),
                    );
                }
                (UiAction::SetValue { text }, Some(node)) => self.update_receipt(
                    pending.outcome.receipt_id,
                    if post_render_target_identity_matches(&pending, node)
                        && observed_value_matches(
                            &pending.author_id,
                            &pending.enqueued_value,
                            text,
                        )
                        && observed_value_matches(&pending.author_id, &node.value, text)
                    {
                        ActionReceiptStatus::Indeterminate
                    } else {
                        ActionReceiptStatus::Rejected
                    },
                    node.value.clone(),
                    Some(if observed_value_matches(
                        &pending.author_id,
                        &pending.enqueued_value,
                        text,
                    ) {
                        format!(
                            "requested value '{text}' was already present before dispatch; mutation cannot be proven"
                        )
                    } else {
                        format!("post-render value did not acknowledge requested value '{text}'")
                    }),
                ),
                (UiAction::SetValue { .. }, None) => self.update_receipt(
                    pending.outcome.receipt_id,
                    ActionReceiptStatus::Rejected,
                    None,
                    Some("target disappeared before mutation acknowledgement".to_owned()),
                ),
                (
                    UiAction::NativeSetValue { text } | UiAction::ReplaceSelectedText { text },
                    Some(node),
                ) if post_render_target_identity_matches(&pending, node)
                    && pending.enqueued_value.as_deref() != Some(text.as_str())
                    && node.value.as_deref() == Some(text.as_str()) =>
                {
                    self.update_receipt(
                        pending.outcome.receipt_id,
                        ActionReceiptStatus::Indeterminate,
                        node.value.clone(),
                        Some(
                            "requested value is visible, but the snapshot carries no causal mutation token; concurrent or replacement writes cannot be attributed to Argus"
                                .to_owned(),
                        ),
                    );
                }
                (
                    UiAction::NativeSetValue { text } | UiAction::ReplaceSelectedText { text },
                    Some(node),
                ) => self.update_receipt(
                    pending.outcome.receipt_id,
                    if post_render_target_identity_matches(&pending, node)
                        && pending.enqueued_value.as_deref() == Some(text.as_str())
                        && node.value.as_deref() == Some(text.as_str())
                    {
                        ActionReceiptStatus::Indeterminate
                    } else {
                        ActionReceiptStatus::Rejected
                    },
                    node.value.clone(),
                    Some(if pending.enqueued_value.as_deref() == Some(text.as_str()) {
                        format!(
                            "requested value '{text}' was already present before dispatch; mutation cannot be proven"
                        )
                    } else {
                        format!(
                            "post-render value did not exactly acknowledge requested value '{text}'"
                        )
                    }),
                ),
                (UiAction::NativeSetValue { .. } | UiAction::ReplaceSelectedText { .. }, None) => {
                    self.update_receipt(
                        pending.outcome.receipt_id,
                        ActionReceiptStatus::Rejected,
                        None,
                        Some("target disappeared before mutation acknowledgement".to_owned()),
                    )
                }
                (UiAction::Click | UiAction::ClickWithPayload { .. } | UiAction::ShowContextMenu, Some(node)) => {
                    let reason = if post_render_target_identity_matches(&pending, node) {
                        "click was dispatched, but this target exposes no action-specific completion predicate"
                    } else {
                        "click target identity changed before acknowledgement"
                    };
                    self.update_receipt(
                        pending.outcome.receipt_id,
                        ActionReceiptStatus::Indeterminate,
                        node.value.clone(),
                        Some(reason.to_owned()),
                    );
                }
                (UiAction::Click | UiAction::ClickWithPayload { .. } | UiAction::ShowContextMenu, None) => self.update_receipt(
                    pending.outcome.receipt_id,
                    ActionReceiptStatus::Indeterminate,
                    None,
                    Some("click target disappeared before its effect could be observed".to_owned()),
                ),
                (UiAction::Focus | UiAction::Select | UiAction::Scroll, Some(node)) => {
                    self.update_receipt(
                        pending.outcome.receipt_id,
                        ActionReceiptStatus::Indeterminate,
                        node.value.clone(),
                        Some(
                            "no explicit focus, selection, or scroll predicate is exposed for post-render acknowledgement"
                                .to_owned(),
                        ),
                    );
                }
                (UiAction::Focus | UiAction::Select | UiAction::Scroll, None) => self
                    .update_receipt(
                        pending.outcome.receipt_id,
                        ActionReceiptStatus::Indeterminate,
                        None,
                        Some("target disappeared before its effect could be observed".to_owned()),
                    ),
            }
        }
    }

    pub fn receipts(&mut self) -> Vec<ActionReceipt> {
        self.expire_stale_actions();
        self.receipts.iter().cloned().collect()
    }

    #[doc(hidden)]
    pub fn cancel_pending_actions(&mut self) {
        let ids: Vec<_> = self.queue.iter().chain(self.in_flight.iter())
            .map(|pending| pending.outcome.receipt_id).collect();
        for id in ids {
            self.update_receipt(id, ActionReceiptStatus::Indeterminate, None,
                Some("action channel session ended before acknowledgement".to_owned()));
        }
        self.queue.clear();
        self.in_flight.clear();
        for (_, ticket) in self.handler_tickets.drain() {
            ticket.release();
        }
    }

    #[doc(hidden)]
    pub fn update_receipt(
        &mut self,
        receipt_id: u64,
        status: ActionReceiptStatus,
        observed_value: Option<String>,
        rejection: Option<String>,
    ) {
        let terminal = !matches!(status, ActionReceiptStatus::Queued | ActionReceiptStatus::Dispatched);
        if terminal {
            if let Some(ticket) = self.handler_tickets.remove(&receipt_id) {
                ticket.release();
            }
        }
        if let Some(receipt) = self
            .receipts
            .iter_mut()
            .find(|receipt| receipt.receipt_id == receipt_id)
        {
            if !matches!(receipt.status, ActionReceiptStatus::Queued | ActionReceiptStatus::Dispatched) {
                return;
            }
            receipt.status = status;
            receipt.observed_value = if is_sensitive_author_id(&receipt.target) {
                None
            } else { observed_value };
            receipt.rejection = if is_sensitive_author_id(&receipt.target) {
                rejection.map(|_| "secret input action was not acknowledged".to_owned())
            } else { rejection };
        }
    }

    #[doc(hidden)]
    pub fn update_receipt_generation(&mut self, receipt_id: u64, generation: &str) {
        if let Some(receipt) = self
            .receipts
            .iter_mut()
            .find(|receipt| receipt.receipt_id == receipt_id)
        {
            receipt.expected_generation = generation.to_owned();
        }
    }

    #[doc(hidden)]
    pub fn trim_receipts(&mut self) {
        const MAX_RECEIPTS: usize = 256;
        while self.receipts.len() > MAX_RECEIPTS {
            if self.receipts.front().is_some_and(|receipt| {
                matches!(
                    receipt.status,
                    ActionReceiptStatus::Queued | ActionReceiptStatus::Dispatched
                )
            }) {
                break;
            }
            if let Some(receipt) = self.receipts.pop_front() {
                if let Some(ticket) = self.handler_tickets.remove(&receipt.receipt_id) {
                    ticket.release();
                }
            }
        }
    }

    #[doc(hidden)]
    pub fn expire_stale_actions(&mut self) {
        let now = Instant::now();
        let mut expired = Vec::new();
        self.queue.retain(|pending| {
            let timed_out =
                now.saturating_duration_since(pending.enqueued_at) >= ACTION_LEASE_TIMEOUT;
            if timed_out {
                expired.push((pending.outcome.receipt_id, pending.enqueued_value.clone()));
            }
            !timed_out
        });
        self.in_flight.retain(|pending| {
            let timed_out =
                now.saturating_duration_since(pending.enqueued_at) >= ACTION_LEASE_TIMEOUT;
            if timed_out {
                expired.push((pending.outcome.receipt_id, pending.enqueued_value.clone()));
            }
            !timed_out
        });
        for (receipt_id, _enqueued_value) in expired {
            self.update_receipt(
                receipt_id,
                ActionReceiptStatus::Indeterminate,
                None,
                Some("action acknowledgement deadline elapsed; target lease released".to_owned()),
            );
        }
    }
}

impl<H: ActionHost> Drop for ActionChannel<H> {
    fn drop(&mut self) {
        for ticket in self.handler_tickets.values() {
            ticket.release();
        }
    }
}

#[doc(hidden)]
pub fn post_render_target_identity_matches(
    pending: &PendingAction,
    node: &UiTreeNode,
) -> bool {
    node.node_id == pending.outcome.request.target.0
        && node.role == pending.expected_role
        && !node.disabled
        && node
            .actions
            .iter()
            .any(|action| action == &pending.expected_action)
}

#[doc(hidden)]
pub enum ClickCompletionAcknowledgement {
    StillPending {
        observed_value: Option<String>,
    },
    Terminal {
        status: ActionReceiptStatus,
        observed_value: Option<String>,
        rejection: Option<String>,
    },
}

/// Name a missing completion token when the product published the typed MT-113 unavailable marker in
/// its place, so the receipt says WHICH field overran WHICH budget instead of the generic "malformed".
#[doc(hidden)]
pub fn unavailable_reason(observed: Option<&str>, fallback: &str) -> String {
    observed
        .and_then(parse_click_completion_unavailable)
        .map(|marker| {
            format!(
                "completion token unavailable: field `{}` is {} bytes, over its {}-byte budget (effect `{}`, generation {}); this control cannot be terminalised until its author_id is composed within budget",
                marker.field, marker.bytes, marker.budget, marker.effect, marker.generation
            )
        })
        .unwrap_or_else(|| fallback.to_owned())
}

#[doc(hidden)]
pub fn acknowledge_click_completion(
    pending: &PendingAction,
    snapshot: &UiTreeSnapshot,
) -> ClickCompletionAcknowledgement {
    let indeterminate =
        |observed_value: Option<String>, reason: &str| ClickCompletionAcknowledgement::Terminal {
            status: ActionReceiptStatus::Indeterminate,
            observed_value,
            rejection: Some(reason.to_owned()),
        };
    match pending
        .click_completion
        .as_ref()
        .expect("caller checks click-completion presence")
    {
        PendingClickCompletion::SameTarget { baseline } => {
            let Some(node) = snapshot.find_unique_by_author_id(&pending.author_id) else {
                return indeterminate(
                    None,
                    "same-target completion target disappeared before acknowledgement",
                );
            };
            let observed = node.value.clone();
            if !post_render_target_identity_matches(pending, node) {
                return indeterminate(
                    observed,
                    "same-target completion identity or action capability drifted",
                );
            }
            let Some(applied) = node.value.as_deref().and_then(parse_click_completion_token) else {
                let reason = unavailable_reason(
                    node.value.as_deref(),
                    "same-target completion token is malformed",
                );
                return indeterminate(observed, &reason);
            };
            let generation_matches = baseline
                .generation
                .checked_add(1)
                .is_some_and(|expected| applied.generation == expected);
            if baseline.state != ClickCompletionState::Pending
                && applied.valid_same_target()
                && applied.effect == baseline.effect
                && applied.context == baseline.context
                && generation_matches
            {
                match applied.state {
                    ClickCompletionState::Pending => ClickCompletionAcknowledgement::StillPending {
                        observed_value: observed,
                    },
                    ClickCompletionState::Applied => ClickCompletionAcknowledgement::Terminal {
                        status: ActionReceiptStatus::Applied,
                        observed_value: observed,
                        rejection: None,
                    },
                    ClickCompletionState::Failed => indeterminate(
                        observed,
                        "same-target completion cannot publish an observer failure",
                    ),
                    ClickCompletionState::Ready => indeterminate(
                        observed,
                        "same-target completion remained ready after dispatch",
                    ),
                }
            } else {
                indeterminate(
                    observed,
                    "same-target completion did not make the exact ready-to-applied generation transition",
                )
            }
        }
        PendingClickCompletion::Observer {
            declaration,
            observer_author_id,
            observer_node_id,
            observer_role,
            dispatch_validated,
            ..
        } => {
            if !dispatch_validated {
                return indeterminate(None, "observer identity/context was not valid at dispatch");
            }
            let Some(observer) = snapshot.find_unique_by_author_id(observer_author_id) else {
                return indeterminate(None, "observer disappeared before acknowledgement");
            };
            let observed = observer.value.clone();
            if observer.node_id != *observer_node_id || observer.role != *observer_role {
                return indeterminate(observed, "observer identity drifted before acknowledgement");
            }
            let Some(applied) = observer
                .value
                .as_deref()
                .and_then(parse_click_completion_token)
            else {
                let reason = unavailable_reason(
                    observer.value.as_deref(),
                    "observer completion token is malformed",
                );
                return indeterminate(observed, &reason);
            };
            let post_target = snapshot.find_unique_by_author_id(&pending.author_id);
            if declaration.persistent_target
                || (declaration.flexible_target && post_target.is_some())
            {
                let Some(post_target) = post_target else {
                    return indeterminate(
                        None,
                        "observer target disappeared before acknowledgement",
                    );
                };
                // Both persistent and flexible observer targets may be temporarily disabled while an
                // asynchronous mutation is pending. Presence + stable node/role is sufficient during
                // that non-terminal window; terminal flexible semantics remain strict below (Applied
                // requires absence, Failed requires a fully actionable present target).
                let pending_async_target_identity = applied.state == ClickCompletionState::Pending
                    && post_target.node_id == pending.outcome.request.target.0
                    && post_target.role == pending.expected_role
                    && (post_target.disabled
                        || post_target
                            .actions
                            .iter()
                            .any(|action| action == &pending.expected_action));
                if !pending_async_target_identity
                    && !post_render_target_identity_matches(pending, post_target)
                {
                    return indeterminate(
                        post_target.value.clone(),
                        "persistent observer target identity or action capability drifted",
                    );
                }
                let post_declaration = post_target
                    .value
                    .as_deref()
                    .and_then(parse_click_completion_token);
                let declaration_advanced = post_declaration.as_ref().is_some_and(|post| {
                    post.valid_observer_target_declaration()
                        && post.persistent_target == declaration.persistent_target
                        && post.flexible_target == declaration.flexible_target
                        && post.effect == declaration.effect
                        && post.context == declaration.context
                        && post.observer_author_id == declaration.observer_author_id
                        && post.semantic_value == declaration.semantic_value
                        && declaration
                            .generation
                            .checked_add(1)
                            .is_some_and(|generation| post.generation == generation)
                });
                if !declaration_advanced {
                    return indeterminate(
                        post_target.value.clone(),
                        "persistent observer target declaration did not make the exact generation transition",
                    );
                }
            } else if !declaration.flexible_target && post_target.is_some() {
                return indeterminate(
                    None,
                    "observer completion requires the transient click target to disappear",
                );
            }
            let generation_matches = declaration
                .generation
                .checked_add(1)
                .is_some_and(|expected| applied.generation == expected);
            if applied.valid_observer_state()
                && applied.effect == declaration.effect
                && applied.context == declaration.context
                && generation_matches
                && applied.pending_target.as_deref() == Some(pending.author_id.as_str())
                && applied.semantic_value == declaration.semantic_value
            {
                if declaration.flexible_target
                    && ((applied.state == ClickCompletionState::Applied && post_target.is_some())
                        || (applied.state == ClickCompletionState::Failed && post_target.is_none()))
                {
                    return indeterminate(
                        observed,
                        "flexible observer terminal state does not match Retry target presence",
                    );
                }
                match applied.state {
                    ClickCompletionState::Pending => ClickCompletionAcknowledgement::StillPending {
                        observed_value: observed,
                    },
                    ClickCompletionState::Applied => ClickCompletionAcknowledgement::Terminal {
                        status: ActionReceiptStatus::Applied,
                        observed_value: observed,
                        rejection: None,
                    },
                    ClickCompletionState::Failed => ClickCompletionAcknowledgement::Terminal {
                        status: ActionReceiptStatus::Rejected,
                        observed_value: observed,
                        rejection: applied.terminal_error.clone(),
                    },
                    ClickCompletionState::Ready => indeterminate(
                        observed,
                        "observer completion remained ready after dispatch",
                    ),
                }
            } else {
                indeterminate(
                    observed,
                    "observer completion did not match the exact effect/context/target/value generation transition",
                )
            }
        }
    }
}

#[doc(hidden)]
pub fn pending_click_completion(
    snapshot: &UiTreeSnapshot,
    target: &UiTreeNode,
    action: &UiAction,
) -> Option<PendingClickCompletion> {
    if !is_effect_activation(action) {
        return None;
    }
    let token = parse_click_completion_token(target.value.as_deref()?)?;
    let context_menu_effect = token.effect == "pane-header-context-menu";
    if matches!(action, UiAction::ShowContextMenu) != context_menu_effect {
        return None;
    }
    if token.valid_same_target() && token.state != ClickCompletionState::Pending {
        return Some(PendingClickCompletion::SameTarget { baseline: token });
    }
    if !token.valid_observer_target_declaration() {
        return None;
    }
    let observer_author_id = token.observer_author_id.clone()?;
    let observer = snapshot.find_unique_by_author_id(&observer_author_id)?;
    let observer_raw_baseline = observer.value.clone()?;
    let observer_token = parse_click_completion_token(&observer_raw_baseline)?;
    if !observer_token.valid_observer_state()
        || observer_token.state == ClickCompletionState::Pending
        || observer_token.effect != token.effect
        || observer_token.context != token.context
        || observer_token.generation != token.generation
    {
        return None;
    }
    Some(PendingClickCompletion::Observer {
        declaration: token,
        observer_author_id,
        observer_node_id: observer.node_id,
        observer_role: observer.role.clone(),
        observer_raw_baseline,
        dispatch_validated: false,
    })
}

#[doc(hidden)]
pub fn pending_set_value_completion(
    snapshot: &UiTreeSnapshot,
    target_author_id: &str,
    action: &UiAction,
) -> Option<PendingSetValueCompletion> {
    if !matches!(action, UiAction::SetValue { .. }) || is_sensitive_author_id(target_author_id) {
        return None;
    }
    let observer_author_id = set_value_completion_author_id(target_author_id);
    let observer = snapshot.find_unique_by_author_id(&observer_author_id)?;
    let observer_raw_baseline = observer.value.clone()?;
    let baseline = parse_set_value_completion(&observer_raw_baseline)?;
    if baseline.target != target_author_id {
        return None;
    }
    Some(PendingSetValueCompletion {
        baseline,
        observer_author_id,
        observer_node_id: observer.node_id,
        observer_role: observer.role.clone(),
        observer_raw_baseline,
        dispatch_validated: false,
    })
}

#[doc(hidden)]
pub enum SetValueCompletionAcknowledgement {
    StillPending {
        observed_value: Option<String>,
    },
    Terminal {
        status: ActionReceiptStatus,
        observed_value: Option<String>,
        rejection: Option<String>,
    },
}

#[doc(hidden)]
pub fn acknowledge_set_value_completion(
    pending: &PendingAction,
    snapshot: &UiTreeSnapshot,
) -> SetValueCompletionAcknowledgement {
    let completion = pending
        .set_value_completion
        .as_ref()
        .expect("caller checks SetValue completion presence");
    let UiAction::SetValue { text } = &pending.action else {
        unreachable!("SetValue completion is registered only for SetValue")
    };
    let terminal =
        |status, observed_value, rejection: &str| SetValueCompletionAcknowledgement::Terminal {
            status,
            observed_value,
            rejection: Some(rejection.to_owned()),
        };
    if !completion.dispatch_validated {
        return terminal(
            ActionReceiptStatus::Indeterminate,
            None,
            "SetValue completion observer changed before dispatch",
        );
    }
    let Some(target) = snapshot.find_unique_by_author_id(&pending.author_id) else {
        return terminal(
            ActionReceiptStatus::Rejected,
            None,
            "SetValue target disappeared before acknowledgement",
        );
    };
    if !post_render_target_identity_matches(pending, target) {
        return terminal(
            ActionReceiptStatus::Rejected,
            target.value.clone(),
            "SetValue target identity or action capability drifted",
        );
    }
    let Some(observer) = snapshot.find_unique_by_author_id(&completion.observer_author_id) else {
        return terminal(
            ActionReceiptStatus::Indeterminate,
            target.value.clone(),
            "SetValue completion observer disappeared before acknowledgement",
        );
    };
    if observer.node_id != completion.observer_node_id || observer.role != completion.observer_role
    {
        return terminal(
            ActionReceiptStatus::Indeterminate,
            target.value.clone(),
            "SetValue completion observer identity drifted",
        );
    }
    let Some(observed_completion) = observer
        .value
        .as_deref()
        .and_then(parse_set_value_completion)
    else {
        return terminal(
            ActionReceiptStatus::Indeterminate,
            target.value.clone(),
            "SetValue completion observer token is malformed",
        );
    };
    if observed_completion == completion.baseline {
        return SetValueCompletionAcknowledgement::StillPending {
            observed_value: target.value.clone(),
        };
    }
    let generation_matches = completion
        .baseline
        .generation
        .checked_add(1)
        .is_some_and(|generation| observed_completion.generation == generation);
    let requested_sha256 = set_value_sha256(text);
    let completion_value_matches = observed_completion.applied_byte_len == Some(text.len() as u64)
        && observed_completion.applied_sha256.as_deref() == Some(requested_sha256.as_str())
        && observed_completion
            .applied_value
            .as_deref()
            .is_none_or(|value| value == text);
    if observed_completion.target == pending.author_id
        && generation_matches
        && completion_value_matches
        && target.value.as_deref() == Some(text.as_str())
    {
        return SetValueCompletionAcknowledgement::Terminal {
            status: ActionReceiptStatus::Applied,
            observed_value: target.value.clone(),
            rejection: None,
        };
    }
    terminal(
        ActionReceiptStatus::Indeterminate,
        target.value.clone(),
        "SetValue completion did not make the exact target/generation/value transition",
    )
}

#[doc(hidden)]
pub fn is_effect_activation(action: &UiAction) -> bool {
    is_click_activation(action) || matches!(action, UiAction::ShowContextMenu)
}

#[doc(hidden)]
pub fn is_click_activation(action: &UiAction) -> bool {
    matches!(action, UiAction::Click | UiAction::ClickWithPayload { .. })
}

#[doc(hidden)]
pub fn observer_dispatch_identity_matches(
    snapshot: &UiTreeSnapshot,
    declaration: &ClickCompletionToken,
    observer_author_id: &str,
    observer_node_id: u64,
    observer_role: &str,
    observer_raw_baseline: &str,
) -> bool {
    let Some(observer) = snapshot.find_unique_by_author_id(observer_author_id) else {
        return false;
    };
    if observer.node_id != observer_node_id
        || observer.role != observer_role
        || observer.value.as_deref() != Some(observer_raw_baseline)
    {
        return false;
    }
    let Some(token) = observer
        .value
        .as_deref()
        .and_then(parse_click_completion_token)
    else {
        return false;
    };
    token.valid_observer_state()
        && token.state != ClickCompletionState::Pending
        && token.effect == declaration.effect
        && token.context == declaration.context
        && token.generation == declaration.generation
}

#[doc(hidden)]
pub fn revalidate_pending(
    pending: &mut PendingAction,
    snapshot: &UiTreeSnapshot,
) -> Result<(), String> {
    let node = snapshot
        .find_unique_by_author_id(&pending.author_id)
        .ok_or_else(|| "target disappeared or became ambiguous before dispatch".to_owned())?;
    if node.node_id != pending.outcome.request.target.0 {
        return Err("target NodeId changed before dispatch".to_owned());
    }
    if node.role != pending.expected_role {
        return Err("target role changed before dispatch".to_owned());
    }
    if node.disabled {
        return Err("target became disabled before dispatch".to_owned());
    }
    if !node
        .actions
        .iter()
        .any(|action| action == &pending.expected_action)
    {
        return Err("target no longer supports the requested action".to_owned());
    }
    if node.value != pending.enqueued_value {
        return Err("target value changed before dispatch".to_owned());
    }
    if let Some(PendingClickCompletion::Observer {
        declaration,
        observer_author_id,
        observer_node_id,
        observer_role,
        observer_raw_baseline,
        dispatch_validated,
    }) = &mut pending.click_completion
    {
        *dispatch_validated = observer_dispatch_identity_matches(
            snapshot,
            declaration,
            observer_author_id,
            *observer_node_id,
            observer_role,
            observer_raw_baseline,
        );
    }
    if let Some(completion) = &mut pending.set_value_completion {
        let observer = snapshot.find_unique_by_author_id(&completion.observer_author_id);
        completion.dispatch_validated = observer.is_some_and(|observer| {
            observer.node_id == completion.observer_node_id
                && observer.role == completion.observer_role
                && observer.value.as_deref() == Some(completion.observer_raw_baseline.as_str())
                && observer
                    .value
                    .as_deref()
                    .and_then(parse_set_value_completion)
                    .as_ref()
                    == Some(&completion.baseline)
        });
    }
    Ok(())
}

#[doc(hidden)]
pub fn validate_target_value<H: ActionHost>(
    author_id: &str,
    node: &UiTreeNode,
    action: &UiAction,
) -> Result<(), ActionError> {
    let UiAction::SetValue { text } = action else {
        return Ok(());
    };
    let invalid = |reason: &str| ActionError::InvalidValue {
        author_id: author_id.to_owned(),
        value: text.clone(),
        reason: reason.to_owned(),
    };
    let lower = text.trim().to_ascii_lowercase();
    match author_id {
        "settings-editor-font-size" => validate_number(text, 6.0, 48.0, false)
            .map_err(|_| invalid("expected a finite number in 6..=48"))?,
        "settings-editor-tab-size" => validate_number(text, 1.0, 16.0, true)
            .map_err(|_| invalid("expected an integer in 1..=16"))?,
        "settings-editor-wrap-column" => validate_number(text, 20.0, 400.0, true)
            .map_err(|_| invalid("expected an integer in 20..=400"))?,
        "settings-editor-line-height" => validate_number(text, 1.0, 2.0, false)
            .map_err(|_| invalid("expected a finite number in 1..=2"))?,
        "settings-editor-word-wrap"
            if !matches!(
                lower.as_str(),
                "off" | "on" | "viewport" | "on (viewport)" | "bounded" | "bounded column"
            ) =>
        {
            return Err(invalid("expected off, on, or bounded"))
        }
        "settings-editor-render-whitespace"
            if !matches!(lower.as_str(), "none" | "boundary" | "all") =>
        {
            return Err(invalid("expected none, boundary, or all"))
        }
        "settings-syntax-palette-mode"
            if !matches!(lower.as_str(), "muted" | "standard" | "custom") =>
        {
            return Err(invalid("expected muted, standard, or custom"))
        }
        _ if author_id.starts_with("settings-keybind-row-") => {
            H::validate_value(author_id, text).map_err(|reason| invalid(&reason))?;
        }
        _ if author_id.starts_with("settings-syntax-swatch-") && !valid_srgba(text) => {
            return Err(invalid(
                "expected #RRGGBB, #RRGGBBAA, or a JSON [r,g,b,a] byte array",
            ))
        }
        _ if author_id.starts_with("wiki.edit-area.") => {
            H::validate_value(author_id, text).map_err(|reason| invalid(&reason))?;
        }
        _ if matches!(node.role.as_str(), "SpinButton" | "Slider") => {
            text.parse::<f64>()
                .ok()
                .filter(|value| value.is_finite())
                .ok_or_else(|| ActionError::InvalidNumericValue {
                    author_id: author_id.to_owned(),
                    value: text.clone(),
                })?;
        }
        _ => {}
    }
    Ok(())
}

#[doc(hidden)]
pub fn validate_number(text: &str, min: f64, max: f64, integer: bool) -> Result<(), ()> {
    let value = text.parse::<f64>().map_err(|_| ())?;
    if !value.is_finite() || value < min || value > max || (integer && value.fract() != 0.0) {
        return Err(());
    }
    Ok(())
}

#[doc(hidden)]
pub fn valid_srgba(text: &str) -> bool {
    parse_srgba_channels(text).is_some()
}

#[doc(hidden)]
pub fn parse_srgba_channels(text: &str) -> Option<[u8; 4]> {
    let trimmed = text.trim();
    if let Some(hex) = trimmed.strip_prefix('#') {
        if !matches!(hex.len(), 6 | 8)
            || !hex.is_ascii()
            || !hex.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return None;
        }
        let byte = |start| u8::from_str_radix(hex.get(start..start + 2)?, 16).ok();
        return Some([
            byte(0)?,
            byte(2)?,
            byte(4)?,
            if hex.len() == 8 { byte(6)? } else { 255 },
        ]);
    }
    serde_json::from_str::<[u8; 4]>(trimmed).ok()
}

#[doc(hidden)]
pub fn observed_value_matches(author_id: &str, observed: &Option<String>, requested: &str) -> bool {
    let Some(observed) = observed.as_deref() else {
        return false;
    };
    let requested_lower = requested.trim().to_ascii_lowercase();
    match author_id {
        "settings-editor-word-wrap" => match requested_lower.as_str() {
            "off" => observed == "Off",
            "on" | "viewport" | "on (viewport)" => observed == "On (viewport)",
            "bounded" | "bounded column" => observed.starts_with("Bounded"),
            _ => false,
        },
        "settings-editor-render-whitespace" | "settings-syntax-palette-mode" => {
            observed.eq_ignore_ascii_case(&requested_lower)
        }
        _ if author_id.starts_with("settings-syntax-swatch-") => {
            parse_srgba_channels(observed) == parse_srgba_channels(requested)
        }
        _ if matches!(
            author_id,
            "settings-editor-font-size"
                | "settings-editor-tab-size"
                | "settings-editor-wrap-column"
                | "settings-editor-line-height"
        ) =>
        {
            let observed_number = observed
                .split_whitespace()
                .next()
                .and_then(|value| value.trim_end_matches(['×']).parse::<f64>().ok());
            let requested_number = requested.parse::<f64>().ok();
            matches!((observed_number, requested_number), (Some(a), Some(b)) if (a - b).abs() < 0.0001)
        }
        _ => observed == requested,
    }
}
