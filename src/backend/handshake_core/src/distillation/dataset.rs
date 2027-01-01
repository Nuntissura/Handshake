//! Dataset assembly for adapter training (Master Spec Section 9.1.3.2).
//!
//! Filters Skill Bank entries, scores them, and splits into new + replay
//! batches for distillation jobs.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::models::skill_bank::{ActorRole, QualityTag, SkillBankLogEntry};

use super::scoring::compute_data_trust_score;

/// Configuration for dataset assembly, stored in `distill_job.config_json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatasetConfig {
    /// Fraction of the budget allocated to new (recent) entries, e.g. 0.7.
    pub new_ratio: f64,
    /// Number of days defining the "recent" time window.
    pub recent_window_days: u32,
    /// Maximum total examples to include in the dataset.
    pub max_examples: usize,
    /// Minimum data_trust_score to be eligible.
    pub min_trust_score: f64,
    /// Task types considered code-related for candidate filtering.
    pub code_task_types: Vec<String>,
}

/// A row destined for the `distill_example` table.
#[derive(Debug, Clone, PartialEq)]
pub struct DistillExample {
    pub job_id: Uuid,
    pub log_entry_id: Uuid,
    pub role: ActorRole,
    pub is_replay: bool,
    pub sample_weight: f64,
}

/// Build a distill dataset from candidate Skill Bank entries.
///
/// Implements Section 9.1.3.2:
/// 1. Filter candidates: `quality_tag` in (Good, NeedsEdit), no secrets/PII,
///    task type in `code_task_types`.
/// 2. Compute `data_trust_score` for each; exclude below `min_trust_score`.
/// 3. Split into new batch (within `recent_window_days` of `now`) and replay
///    batch (older entries).
/// 4. Allocate budget per `new_ratio`, select highest-scoring entries from
///    each batch.
///
/// Returns `DistillExample` rows with `sample_weight = data_trust_score`.
pub fn build_distill_dataset(
    job_id: Uuid,
    target_role: ActorRole,
    config: &DatasetConfig,
    candidates: &[SkillBankLogEntry],
    now: DateTime<Utc>,
) -> Vec<DistillExample> {
    // 1) Filter: quality, privacy, task type
    let filtered = candidates.iter().filter(|e| {
        matches!(
            e.quality.quality_tag,
            QualityTag::Good | QualityTag::NeedsEdit
        ) && !e.privacy.contains_secrets
            && !e.privacy.pii_present
            && config.code_task_types.contains(&e.task.r#type)
    });

    // 2) Score and apply minimum threshold
    let mut scored: Vec<(&SkillBankLogEntry, f64)> = filtered
        .map(|e| (e, compute_data_trust_score(e)))
        .filter(|(_, score)| *score >= config.min_trust_score)
        .collect();

    // Stable sort by score descending for deterministic selection
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

    // 3) Split into new_batch (recent) and replay_batch (older)
    let cutoff = now - chrono::Duration::days(config.recent_window_days as i64);
    let (mut new_batch, mut replay_batch): (Vec<_>, Vec<_>) =
        scored.into_iter().partition(|(e, _)| e.timestamp >= cutoff);

    // Re-sort after partition (partition does not preserve order)
    new_batch.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    replay_batch.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

    // 4) Allocate budget
    let max = config.max_examples;
    let new_budget = ((max as f64) * config.new_ratio).ceil() as usize;
    let replay_budget = max.saturating_sub(new_budget);

    new_batch.truncate(new_budget);
    replay_batch.truncate(replay_budget);

    // Build output examples
    let mut examples = Vec::with_capacity(new_batch.len() + replay_batch.len());

    for (entry, score) in &new_batch {
        examples.push(DistillExample {
            job_id,
            log_entry_id: entry.log_id,
            role: target_role,
            is_replay: false,
            sample_weight: *score,
        });
    }
    for (entry, score) in &replay_batch {
        examples.push(DistillExample {
            job_id,
            log_entry_id: entry.log_id,
            role: target_role,
            is_replay: true,
            sample_weight: *score,
        });
    }

    examples
}
