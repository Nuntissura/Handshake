use std::path::{Path, PathBuf};

use handshake_core::operator_foreground::foreground_exception::{
    ForegroundException, DIAG_BANNER_REQUEST_EVENT_TYPE, FOREGROUND_WARNING_REQUEST_EVENT_TYPE,
};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};
use tauri_plugin_notification::NotificationExt;
use uuid::Uuid;

pub const DIAG_BANNER_REQUEST: &str = "DIAG_BANNER_REQUEST";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForegroundWarningRequest {
    pub event_type: String,
    pub diagnostics_event_type: String,
    pub exception_id: String,
    pub wp_id: String,
    pub reason: String,
    pub max_duration_ms: u64,
    pub notification_title: String,
    pub notification_body: String,
    pub diagnostics_banner_body: String,
    pub timestamp_utc: String,
}

#[tauri::command]
pub fn foreground_warning_emit(
    app: AppHandle,
    request: ForegroundWarningRequest,
) -> Result<(), String> {
    validate_foreground_warning_request(&foreground_warning_repo_root()?, &request)?;
    emit_foreground_warning(&app, &request)
}

pub fn emit_foreground_warning(
    app: &AppHandle,
    request: &ForegroundWarningRequest,
) -> Result<(), String> {
    app.emit(DIAG_BANNER_REQUEST, request)
        .map_err(|error| format!("DIAG_BANNER_REQUEST emit failed: {error}"))?;

    let notification = app
        .notification()
        .builder()
        .title(request.notification_title.clone())
        .body(request.notification_body.clone());
    tauri_plugin_notification::NotificationBuilder::show(notification)
        .map_err(|error| format!("foreground notification failed: {error}"))?;
    Ok(())
}

fn validate_foreground_warning_request(
    repo_root: &Path,
    request: &ForegroundWarningRequest,
) -> Result<(), String> {
    if request.event_type != FOREGROUND_WARNING_REQUEST_EVENT_TYPE {
        return Err(format!(
            "FOREGROUND_WARNING_INVALID_EVENT_TYPE: expected {}, got {}",
            FOREGROUND_WARNING_REQUEST_EVENT_TYPE, request.event_type
        ));
    }
    if request.diagnostics_event_type != DIAG_BANNER_REQUEST_EVENT_TYPE {
        return Err(format!(
            "FOREGROUND_WARNING_INVALID_DIAGNOSTICS_EVENT_TYPE: expected {}, got {}",
            DIAG_BANNER_REQUEST_EVENT_TYPE, request.diagnostics_event_type
        ));
    }
    let exception_id = Uuid::parse_str(request.exception_id.trim())
        .map_err(|error| format!("FOREGROUND_WARNING_INVALID_EXCEPTION_ID: {error}"))?;
    let active =
        ForegroundException::has_active_declaration(repo_root, request.wp_id.trim(), exception_id)
            .map_err(|error| format!("FOREGROUND_WARNING_DECLARATION_CHECK_FAILED: {error}"))?;
    if !active {
        return Err(format!(
            "FOREGROUND_WARNING_UNDECLARED_EXCEPTION: wp_id={} exception_id={}",
            request.wp_id, request.exception_id
        ));
    }
    Ok(())
}

fn foreground_warning_repo_root() -> Result<PathBuf, String> {
    if let Ok(value) = std::env::var("HANDSHAKE_REPO_ROOT") {
        let root = PathBuf::from(value);
        if root.join(".GOV").exists() {
            return Ok(root);
        }
    }

    let mut current = std::env::current_dir()
        .map_err(|error| format!("FOREGROUND_WARNING_CWD_UNAVAILABLE: {error}"))?;
    for _ in 0..8 {
        if current.join(".GOV").exists() {
            return Ok(current);
        }
        if !current.pop() {
            break;
        }
    }
    Err("FOREGROUND_WARNING_REPO_ROOT_UNAVAILABLE: no .GOV ancestor found".to_string())
}
