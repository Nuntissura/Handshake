//! The safety copies of unsaved code, and the folder each workspace has open.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use document_state::file_meta::Eol;
use handshake_text_mechanics::buffer::TextBuffer;

use crate::text::{hash, read_text_file, Hash};

/// Unsaved code, kept in the account's own data folder (never in a project folder) until it is saved or
/// given up.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Unsaved {
    pub key: String,
    /// Empty for text that has no file.
    pub path: String,
    pub workspace_id: String,
    /// The file the text was edited from, as in [`Baseline`].
    pub hash: Option<Hash>,
    pub bom: bool,
    pub mixed_new_lines: bool,
    /// The line ending the document is saved with. The text alone does not always tell it.
    pub crlf: bool,
    pub text: String,
    /// The record file this was read from; it is removed once the text is written under this run's name.
    #[serde(skip)]
    pub file: PathBuf,
}

/// Where the recovery copies of all accounts are: `unsaved-code` in Handshake's data folder, so that it is
/// found, moved and backed up with the rest. The data folder is chosen as the server chooses it
/// (`HANDSHAKE_DATA_DIR`, else `handshake` under the local application data); the app knows it only from
/// its own environment. `HANDSHAKE_UNSAVED_CODE_DIR` moves this folder alone (tests).
fn recovery_root(
    own: Option<std::ffi::OsString>,
    data: Option<std::ffi::OsString>,
    local: Option<PathBuf>,
) -> Option<PathBuf> {
    let set = |value: Option<std::ffi::OsString>| value.filter(|value| !value.is_empty()).map(PathBuf::from);
    set(own).or_else(|| set(data).or_else(|| local.map(|local| local.join("handshake"))).map(|data| data.join("unsaved-code")))
}

/// The folder of one account.
pub fn recovery_dir(account_id: &str) -> Option<PathBuf> {
    let root = recovery_root(
        std::env::var_os("HANDSHAKE_UNSAVED_CODE_DIR"),
        std::env::var_os("HANDSHAKE_DATA_DIR"),
        dirs::data_local_dir(),
    )?;
    let account: String = account_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    (!account.is_empty()).then(|| root.join(account))
}

pub fn short_name(key: &str) -> String {
    hash(key.as_bytes()).iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

/// Tells the record files of this run from those that earlier runs left.
fn run() -> &'static str {
    static RUN: OnceLock<String> = OnceLock::new();
    RUN.get_or_init(|| {
        let started = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        format!("{}-{:x}", std::process::id(), started.map_or(0, |since| since.as_nanos()))
    })
}

/// The writer name of one shell. Signing out and in builds a new shell in the same run.
fn new_writer() -> String {
    static SHELLS: AtomicU64 = AtomicU64::new(0);
    format!("{}.{}", run(), SHELLS.fetch_add(1, Ordering::Relaxed))
}

/// One file for each writer, workspace and document: a copy of one workspace never replaces that of another,
/// and nothing typed now replaces a record that an earlier run or shell left, whether or not it was read yet.
fn record_file(dir: &Path, workspace_id: &str, key: &str, writer: &str) -> PathBuf {
    dir.join(format!("{}-{writer}.json", short_name(&format!("{workspace_id}\n{key}"))))
}

/// A run keeps this file locked while it lives, so that no other Handshake takes over its records.
fn run_lock(dir: &Path, run: &str) -> PathBuf {
    dir.join(format!("run-{run}.lock"))
}

fn hold_run_lock(dir: &Path) {
    static HELD: Mutex<Vec<(PathBuf, std::fs::File)>> = Mutex::new(Vec::new());
    let path = run_lock(dir, run());
    let mut held = HELD.lock().unwrap_or_else(|error| error.into_inner());
    if held.iter().any(|(held, _)| *held == path) {
        return;
    }
    // Where the drive cannot lock, the records are written all the same.
    if let Ok(file) = std::fs::File::create(&path) {
        if file.try_lock().is_ok() {
            held.push((path, file));
        }
    }
}

/// Whether the record belongs to another Handshake that is still running.
fn of_a_live_run(dir: &Path, record: &Path) -> bool {
    let stem = record.file_stem().and_then(|stem| stem.to_str());
    let Some((_, writer)) = stem.and_then(|stem| stem.split_once('-')) else { return false };
    let process = writer.split_once('.').map_or(writer, |(process, _)| process);
    if process == run() {
        return false;
    }
    let Ok(lock) = std::fs::OpenOptions::new().write(true).open(run_lock(dir, process)) else { return false };
    matches!(lock.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

/// Written beside and renamed, so a forced end leaves the old record or the new one, never half of one.
fn write_record(dir: &Path, record: &Unsaved, writer: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    // Before the first record: whoever finds one can tell that its writer is alive.
    hold_run_lock(dir);
    let target = record_file(dir, &record.workspace_id, &record.key, writer);
    let temporary = target.with_extension("tmp");
    let mut file = std::fs::File::create(&temporary)?;
    file.write_all(&serde_json::to_vec(record)?)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, &target)?;
    // Only now is the record this text was read from of no use.
    if !record.file.as_os_str().is_empty() && record.file != target {
        let _ = std::fs::remove_file(&record.file);
    }
    Ok(())
}

fn remove_record(dir: &Path, workspace_id: &str, key: &str, writer: &str) {
    let target = record_file(dir, workspace_id, key, writer);
    let _ = std::fs::remove_file(target.with_extension("tmp"));
    let _ = std::fs::remove_file(target);
}

/// The records of a workspace that still differ from their files, the newest first for each document.
/// A record that says what its file says was saved; it is removed. An unreadable record stays on disk.
pub fn records_to_restore(dir: &Path, workspace_id: &str) -> Vec<Unsaved> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut found: Vec<(SystemTime, Unsaved)> = Vec::new();
    for file in entries.flatten().map(|entry| entry.path()) {
        if file.extension().and_then(|value| value.to_str()) != Some("json") || of_a_live_run(dir, &file) {
            continue;
        }
        let Some(mut record) = std::fs::read(&file).ok().and_then(|bytes| serde_json::from_slice::<Unsaved>(&bytes).ok())
        else {
            continue;
        };
        if !record.workspace_id.is_empty() && record.workspace_id != workspace_id {
            continue;
        }
        let written = std::fs::metadata(&file).and_then(|meta| meta.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
        record.file = file;
        let disk = (!record.path.is_empty()).then(|| read_text_file(Path::new(&record.path)).ok()).flatten();
        // Equal text is not enough: a changed line ending is unsaved work too.
        let saved = disk.is_some_and(|disk| {
            // Mixed line endings are written as they are, so only the very same text is saved.
            if record.mixed_new_lines {
                return disk.text == record.text;
            }
            let same_endings =
                !disk.text.contains('\n') || (Eol::detect(&disk.text) == Eol::Crlf) == record.crlf;
            same_endings && disk.text.replace("\r\n", "\n") == record.text.replace("\r\n", "\n")
        });
        if saved {
            let _ = std::fs::remove_file(&record.file);
            continue;
        }
        found.push((written, record));
    }
    found.sort_by(|(a_time, a), (b_time, b)| a.key.cmp(&b.key).then(b_time.cmp(a_time)));
    found.into_iter().map(|(_, record)| record).collect()
}

/// The folder the person opened in each workspace, kept beside the unsaved code of the account.
pub fn opened_folders(dir: &Path) -> HashMap<String, String> {
    std::fs::read(dir.join("code-folders.map"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn remember_folder(dir: &Path, workspace_id: &str, folder: &str) -> std::io::Result<()> {
    let mut folders = opened_folders(dir);
    folders.insert(workspace_id.to_owned(), folder.to_owned());
    std::fs::create_dir_all(dir)?;
    let temporary = dir.join("code-folders.tmp");
    let mut file = std::fs::File::create(&temporary)?;
    file.write_all(&serde_json::to_vec(&folders)?)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, dir.join("code-folders.map"))
}

enum Job {
    Write(PathBuf, Unsaved, TextBuffer),
    Remove(PathBuf, String, String),
    Done(mpsc::Sender<()>),
}

/// Writes and removes the records on its own thread, in the order asked.
pub struct Keeper {
    jobs: Option<mpsc::Sender<Job>>,
    failed: Arc<Mutex<Option<String>>>,
    /// Part of the names of the records written and removed here.
    writer: String,
}

impl Default for Keeper {
    fn default() -> Self {
        Self { jobs: None, failed: Arc::default(), writer: new_writer() }
    }
}

impl Keeper {
    /// Where the copy of this document is written.
    pub fn record_file(&self, dir: &Path, workspace_id: &str, key: &str) -> PathBuf {
        record_file(dir, workspace_id, key, &self.writer)
    }

    fn send(&mut self, job: Job) {
        if self.jobs.is_none() {
            let (sender, receiver) = mpsc::channel::<Job>();
            let failed = Arc::clone(&self.failed);
            let writer = self.writer.clone();
            let worker = std::thread::Builder::new().name("unsaved-code".to_owned()).spawn(move || {
                for job in receiver {
                    match job {
                        Job::Write(dir, mut record, text) => {
                            record.text = text.to_string();
                            if let Err(error) = write_record(&dir, &record, &writer) {
                                *failed.lock().unwrap_or_else(|e| e.into_inner()) = Some(error.to_string());
                            }
                        }
                        Job::Remove(dir, workspace_id, key) => remove_record(&dir, &workspace_id, &key, &writer),
                        Job::Done(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            });
            self.jobs = worker.is_ok().then_some(sender);
        }
        let sent = self.jobs.as_ref().is_some_and(|jobs| jobs.send(job).is_ok());
        if !sent {
            *self.failed.lock().unwrap_or_else(|e| e.into_inner()) = Some("the writer is not running".to_owned());
        }
    }

    pub fn write(&mut self, dir: &Path, record: Unsaved, text: TextBuffer) {
        self.send(Job::Write(dir.to_owned(), record, text));
    }

    pub fn remove(&mut self, dir: &Path, workspace_id: &str, key: &str) {
        self.send(Job::Remove(dir.to_owned(), workspace_id.to_owned(), key.to_owned()));
    }

    /// Wait until everything asked for is on disk.
    pub fn flush(&mut self, wait: Duration) -> bool {
        if self.jobs.is_none() {
            return true;
        }
        let (done, finished) = mpsc::channel();
        self.send(Job::Done(done));
        finished.recv_timeout(wait).is_ok()
    }

    pub fn take_failure(&self) -> Option<String> {
        self.failed.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}
