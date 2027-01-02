use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::tree::{RunningProcess, Tree};
use crate::{FolderTrust, Framing, Limits, Program, StartError};

/// How long a program may live on after it closed its output, and how long its last text is waited for.
const LAST_WORDS: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// We asked for it.
    Asked,
    /// It ended by itself.
    Itself,
    /// It closed its output or wrote something that is no message.
    BrokenOutput,
    /// It did not read its input within the time limit.
    NotReading,
    /// Its owner called [`Helper::end_stuck`].
    Stuck,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct End {
    pub reason: EndReason,
    pub code: Option<i32>,
    /// The end of what it wrote to stderr.
    pub stderr: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendError {
    Ended,
    /// The program reads too slowly; this message was not sent.
    TooMuchWaiting,
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Ended => "the program has ended",
            Self::TooMuchWaiting => "the program does not read its input fast enough",
        })
    }
}

impl std::error::Error for SendError {}

struct Shared {
    tree: Tree,
    asked: AtomicBool,
    /// Why we ended it, when that was not asked for.
    failure: Mutex<Option<EndReason>>,
    stderr: Mutex<VecDeque<u8>>,
    waiting: AtomicUsize,
    end: watch::Sender<Option<End>>,
}

impl Shared {
    fn fail(&self, reason: EndReason) {
        lock(&self.failure).get_or_insert(reason);
        self.tree.end();
    }

    fn stderr(&self) -> String {
        let bytes: Vec<u8> = lock(&self.stderr).iter().copied().collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// A running helper program. Dropping it ends the program and everything it started.
pub struct Helper {
    shared: Arc<Shared>,
    input: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    limits: Limits,
    pid: u32,
}

/// Where the program wrote a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// What the program sends. What it wrote before its end can still be read after it.
pub struct Messages(mpsc::Receiver<(Stream, Vec<u8>)>);

impl Messages {
    /// The next message. With [`Limits::live_stderr`] use [`next_marked`](Self::next_marked), which tells the streams
    /// apart.
    pub async fn next(&mut self) -> Option<Vec<u8>> {
        self.next_marked().await.map(|(_, message)| message)
    }

    pub async fn next_marked(&mut self) -> Option<(Stream, Vec<u8>)> {
        self.0.recv().await
    }
}

impl Helper {
    pub fn start(program: &Program, limits: &Limits, trust: &dyn FolderTrust) -> Result<(Self, Messages), StartError> {
        Self::start_watched(program, limits, trust, |_| {})
    }

    /// `on_end` runs once, before the end is visible to others.
    pub(crate) fn start_watched(
        program: &Program,
        limits: &Limits,
        trust: &dyn FolderTrust,
        on_end: impl FnOnce(&End) + Send + 'static,
    ) -> Result<(Self, Messages), StartError> {
        let (mut child, tree) = program.spawn(limits.memory, trust)?;
        let pid = child.id().unwrap_or_default();
        let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(StartError::Io(std::io::Error::other("it has no streams")));
        };
        let shared = Arc::new(Shared {
            tree,
            asked: AtomicBool::new(false),
            failure: Mutex::default(),
            stderr: Mutex::default(),
            waiting: AtomicUsize::new(0),
            end: watch::Sender::new(None),
        });
        let (input, outgoing) = mpsc::unbounded_channel();
        let (incoming, messages) = mpsc::channel(64);
        tokio::spawn(write_input(Arc::clone(&shared), stdin, outgoing, limits.write));
        let live = limits.live_stderr.then(|| incoming.clone());
        tokio::spawn(read_output(Arc::clone(&shared), stdout, incoming, limits.clone()));
        let last_words = tokio::spawn(read_stderr(Arc::clone(&shared), stderr, live, limits.clone()));
        tokio::spawn(wait_for_end(Arc::clone(&shared), child, last_words, on_end));
        let helper = Self { shared, input: Mutex::new(Some(input)), limits: limits.clone(), pid };
        Ok((helper, Messages(messages)))
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn is_running(&self) -> bool {
        self.shared.end.borrow().is_none()
    }

    /// Hands over one message without its framing.
    pub fn send(&self, message: Vec<u8>) -> Result<(), SendError> {
        let input = lock(&self.input);
        let Some(input) = input.as_ref().filter(|_| self.is_running()) else {
            return Err(SendError::Ended);
        };
        let frame = self.limits.framing.frame(message);
        let size = frame.len();
        // One message always fits, however large.
        let waiting = self.shared.waiting.load(Ordering::Acquire);
        if waiting > 0 && waiting + size > self.limits.waiting_bytes {
            return Err(SendError::TooMuchWaiting);
        }
        self.shared.waiting.fetch_add(size, Ordering::AcqRel);
        input.send(frame).map_err(|_| SendError::Ended)
    }

    /// The end of what it wrote to stderr until now.
    pub fn stderr(&self) -> String {
        self.shared.stderr()
    }

    pub fn end(&self) -> Option<End> {
        self.shared.end.borrow().clone()
    }

    pub async fn ended(&self) -> End {
        let mut end = self.shared.end.subscribe();
        let end = end.wait_for(Option::is_some).await;
        // The sender lives in `self.shared`, so the wait cannot fail while this borrow lasts.
        end.ok().and_then(|end| end.clone()).unwrap_or(End { reason: EndReason::Asked, code: None, stderr: String::new() })
    }

    /// Sends what still waits, closes its input and gives it `grace` to end by itself.
    pub async fn stop(&self, grace: Duration) -> End {
        self.shared.asked.store(true, Ordering::Release);
        lock(&self.input).take();
        if tokio::time::timeout(grace, self.ended()).await.is_err() {
            self.shared.tree.end();
        }
        self.ended().await
    }

    /// Ends it because it does not answer any more. Unlike [`kill`](Self::kill) this counts as a crash.
    pub fn end_stuck(&self) {
        self.shared.fail(EndReason::Stuck);
    }

    /// Everything that runs in its tree now, the program itself included.
    pub fn running(&self) -> Vec<RunningProcess> {
        self.shared.tree.running()
    }

    /// Ends it and everything it started, without waiting.
    pub fn kill(&self) {
        self.shared.asked.store(true, Ordering::Release);
        self.shared.tree.end();
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        self.kill();
    }
}

async fn write_input(
    shared: Arc<Shared>,
    mut stdin: ChildStdin,
    mut outgoing: mpsc::UnboundedReceiver<Vec<u8>>,
    limit: Duration,
) {
    while let Some(frame) = outgoing.recv().await {
        let written = tokio::time::timeout(limit, async {
            stdin.write_all(&frame).await?;
            stdin.flush().await
        })
        .await;
        shared.waiting.fetch_sub(frame.len(), Ordering::AcqRel);
        match written {
            Ok(Ok(())) => {}
            // It closed its input. Whether it also ends is seen by the others.
            Ok(Err(_)) => return,
            Err(_) => return shared.fail(EndReason::NotReading),
        }
    }
}

async fn read_output(
    shared: Arc<Shared>,
    stdout: impl AsyncRead + Unpin,
    incoming: mpsc::Sender<(Stream, Vec<u8>)>,
    limits: Limits,
) {
    let mut stdout = BufReader::new(stdout);
    loop {
        match limits.framing.read(&mut stdout, limits.message_bytes).await {
            Ok(Some(message)) => {
                if incoming.send((Stream::Stdout, message)).await.is_err() {
                    // Nobody listens any more. Keep reading, so that the program does not get stuck on a full pipe.
                    let _ = tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await;
                    return;
                }
            }
            Ok(None) => break,
            Err(_) => return shared.fail(EndReason::BrokenOutput),
        }
    }
    drop(incoming);
    if limits.framing == Framing::Lines {
        return; // No protocol: it may go on without this stream.
    }
    let mut end = shared.end.subscribe();
    let ended = tokio::time::timeout(LAST_WORDS * 2, end.wait_for(Option::is_some)).await.is_ok();
    if !ended {
        shared.fail(EndReason::BrokenOutput);
    }
}

async fn read_stderr(
    shared: Arc<Shared>,
    mut stderr: impl AsyncRead + Unpin,
    mut live: Option<mpsc::Sender<(Stream, Vec<u8>)>>,
    limits: Limits,
) {
    let mut part = vec![0; 8 * 1024];
    let mut line = Vec::new();
    while let Ok(read @ 1..) = stderr.read(&mut part).await {
        {
            let mut kept = lock(&shared.stderr);
            kept.extend(&part[..read]);
            let too_many = kept.len().saturating_sub(limits.stderr_bytes);
            kept.drain(..too_many);
        }
        if live.is_none() {
            continue;
        }
        for piece in part[..read].split_inclusive(|byte| *byte == b'\n') {
            line.extend(piece);
            // A line above the limit comes in parts.
            if line.ends_with(b"\n") || line.len() >= limits.message_bytes {
                deliver_line(&mut live, std::mem::take(&mut line)).await;
            }
        }
    }
    if !line.is_empty() {
        deliver_line(&mut live, line).await;
    }
}

async fn deliver_line(live: &mut Option<mpsc::Sender<(Stream, Vec<u8>)>>, mut line: Vec<u8>) {
    if line.ends_with(b"\n") {
        line.pop();
        if line.ends_with(b"\r") {
            line.pop();
        }
    }
    if let Some(sender) = live {
        if sender.send((Stream::Stderr, line)).await.is_err() {
            *live = None; // Nobody listens any more.
        }
    }
}

async fn wait_for_end(shared: Arc<Shared>, mut child: Child, last_words: JoinHandle<()>, on_end: impl FnOnce(&End)) {
    let status = child.wait().await;
    // What it started ends with it.
    shared.tree.end();
    let _ = tokio::time::timeout(LAST_WORDS, last_words).await;
    let reason = if shared.asked.load(Ordering::Acquire) {
        EndReason::Asked
    } else {
        lock(&shared.failure).unwrap_or(EndReason::Itself)
    };
    let end = End { reason, code: status.ok().and_then(|status| status.code()), stderr: shared.stderr() };
    on_end(&end);
    shared.end.send_replace(Some(end));
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
