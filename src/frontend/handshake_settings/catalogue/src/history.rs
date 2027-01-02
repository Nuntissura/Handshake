//! For `handshake_code_editor_file_history`.

use std::collections::BTreeMap;

use handshake_code_editor_file_history::{Limits, Rules};
use handshake_settings_registry::{Kind, Place, Setting};
use handshake_settings_values::Settings;
use serde_json::json;

use crate::is_pattern;

const KB: u64 = 1024;
const MB: u64 = 1024 * KB;

pub fn settings() -> Vec<Setting> {
    let start = Limits::default();
    let new = |key, kind, start, name, explanation| {
        Setting::new(key, Place::FilesAndLinks, kind, start, name, explanation, "handshake_code_editor_file_history: Rules")
            .other_words("local history recovery snapshot version")
    };
    vec![
        new(
            "workbench.localHistory.enabled",
            Kind::OnOff,
            json!(true),
            "Keep earlier versions",
            "Each save of a file on disk keeps the version before it, so that you can go back.",
        ),
        new(
            "workbench.localHistory.maxFileEntries",
            Kind::Whole { least: 1, most: 10_000 },
            json!(start.per_file),
            "Versions of a file",
            "The oldest version goes when there are more.",
        ),
        new(
            "workbench.localHistory.maxFileSize",
            Kind::Whole { least: 1, most: 1_048_576 },
            json!(start.file_bytes / KB),
            "Largest file with earlier versions",
            "In KB. A larger file keeps no earlier versions.",
        )
        .advanced(),
        new(
            "workbench.localHistory.mergeWindow",
            Kind::Whole { least: 0, most: 86_400 },
            json!(start.together_seconds),
            "Saves that become one version",
            "In seconds. Saves this soon after each other are kept as one.",
        )
        .advanced(),
        new(
            "workbench.localHistory.exclude",
            Kind::table_of(is_pattern, Kind::OnOff),
            json!({}),
            "Files without earlier versions",
            "Patterns of files and folders. Files that hold passwords or keys by their name are never kept.",
        ),
        new(
            "handshake.localHistory.days",
            Kind::or_nothing(Kind::Whole { least: 1, most: 36_500 }),
            json!(start.days),
            "Days that versions are kept",
            "Older versions go. Without a number their age does not count.",
        ),
        new(
            "handshake.localHistory.totalSize",
            Kind::Whole { least: 1, most: 1_048_576 },
            json!(start.all_bytes / MB),
            "Space for all versions",
            "In MB. The oldest versions go when they need more.",
        )
        .advanced(),
    ]
}

/// What is kept of the files that are saved; `None` when nothing is.
pub fn rules(settings: &Settings) -> Result<Option<Rules>, String> {
    if !settings.get::<bool>("workbench.localHistory.enabled", None)? {
        return Ok(None);
    }
    let limits = Limits {
        per_file: settings.get("workbench.localHistory.maxFileEntries", None)?,
        days: settings.get("handshake.localHistory.days", None)?,
        file_bytes: settings.get::<u64>("workbench.localHistory.maxFileSize", None)? * KB,
        all_bytes: settings.get::<u64>("handshake.localHistory.totalSize", None)? * MB,
        together_seconds: settings.get("workbench.localHistory.mergeWindow", None)?,
    };
    let left_out: BTreeMap<String, bool> = settings.get("workbench.localHistory.exclude", None)?;
    let left_out: Vec<&str> = left_out.iter().filter(|(_, on)| **on).map(|(pattern, _)| pattern.as_str()).collect();
    Rules::new(limits, &left_out.join(",")).map(Some)
}
