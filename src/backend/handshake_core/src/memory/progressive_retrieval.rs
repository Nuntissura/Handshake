//! MT-161 (part 2): ProgressiveRetriever — Tiered retrieval pipeline with
//! graceful degradation under CPU/GPU load.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::capsule::DegradationTier;

/// Trait to expose runtime load pressure to the retriever. Production
/// wires to actual CPU/GPU metrics; tests inject a fixed value.
pub trait LoadSignal {
    fn current_pressure(&self) -> f64; // [0.0, 1.0]
}

/// Retrieval tier markers used in DegradationReport. The pipeline tries
/// each tier in order, skipping the latest under high pressure.
pub const TIER_FULL_TEXT: &str = "full_text";
pub const TIER_VECTOR: &str = "vector";
pub const TIER_GRAPH_EXPANSION: &str = "graph_expansion";
pub const TIER_RERANK: &str = "re_rank";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetrievedItem {
    pub item_id: String,
    pub score: f64,
    pub tier: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DegradationReport {
    pub tiers_completed: Vec<String>,
    pub tiers_skipped: Vec<String>,
    pub load_signal_at_start: f64,
    pub started_at_utc: DateTime<Utc>,
    pub total_duration_ms: u64,
    pub tier_chosen: DegradationTier,
}

#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum RetrievalError {
    #[error("all tiers failed; no items retrieved")]
    AllTiersFailed,
    #[error("retrieval tier {tier} failed: {message}")]
    TierFailed { tier: String, message: String },
}

/// Hook for one tier of the pipeline. Production wires each tier to a
/// real backend (BM25, vector search, graph traversal, re-ranker); tests
/// inject closures.
pub trait RetrievalTier {
    fn tier_name(&self) -> &'static str;
    fn execute(
        &self,
        query: &str,
        carry: &[RetrievedItem],
    ) -> Result<Vec<RetrievedItem>, RetrievalError>;
}

pub struct ProgressiveRetriever<'a> {
    pub full_text: &'a dyn RetrievalTier,
    pub vector: &'a dyn RetrievalTier,
    pub graph: &'a dyn RetrievalTier,
    pub rerank: &'a dyn RetrievalTier,
}

impl<'a> ProgressiveRetriever<'a> {
    pub fn new(
        full_text: &'a dyn RetrievalTier,
        vector: &'a dyn RetrievalTier,
        graph: &'a dyn RetrievalTier,
        rerank: &'a dyn RetrievalTier,
    ) -> Self {
        Self {
            full_text,
            vector,
            graph,
            rerank,
        }
    }

    pub fn retrieve_progressive(
        &self,
        query: &str,
        top_k: u32,
        tier_request: DegradationTier,
        load: &dyn LoadSignal,
    ) -> Result<(Vec<RetrievedItem>, DegradationReport), RetrievalError> {
        let pressure = load.current_pressure();
        let started_at_utc = Utc::now();
        let started = std::time::Instant::now();
        let mut completed: Vec<String> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();
        let mut carry: Vec<RetrievedItem> = Vec::new();

        // Tier policy:
        // - Strict: run only full_text + vector.
        // - Tiered: run all four if pressure < 0.6.
        // - Aggressive: run only full_text if pressure > 0.8; otherwise
        //   full_text + vector.
        let run_full_text = true; // always
        let (run_vector, run_graph, run_rerank) = match tier_request {
            DegradationTier::Strict => (true, false, false),
            DegradationTier::Tiered => {
                let allow_full = pressure < 0.6;
                (true, allow_full, allow_full)
            }
            DegradationTier::Aggressive => {
                let high_pressure = pressure > 0.8;
                (!high_pressure, false, false)
            }
        };

        if run_full_text {
            match self.full_text.execute(query, &carry) {
                Ok(items) => {
                    completed.push(self.full_text.tier_name().to_string());
                    carry = items;
                }
                Err(e) => {
                    skipped.push(self.full_text.tier_name().to_string());
                    // If even full_text fails we can't continue.
                    let _ = e;
                }
            }
        }
        if run_vector {
            match self.vector.execute(query, &carry) {
                Ok(items) => {
                    completed.push(self.vector.tier_name().to_string());
                    carry = items;
                }
                Err(_) => skipped.push(self.vector.tier_name().to_string()),
            }
        } else {
            skipped.push(self.vector.tier_name().to_string());
        }
        if run_graph {
            match self.graph.execute(query, &carry) {
                Ok(items) => {
                    completed.push(self.graph.tier_name().to_string());
                    carry = items;
                }
                Err(_) => skipped.push(self.graph.tier_name().to_string()),
            }
        } else {
            skipped.push(self.graph.tier_name().to_string());
        }
        if run_rerank {
            match self.rerank.execute(query, &carry) {
                Ok(items) => {
                    completed.push(self.rerank.tier_name().to_string());
                    carry = items;
                }
                Err(_) => skipped.push(self.rerank.tier_name().to_string()),
            }
        } else {
            skipped.push(self.rerank.tier_name().to_string());
        }

        if completed.is_empty() {
            return Err(RetrievalError::AllTiersFailed);
        }

        carry.truncate(top_k as usize);
        Ok((
            carry,
            DegradationReport {
                tiers_completed: completed,
                tiers_skipped: skipped,
                load_signal_at_start: pressure,
                started_at_utc,
                total_duration_ms: started.elapsed().as_millis() as u64,
                tier_chosen: tier_request,
            },
        ))
    }
}
