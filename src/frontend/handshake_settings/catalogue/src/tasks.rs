//! For `handshake_code_editor_run_tasks`.

use handshake_code_editor_run_tasks::Shell;
use handshake_settings_registry::{Kind, Place, Setting};
use handshake_settings_values::Settings;
use serde_json::json;

use crate::terminal::{program, program_fields, Program, STARTS};

pub fn settings() -> Vec<Setting> {
    vec![Setting::new(
        "terminal.integrated.automationProfile.windows",
        Place::DebuggingAndTasks,
        Kind::or_nothing(Kind::Record(program_fields())),
        json!(null),
        "Shell for tasks",
        "The program that runs the command lines of tasks. Without one that is PowerShell.",
        "handshake_code_editor_run_tasks: TaskRunner::set_shell",
    )
    .danger(STARTS)]
}

/// For `TaskRunner::set_shell`.
pub fn shell(settings: &Settings) -> Result<Option<Shell>, String> {
    let chosen: Option<Program> = settings.get("terminal.integrated.automationProfile.windows", None)?;
    let Some(chosen) = chosen else { return Ok(None) };
    let path = program(&chosen.path).ok_or("The shell for tasks in your settings is not on this computer.")?;
    Ok(Some(Shell { path, args: chosen.args }))
}
