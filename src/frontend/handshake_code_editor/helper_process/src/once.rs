use std::fmt;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::{FolderTrust, Program, StartError};

#[derive(Debug, Clone)]
pub struct RunLimits {
    pub time: Duration,
    /// The most it may write to stdout, and to stderr.
    pub output_bytes: usize,
    /// The most memory it and everything it starts may use together. Windows only.
    pub memory: Option<usize>,
}

impl Default for RunLimits {
    fn default() -> Self {
        Self { time: Duration::from_secs(10), output_bytes: 64 * 1024 * 1024, memory: None }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(Debug)]
pub enum RunError {
    Start(StartError),
    /// It took longer than the time limit and was ended.
    TooLong,
    /// It wrote more than the limit and was ended. Part of an output is never returned as if it were whole.
    TooMuchOutput,
    Io(std::io::Error),
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Start(error) => error.fmt(f),
            Self::TooLong => write!(f, "it took too long"),
            Self::TooMuchOutput => write!(f, "it wrote too much"),
            Self::Io(error) => write!(f, "it could not be read: {error}"),
        }
    }
}

impl std::error::Error for RunError {}

/// Runs a program to its end with `input` on its stdin. Dropping the future ends the program.
pub async fn run_to_end(
    program: &Program,
    input: &[u8],
    limits: &RunLimits,
    trust: &dyn FolderTrust,
) -> Result<Output, RunError> {
    // `tree` is dropped on every way out of here, and ends what is left.
    let (mut child, tree) = program.spawn(limits.memory, trust).map_err(RunError::Start)?;
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let write = async {
        if let Some(mut stdin) = stdin {
            // A program may end without reading everything; its exit code tells what that means.
            let _ = stdin.write_all(input).await;
            let _ = stdin.shutdown().await;
        }
        Ok(())
    };
    let most = limits.output_bytes as u64 + 1;
    let read = async |stream: Option<Box<dyn tokio::io::AsyncRead + Send + Unpin>>| {
        let mut bytes = Vec::new();
        if let Some(stream) = stream {
            stream.take(most).read_to_end(&mut bytes).await.map_err(RunError::Io)?;
        }
        if bytes.len() as u64 == most {
            return Err(RunError::TooMuchOutput);
        }
        Ok(bytes)
    };
    let run = async {
        let ((), stdout, stderr) = tokio::try_join!(
            write,
            read(stdout.map(|stream| Box::new(stream) as _)),
            read(stderr.map(|stream| Box::new(stream) as _)),
        )?;
        let status = child.wait().await.map_err(RunError::Io)?;
        Ok(Output { code: status.code(), stdout, stderr })
    };
    let result = tokio::time::timeout(limits.time, run).await.unwrap_or(Err(RunError::TooLong));
    tree.end();
    result
}
