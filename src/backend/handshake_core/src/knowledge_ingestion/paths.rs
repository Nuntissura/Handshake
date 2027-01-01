//! MT-083 PathPortabilityNormalizer: one normalization gate every ingested
//! path passes before it may appear in durable records.
//!
//! Builds ON the storage-layer normalizer
//! (`storage::knowledge::normalize_repo_relative_path`, mirrored by the
//! `chk_*_path_portable` DB constraints) and strengthens it for ingestion
//! input, which can carry operator-pasted Windows paths and arbitrary
//! filenames:
//!
//! * forward slashes only; backslashes are separators, normalized to `/`
//! * no drive letters (`C:`), rooted paths (`/x`, `\x`), or UNC (`//server`,
//!   `\\?\C:\...`) — machine-local anchoring is runtime configuration, never
//!   stored authority ([GLOBAL-PORTABILITY])
//! * no `..` escapes; `.` segments and empty segments (`a//b`, `a/./b`)
//!   collapse away; a leading `./` is stripped
//! * Unicode NFC so `é` (composed) and `e\u{301}` (decomposed) address the
//!   SAME source row regardless of which filesystem produced the name
//! * no control characters / NUL
//! * Windows-interop hardening: reserved device names (`CON`, `NUL`,
//!   `COM1`…) and trailing dots/spaces in segments are rejected — such paths
//!   cannot round-trip through a Windows checkout
//!
//! The output is idempotent: `normalize(normalize(x)) == normalize(x)`.

use unicode_normalization::{is_nfc, UnicodeNormalization};

use super::{IngestionError, IngestionResult};

/// Windows reserved device names (case-insensitive, with or without
/// extension): files with these names break Windows checkouts.
const WINDOWS_RESERVED: &[&str] = &[
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

fn validation(detail: impl Into<String>) -> IngestionError {
    IngestionError::Validation(detail.into())
}

/// Normalize a candidate source-relative path for durable ingestion records.
///
/// Returns the canonical repo/root-relative POSIX form, or a typed
/// validation error naming the violated rule. The empty string (the root
/// itself) is NOT a valid source path — sources are files.
pub fn normalize_source_relative_path(input: &str) -> IngestionResult<String> {
    if input.trim() != input {
        return Err(validation(
            "path must not carry surrounding whitespace".to_string(),
        ));
    }
    if input.is_empty() {
        return Err(validation("source path must not be empty"));
    }
    if input.chars().any(|c| c.is_control()) {
        return Err(validation(
            "path must not contain control characters".to_string(),
        ));
    }

    // Separator normalization first so all later checks see POSIX form.
    let slashed = input.replace('\\', "/");

    // Machine-local authority rejections.
    if slashed.starts_with("//") {
        return Err(validation(format!(
            "UNC/network path authority is forbidden: {input}"
        )));
    }
    if slashed.starts_with('/') {
        return Err(validation(format!(
            "rooted path authority is forbidden, paths must be root-relative: {input}"
        )));
    }
    let mut chars = slashed.chars();
    if let (Some(first), Some(':')) = (chars.next(), chars.next()) {
        if first.is_ascii_alphabetic() {
            return Err(validation(format!(
                "drive-letter path authority is forbidden: {input}"
            )));
        }
    }
    if slashed.contains(':') {
        // Also catches `\\?\C:\...` after separator normalization and NTFS
        // alternate data stream syntax (`file.txt:stream`).
        return Err(validation(format!(
            "':' is not portable in relative paths: {input}"
        )));
    }

    // Segment-wise normalization: drop `.` and empty segments, reject `..`,
    // reject Windows-breaking segment shapes.
    let mut segments: Vec<&str> = Vec::new();
    for segment in slashed.split('/') {
        match segment {
            "" | "." => continue,
            ".." => {
                return Err(validation(format!(
                    "parent-directory escape is forbidden: {input}"
                )))
            }
            _ => {
                if segment.ends_with('.') || segment.ends_with(' ') {
                    return Err(validation(format!(
                        "segment '{segment}' ends with a dot/space and cannot round-trip on Windows"
                    )));
                }
                let stem = segment.split('.').next().unwrap_or(segment);
                if WINDOWS_RESERVED.contains(&stem.to_ascii_lowercase().as_str()) {
                    return Err(validation(format!(
                        "segment '{segment}' is a reserved Windows device name"
                    )));
                }
                segments.push(segment);
            }
        }
    }
    if segments.is_empty() {
        return Err(validation(format!("path normalizes to nothing: {input}")));
    }

    let joined = segments.join("/");
    // Unicode NFC: one canonical byte form per visible name.
    let normalized = if is_nfc(&joined) {
        joined
    } else {
        joined.nfc().collect::<String>()
    };
    Ok(normalized)
}
