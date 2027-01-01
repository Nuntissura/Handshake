//! The workspaces the backend knows, the chosen one, and the folder of each on this computer.

use std::fmt;
use std::path::{Path, PathBuf};

/// A canonical, existing filesystem directory explicitly bound to a workspace.
///
/// The path is canonicalized when it is bound, so launch-time consumers never need the process cwd to
/// interpret a relative path. It stays private so callers cannot construct an unchecked root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceRoot(PathBuf);

impl WorkspaceRoot {
    fn resolve(
        workspace_id: &str,
        supplied_root: impl AsRef<Path>,
    ) -> Result<Self, WorkspaceRootError> {
        let supplied_root = supplied_root.as_ref();
        let supplied_text = supplied_root.display().to_string();
        if supplied_root.as_os_str().is_empty() {
            return Err(WorkspaceRootError::Missing {
                workspace_id: workspace_id.to_owned(),
            });
        }
        if !supplied_root.is_absolute() {
            return Err(WorkspaceRootError::NotAbsolute {
                workspace_id: workspace_id.to_owned(),
                supplied_root: supplied_text,
            });
        }
        let canonical = std::fs::canonicalize(supplied_root).map_err(|error| {
            WorkspaceRootError::Unresolvable {
                workspace_id: workspace_id.to_owned(),
                supplied_root: supplied_text.clone(),
                reason: error.to_string(),
            }
        })?;
        if !canonical.is_dir() {
            return Err(WorkspaceRootError::NotDirectory {
                workspace_id: workspace_id.to_owned(),
                supplied_root: canonical.display().to_string(),
            });
        }
        Ok(Self(canonical))
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

/// Typed failures for workspace-root binding and launch-time resolution.
///
/// Every variant has a stable operator-facing code in its [`fmt::Display`] representation. In
/// particular, `Missing` is deliberately not recoverable through `std::env::current_dir()`; that
/// fallback is the MT-125 defect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceRootError {
    WorkspaceNotOpen {
        workspace_id: String,
    },
    Missing {
        workspace_id: String,
    },
    NotAbsolute {
        workspace_id: String,
        supplied_root: String,
    },
    Unresolvable {
        workspace_id: String,
        supplied_root: String,
        reason: String,
    },
    NotDirectory {
        workspace_id: String,
        supplied_root: String,
    },
    NonUnicode {
        workspace_id: String,
        supplied_root: String,
    },
}

impl fmt::Display for WorkspaceRootError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WorkspaceNotOpen { workspace_id } => write!(
                f,
                "WorkspaceNotOpen workspace_id={workspace_id}; select an open workspace before launching"
            ),
            Self::Missing { workspace_id } => write!(
                f,
                "WorkspaceRootMissing workspace_id={workspace_id}; use FILE > Open Workspace… to bind an existing absolute folder before launching"
            ),
            Self::NotAbsolute {
                workspace_id,
                supplied_root,
            } => write!(
                f,
                "WorkspaceRootNotAbsolute workspace_id={workspace_id} root={supplied_root}; bind an absolute workspace folder"
            ),
            Self::Unresolvable {
                workspace_id,
                supplied_root,
                reason,
            } => write!(
                f,
                "WorkspaceRootUnresolvable workspace_id={workspace_id} root={supplied_root}: {reason}"
            ),
            Self::NotDirectory {
                workspace_id,
                supplied_root,
            } => write!(
                f,
                "WorkspaceRootNotDirectory workspace_id={workspace_id} root={supplied_root}"
            ),
            Self::NonUnicode {
                workspace_id,
                supplied_root,
            } => write!(
                f,
                "WorkspaceRootNonUnicode workspace_id={workspace_id} root={supplied_root}; terminal and model-session requests require Unicode paths"
            ),
        }
    }
}

impl std::error::Error for WorkspaceRootError {}

fn request_path_text(workspace_id: &str, path: &Path) -> Result<String, WorkspaceRootError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| WorkspaceRootError::NonUnicode {
            workspace_id: workspace_id.to_owned(),
            supplied_root: path.display().to_string(),
        })
}

/// One open project (workspace), mirroring the React `ProjectItem` (`app/src/App.tsx`). The backend
/// `Workspace { id, name, created_at, updated_at }` row supplies identity/display data; the native
/// workspace-opening flow binds the canonical filesystem root separately because the backend row has
/// no filesystem-root field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectItem {
    /// Stable workspace id (the `active_project_id` value and the `/workspaces/:id/...` path segment).
    pub id: String,
    /// Display name shown on the tab.
    pub name: String,
    /// Canonical existing directory chosen for this workspace. `None` is a valid loaded state, but
    /// terminal/model-folder launch must surface [`WorkspaceRootError::Missing`] rather than fall back.
    filesystem_root: Option<WorkspaceRoot>,
}

impl ProjectItem {
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            filesystem_root: None,
        }
    }

    pub fn filesystem_root(&self) -> Option<&Path> {
        self.filesystem_root.as_ref().map(WorkspaceRoot::as_path)
    }
}

/// The fetch state of the workspace list, so the strip can show a loading/error affordance without
/// blocking the render loop (red-team: a `/workspaces` timeout must never stall the shell).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FetchState {
    /// No fetch has resolved yet; the strip shows whatever projects it currently has (possibly none).
    #[default]
    Idle,
    /// A fetch is in flight (a background task is running).
    Loading,
    /// The last fetch failed; the PREVIOUS project list is retained and this message is shown inline.
    Error(String),
}

/// The workspaces in their order, the chosen one, and how the last reading of them went.
#[derive(Debug, Clone)]
pub struct WorkspaceList {
    projects: Vec<ProjectItem>,
    active_id: String,
    fetch_state: FetchState,
}

impl WorkspaceList {
    /// Build a tab bar from a project list and the active project id.
    pub fn new(projects: Vec<ProjectItem>, active_id: impl Into<String>) -> Self {
        Self {
            projects,
            active_id: active_id.into(),
            fetch_state: FetchState::Idle,
        }
    }

    /// Read-only view of the current project list.
    pub fn projects(&self) -> &[ProjectItem] {
        &self.projects
    }

    /// The active project id.
    pub fn active_id(&self) -> &str {
        &self.active_id
    }

    /// Bind the canonical filesystem root for an already-open workspace.
    ///
    /// This is the single frontend plumbing seam for an operator-facing workspace chooser. It rejects
    /// relative, missing, and non-directory paths without consulting the process cwd.
    pub fn bind_workspace_root(
        &mut self,
        workspace_id: &str,
        root: impl AsRef<Path>,
    ) -> Result<(), WorkspaceRootError> {
        let project = self
            .projects
            .iter_mut()
            .find(|project| project.id == workspace_id)
            .ok_or_else(|| WorkspaceRootError::WorkspaceNotOpen {
                workspace_id: workspace_id.to_owned(),
            })?;
        project.filesystem_root = Some(WorkspaceRoot::resolve(workspace_id, root)?);
        Ok(())
    }

    /// The folder chosen for an open workspace, whether or not it is there now.
    pub fn chosen_root(&self, workspace_id: &str) -> Option<String> {
        let project = self.projects.iter().find(|project| project.id == workspace_id)?;
        project.filesystem_root.as_ref()?.as_path().to_str().map(str::to_owned)
    }

    /// Take back the folder stored with the person's layout, unless one is chosen already. A folder that is
    /// gone stays chosen: every use of it fails until it is back or another one is chosen.
    pub fn restore_workspace_root(&mut self, workspace_id: &str, stored: &str) {
        let stored = PathBuf::from(stored);
        if let Some(project) = self.projects.iter_mut().find(|project| project.id == workspace_id) {
            if stored.is_absolute() {
                project.filesystem_root.get_or_insert(WorkspaceRoot(stored));
            }
        }
    }

    /// Resolve an open workspace's canonical root as request-safe Unicode text.
    ///
    /// The stored root was canonicalized at bind time. Metadata is checked again here so a directory
    /// deleted or disconnected after binding fails typed instead of launching against stale state.
    pub fn workspace_root_text(&self, workspace_id: &str) -> Result<String, WorkspaceRootError> {
        let project = self
            .projects
            .iter()
            .find(|project| project.id == workspace_id)
            .ok_or_else(|| WorkspaceRootError::WorkspaceNotOpen {
                workspace_id: workspace_id.to_owned(),
            })?;
        let root = project
            .filesystem_root
            .as_ref()
            .ok_or_else(|| WorkspaceRootError::Missing {
                workspace_id: workspace_id.to_owned(),
            })?;
        let path = root.as_path();
        let request_text = request_path_text(workspace_id, path)?;
        let metadata =
            std::fs::metadata(path).map_err(|error| WorkspaceRootError::Unresolvable {
                workspace_id: workspace_id.to_owned(),
                supplied_root: path.display().to_string(),
                reason: error.to_string(),
            })?;
        if !metadata.is_dir() {
            return Err(WorkspaceRootError::NotDirectory {
                workspace_id: workspace_id.to_owned(),
                supplied_root: path.display().to_string(),
            });
        }
        Ok(request_text)
    }

    /// Set the active project id (called by the app after a successful switch so the highlight tracks
    /// the shell's `active_project_id`).
    pub fn set_active_id(&mut self, id: impl Into<String>) {
        self.active_id = id.into();
    }

    /// The current fetch state.
    pub fn fetch_state(&self) -> &FetchState {
        &self.fetch_state
    }

    /// Mark that a workspace fetch is in flight.
    pub fn set_loading(&mut self) {
        self.fetch_state = FetchState::Loading;
    }

    /// Apply a fetched workspace list (success path). On an empty result the previous list is replaced
    /// by an empty list so the strip renders the "No projects" placeholder. The active id is preserved
    /// if it still exists in the new list, otherwise it falls back to the first project (so the
    /// highlight is never orphaned).
    pub fn apply_fetched(&mut self, mut projects: Vec<ProjectItem>) {
        // GET /workspaces currently returns identity/display metadata only. Preserve any canonical root
        // already chosen for the same workspace id so a background refresh cannot silently discard the
        // launch boundary. New backend rows remain explicitly unbound and therefore fail typed.
        for incoming in &mut projects {
            if incoming.filesystem_root.is_none() {
                incoming.filesystem_root = self
                    .projects
                    .iter()
                    .find(|existing| existing.id == incoming.id)
                    .and_then(|existing| existing.filesystem_root.clone());
            }
        }
        let active_still_present = projects.iter().any(|p| p.id == self.active_id);
        self.projects = projects;
        if !active_still_present {
            if let Some(first) = self.projects.first() {
                self.active_id = first.id.clone();
            }
        }
        self.fetch_state = FetchState::Idle;
    }

    /// Record a fetch failure. The PREVIOUS project list is retained (red-team control: a transient
    /// `/workspaces` error must not blank the strip), and an inline error label is shown.
    pub fn apply_fetch_error(&mut self, message: impl Into<String>) {
        self.fetch_state = FetchState::Error(message.into());
    }
}
