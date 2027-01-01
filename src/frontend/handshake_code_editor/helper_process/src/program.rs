use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::{Child, Command};

use crate::tree::Tree;
use crate::{FolderTrust, Framing};

/// A program to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    /// Absolute path of the program.
    pub path: PathBuf,
    pub args: Vec<OsString>,
    /// Added to the environment of Handshake; `None` takes a variable away.
    pub env: Vec<(OsString, Option<OsString>)>,
    /// The folder it runs in.
    pub folder: PathBuf,
    project: Option<PathBuf>,
}

impl Program {
    /// A program that works for a project. It starts only when the person trusts `project`.
    pub fn for_project(path: impl Into<PathBuf>, project: impl Into<PathBuf>) -> Self {
        let project = project.into();
        Self {
            path: path.into(),
            args: Vec::new(),
            env: Vec::new(),
            folder: project.clone(),
            project: Some(project),
        }
    }

    /// A program that reads nothing of any project, such as a question for its version. It runs in its own folder.
    pub fn without_project(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        Self {
            folder: path.parent().map(Path::to_path_buf).unwrap_or_default(),
            path,
            args: Vec::new(),
            env: Vec::new(),
            project: None,
        }
    }

    /// The project whose trust is needed.
    pub fn project(&self) -> Option<&Path> {
        self.project.as_deref()
    }

    pub fn args<A: Into<OsString>>(mut self, args: impl IntoIterator<Item = A>) -> Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn env(mut self, name: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((name.into(), Some(value.into())));
        self
    }

    /// Starts it with three pipes, without a window, as the root of a process tree of its own.
    pub(crate) fn spawn(&self, memory: Option<usize>, trust: &dyn FolderTrust) -> Result<(Child, Tree), StartError> {
        for path in [Some(&self.path), Some(&self.folder), self.project.as_ref()].into_iter().flatten() {
            if !path.is_absolute() {
                return Err(StartError::NotAbsolute(path.clone()));
            }
        }
        if let Some(project) = &self.project {
            // Takes `..` out, so that the question is about the folder that is really meant.
            let project = std::path::absolute(project).map_err(StartError::Io)?;
            if !trust.is_trusted(&project) {
                return Err(StartError::NotTrusted(project));
            }
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(StartError::NoRuntime);
        }
        let mut command = Command::new(&self.path);
        command
            .args(&self.args)
            .current_dir(&self.folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (name, value) in &self.env {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        Tree::spawn(&mut command, memory).map_err(StartError::Io)
    }
}

#[derive(Debug, Clone)]
pub struct Limits {
    pub framing: Framing,
    /// The largest message the program may send.
    pub message_bytes: usize,
    /// How much may wait for a program that reads slowly.
    pub waiting_bytes: usize,
    /// How long the program may take to read one message. After that it counts as stuck and is ended.
    pub write: Duration,
    /// How much of the end of its stderr is kept.
    pub stderr_bytes: usize,
    /// The most memory the program and everything it starts may use together. Windows only.
    pub memory: Option<usize>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            framing: Framing::ContentLength,
            message_bytes: 64 * 1024 * 1024,
            waiting_bytes: 64 * 1024 * 1024,
            write: Duration::from_secs(30),
            stderr_bytes: 64 * 1024,
            memory: None,
        }
    }
}

#[derive(Debug)]
pub enum StartError {
    /// The person has not trusted this project folder.
    NotTrusted(PathBuf),
    NotAbsolute(PathBuf),
    /// It crashed a moment ago; try again after this time.
    Waiting(Duration),
    /// It crashed too often. `stderr` is the end of what it wrote the last time.
    TooManyCrashes { stderr: String },
    /// Not called on a tokio runtime.
    NoRuntime,
    Io(std::io::Error),
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotTrusted(folder) => write!(f, "the folder {} is not trusted", folder.display()),
            Self::NotAbsolute(path) => write!(f, "{} is not an absolute path", path.display()),
            Self::Waiting(time) => write!(f, "it crashed; the next start is in {} ms", time.as_millis()),
            Self::TooManyCrashes { stderr } if stderr.trim().is_empty() => write!(f, "it crashed too often"),
            Self::TooManyCrashes { stderr } => write!(f, "it crashed too often: {}", stderr.trim()),
            Self::NoRuntime => write!(f, "there is no runtime to start it on"),
            Self::Io(error) => write!(f, "it did not start: {error}"),
        }
    }
}

impl std::error::Error for StartError {}
