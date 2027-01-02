//! What is true about the launch: in plain words for a person, and as a record that a model can search.

use std::fmt;

use crate::{Form, Job};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Filling,
    NoFolder { reason: String },
    FolderSet { workspace: String, folder: String },
    Sending { session: String },
    Created { session: String, job: Job },
    /// The request failed. The backend may have created the job all the same.
    Unconfirmed { session: String, reason: String },
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Model session: ")?;
        match self {
            Self::Filling => f.write_str("choose folder, model, and wrapper"),
            Self::NoFolder { reason } => write!(f, "{reason}; recovery=FILE > Open Workspace… then retry"),
            Self::FolderSet { workspace, folder } => {
                write!(f, "WorkspaceRootBound workspace_id={workspace} root={folder}; retry model-session launch")
            }
            Self::Sending { session } => write!(f, "POST /jobs pending; session {session}"),
            Self::Created { session, job } => {
                write!(f, "/jobs job {}", job.id)?;
                if let Some(workflow) = &job.workflow {
                    write!(f, " workflow {workflow}")?;
                }
                let state = job.state.as_deref().unwrap_or("unknown");
                write!(f, " session {session} status={state}; NEEDS_MANAGED_RESOURCE_PROOF")
            }
            Self::Unconfirmed { session, reason } => write!(f, "POST /jobs failed for session {session}: {reason}"),
        }
    }
}

impl Status {
    pub(crate) fn plain(&self, form: Option<&Form>, sending: bool) -> String {
        let missing = form.and_then(Form::missing);
        let text = match self {
            Self::Filling if form.is_some() => missing.unwrap_or("Ready to launch."),
            Self::Filling => "Not everything is filled in yet.",
            Self::NoFolder { .. } => "Choose the workspace folder first: FILE > Open Workspace…",
            Self::FolderSet { .. } => match (missing, form) {
                (Some(missing), _) => return format!("The workspace folder is set. {missing}"),
                (None, Some(_)) if !sending => "The workspace folder is set. You can launch now.",
                _ => "The workspace folder is set.",
            },
            Self::Sending { .. } => "The job is being created.",
            Self::Unconfirmed { .. } => {
                "It is not confirmed that the job was created. If you launch again, it can run twice."
            }
            Self::Created { job, .. } => match job.state.as_deref().unwrap_or_default() {
                "queued" => "The job was created and is waiting to start.",
                "running" => "The job was created and is running.",
                "completed" => "The job was created and is done.",
                "completed_with_issues" => "The job was created and is done, with issues.",
                "failed" | "poisoned" => "The job was created and failed.",
                "cancelled" => "The job was created and then cancelled.",
                "awaiting_user" => {
                    "The job was created, but it stopped and waits for a person. You find it in the tab Jobs."
                }
                "stalled" | "awaiting_validation" => {
                    "The job was created, but it stopped. You find it in the tab Jobs."
                }
                _ => "The job was created. Its state is not known.",
            },
        };
        text.to_owned()
    }
}
