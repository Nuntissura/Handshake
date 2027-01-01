//! Deterministic adapter selection with typed fallback evidence.
//!
//! `select_adapter(...)` picks an adapter from a registry given a tier
//! preference. When the preferred tier is UNSUPPORTED or BLOCKED, the selector
//! falls back to the next-best tier and records the fallback as a typed
//! `AdapterFallbackEvidenceV1` so audits and DCC can see the downgrade.
//!
//! Fallback chain:
//!   HardIsolation -> Process -> (none; return error)
//!   Wasm          -> Process -> (none; return error)
//!
//! Fallback is never silent: a non-empty `fallbacks` vec means the operator's
//! preferred tier was not available.

use serde::{Deserialize, Serialize};

use super::adapter::{AdapterError, AdapterIsolationTier, SandboxAdapter};
use super::hard_isolation::{HardIsolationAdapter, HardIsolationAvailability};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterFallbackEvidenceV1 {
    pub requested_tier: AdapterIsolationTier,
    pub fell_back_to_tier: AdapterIsolationTier,
    pub selected_adapter_id: String,
    pub availability_state: String,
    pub reason: String,
}

pub struct SelectionResult<'a> {
    pub adapter: &'a dyn SandboxAdapter,
    pub fallbacks: Vec<AdapterFallbackEvidenceV1>,
}

/// Pluggable registry view: hard-isolation adapters first (so the selector can
/// probe them), then process-tier adapters.
pub struct AdapterRegistryView<'a> {
    pub hard_isolation: Vec<&'a dyn HardIsolationAdapter>,
    pub process_tier: Vec<&'a dyn SandboxAdapter>,
    pub wasm: Vec<&'a dyn SandboxAdapter>,
}

impl<'a> AdapterRegistryView<'a> {
    pub fn empty() -> Self {
        Self {
            hard_isolation: Vec::new(),
            process_tier: Vec::new(),
            wasm: Vec::new(),
        }
    }
}

pub fn select_adapter<'a>(
    registry: &'a AdapterRegistryView<'a>,
    preferred: AdapterIsolationTier,
) -> Result<SelectionResult<'a>, AdapterError> {
    let mut fallbacks: Vec<AdapterFallbackEvidenceV1> = Vec::new();

    let try_process =
        || -> Option<&'a dyn SandboxAdapter> { registry.process_tier.first().copied() };
    let try_wasm = || -> Option<&'a dyn SandboxAdapter> { registry.wasm.first().copied() };

    let record_fallback = |fallbacks: &mut Vec<AdapterFallbackEvidenceV1>,
                           from: AdapterIsolationTier,
                           adapter: &dyn SandboxAdapter,
                           availability_state: String| {
        let to = adapter.kind().tier;
        let reason = match from {
            AdapterIsolationTier::HardIsolation => {
                "preferred HardIsolation tier was UNSUPPORTED/BLOCKED; falling back".to_string()
            }
            AdapterIsolationTier::Wasm => {
                "preferred Wasm tier had no available adapter; falling back to process".to_string()
            }
            AdapterIsolationTier::Process => "no fallback needed".to_string(),
        };
        fallbacks.push(AdapterFallbackEvidenceV1 {
            requested_tier: from,
            fell_back_to_tier: to,
            selected_adapter_id: adapter.kind().id,
            availability_state,
            reason,
        });
    };

    match preferred {
        AdapterIsolationTier::HardIsolation => {
            let hard_isolation_probes = probe_hard_isolation_once(registry);
            if let Some((a, _)) = hard_isolation_probes.iter().find(|(_, availability)| {
                matches!(availability, HardIsolationAvailability::Available { .. })
            }) {
                return Ok(SelectionResult {
                    adapter: a.as_sandbox_adapter(),
                    fallbacks,
                });
            }
            if let Some(a) = try_process() {
                record_fallback(
                    &mut fallbacks,
                    AdapterIsolationTier::HardIsolation,
                    a,
                    describe_hard_isolation_probes(&hard_isolation_probes),
                );
                return Ok(SelectionResult {
                    adapter: a,
                    fallbacks,
                });
            }
            Err(AdapterError::Unavailable(
                "no HardIsolation adapter available and no Process fallback registered".into(),
            ))
        }
        AdapterIsolationTier::Wasm => {
            if let Some(a) = try_wasm() {
                return Ok(SelectionResult {
                    adapter: a,
                    fallbacks,
                });
            }
            if let Some(a) = try_process() {
                record_fallback(
                    &mut fallbacks,
                    AdapterIsolationTier::Wasm,
                    a,
                    "no Wasm adapter registered".to_string(),
                );
                return Ok(SelectionResult {
                    adapter: a,
                    fallbacks,
                });
            }
            Err(AdapterError::Unavailable(
                "no Wasm adapter available and no Process fallback registered".into(),
            ))
        }
        AdapterIsolationTier::Process => match try_process() {
            Some(a) => Ok(SelectionResult {
                adapter: a,
                fallbacks,
            }),
            None => Err(AdapterError::Unavailable(
                "no Process-tier adapter registered".into(),
            )),
        },
    }
}

fn probe_hard_isolation_once<'a>(
    registry: &'a AdapterRegistryView<'a>,
) -> Vec<(&'a dyn HardIsolationAdapter, HardIsolationAvailability)> {
    registry
        .hard_isolation
        .iter()
        .map(|adapter| (*adapter, adapter.probe_availability()))
        .collect()
}

fn describe_hard_isolation_probes(
    probes: &[(&dyn HardIsolationAdapter, HardIsolationAvailability)],
) -> String {
    if probes.is_empty() {
        return "no HardIsolation adapters registered".to_string();
    }
    probes
        .iter()
        .map(|(adapter, availability)| {
            format!("{}={}", adapter.kind().id, availability.short_label())
        })
        .collect::<Vec<_>>()
        .join(",")
}
