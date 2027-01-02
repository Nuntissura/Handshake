use chrono::{DateTime, Utc};
use handshake_program_environment::Reader;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str;
use std::sync::Mutex;
use uuid::Uuid;

use crate::flight_recorder::{FlightRecorderActor, FlightRecorderEvent, FlightRecorderEventType};

static SESSION_WORKTREE_GIT_LOCK: Mutex<()> = Mutex::new(());

/// Tracks active session-level workspace allocations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionWorktreeAllocation {
    pub session_id: String,
    pub worktree_path: PathBuf,
}

impl SessionWorktreeAllocation {
    pub fn new(session_id: impl Into<String>, worktree_path: impl Into<PathBuf>) -> Self {
        Self {
            session_id: session_id.into(),
            worktree_path: worktree_path.into(),
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct SessionWorktreeRegistry {
    allocations: HashMap<String, PathBuf>,
}

impl SessionWorktreeRegistry {
    pub fn new() -> Self {
        Self {
            allocations: HashMap::new(),
        }
    }

    pub fn put(&mut self, allocation: SessionWorktreeAllocation) {
        self.allocations
            .insert(allocation.session_id, allocation.worktree_path);
    }

    pub fn get(&self, session_id: &str) -> Option<&PathBuf> {
        self.allocations.get(session_id)
    }

    pub fn remove(&mut self, session_id: &str) -> Option<SessionWorktreeAllocation> {
        self.allocations
            .remove(session_id)
            .map(|worktree_path| SessionWorktreeAllocation::new(session_id, worktree_path))
    }

    pub fn len(&self) -> usize {
        self.allocations.len()
    }

    pub fn is_empty(&self) -> bool {
        self.allocations.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &PathBuf)> {
        self.allocations.iter()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MergeBackConflictReport {
    pub conflicting_files: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MergeBackArtifact {
    pub session_id: String,
    pub worktree_path: String,
    pub produced_at: DateTime<Utc>,
    pub diff_patch: String,
    pub conflict_report: Option<MergeBackConflictReport>,
}

impl MergeBackArtifact {
    pub fn has_conflicts(&self) -> bool {
        self.conflict_report
            .as_ref()
            .is_some_and(|report| !report.conflicting_files.is_empty())
    }
}

/// INV-WS-002: Fail-closed isolation enforcement.
/// If the session has no worktree allocation in the registry, execution MUST be denied.
pub fn validate_session_has_isolation<'a>(
    registry: &'a SessionWorktreeRegistry,
    session_id: &str,
) -> Result<&'a PathBuf, IsolationDenial> {
    registry
        .get(session_id)
        .ok_or_else(|| IsolationDenial::NoIsolation {
            session_id: session_id.to_string(),
        })
}

/// Result of a cross-session access check.
/// When the path falls inside another session's worktree, this captures the
/// owning session id so callers can emit FR events regardless of approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CrossSessionCheckResult {
    /// Path does not belong to any other session -- no restriction.
    NoConflict,
    /// Path belongs to another session but operator approved access.
    ApprovedOverride { target_session: String },
    /// Path belongs to another session and access is denied (no approval).
    Denied { target_session: String },
}

/// INV-WS-003: Cross-session file access denial.
/// A session MUST NOT access paths inside another session's worktree unless
/// explicit operator approval is provided.
pub fn validate_no_cross_session_access(
    registry: &SessionWorktreeRegistry,
    session_id: &str,
    target_path: &Path,
    operator_approved: bool,
) -> Result<CrossSessionCheckResult, IsolationDenial> {
    for (other_session, worktree_path) in registry.iter() {
        if other_session == session_id {
            continue;
        }
        if target_path.starts_with(worktree_path) {
            if operator_approved {
                return Ok(CrossSessionCheckResult::ApprovedOverride {
                    target_session: other_session.clone(),
                });
            }
            return Err(IsolationDenial::CrossSessionAccess {
                source_session: session_id.to_string(),
                target_session: other_session.clone(),
                target_path: target_path.to_path_buf(),
            });
        }
    }
    Ok(CrossSessionCheckResult::NoConflict)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IsolationDenial {
    /// INV-WS-002: No worktree allocation exists for this session.
    NoIsolation { session_id: String },
    /// INV-WS-003: Path belongs to another session's worktree.
    CrossSessionAccess {
        source_session: String,
        target_session: String,
        target_path: PathBuf,
    },
}

impl std::fmt::Display for IsolationDenial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IsolationDenial::NoIsolation { session_id } => {
                write!(
                    f,
                    "INV-WS-002: no isolation established for session {session_id}; execution denied"
                )
            }
            IsolationDenial::CrossSessionAccess {
                source_session,
                target_session,
                target_path,
            } => {
                write!(
                    f,
                    "INV-WS-003: session {source_session} denied access to {} (owned by session {target_session})",
                    target_path.display()
                )
            }
        }
    }
}

impl std::error::Error for IsolationDenial {}

impl IsolationDenial {
    /// Build a Flight Recorder event for this denial.
    pub fn to_fr_event(&self, trace_id: Uuid) -> FlightRecorderEvent {
        match self {
            IsolationDenial::NoIsolation { session_id } => FlightRecorderEvent::new(
                FlightRecorderEventType::WorkspaceIsolationDenied,
                FlightRecorderActor::System,
                trace_id,
                json!({
                    "invariant": "INV-WS-002",
                    "session_id": session_id,
                    "reason": self.to_string(),
                }),
            ),
            IsolationDenial::CrossSessionAccess {
                source_session,
                target_session,
                target_path,
            } => FlightRecorderEvent::new(
                FlightRecorderEventType::WorkspaceCrossSessionDenied,
                FlightRecorderActor::System,
                trace_id,
                json!({
                    "invariant": "INV-WS-003",
                    "source_session": source_session,
                    "target_session": target_session,
                    "target_path": target_path.display().to_string(),
                    "reason": self.to_string(),
                }),
            ),
        }
    }
}

/// Build a Flight Recorder event for an operator-approved cross-session access.
pub fn cross_session_approved_fr_event(
    trace_id: Uuid,
    source_session: &str,
    target_session: &str,
    target_path: &Path,
) -> FlightRecorderEvent {
    FlightRecorderEvent::new(
        FlightRecorderEventType::WorkspaceCrossSessionApproved,
        FlightRecorderActor::Human,
        trace_id,
        json!({
            "invariant": "INV-WS-003",
            "source_session": source_session,
            "target_session": target_session,
            "target_path": target_path.display().to_string(),
            "operator_approved": true,
        }),
    )
}

/// INV-WS-002 enforcement entry point with FR event emission.
/// On denial, returns the `IsolationDenial` paired with a ready-to-record
/// `FlightRecorderEvent` so the caller can persist the audit trail.
pub fn enforce_workspace_isolation(
    registry: &SessionWorktreeRegistry,
    session_id: &str,
    trace_id: Uuid,
) -> Result<PathBuf, (IsolationDenial, FlightRecorderEvent)> {
    match validate_session_has_isolation(registry, session_id) {
        Ok(path) => Ok(path.clone()),
        Err(denial) => {
            let fr_event = denial.to_fr_event(trace_id);
            Err((denial, fr_event))
        }
    }
}

/// INV-WS-003 enforcement entry point with FR event emission.
/// On denial, returns the denial paired with a `FlightRecorderEvent`.
/// On approved override, returns the check result paired with the
/// operator-approved FR event so the override is auditable.
pub fn enforce_cross_session_access(
    registry: &SessionWorktreeRegistry,
    session_id: &str,
    target_path: &Path,
    operator_approved: bool,
    trace_id: Uuid,
) -> Result<
    (CrossSessionCheckResult, Option<FlightRecorderEvent>),
    (IsolationDenial, FlightRecorderEvent),
> {
    match validate_no_cross_session_access(registry, session_id, target_path, operator_approved) {
        Ok(CrossSessionCheckResult::ApprovedOverride { ref target_session }) => {
            let fr_event =
                cross_session_approved_fr_event(trace_id, session_id, target_session, target_path);
            Ok((
                CrossSessionCheckResult::ApprovedOverride {
                    target_session: target_session.clone(),
                },
                Some(fr_event),
            ))
        }
        Ok(result) => Ok((result, None)),
        Err(denial) => {
            let fr_event = denial.to_fr_event(trace_id);
            Err((denial, fr_event))
        }
    }
}

pub fn extract_conflicting_files_from_git_status_porcelain_z(status_output: &[u8]) -> Vec<String> {
    let mut files = Vec::new();
    let mut dedupe = HashSet::new();

    for segment in status_output.split(|byte| *byte == b'\0') {
        if segment.len() < 4 {
            continue;
        }

        let status = match segment
            .get(0..2)
            .and_then(|value| str::from_utf8(value).ok())
        {
            Some(value) => value,
            None => continue,
        };

        if !matches!(status, "DD" | "AU" | "UA" | "AA" | "UD" | "DU" | "UU") {
            continue;
        }

        let path = segment
            .get(3..)
            .and_then(|value| str::from_utf8(value).ok())
            .map(|path| path.split('\t').next().unwrap_or_default().to_string())
            .filter(|path| !path.is_empty());

        if let Some(path) = path {
            if dedupe.insert(path.clone()) {
                files.push(path);
            }
        }
    }

    files
}

pub fn collect_merge_back_artifact(
    worktree_path: &Path,
    session_id: impl Into<String>,
) -> io::Result<MergeBackArtifact> {
    let worktree_path = worktree_path.to_string_lossy().to_string();

    let status_output =
        run_git_text_command(&worktree_path, &["status", "--short", "--porcelain", "-z"])?;
    let diff_patch = run_git_text_command(&worktree_path, &["diff", "--binary"])?;
    let conflicting_files =
        extract_conflicting_files_from_git_status_porcelain_z(status_output.as_bytes());

    Ok(MergeBackArtifact {
        session_id: session_id.into(),
        worktree_path,
        produced_at: Utc::now(),
        diff_patch,
        conflict_report: if conflicting_files.is_empty() {
            None
        } else {
            Some(MergeBackConflictReport { conflicting_files })
        },
    })
}

pub fn session_worktree_path(repo_root: &Path, session_id: &str) -> PathBuf {
    if let Ok(root) = env::var("HANDSHAKE_SESSION_WORKTREE_ROOT") {
        let trimmed = root.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join(session_id);
        }
    }
    default_session_worktree_root(repo_root).join(session_id)
}

pub fn default_session_worktree_root(repo_root: &Path) -> PathBuf {
    repo_root
        .parent()
        .unwrap_or(repo_root)
        .join("Handshake_Artifacts")
        .join("handshake-tool")
        .join("session_worktrees")
}

pub fn ensure_session_worktree_allocation(
    repo_root: &Path,
    session_id: &str,
) -> io::Result<SessionWorktreeAllocation> {
    let _git_guard = SESSION_WORKTREE_GIT_LOCK
        .lock()
        .map_err(|_| io::Error::new(io::ErrorKind::Other, "session worktree git lock poisoned"))?;
    let worktree_path = session_worktree_path(repo_root, session_id);

    if worktree_path.exists() {
        let _ = git()?
            .arg("-C")
            .arg(repo_root)
            .args(["-c", "core.longpaths=true"])
            .args(["worktree", "remove", "--force"])
            .arg(&worktree_path)
            .output();
        if worktree_path.exists() {
            fs::remove_dir_all(&worktree_path)?;
        }
    }

    if let Some(parent) = worktree_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let output = git()?
        .arg("-C")
        .arg(repo_root)
        .args(["-c", "core.longpaths=true"])
        .args(["worktree", "add", "--detach"])
        .arg(&worktree_path)
        .arg("HEAD")
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!(
                "git worktree add failed for session {session_id} at {}: {stderr}",
                worktree_path.display()
            ),
        ));
    }

    Ok(SessionWorktreeAllocation::new(session_id, worktree_path))
}

pub fn cleanup_session_worktree(repo_root: &Path, worktree_path: &Path) -> io::Result<()> {
    let _git_guard = SESSION_WORKTREE_GIT_LOCK
        .lock()
        .map_err(|_| io::Error::new(io::ErrorKind::Other, "session worktree git lock poisoned"))?;
    let output = git()?
        .arg("-C")
        .arg(repo_root)
        .args(["-c", "core.longpaths=true"])
        .args(["worktree", "remove", "--force"])
        .arg(worktree_path)
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!(
                "git worktree remove failed for {}: {stderr}",
                worktree_path.display()
            ),
        ));
    }
    Ok(())
}

/// Git for a folder that a model works in: no credential of the person for the programs that a repository names.
fn git() -> io::Result<Command> {
    handshake_program_environment::command("git", Reader::Model, &[])
}

fn run_git_text_command(cwd: &str, args: &[&str]) -> io::Result<String> {
    let output = git()?
        .arg("-C")
        .arg(cwd)
        .args(["-c", "core.longpaths=true"])
        .args(args)
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!(
                "git command failed for {cwd} with args {:?}: {stderr}",
                args
            ),
        ));
    }

    String::from_utf8(output.stdout)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "git output was not valid UTF-8"))
}
