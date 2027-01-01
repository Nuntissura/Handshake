//! Data trust scoring for Skill Bank entries (Master Spec Section 9.1.3.1).
//!
//! Computes a [0.0, 1.0] suitability score for training data selection.

use crate::models::skill_bank::{QualityTag, SkillBankLogEntry, ThumbValue};

/// Compute the data trust score for a Skill Bank log entry.
///
/// Returns a score in `[0.0, 1.0]` indicating suitability for training.
///
/// Hard excludes (returns 0.0):
/// - `contains_secrets` or `pii_present`
/// - `quality_tag == Bad`
/// - `compile_success` is explicitly `false`
/// - `tests_failed > 0` where tests exist
///
/// Soft scoring components:
/// - +0.4 if `quality_tag == Good`
/// - +0.2 if `thumb == Up`
/// - +0.2 * test_pass_ratio (when tests exist)
/// - +0.1 if no security flags
/// - +0.2 * (reasoning_score - 0.5) if present
/// - +0.2 * (factuality_score - 0.5) if present
/// - +0.05 * (style_score - 0.5) if present
/// - -0.1 if output < 128 chars but `thumb == Up`
///
/// Final value is clamped to `[0.0, 1.0]`.
pub fn compute_data_trust_score(entry: &SkillBankLogEntry) -> f64 {
    let privacy = &entry.privacy;
    let quality = &entry.quality;
    let auto_eval = &quality.auto_eval;
    let telemetry = &entry.telemetry;

    // Hard excludes
    if privacy.contains_secrets || privacy.pii_present {
        return 0.0;
    }
    if quality.quality_tag == QualityTag::Bad {
        return 0.0;
    }
    if auto_eval.compile_success == Some(false) {
        return 0.0;
    }
    let total_tests = auto_eval.tests_passed + auto_eval.tests_failed;
    if auto_eval.tests_failed > 0 && total_tests > 0 {
        return 0.0;
    }

    // Soft scoring
    let mut score = 0.0_f64;

    if quality.quality_tag == QualityTag::Good {
        score += 0.4;
    }
    if quality.thumb == ThumbValue::Up {
        score += 0.2;
    }

    if total_tests > 0 {
        let test_ratio = auto_eval.tests_passed as f64 / total_tests as f64;
        score += 0.2 * test_ratio;
    }

    if auto_eval.security_flags.is_empty() {
        score += 0.1;
    }

    if let Some(reasoning) = auto_eval.reasoning_score {
        score += 0.2 * (reasoning - 0.5);
    }

    if let Some(factuality) = auto_eval.factuality_score {
        score += 0.2 * (factuality - 0.5);
    }

    if let Some(style) = auto_eval.style_score {
        score += 0.05 * (style - 0.5);
    }

    let output_len = telemetry.output_char_len.unwrap_or(0);
    if output_len < 128 && quality.thumb == ThumbValue::Up {
        score -= 0.1;
    }

    score.clamp(0.0, 1.0)
}
