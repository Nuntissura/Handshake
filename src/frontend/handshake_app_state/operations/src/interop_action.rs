//! Stage embed, saving a note, and the calendar chips and days of the journal.

use std::time::Instant;

use serde_json::Value;

use crate::observed::{observed_operation, Channel, Observed, TargetMode};

pub const RICH_SAVE_TARGET: &str = "editor.rich.save";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expectation {
    StageEmbedBack {
        baseline_artifact_id: Option<String>,
        baseline_sha256: Option<String>,
    },
    RichSave {
        document_id: String,
        baseline_doc_version: u64,
    },
    CalendarEvent {
        calendar_event_id: String,
    },
    CalendarActivity {
        calendar_event_id: String,
        activity_span_id: String,
        edited_document_ids: Vec<String>,
    },
    JournalDateNav {
        baseline_date_display: String,
    },
}

impl Expectation {
    /// Read the expectation from the meaning the control declared. `None` when it belongs to another control.
    pub fn from_semantic(target: &str, semantic: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(semantic).ok()?;
        if value["target"].as_str() != Some(target) {
            return None;
        }
        let text = |key: &str| value[key].as_str().map(str::to_owned);
        Some(match value["action"].as_str()? {
            "stage-embed-back" => Self::StageEmbedBack {
                baseline_artifact_id: text("baseline_artifact_id"),
                baseline_sha256: text("baseline_sha256"),
            },
            "save-rich-document" => Self::RichSave {
                document_id: text("document_id")?,
                baseline_doc_version: value["baseline_doc_version"].as_u64()?,
            },
            "open-calendar-event" => Self::CalendarEvent { calendar_event_id: text("calendar_event_id")? },
            "open-calendar-activity" => Self::CalendarActivity {
                calendar_event_id: text("calendar_event_id")?,
                activity_span_id: text("activity_span_id")?,
                edited_document_ids: value["edited_document_ids"]
                    .as_array()?
                    .iter()
                    .filter_map(|id| id.as_str().map(str::to_owned))
                    .collect(),
            },
            "journal-date-nav" => Self::JournalDateNav { baseline_date_display: text("baseline_date_display")? },
            _ => return None,
        })
    }
}

/// The version of a saved note, read again from the database.
#[derive(Debug, Clone)]
pub struct SaveReadback {
    pub document_id: String,
    pub result: Result<u64, String>,
}

#[derive(Debug, Clone, Default)]
pub struct InteropAction {
    observed: Observed,
    expectation: Option<Expectation>,
    pub save_readback_requested: bool,
}

observed_operation!(InteropAction, Channel {
    effect: "mt117.interop-action",
    context: "wp-kernel-012-mt-117",
    observer: "mt117.interop-action-completion",
    label: "MT-117 Stage, rich-save and Calendar action completion",
});

impl InteropAction {
    pub fn expectation(&self) -> Option<&Expectation> {
        self.expectation.as_ref()
    }

    pub fn declaration(&self, target: &str, semantic: &str, mode: TargetMode) -> Option<String> {
        self.observed.declare(&Self::CHANNEL, mode, self.observed.bound_semantic(target, semantic))
    }

    pub fn begin(&mut self, now: Instant, target: String, semantic: String, expectation: Expectation) {
        if self.observed.begin(now, target, semantic) {
            self.expectation = Some(expectation);
            self.save_readback_requested = false;
        }
    }
}
