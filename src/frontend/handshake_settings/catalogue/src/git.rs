//! For `handshake_source_control`.

use handshake_git::PullHow;
use handshake_settings_registry::{Kind, Place, Setting};
use handshake_settings_values::Settings;
use serde_json::json;

pub fn settings() -> Vec<Setting> {
    let new = |key, kind, start, name, explanation, read_by| {
        Setting::new(key, Place::Git, kind, start, name, explanation, read_by).other_words("source control")
    };
    vec![
        new(
            "git.autofetch",
            Kind::OnOff,
            json!(false),
            "Fetch by itself",
            "Gets to know new commits of the remote from time to time. Your files do not change.",
            "handshake_source_control: SourceControl::fetch_when_due",
        ),
        new(
            "git.autofetchPeriod",
            Kind::Whole { least: 10, most: 86_400 },
            json!(180),
            "Time between fetches",
            "In seconds, when Handshake fetches by itself.",
            "handshake_source_control: SourceControl::fetch_when_due",
        ),
        new(
            "git.rebaseWhenSync",
            Kind::OnOff,
            json!(false),
            "Rebase when syncing",
            "Puts your commits after the new ones of the remote, without a merge commit.",
            "handshake_source_control: SourceControl::sync",
        ),
    ]
}

/// For `SourceControl::fetch_every`.
pub fn fetch_every(settings: &Settings) -> Result<Option<i64>, String> {
    let on: bool = settings.get("git.autofetch", None)?;
    on.then(|| settings.get("git.autofetchPeriod", None)).transpose()
}

/// For `SourceControl::sync`.
pub fn sync_how(settings: &Settings) -> Result<PullHow, String> {
    let rebase: bool = settings.get("git.rebaseWhenSync", None)?;
    Ok(if rebase { PullHow::Rebase } else { PullHow::Merge })
}
