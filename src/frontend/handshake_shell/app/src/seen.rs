//! What the window shows of the state.

use std::sync::Arc;

use handshake_app_state_motion::MotionPreference;
use handshake_app_state_settings::model::{default_workspace_settings_state, WorkspaceSettingsState};

use crate::layout::Arrangement;

#[derive(Clone, Debug, PartialEq)]
pub struct Workspace {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Seen {
    pub workspaces: Vec<Workspace>,
    /// The open workspace, as the backend confirmed it. Nothing of a workspace may be used before.
    pub workspace: Option<String>,
    /// What the window says while no workspace is open, and the technical text behind it.
    pub line: String,
    pub details: Option<String>,
    pub settings: Arc<WorkspaceSettingsState>,
    pub settings_problem: Option<String>,
    /// The one preference "Reduce motion" of the whole app.
    pub motion: MotionPreference,
    /// The stored layout to put on the screen, and its number: the window takes each number once.
    pub arrange: Option<(u64, Arrangement)>,
    pub layout_problem: Option<&'static str>,
}

impl Default for Seen {
    fn default() -> Self {
        Self {
            workspaces: Vec::new(),
            workspace: None,
            line: String::new(),
            details: None,
            settings: Arc::new(default_workspace_settings_state()),
            settings_problem: None,
            motion: MotionPreference::Normal,
            arrange: None,
            layout_problem: None,
        }
    }
}
