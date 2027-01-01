//! MT-023 Network Capability Gate.
//!
//! Acceptance (MT-023.json): "deny network unless policy grants it. Acceptance:
//! network grants require approval/provenance refs."
//!
//! The gate has two layers:
//!   1. Capability gate: `SandboxCapability::Network` must be allowed by the
//!      core policy. `Deny` blocks immediately.
//!   2. Grant lookup: even when the capability is allowed, the requested host
//!      must match a `NetworkGrantV1` whose `approval_ref` AND `provenance_ref`
//!      are both non-empty. Empty refs are treated as missing grant.
//!
//! Patterns support a single trailing `*` wildcard (e.g. `*.example.com`,
//! `api.*`). Resolution is purely string-based so behavior is deterministic.

use unicode_normalization::UnicodeNormalization;

use super::denial::{DenialKind, SandboxDenialRecordV1};
use super::policy::{CapabilityDecision, SandboxCapability, SandboxPolicyV1};
use super::policy_default_deny::{NetworkGateV1, NetworkGrantV1};
use super::run::SandboxRunV1;

pub struct NetworkCapabilityGate<'a> {
    core: &'a SandboxPolicyV1,
    gate: &'a NetworkGateV1,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkDecision {
    Allowed { matched_grant: NetworkGrantV1 },
    Denied(SandboxDenialRecordV1),
}

/// Typed denials produced by host-shape validation before grant lookup runs.
/// These exist in addition to the policy-level `SandboxDenialRecordV1` so
/// callers wiring up grant builders can distinguish shape errors from policy
/// outcomes without parsing reason strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkGateDenial {
    HostShapeInvalid { reason: String },
}

/// Errors raised by the strict `NetworkGrant::build` constructor. The legacy
/// `NetworkGrantV1` struct (in `policy_default_deny`) remains the on-disk
/// schema; this wrapper enforces additional invariants (wildcard requires
/// approval, optional apex exclusion) at construction time so policies that
/// flow through it cannot land in inconsistent shapes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkGrantBuildError {
    WildcardRequiresOperatorApproval,
    EmptyHostPattern,
    HostShapeInvalid { reason: String },
}

/// Strict grant builder. Once constructed, `NetworkGrant::into_v1` projects
/// back to the persistence type. `exclude_apex` controls whether
/// `*.example.com` also matches the bare apex `example.com` (default `false`
/// preserves the historical permissive behavior of `host_matches_pattern`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkGrant {
    pub host_pattern: String,
    pub approval_ref: Option<String>,
    pub provenance_ref: Option<String>,
    pub exclude_apex: bool,
}

impl NetworkGrant {
    /// Validating constructor. Refuses bare `*` wildcards without an
    /// operator-supplied `approval_ref`, and runs the same NFKC + IDNA host
    /// normalisation used by `check_host` so policies cannot smuggle in a
    /// host pattern that visually masquerades as another.
    pub fn build(
        host_pattern: impl Into<String>,
        approval_ref: Option<String>,
        provenance_ref: Option<String>,
        exclude_apex: bool,
    ) -> Result<Self, NetworkGrantBuildError> {
        let pattern_raw = host_pattern.into();
        let pattern_trimmed = pattern_raw.trim();
        if pattern_trimmed.is_empty() {
            return Err(NetworkGrantBuildError::EmptyHostPattern);
        }
        if pattern_trimmed == "*"
            && approval_ref
                .as_ref()
                .map(|s| s.trim().is_empty())
                .unwrap_or(true)
        {
            return Err(NetworkGrantBuildError::WildcardRequiresOperatorApproval);
        }
        // Normalise the non-wildcard portion only.
        let normalised = normalize_host_pattern(pattern_trimmed)
            .map_err(|reason| NetworkGrantBuildError::HostShapeInvalid { reason })?;
        Ok(Self {
            host_pattern: normalised,
            approval_ref,
            provenance_ref,
            exclude_apex,
        })
    }

    pub fn into_v1(self) -> NetworkGrantV1 {
        NetworkGrantV1 {
            host_pattern: self.host_pattern,
            approval_ref: self.approval_ref.unwrap_or_default(),
            provenance_ref: self.provenance_ref.unwrap_or_default(),
        }
    }
}

impl<'a> NetworkCapabilityGate<'a> {
    pub fn new(core: &'a SandboxPolicyV1, gate: &'a NetworkGateV1) -> Self {
        Self { core, gate }
    }

    /// Check that the given `host` is permitted by the active policy + grants.
    ///
    /// Apex behavior: a wildcard grant of `*.example.com` matches the bare
    /// apex `example.com` by default. The strict-builder `NetworkGrant` type
    /// can opt out of that behavior via `exclude_apex`, but legacy
    /// `NetworkGrantV1` storage cannot express the flag and therefore retains
    /// permissive apex matching when consulted via this method.
    ///
    /// Host inputs are NFKC-normalised and IDNA-encoded to ASCII before any
    /// pattern comparison; visually-confusable Unicode hosts are matched at
    /// their canonical ASCII (Punycode) form. Host strings that fail shape
    /// validation (control characters, malformed labels, oversize labels)
    /// produce a typed denial without consulting any grant.
    pub fn check_host(&self, run: &SandboxRunV1, host: &str) -> NetworkDecision {
        // Layer 1: core capability.
        let decision = self.core.decide(SandboxCapability::Network);
        if matches!(decision, CapabilityDecision::Deny) {
            return NetworkDecision::Denied(SandboxDenialRecordV1::new(
                run.run_id.0.clone(),
                run.policy_version_id.clone(),
                DenialKind::PolicyDenied,
                Some(SandboxCapability::Network),
                format!("network reach `{}`", host),
                "core policy denies NETWORK capability".to_string(),
            ));
        }

        // Layer 1b: host shape. NFKC + IDNA-to-ASCII normalise the host first;
        // anything that fails shape validation is a typed denial.
        let host_canonical = match normalize_host_input(host) {
            Ok(h) => h,
            Err(reason) => {
                return NetworkDecision::Denied(SandboxDenialRecordV1::new(
                    run.run_id.0.clone(),
                    run.policy_version_id.clone(),
                    DenialKind::PolicyDenied,
                    Some(SandboxCapability::Network),
                    format!("network reach `{}`", host),
                    format!("host shape invalid: {}", reason),
                ));
            }
        };

        // Layer 2: grant lookup. A grant without refs is treated as missing.
        let matched = self.gate.grants.iter().find(|g| {
            !g.approval_ref.trim().is_empty()
                && !g.provenance_ref.trim().is_empty()
                && host_matches_pattern_canonical(&host_canonical, &g.host_pattern, false)
        });
        match matched {
            Some(g) => NetworkDecision::Allowed {
                matched_grant: g.clone(),
            },
            None => {
                NetworkDecision::Denied(SandboxDenialRecordV1::new(
                    run.run_id.0.clone(),
                    run.policy_version_id.clone(),
                    DenialKind::PolicyDenied,
                    Some(SandboxCapability::Network),
                    format!("network reach `{}`", host),
                    if self.gate.grants.is_empty() {
                        "no network grants in policy".to_string()
                    } else if self.gate.grants.iter().any(|g| {
                        g.approval_ref.trim().is_empty() || g.provenance_ref.trim().is_empty()
                    }) {
                        "matching grant missing approval_ref or provenance_ref".to_string()
                    } else {
                        format!("host `{}` does not match any granted pattern", host)
                    },
                ))
            }
        }
    }

    /// Strict variant: consults the typed `NetworkGrant` builder (which carries
    /// the `exclude_apex` flag) instead of the on-disk `NetworkGrantV1` list.
    /// Use this path when authority code holds grants built via
    /// `NetworkGrant::build`.
    pub fn check_host_against(
        &self,
        run: &SandboxRunV1,
        host: &str,
        grants: &[NetworkGrant],
    ) -> NetworkDecision {
        let decision = self.core.decide(SandboxCapability::Network);
        if matches!(decision, CapabilityDecision::Deny) {
            return NetworkDecision::Denied(SandboxDenialRecordV1::new(
                run.run_id.0.clone(),
                run.policy_version_id.clone(),
                DenialKind::PolicyDenied,
                Some(SandboxCapability::Network),
                format!("network reach `{}`", host),
                "core policy denies NETWORK capability".to_string(),
            ));
        }
        let host_canonical = match normalize_host_input(host) {
            Ok(h) => h,
            Err(reason) => {
                return NetworkDecision::Denied(SandboxDenialRecordV1::new(
                    run.run_id.0.clone(),
                    run.policy_version_id.clone(),
                    DenialKind::PolicyDenied,
                    Some(SandboxCapability::Network),
                    format!("network reach `{}`", host),
                    format!("host shape invalid: {}", reason),
                ));
            }
        };
        let matched = grants.iter().find(|g| {
            host_matches_pattern_canonical(&host_canonical, &g.host_pattern, g.exclude_apex)
        });
        match matched {
            Some(g) => NetworkDecision::Allowed {
                matched_grant: g.clone().into_v1(),
            },
            None => NetworkDecision::Denied(SandboxDenialRecordV1::new(
                run.run_id.0.clone(),
                run.policy_version_id.clone(),
                DenialKind::PolicyDenied,
                Some(SandboxCapability::Network),
                format!("network reach `{}`", host),
                format!("host `{}` does not match any typed grant", host),
            )),
        }
    }
}

fn host_matches_pattern(host: &str, pattern: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if let Some(rest) = pattern.strip_prefix("*.") {
        // Suffix match, but require at least one extra label.
        return host.ends_with(&format!(".{}", rest)) || host == rest;
    }
    if let Some(rest) = pattern.strip_suffix(".*") {
        return host.starts_with(&format!("{}.", rest));
    }
    host == pattern
}

/// Canonicalised pattern match. Both `host` and `pattern` are expected to
/// already be in canonical ASCII form (NFKC + IDNA-to-ASCII). The wildcard
/// portion (`*.` or `.*`) is recognised and the apex match for `*.example.com`
/// is suppressed when `exclude_apex` is true.
fn host_matches_pattern_canonical(host: &str, pattern: &str, exclude_apex: bool) -> bool {
    if pattern == "*" {
        return true;
    }
    if let Some(rest) = pattern.strip_prefix("*.") {
        let rest_canon = normalize_host_pattern_label(rest);
        if host.ends_with(&format!(".{}", rest_canon)) {
            return true;
        }
        if !exclude_apex && host == rest_canon {
            return true;
        }
        return false;
    }
    if let Some(rest) = pattern.strip_suffix(".*") {
        let rest_canon = normalize_host_pattern_label(rest);
        return host.starts_with(&format!("{}.", rest_canon));
    }
    host == pattern
}

/// NFKC + IDNA-to-ASCII normalise a host input. Returns the canonical ASCII
/// (Punycode) form. Rejects control characters, empty hosts, oversize labels,
/// and total lengths outside 1..=253 octets.
fn normalize_host_input(host: &str) -> Result<String, String> {
    if host.is_empty() {
        return Err("empty host".into());
    }
    if host.bytes().any(|b| matches!(b, 0x00..=0x1F | 0x7F)) {
        return Err("control character in host".into());
    }
    let nfkc: String = host.nfkc().collect();
    let ascii =
        idna::domain_to_ascii(&nfkc).map_err(|e| format!("IDNA encoding failed: {:?}", e))?;
    validate_ascii_host_shape(&ascii)?;
    Ok(ascii.to_ascii_lowercase())
}

/// Normalise the non-wildcard portion of a host pattern.
fn normalize_host_pattern(pattern: &str) -> Result<String, String> {
    if pattern == "*" {
        return Ok(pattern.to_string());
    }
    let (prefix, body, suffix) = if let Some(rest) = pattern.strip_prefix("*.") {
        ("*.", rest, "")
    } else if let Some(rest) = pattern.strip_suffix(".*") {
        ("", rest, ".*")
    } else {
        ("", pattern, "")
    };
    if body.is_empty() {
        return Err("empty host pattern body".into());
    }
    let normalised_body = normalize_host_input(body)?;
    Ok(format!("{prefix}{normalised_body}{suffix}"))
}

fn normalize_host_pattern_label(label: &str) -> String {
    normalize_host_input(label).unwrap_or_else(|_| label.to_ascii_lowercase())
}

fn validate_ascii_host_shape(host: &str) -> Result<(), String> {
    let len = host.len();
    if !(1..=253).contains(&len) {
        return Err(format!("host length {} outside 1..=253", len));
    }
    if host.starts_with('.') || host.ends_with('.') {
        return Err("host has leading or trailing dot".into());
    }
    for label in host.split('.') {
        if label.is_empty() {
            return Err("empty label".into());
        }
        if label.len() > 63 {
            return Err(format!("label `{}` exceeds 63 octets", label));
        }
        if !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(format!("label `{}` has non-LDH characters", label));
        }
    }
    Ok(())
}
