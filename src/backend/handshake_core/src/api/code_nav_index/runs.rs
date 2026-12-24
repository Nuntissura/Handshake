//! The background index runs of this process: one at a time in a workspace. They are not stored; after a restart there is
//! none, and a new run writes only what is missing.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use serde::Serialize;

use super::ApiError;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RunState {
    #[default]
    Idle,
    Running,
    Stopping,
    Stopped,
    Completed,
    Failed,
}

impl RunState {
    fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::Stopping)
    }
}

/// How far a run is.
#[derive(Clone, Debug, Default, Serialize)]
pub(super) struct Progress {
    run_id: Option<String>,
    state: RunState,
    root_path: Option<String>,
    /// `None` while the folder is read.
    pub(super) files_total: Option<usize>,
    /// With the unchanged and the failed ones.
    pub(super) files_done: usize,
    pub(super) files_unchanged: usize,
    pub(super) files_failed: usize,
    pub(super) symbol_count: usize,
    error: Option<String>,
}

#[derive(Default)]
struct Workspace {
    latest: Progress,
    turn: Arc<tokio::sync::Mutex<()>>,
}

static WORKSPACES: LazyLock<Mutex<HashMap<String, Workspace>>> = LazyLock::new(Mutex::default);

fn workspaces() -> MutexGuard<'static, HashMap<String, Workspace>> {
    WORKSPACES.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn progress(workspace_id: &str) -> Progress {
    workspaces()
        .get(workspace_id)
        .map(|workspace| workspace.latest.clone())
        .unwrap_or_default()
}

/// Held while files of the workspace are read and written, by a background run for each portion and by a save.
pub(super) fn turn(workspace_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    workspaces()
        .entry(workspace_id.to_owned())
        .or_default()
        .turn
        .clone()
}

/// Asks the run to stop. `false` when it does not run.
pub(super) fn stop(workspace_id: &str, run_id: &str) -> bool {
    let mut workspaces = workspaces();
    let Some(latest) = workspaces
        .get_mut(workspace_id)
        .map(|workspace| &mut workspace.latest)
        .filter(|latest| latest.state.is_active() && latest.run_id.as_deref() == Some(run_id))
    else {
        return false;
    };
    latest.state = RunState::Stopping;
    true
}

/// The run that is active in its workspace. Dropped before its end, after a panic for example, it has failed.
pub(super) struct Run {
    workspace_id: String,
    id: String,
}

impl Run {
    /// Starts a run, or gives the id of the one that is active.
    pub(super) fn start(workspace_id: &str, root_path: &str) -> Result<Self, Option<String>> {
        let mut workspaces = workspaces();
        let latest = &mut workspaces.entry(workspace_id.to_owned()).or_default().latest;
        if latest.state.is_active() {
            return Err(latest.run_id.clone());
        }
        let id = uuid::Uuid::now_v7().to_string();
        *latest = Progress {
            run_id: Some(id.clone()),
            state: RunState::Running,
            root_path: Some(root_path.to_owned()),
            ..Progress::default()
        };
        Ok(Self {
            workspace_id: workspace_id.to_owned(),
            id,
        })
    }

    pub(super) fn id(&self) -> &str {
        &self.id
    }

    pub(super) fn is_stopping(&self) -> bool {
        progress(&self.workspace_id).state == RunState::Stopping
    }

    /// Changes the progress of this run, and never that of the next one.
    pub(super) fn change(&self, change: impl FnOnce(&mut Progress)) {
        let mut workspaces = workspaces();
        if let Some(latest) = workspaces
            .get_mut(&self.workspace_id)
            .map(|workspace| &mut workspace.latest)
            .filter(|latest| latest.run_id.as_deref() == Some(self.id.as_str()))
        {
            change(latest);
        }
    }

    pub(super) fn end(self, result: Result<(), &ApiError>) {
        self.change(|latest| match result {
            Ok(()) if latest.state == RunState::Stopping => latest.state = RunState::Stopped,
            Ok(()) => latest.state = RunState::Completed,
            Err((_, body)) => {
                let text = body.get("detail").or_else(|| body.get("error"));
                latest.error = text.and_then(|text| text.as_str()).map(str::to_owned);
                latest.state = RunState::Failed;
            }
        });
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.change(|latest| {
            if latest.state.is_active() {
                latest.state = RunState::Failed;
                latest.error = Some("the index run ended unexpectedly".to_owned());
            }
        });
    }
}
