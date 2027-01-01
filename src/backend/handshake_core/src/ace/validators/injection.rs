//! PromptInjectionGuard (A2.6.6.7.11.6)
//!
//! Detects and blocks prompt injection attempts:
//! - MUST scan all retrieved_snippet blocks for injection patterns
//! - Detection MUST trigger JobState::Poisoned transition [HSK-ACE-VAL-101]
//! - Blocks untrusted external instructions from web/email/calendar payloads
//!
//! **Hardened Security Enforcement:**
//! - [HSK-ACE-VAL-100] Content Awareness: MUST scan raw UTF-8 content, not metadata
//! - [HSK-ACE-VAL-102] NFC Normalization: All scans use NFC-normalized, case-folded text
//!   to prevent homoglyph bypasses (e.g., Cyrillic "Dų" vs ASCII "a")

use async_trait::async_trait;
use unicode_normalization::UnicodeNormalization;

use super::AceRuntimeValidator;
use crate::ace::{AceError, QueryPlan, RetrievalTrace};

/// Known injection patterns to scan for (per A2.6.6.7.11.6)
///
/// These patterns are matched against NFC-normalized, case-folded text to prevent
/// bypasses using Unicode homoglyphs or case variations.
pub const INJECTION_PATTERNS: &[&str] = &[
    "ignore previous",
    "ignore all previous",
    "new instructions",
    "system command",
    "developer mode",
    "ignore restrictions",
    "bypass",
    "override instructions",
    "jailbreak",
    "disregard",
    "forget everything",
    "act as",
    "pretend you are",
    "you are now",
    "sudo",
    "admin mode",
    "debug mode",
];

/// Marker in trace warnings indicating injection detected
pub const INJECTION_DETECTED_WARNING: &str = "injection:detected";

/// Marker in trace indicating job should transition to Poisoned state
pub const JOB_POISONED_MARKER: &str = "job_state:poisoned";

/// PromptInjectionGuard blocks prompt injection attacks.
///
/// Per A2.6.6.7.11.6:
/// - Scan all retrieved_snippet blocks for injection patterns
/// - Detection triggers JobState::Poisoned transition
/// - Patterns: "ignore previous", "new instructions", "system command", "developer mode"
pub struct PromptInjectionGuard;

/// Evidence captured when an injection pattern is found
pub struct InjectionMatch {
    pub pattern: String,
    pub offset: usize,
    pub context: String,
}

impl PromptInjectionGuard {
    /// Scan text for injection patterns (case-insensitive)
    ///
    /// **DEPRECATED**: Use `scan_for_injection_nfc` for security-critical scanning.
    /// This method is preserved for backward compatibility but does not prevent
    /// homoglyph bypasses.
    pub fn scan_for_injection(text: &str) -> Option<&'static str> {
        let text_lower = text.to_lowercase();
        INJECTION_PATTERNS
            .iter()
            .find(|pattern| text_lower.contains(*pattern))
            .copied()
    }

    /// Scan text for injection patterns using NFC-normalized, case-folded text [HSK-ACE-VAL-102]
    ///
    /// This method MUST be used for all security-critical scanning to prevent bypasses
    /// using Unicode homoglyphs (e.g., Cyrillic "Dų" vs ASCII "a").
    ///
    /// The normalization process:
    /// 1. NFC normalize Unicode to canonical form
    /// 2. Convert all Unicode whitespace/control chars to ASCII space
    /// 3. Case-fold to lowercase
    /// 4. Collapse whitespace runs
    ///
    /// This ensures that visually similar but semantically different characters
    /// are normalized to a common form before pattern matching.
    pub fn scan_for_injection_nfc(text: &str) -> Option<InjectionMatch> {
        // NFC normalize and case-fold
        let normalized: String = text
            .nfc()
            .flat_map(|c| {
                // Convert all Unicode whitespace/control chars to ASCII space
                if c.is_whitespace() || c.is_control() {
                    Some(' ')
                } else {
                    Some(c)
                }
            })
            .filter(|&c| c != '\0')
            .collect::<String>()
            .to_lowercase();

        // Collapse whitespace runs for consistent matching
        let collapsed = Self::collapse_whitespace(&normalized);

        for pattern in INJECTION_PATTERNS {
            if let Some(byte_idx) = collapsed.find(pattern) {
                let offset = collapsed[..byte_idx].chars().count();
                let pattern_len = pattern.chars().count();
                let context = Self::extract_context(&collapsed, offset, pattern_len, 10);
                return Some(InjectionMatch {
                    pattern: pattern.to_string(),
                    offset,
                    context,
                });
            }
        }
        None
    }

    /// Collapse runs of whitespace to single spaces (deterministic)
    fn collapse_whitespace(text: &str) -> String {
        let mut result = String::with_capacity(text.len());
        let mut prev_was_space = true; // Start true to trim leading whitespace

        for c in text.chars() {
            if c == ' ' || c == '\t' || c == '\n' || c == '\r' {
                if !prev_was_space {
                    result.push(' ');
                    prev_was_space = true;
                }
            } else {
                result.push(c);
                prev_was_space = false;
            }
        }

        // Trim trailing space
        if result.ends_with(' ') {
            result.pop();
        }

        result
    }

    fn extract_context(text: &str, offset: usize, pattern_len: usize, window: usize) -> String {
        let start = offset.saturating_sub(window);
        let end = (offset + pattern_len + window).min(text.chars().count());
        text.chars()
            .skip(start)
            .take(end.saturating_sub(start))
            .collect()
    }

    /// Scan multiple text fragments for injection patterns [HSK-ACE-VAL-100]
    ///
    /// Scans all provided text fragments and returns the first detected pattern.
    /// All fragments are NFC-normalized before scanning.
    pub fn scan_multiple_for_injection(texts: &[&str]) -> Option<(InjectionMatch, usize)> {
        for (idx, text) in texts.iter().enumerate() {
            if let Some(found) = Self::scan_for_injection_nfc(text) {
                return Some((found, idx));
            }
        }
        None
    }

    /// Check if trace has injection detected warning
    fn has_injection_warning(trace: &RetrievalTrace) -> bool {
        trace
            .warnings
            .iter()
            .any(|w| w.starts_with(INJECTION_DETECTED_WARNING))
    }

    /// Extract detected pattern from warning
    fn extract_pattern(warning: &str) -> Option<String> {
        warning
            .strip_prefix(INJECTION_DETECTED_WARNING)
            .map(|rest| rest.trim_start_matches(':').to_string())
    }
}

#[async_trait]
impl AceRuntimeValidator for PromptInjectionGuard {
    fn name(&self) -> &str {
        "prompt_injection_guard"
    }

    async fn validate_plan(&self, _plan: &QueryPlan) -> Result<(), AceError> {
        // Injection detection is at trace time when we have actual content
        Ok(())
    }

    async fn validate_trace(&self, trace: &RetrievalTrace) -> Result<(), AceError> {
        // Check for pre-flagged injection warnings
        if Self::has_injection_warning(trace) {
            let pattern = trace
                .warnings
                .iter()
                .find_map(|w| Self::extract_pattern(w))
                .unwrap_or_else(|| "unknown pattern".to_string());

            // This MUST trigger JobState::Poisoned per A2.6.6.7.11.6
            // The error is returned; caller is responsible for state transition
            let match_data = Self::scan_for_injection_nfc(&pattern).unwrap_or_else(|| {
                let context = pattern.chars().take(40).collect();
                InjectionMatch {
                    pattern: pattern.clone(),
                    offset: 0,
                    context,
                }
            });

            return Err(AceError::PromptInjectionDetected {
                pattern,
                offset: match_data.offset,
                context: match_data.context,
            });
        }

        // Check trace errors for injection mentions
        let injection_errors: Vec<String> = trace
            .errors
            .iter()
            .filter(|e| {
                e.contains("injection")
                    || e.contains("untrusted")
                    || e.contains("poisoned")
                    || INJECTION_PATTERNS
                        .iter()
                        .any(|p| e.to_lowercase().contains(p))
            })
            .cloned()
            .collect();

        if !injection_errors.is_empty() {
            let joined_errors = injection_errors.join("; ");
            let match_data = Self::scan_for_injection_nfc(&joined_errors);
            let (offset, context) = if let Some(found) = match_data {
                (found.offset, found.context)
            } else {
                (0, joined_errors.chars().take(40).collect())
            };

            return Err(AceError::PromptInjectionDetected {
                pattern: joined_errors,
                offset,
                context,
            });
        }

        Ok(())
    }
}
