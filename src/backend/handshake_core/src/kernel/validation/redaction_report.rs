//! MT-039: Redaction report.
//!
//! Acceptance: default export is redacted and denied artifacts are listed.
//! `RedactionReport` is an exportable companion to the artifact bundle that
//! enumerates which artifacts were redacted (kept out of the export) and why.
//! It is classified as `Kb003ArtifactClass::RedactionNote` whose taxonomy
//! row has `exportable_by_default = false`; the report itself is what
//! operators consult to know what was withheld.

use serde::{Deserialize, Serialize};

use crate::kernel::kb003_artifact_classes::{Kb003ArtifactClass, metadata_for};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactionEntry {
    pub artifact_ref: String,
    pub artifact_class: Kb003ArtifactClass,
    pub reason: String,
}

impl RedactionEntry {
    pub fn new(
        artifact_ref: impl Into<String>,
        artifact_class: Kb003ArtifactClass,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            artifact_ref: artifact_ref.into(),
            artifact_class,
            reason: reason.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactionReport {
    pub artifact_class: Kb003ArtifactClass,
    pub entries: Vec<RedactionEntry>,
}

impl RedactionReport {
    /// Build a redaction report. Any artifact whose taxonomy row sets
    /// `exportable_by_default = false` and which is therefore withheld from
    /// the default export should be listed here with a typed reason.
    pub fn new(entries: Vec<RedactionEntry>) -> Self {
        Self {
            artifact_class: Kb003ArtifactClass::RedactionNote,
            entries,
        }
    }

    /// Filter a candidate export list against the default exportability
    /// policy. Returns (exported, redacted). Redacted entries are returned
    /// as `RedactionEntry` records so the caller can build a report.
    pub fn partition_default_policy(
        members: &[(String, Kb003ArtifactClass)],
    ) -> (Vec<(String, Kb003ArtifactClass)>, Vec<RedactionEntry>) {
        let mut exported = Vec::new();
        let mut redacted = Vec::new();
        for (artifact_ref, class) in members {
            let exportable = metadata_for(*class)
                .map(|m| m.exportable_by_default)
                .unwrap_or(false);
            if exportable {
                exported.push((artifact_ref.clone(), *class));
            } else {
                redacted.push(RedactionEntry::new(
                    artifact_ref.clone(),
                    *class,
                    "artifact class non-exportable by default policy",
                ));
            }
        }
        (exported, redacted)
    }
}
