//! Sends the signed reports of earlier runs to the backend, and does with each file what the answer asks for.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use handshake_backend_connection::{shared_client, Authorize};
use handshake_shell_backend::session::AuthenticatedContext;
use palmistry_control_protocol::{
    is_survivor_report_name, SurvivorMinidumpStatus, SurvivorReport, SurvivorReportKind, SURVIVOR_INDEX_FILE_NAME,
    SURVIVOR_REPORT_SCHEMA_ID,
};
use reqwest::StatusCode;
use serde::Serialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::folders::Folders;
use crate::key::{proof, Secret};

const PATH: &str = "/internal-diagnostics/palmistry/recover";
/// The backend takes none that is older.
const OLDEST: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const LARGEST: u64 = 2 * 1024 * 1024;

/// What became of a report. One that is not among the answers is sent again later.
pub(crate) enum Became {
    Stored,
    /// The backend holds another report under the same id.
    Conflict,
    /// Broken, from another computer, or of a form that is not known here.
    NotTaken,
}

pub(crate) struct Sender {
    pub(crate) folders: Folders,
    pub(crate) account: Arc<AuthenticatedContext>,
    pub(crate) address: String,
    pub(crate) session: Uuid,
    pub(crate) launch: Uuid,
    pub(crate) secret: Secret,
}

impl Sender {
    pub(crate) async fn send_all(self, settled: HashSet<Uuid>) -> Vec<(SurvivorReport, Became)> {
        let mut became = Vec::new();
        for report in self.waiting() {
            // A report of this run is about a run that has not ended.
            if report.session_id == self.session || settled.contains(&report.record_id) {
                continue;
            }
            match self.send(&report).await {
                Ok(Some(answer)) => became.push((report, answer)),
                Ok(None) => {}
                // The backend answers nobody now.
                Err(()) => break,
            }
        }
        became
    }

    fn waiting(&self) -> Vec<SurvivorReport> {
        let index = std::fs::read_to_string(self.folders.reports.join(SURVIVOR_INDEX_FILE_NAME)).unwrap_or_default();
        let names: HashSet<&str> = index.lines().map(str::trim).collect();
        let plain = |name: &&str| is_survivor_report_name(name) && !name.contains(['/', '\\']);
        let mut reports: Vec<_> = names.into_iter().filter(plain).filter_map(|name| self.read(name)).collect();
        reports.sort_by_key(|report| (report.observed_at_unix_ms, report.record_id));
        reports
    }

    fn read(&self, name: &str) -> Option<SurvivorReport> {
        let path = self.folders.reports.join(name);
        // One that is gone was put aside, or cleaned up by the watcher.
        let about = std::fs::symlink_metadata(&path).ok()?;
        if !about.is_file() || about.len() > LARGEST {
            self.folders.reject(name);
            return None;
        }
        let bytes = std::fs::read(&path).ok()?;
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            self.folders.reject(name);
            return None;
        };
        // A form that this version does not know stays for one that does.
        let report: SurvivorReport = serde_json::from_value(value).ok()?;
        if report.schema_id != SURVIVOR_REPORT_SCHEMA_ID || report.file_name() != name {
            return None;
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        if now.saturating_sub(Duration::from_millis(report.observed_at_unix_ms)) > OLDEST {
            self.folders.reject(name);
            return None;
        }
        (!self.folders.is_stored(report.record_id)).then_some(report)
    }

    async fn send(&self, report: &SurvivorReport) -> Result<Option<Became>, ()> {
        let (kind, minidump) = (word(&report.kind), word(&report.minidump_status));
        let number = |value: Option<u64>| value.map(|value| value.to_string()).unwrap_or_default();
        let values = [
            self.session.to_string(),
            self.launch.to_string(),
            report.record_id.to_string(),
            report.session_id.to_string(),
            kind.clone(),
            report.observed_at_unix_ms.to_string(),
            report.parent_pid.to_string(),
            number(report.parent_exit_code.map(u64::from)),
            number(report.heartbeat_stale_ms),
            report.os_hung_window_confirmed.to_string(),
            minidump.clone(),
            report.process_uuid.to_string(),
        ];
        let body = json!({
            "current_session_id": self.session,
            "launch_nonce": self.launch,
            "source_process_uuid": report.process_uuid,
            "summary": {
                "record_id": report.record_id,
                "source_session_id": report.session_id,
                "kind": kind,
                "observed_at_unix_ms": report.observed_at_unix_ms,
                "parent_pid": report.parent_pid,
                "parent_exit_code": report.parent_exit_code,
                "heartbeat_stale_ms": report.heartbeat_stale_ms,
                "os_hung_window_confirmed": report.os_hung_window_confirmed,
                "minidump_status": minidump,
                "imported": false,
            },
            "proof": proof(&self.secret, &values).ok_or(())?,
        });
        let request = shared_client().post(format!("{}{PATH}", self.address)).timeout(Duration::from_secs(8)).json(&body);
        let response = self.account.authorize_builder(request).map_err(drop)?.send().await.map_err(drop)?;
        let status = response.status();
        // Only this one says that the sign-in is over: 403 is also the answer for the report of somebody else.
        if status == StatusCode::UNAUTHORIZED {
            self.account.observe_status(status);
        }
        let answer: Value = response.json().await.unwrap_or_default();
        let why = answer["reason"].as_str().unwrap_or_default();
        tracing::info!(record = %report.record_id, status = status.as_u16(), why, "crash report sent");
        match (status.as_u16(), why) {
            (200, _) => {
                let (summary, id) = (&answer["summary"], report.record_id.to_string());
                let stored = answer["imported"] == true && summary["imported"] == true && summary["record_id"] == id;
                if stored {
                    if let Err(error) = self.folders.set_stored(report.record_id) {
                        tracing::warn!(%error, "a stored crash report could not be marked");
                    }
                }
                Ok(stored.then_some(Became::Stored))
            }
            (409, "report_conflict") => Ok(Some(Became::Conflict)),
            (409, "other_host") => Ok(Some(Became::NotTaken)),
            (400, "report_invalid") => {
                self.folders.reject(&report.file_name());
                Ok(Some(Became::NotTaken))
            }
            (401 | 503, _) => Err(()),
            _ => Ok(None),
        }
    }
}

/// The word of the wire for a kind or a status.
fn word(value: &impl Serialize) -> String {
    json!(value).as_str().unwrap_or_default().to_owned()
}

/// One sentence for the person about an earlier run.
pub(crate) fn sentence(report: &SurvivorReport, became: &Became) -> Option<String> {
    let time = i64::try_from(report.observed_at_unix_ms).ok().and_then(chrono::DateTime::from_timestamp_millis);
    let time = time.map_or_else(
        || "an unknown day".to_owned(),
        |time| time.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string(),
    );
    // After a freeze Handshake may have gone on and ended as usual.
    let (event, kind) = match report.kind {
        SurvivorReportKind::GuiFreeze => ("did not respond", "freeze"),
        SurvivorReportKind::UnexpectedExit => ("ended unexpectedly", "crash"),
    };
    let exit = report.parent_exit_code.map(|code| format!(", exit 0x{code:X}")).unwrap_or_default();
    let minidump = match report.minidump_status {
        SurvivorMinidumpStatus::Written => "memory dump written",
        SurvivorMinidumpStatus::FailedWhileRunning => "memory dump failed",
        SurvivorMinidumpStatus::NotRequested => "no memory dump",
    };
    match became {
        Became::Stored => Some(format!("Handshake {event} on {time} ({kind}{exit}, {minidump}).")),
        Became::Conflict => Some(format!("Handshake {event} on {time}. This report does not fit the stored one.")),
        Became::NotTaken => None,
    }
}
