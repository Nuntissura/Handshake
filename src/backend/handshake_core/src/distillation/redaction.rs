//! PII and secret redaction for Skill Bank entries (Master Spec Section 9, §1.1.3).
//!
//! Scans text content in chat snapshots for secrets (API keys, high-entropy
//! tokens, .env patterns) and PII (emails, phone numbers), replaces detected
//! spans with typed placeholders, and sets privacy flags.

use regex::Regex;

use crate::models::skill_bank::{ChatSnapshot, Content, SkillBankLogEntry};

/// Result of redacting a [`SkillBankLogEntry`].
#[derive(Debug, Clone)]
pub struct RedactionResult {
    /// The entry with sensitive spans replaced by placeholders.
    pub redacted_entry: SkillBankLogEntry,
    /// Whether any secret-like patterns were detected.
    pub secrets_found: bool,
    /// Whether any PII patterns were detected.
    pub pii_found: bool,
}

/// Placeholder tokens inserted in place of redacted content.
const SECRET_PLACEHOLDER: &str = "[REDACTED_SECRET]";
const EMAIL_PLACEHOLDER: &str = "[REDACTED_EMAIL]";
const PHONE_PLACEHOLDER: &str = "[REDACTED_PHONE]";
const IBAN_PLACEHOLDER: &str = "[REDACTED_IBAN]";
const ENV_PLACEHOLDER: &str = "[REDACTED_ENV]";

/// Scan and redact a [`SkillBankLogEntry`] before persistence or training.
///
/// Applies a chain of cheap regex detectors:
/// - API key / secret patterns (Bearer tokens, AWS keys, generic API keys)
/// - `.env`-style `KEY=value` patterns for known secret variable names
/// - High-entropy hex/base64 tokens (>= 32 chars)
/// - Email addresses
/// - Phone numbers (international and US formats)
///
/// Detected spans are replaced with typed placeholders and the entry's
/// privacy flags (`contains_secrets`, `pii_present`, `redaction_applied`)
/// are set accordingly.
pub fn redact_entry(raw_entry: &SkillBankLogEntry) -> RedactionResult {
    let mut entry = raw_entry.clone();
    let mut secrets_found = false;
    let mut pii_found = false;

    let redact_text = |text: &str, secrets: &mut bool, pii: &mut bool| -> String {
        let mut result = text.to_string();

        // .env-style patterns for known secret variable names (most specific, run first)
        let env_re = Regex::new(
            r"(?i)(DATABASE_URL|DB_PASSWORD|SECRET_KEY|PRIVATE_KEY|AWS_SECRET_ACCESS_KEY|OPENAI_API_KEY|ANTHROPIC_API_KEY)\s*=\s*\S+",
        )
        .unwrap();
        if env_re.is_match(&result) {
            *secrets = true;
            result = env_re.replace_all(&result, ENV_PLACEHOLDER).to_string();
        }

        // API key / Bearer token patterns
        let bearer_re = Regex::new(r"(?i)Bearer\s+[A-Za-z0-9\-._~+/]+=*").unwrap();
        if bearer_re.is_match(&result) {
            *secrets = true;
            result = bearer_re
                .replace_all(&result, SECRET_PLACEHOLDER)
                .to_string();
        }

        // AWS-style access keys (AKIA...)
        let aws_re = Regex::new(r"AKIA[0-9A-Z]{16}").unwrap();
        if aws_re.is_match(&result) {
            *secrets = true;
            result = aws_re.replace_all(&result, SECRET_PLACEHOLDER).to_string();
        }

        // Generic API key patterns (api_key=..., apikey:..., etc.)
        let api_key_re =
            Regex::new(r"(?i)(api[_-]?key|api[_-]?secret|token|password|secret)\s*[=:]\s*\S+")
                .unwrap();
        if api_key_re.is_match(&result) {
            *secrets = true;
            result = api_key_re
                .replace_all(&result, SECRET_PLACEHOLDER)
                .to_string();
        }

        // High-entropy hex strings (>= 32 hex chars)
        let hex_re = Regex::new(r"\b[0-9a-fA-F]{32,}\b").unwrap();
        if hex_re.is_match(&result) {
            *secrets = true;
            result = hex_re.replace_all(&result, SECRET_PLACEHOLDER).to_string();
        }

        // High-entropy base64 tokens (>= 32 base64 chars, optionally padded).
        // Guard rejects natural-language identifiers via two paths:
        //   A. If the match contains a digit, +, or / → structurally non-prose.
        //   B. If pure-alpha, require:
        //      1. Case balance: uppercase ratio 0.40–0.60.
        //      2. Low identifier score: avg_run + 3 × vowel_ratio < 3.5.
        //         CamelCase identifiers score high because they have BOTH long
        //         same-case runs from acronyms (avg_run ≥ 2.9) AND vowels from
        //         English words (~35%). Random base64 can spike on ONE axis
        //         (high avg_run OR high vowels) but not both simultaneously —
        //         expected score ≈ 2.0 + 3×0.19 = 2.58, std ≈ 0.35.
        // Then: distinct-character ratio ≥ 0.55 filters low-diversity strings.
        let base64_re = Regex::new(r"\b[A-Za-z0-9+/]{32,}={0,2}").unwrap();
        {
            let mut new_result = String::new();
            let mut last_end = 0;
            let mut any_replaced = false;
            for m in base64_re.find_iter(&result) {
                new_result.push_str(&result[last_end..m.start()]);
                let stripped = m.as_str().trim_end_matches('=');
                let has_non_alpha = stripped
                    .bytes()
                    .any(|b| b.is_ascii_digit() || b == b'+' || b == b'/');
                let looks_random = if has_non_alpha {
                    true
                } else {
                    let upper = stripped.bytes().filter(|b| b.is_ascii_uppercase()).count();
                    let alpha = stripped.bytes().filter(|b| b.is_ascii_alphabetic()).count();
                    let upper_ratio = upper as f64 / alpha as f64;
                    let bytes: Vec<u8> = stripped.bytes().collect();
                    let mut runs = 1u32;
                    for i in 1..bytes.len() {
                        if bytes[i - 1].is_ascii_uppercase() != bytes[i].is_ascii_uppercase() {
                            runs += 1;
                        }
                    }
                    let avg_run = bytes.len() as f64 / runs as f64;
                    let vowels = stripped
                        .bytes()
                        .filter(|b| {
                            matches!(
                                b,
                                b'a' | b'e' | b'i' | b'o' | b'u' | b'A' | b'E' | b'I' | b'O' | b'U'
                            )
                        })
                        .count();
                    let vowel_ratio = vowels as f64 / stripped.len() as f64;
                    let ident_score = avg_run + 3.0 * vowel_ratio;
                    (0.40..=0.60).contains(&upper_ratio) && ident_score < 3.5
                };
                let len = stripped.len() as f64;
                let mut seen = [false; 256];
                for b in stripped.bytes() {
                    seen[b as usize] = true;
                }
                let distinct = seen.iter().filter(|&&v| v).count() as f64;
                let ratio = distinct / len;
                if looks_random && ratio >= 0.55 {
                    new_result.push_str(SECRET_PLACEHOLDER);
                    any_replaced = true;
                } else {
                    new_result.push_str(m.as_str());
                }
                last_end = m.end();
            }
            if any_replaced {
                new_result.push_str(&result[last_end..]);
                *secrets = true;
                result = new_result;
            }
        }

        // Email addresses
        let email_re = Regex::new(r"[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}").unwrap();
        if email_re.is_match(&result) {
            *pii = true;
            result = email_re.replace_all(&result, EMAIL_PLACEHOLDER).to_string();
        }

        // IBAN (International Bank Account Number) — must run before phone
        // to prevent phone regex from consuming digit sequences within IBANs
        let iban_re = Regex::new(
            r"(?i)\b[A-Z]{2}\d{2}[\s]?[A-Z0-9]{4}[\s]?(?:[A-Z0-9]{4}[\s]?){2,7}[A-Z0-9]{1,4}\b",
        )
        .unwrap();
        if iban_re.is_match(&result) {
            *pii = true;
            result = iban_re.replace_all(&result, IBAN_PLACEHOLDER).to_string();
        }

        // Phone numbers (international and US formats)
        let phone_re =
            Regex::new(r"(\+\d{1,3}[-.\s]?)?\(?\d{3}\)?[-.\s]?\d{3}[-.\s]?\d{4}").unwrap();
        if phone_re.is_match(&result) {
            *pii = true;
            result = phone_re.replace_all(&result, PHONE_PLACEHOLDER).to_string();
        }

        result
    };

    let redact_content = |content: &mut Content, secrets: &mut bool, pii: &mut bool| match content {
        Content::Plain(ref mut text) => {
            *text = redact_text(text, secrets, pii);
        }
        Content::Segments(ref mut segments) => {
            for seg in segments.iter_mut() {
                seg.text = redact_text(&seg.text, secrets, pii);
                if let Some(ref fp) = seg.file_path {
                    let redacted = redact_text(fp, secrets, pii);
                    seg.file_path = Some(redacted);
                }
            }
        }
    };

    // Recursively redact string values inside serde_json::Value trees.
    fn redact_json_value(
        val: &serde_json::Value,
        redact_text: &dyn Fn(&str, &mut bool, &mut bool) -> String,
        secrets: &mut bool,
        pii: &mut bool,
    ) -> serde_json::Value {
        match val {
            serde_json::Value::String(s) => serde_json::Value::String(redact_text(s, secrets, pii)),
            serde_json::Value::Array(arr) => serde_json::Value::Array(
                arr.iter()
                    .map(|v| redact_json_value(v, redact_text, secrets, pii))
                    .collect(),
            ),
            serde_json::Value::Object(map) => {
                let mut out = serde_json::Map::new();
                for (k, v) in map {
                    out.insert(k.clone(), redact_json_value(v, redact_text, secrets, pii));
                }
                serde_json::Value::Object(out)
            }
            other => other.clone(),
        }
    }

    let redact_snapshot = |snapshot: &mut ChatSnapshot, secrets: &mut bool, pii: &mut bool| {
        for msg in snapshot.messages.iter_mut() {
            redact_content(&mut msg.content, secrets, pii);
            let redacted_meta: std::collections::HashMap<String, serde_json::Value> = msg
                .metadata
                .iter()
                .map(|(k, v)| (k.clone(), redact_json_value(v, &redact_text, secrets, pii)))
                .collect();
            msg.metadata = redacted_meta;
        }
    };

    redact_snapshot(
        &mut entry.snapshots_input,
        &mut secrets_found,
        &mut pii_found,
    );
    redact_snapshot(
        &mut entry.snapshots_output_raw,
        &mut secrets_found,
        &mut pii_found,
    );
    if let Some(ref mut final_snap) = entry.snapshots_output_final {
        redact_snapshot(final_snap, &mut secrets_found, &mut pii_found);
    }

    // Scan context_refs.files[].path for PII leakage in provenance paths
    for file_ref in entry.context_refs.files.iter_mut() {
        file_ref.path = redact_text(&file_ref.path, &mut secrets_found, &mut pii_found);
    }

    // Also scan request_summary
    if let Some(ref summary) = entry.task.request_summary {
        let redacted = redact_text(summary, &mut secrets_found, &mut pii_found);
        entry.task.request_summary = Some(redacted);
    }

    // Scan edit_summary in UserEditStats
    if let Some(ref summary) = entry.quality.user_edit_stats.edit_summary {
        let redacted = redact_text(summary, &mut secrets_found, &mut pii_found);
        entry.quality.user_edit_stats.edit_summary = Some(redacted);
    }

    // Set privacy flags
    entry.privacy.contains_secrets = secrets_found;
    entry.privacy.pii_present = pii_found;
    entry.privacy.redaction_applied = secrets_found || pii_found;

    RedactionResult {
        redacted_entry: entry,
        secrets_found,
        pii_found,
    }
}
