//! Code files on disk, without the screen toolkit: what is opened as text, what a save may overwrite, and
//! what changed outside the app. A save compares the content of the file with what was opened or saved
//! last, never only the time.
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use crate::code_editor::{Eol, TextBuffer};

/// Larger files are refused: the editor holds and highlights the whole text.
pub(super) const MAX_CODE_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// The start of the error of a save that did not write because the file is not the one that was opened.
pub(super) const CHANGED_ON_DISK: &str = "the file was changed outside Handshake";
const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

pub(super) type Hash = [u8; 32];

pub(super) fn hash(bytes: &[u8]) -> Hash {
    Sha256::digest(bytes).into()
}

/// The content of a file on disk; `None` when there is no file.
pub(super) fn disk_hash(path: &Path) -> Result<Option<Hash>, String> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let mut digest = Sha256::new();
    let mut part = vec![0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut part).map_err(|error| error.to_string())?;
        if read == 0 {
            return Ok(Some(digest.finalize().into()));
        }
        digest.update(&part[..read]);
    }
}

/// A path as a person writes it (without the Windows `\\?\` prefix of a resolved path).
pub(super) fn plain(path: &Path) -> String {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned(),
    }
}

/// A file read as text: the text without the byte order mark, and what a save needs to keep its form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DiskText {
    pub(super) text: String,
    pub(super) form: Baseline,
}

/// What a code tab was opened from or saved to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Baseline {
    /// Content of the file; `None` when the person expects no file at the path.
    pub(super) hash: Option<Hash>,
    pub(super) bom: bool,
    /// The file has both `\r\n` and lone `\n`: its text is written as it is.
    pub(super) mixed_new_lines: bool,
}

pub(super) fn decode(bytes: Vec<u8>) -> Result<DiskText, String> {
    let file_hash = hash(&bytes);
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        return Err("This file is UTF-16 text. Handshake opens UTF-8 text files.".to_owned());
    }
    if bytes.contains(&0) {
        return Err("This is not a text file, so it is not opened.".to_owned());
    }
    let bom = bytes.starts_with(&BOM);
    let mut text = String::from_utf8(bytes)
        .map_err(|_| "This file is not UTF-8 text, so it is not opened.".to_owned())?;
    if bom {
        text.drain(..BOM.len());
    }
    let crlf = text.matches("\r\n").count();
    let mixed_new_lines = crlf > 0 && crlf < text.matches('\n').count();
    Ok(DiskText { text, form: Baseline { hash: Some(file_hash), bom, mixed_new_lines } })
}

pub(super) fn read_text_file(path: &Path) -> Result<DiskText, String> {
    let meta = std::fs::metadata(path).map_err(|error| error.to_string())?;
    if !meta.is_file() {
        return Err("This is not a file.".to_owned());
    }
    let too_large = |bytes: u64| {
        format!(
            "This file is too large to open: {} MB. Handshake opens code files up to {} MB.",
            bytes.div_ceil(1024 * 1024),
            MAX_CODE_FILE_BYTES / (1024 * 1024),
        )
    };
    if meta.len() > MAX_CODE_FILE_BYTES {
        return Err(too_large(meta.len()));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_CODE_FILE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_CODE_FILE_BYTES {
        return Err(too_large(bytes.len() as u64));
    }
    decode(bytes)
}

/// The bytes to write. Typed and pasted lines get the line ending of the file; a byte order mark stays.
pub(super) fn encode(text: &str, form: Baseline, eol: Eol) -> Vec<u8> {
    let mut bytes = if form.bom { BOM.to_vec() } else { Vec::new() };
    if form.mixed_new_lines {
        bytes.extend_from_slice(text.as_bytes());
    } else {
        let unix = text.replace("\r\n", "\n");
        match eol {
            Eol::Crlf => bytes.extend_from_slice(unix.replace('\n', "\r\n").as_bytes()),
            Eol::Lf => bytes.extend_from_slice(unix.as_bytes()),
        }
    }
    bytes
}

/// Write a document to the file the person picked, with its byte order mark and line endings. `seen` is
/// what was there when they agreed to replace it. Returns the form of the written file.
pub(super) fn save_as(
    seen: Option<Hash>,
    text: &str,
    form: Baseline,
    eol: Eol,
    write: impl FnOnce(&[u8], Option<Option<Hash>>) -> Result<(), String>,
) -> Result<Baseline, String> {
    let bytes = encode(text, form, eol);
    write(&bytes, Some(seen))?;
    Ok(Baseline { hash: Some(hash(&bytes)), ..form })
}

/// The baselines of the open code documents, by document key. The save worker reads and updates them.
#[derive(Clone, Default)]
pub(super) struct Baselines(Arc<Mutex<HashMap<String, Baseline>>>);

impl Baselines {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Baseline>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn get(&self, key: &str) -> Option<Baseline> {
        self.map().get(key).copied()
    }

    pub(super) fn set(&self, key: &str, baseline: Baseline) {
        self.map().insert(key.to_owned(), baseline);
    }

    pub(super) fn is_empty(&self) -> bool {
        self.map().is_empty()
    }

    pub(super) fn remove(&self, key: &str) {
        self.map().remove(key);
    }

    /// Write the text of a document over its file, only when the file is still the one that was opened or
    /// saved last. `baseline` is taken when the save starts, so a tab closed meanwhile does not remove the
    /// check or the byte order mark. `write` gets the bytes and the content that the file must still have
    /// when it is replaced (`Some(None)`: there must be no file).
    pub(super) fn save(
        &self,
        key: &str,
        path: &Path,
        baseline: Option<Baseline>,
        text: &str,
        eol: Eol,
        write: impl FnOnce(&[u8], Option<Option<Hash>>) -> Result<(), String>,
    ) -> Result<(), String> {
        let Some(baseline) = baseline else {
            return write(text.as_bytes(), None);
        };
        let bytes = encode(text, baseline, eol);
        let written = hash(&bytes);
        let now = disk_hash(path)?;
        if now != baseline.hash && now != Some(written) {
            return Err(CHANGED_ON_DISK.to_owned());
        }
        write(&bytes, Some(now))?;
        // Not for a document that was closed or read anew meanwhile.
        if let Some(entry) = self.map().get_mut(key).filter(|entry| **entry == baseline) {
            entry.hash = Some(written);
        }
        Ok(())
    }
}

/// What is at the path of an open document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum OnDisk {
    Text(DiskText),
    /// A file that is not opened as text any more.
    Other { hash: Option<Hash>, why: String },
    Gone,
}

impl OnDisk {
    pub(super) fn hash(&self) -> Option<Hash> {
        match self {
            OnDisk::Text(disk) => disk.form.hash,
            OnDisk::Other { hash, .. } => *hash,
            OnDisk::Gone => None,
        }
    }
}

/// Time and length of a file, to read it only after it was touched.
pub(super) type Stamp = Option<(Option<SystemTime>, u64)>;

/// `None` when the file still has the stamp `seen`; otherwise its new stamp and content.
pub(super) fn look(path: &Path, seen: Option<Stamp>) -> Option<(Stamp, OnDisk)> {
    let stamp = match std::fs::metadata(path) {
        Ok(meta) => Some((meta.modified().ok(), meta.len())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        // Not readable at this moment: look again later.
        Err(_) => return None,
    };
    if seen == Some(stamp) {
        return None;
    }
    let disk = if stamp.is_none() {
        OnDisk::Gone
    } else {
        match read_text_file(path) {
            Ok(text) => OnDisk::Text(text),
            Err(why) => OnDisk::Other { hash: disk_hash(path).ok()?, why },
        }
    };
    Some((stamp, disk))
}

/// An outside change that the person has to decide about.
pub(super) struct Conflict {
    pub(super) key: String,
    pub(super) path: PathBuf,
    /// What the file holds now; `None` while it is read.
    pub(super) theirs: Option<OnDisk>,
}

/// What the app does about a look at an open file.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Seen {
    Nothing,
    /// The tab has no unsaved text: it takes the new content.
    Reload(DiskText),
    /// The person decides; a [`Conflict`] is open.
    Ask,
    /// The file of a tab without unsaved text is gone.
    Gone,
}

/// The outside changes of the open files.
#[derive(Default)]
pub(super) struct Watch {
    pub(super) stamps: HashMap<String, Stamp>,
    /// Content that the person already saw and left undecided.
    dismissed: HashMap<String, Option<Hash>>,
    pub(super) conflicts: Vec<Conflict>,
}

impl Watch {
    pub(super) fn forget(&mut self, key: &str) {
        self.stamps.remove(key);
        self.dismissed.remove(key);
        self.conflicts.retain(|conflict| conflict.key != key);
    }

    fn open(&mut self, key: &str, path: &Path, theirs: Option<OnDisk>) {
        match self.conflicts.iter_mut().find(|conflict| conflict.key == key) {
            Some(conflict) => conflict.theirs = theirs,
            None => self.conflicts.push(Conflict { key: key.to_owned(), path: path.to_owned(), theirs }),
        }
    }

    /// A save did not write: ask, after the file is read.
    pub(super) fn ask(&mut self, key: &str, path: &Path) {
        self.stamps.remove(key);
        self.dismissed.remove(key);
        self.open(key, path, None);
    }

    /// Decide later. The next save asks again; the same content does not ask again by itself.
    pub(super) fn later(&mut self, key: &str) {
        if let Some(theirs) = self.take(key).and_then(|conflict| conflict.theirs) {
            self.dismissed.insert(key.to_owned(), theirs.hash());
        }
    }

    pub(super) fn take(&mut self, key: &str) -> Option<Conflict> {
        let index = self.conflicts.iter().position(|conflict| conflict.key == key)?;
        Some(self.conflicts.remove(index))
    }

    pub(super) fn seen(&mut self, key: &str, path: &Path, disk: OnDisk, baseline: Baseline, dirty: bool) -> Seen {
        if disk.hash() == baseline.hash {
            self.dismissed.remove(key);
            self.take(key);
            return Seen::Nothing;
        }
        if self.conflicts.iter().any(|conflict| conflict.key == key) {
            self.open(key, path, Some(disk));
            return Seen::Nothing;
        }
        match disk {
            OnDisk::Text(text) if !dirty => Seen::Reload(text),
            OnDisk::Gone if !dirty => Seen::Gone,
            disk => {
                if self.dismissed.get(key) == Some(&disk.hash()) {
                    return Seen::Nothing;
                }
                self.open(key, path, Some(disk));
                Seen::Ask
            }
        }
    }
}

/// Unsaved code, kept in the account's own data folder (never in a project folder) until it is saved or
/// given up.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Unsaved {
    pub(super) key: String,
    /// Empty for text that has no file.
    pub(super) path: String,
    pub(super) workspace_id: String,
    /// The file the text was edited from, as in [`Baseline`].
    pub(super) hash: Option<Hash>,
    pub(super) bom: bool,
    pub(super) mixed_new_lines: bool,
    /// The line ending the document is saved with. The text alone does not always tell it.
    pub(super) crlf: bool,
    pub(super) text: String,
    /// The record file this was read from; it is removed once the text is written under this run's name.
    #[serde(skip)]
    pub(super) file: PathBuf,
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
pub(super) fn recovery_dir(account_id: &str) -> Option<PathBuf> {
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

pub(super) fn short_name(key: &str) -> String {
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
pub(super) fn records_to_restore(dir: &Path, workspace_id: &str) -> Vec<Unsaved> {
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
pub(super) fn opened_folders(dir: &Path) -> HashMap<String, String> {
    std::fs::read(dir.join("code-folders.map"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub(super) fn remember_folder(dir: &Path, workspace_id: &str, folder: &str) -> std::io::Result<()> {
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
pub(super) struct Keeper {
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
    pub(super) fn record_file(&self, dir: &Path, workspace_id: &str, key: &str) -> PathBuf {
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

    pub(super) fn write(&mut self, dir: &Path, record: Unsaved, text: TextBuffer) {
        self.send(Job::Write(dir.to_owned(), record, text));
    }

    pub(super) fn remove(&mut self, dir: &Path, workspace_id: &str, key: &str) {
        self.send(Job::Remove(dir.to_owned(), workspace_id.to_owned(), key.to_owned()));
    }

    /// Wait until everything asked for is on disk.
    pub(super) fn flush(&mut self, wait: Duration) -> bool {
        if self.jobs.is_none() {
            return true;
        }
        let (done, finished) = mpsc::channel();
        self.send(Job::Done(done));
        finished.recv_timeout(wait).is_ok()
    }

    pub(super) fn take_failure(&self) -> Option<String> {
        self.failed.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}
