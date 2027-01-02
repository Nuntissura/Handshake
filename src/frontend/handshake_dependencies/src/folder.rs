//! The folder of one item: a folder for each version with a list of its files, and the file that says which one counts.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::InstallError;

const INSTALLED: &str = "installed.json";
const LOCK: &str = "lock";
const WORK: &str = "work";
const FILES: &str = ".files.json";
const PART: &str = "part";

/// The version that counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installed {
    pub version: String,
    /// The name of its folder in the folder of the item.
    pub folder: String,
    /// By name, from its folder on.
    pub programs: BTreeMap<String, PathBuf>,
    /// The one before it, to go back to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<Box<Installed>>,
}

/// How closely to look at the files.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Contents {
    Sizes,
    Bytes,
}

/// The files that we placed, from the folder of their version on.
pub(crate) type Files = BTreeMap<PathBuf, Placed>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Placed {
    pub bytes: u64,
    pub sha256: String,
}

fn is_inside(path: &Path) -> bool {
    !path.as_os_str().is_empty() && path.components().all(|part| matches!(part, Component::Normal(_)))
}

impl Installed {
    pub fn read(folder: &Path, id: &str) -> Option<Self> {
        let text = fs::read(folder.join(id).join(INSTALLED)).ok()?;
        // A damaged file must not lead out of the folder.
        let safe = |one: &Self| is_inside(Path::new(&one.folder)) && one.programs.values().all(|path| is_inside(path));
        let installed = serde_json::from_slice::<Self>(&text).ok().filter(safe)?;
        installed.previous.as_deref().is_none_or(safe).then_some(installed)
    }

    /// Whether all its files are still as we placed them. Files of others do not matter.
    pub(crate) fn is_whole(&self, item: &Path, contents: Contents) -> bool {
        let version = item.join(&self.folder);
        let Ok(files) = read_files(&version) else { return false };
        files.iter().all(|(path, placed)| {
            let path = version.join(path);
            let size = path.metadata().is_ok_and(|data| data.is_file() && data.len() == placed.bytes);
            size && match contents {
                Contents::Sizes => true,
                Contents::Bytes => sum_of(&path).is_ok_and(|sum| sum == placed.sha256),
            }
        })
    }
}

/// Where the download with this name is in the folder of its item.
pub(crate) fn part(item: &Path, name: &str) -> PathBuf {
    item.join(name).with_extension(PART)
}

pub(crate) struct ItemFolder {
    path: PathBuf,
    installed: Option<Installed>,
    /// Held as long as this lives, also against another Handshake.
    lock: File,
}

/// A folder for work, empty at the start and gone at the end.
pub(crate) struct Work(PathBuf);

impl Work {
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let _ = delete(&self.0);
    }
}

impl ItemFolder {
    pub(crate) fn open(folder: &Path, id: &str) -> Result<Self, InstallError> {
        if !is_inside(Path::new(id)) {
            return Err(io::Error::other("it has no usable name").into());
        }
        let path = folder.join(id);
        fs::create_dir_all(&path)?;
        let lock = File::create(path.join(LOCK))?;
        lock.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => InstallError::Busy,
            TryLockError::Error(error) => error.into(),
        })?;
        Ok(Self { installed: Installed::read(folder, id), path, lock })
    }

    /// A download so far. It stays for the next time when it is cut off.
    pub(crate) fn part(&self, name: &str) -> PathBuf {
        part(&self.path, name)
    }

    pub(crate) fn work(&self) -> Result<Work, InstallError> {
        let path = self.path.join(WORK);
        // What an installation left that was cut off.
        delete(&path)?;
        fs::create_dir(&path)?;
        Ok(Work(path))
    }

    /// Makes `contents` the version that counts. What was there stays until this has succeeded.
    pub(crate) fn take(
        mut self,
        contents: &Path,
        files: &Files,
        version: &str,
        programs: BTreeMap<String, PathBuf>,
    ) -> Result<Installed, InstallError> {
        // The folder of the same version may be in use, so a second one gets a number.
        let names = std::iter::once(version.to_owned()).chain((2..).map(|number| format!("{version}_{number}")));
        let mut free = names.filter(|name| !self.path.join(name).exists());
        let folder = free.next().unwrap_or_default();
        let place = self.path.join(&folder);
        write_whole(&files_of(&place), &serde_json::to_vec(files).map_err(io::Error::from)?)?;
        rename_scanned(contents, &place)?;
        let previous = self.installed.take().and_then(|mut before| {
            let earlier = before.previous.take();
            // A repair of the same version is no version to go back from.
            if before.version == version { earlier } else { Some(Box::new(before)) }
        });
        let installed = Installed { version: version.to_owned(), folder, programs, previous };
        self.write(&installed)?;
        self.clean(Some(&installed));
        Ok(installed)
    }

    pub(crate) fn roll_back(mut self) -> Result<Installed, InstallError> {
        let mut current = self.installed.take().ok_or(InstallError::NothingBefore)?;
        let mut before = *current.previous.take().ok_or(InstallError::NothingBefore)?;
        if !before.is_whole(&self.path, Contents::Sizes) {
            return Err(InstallError::NothingBefore);
        }
        before.previous = Some(Box::new(current));
        self.write(&before)?;
        Ok(before)
    }

    /// Deletes what we placed. What still runs cannot be deleted; then this fails, but it is not used any more.
    pub(crate) fn remove(self) -> Result<(), InstallError> {
        match fs::remove_file(self.path.join(INSTALLED)) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        let _ = delete(&self.path.join(WORK));
        if self.clean(None) {
            return Err(InstallError::InUse);
        }
        let Self { path, lock, .. } = self;
        drop(lock);
        let _ = fs::remove_file(path.join(LOCK));
        // Fails when someone else has put something there, and that stays.
        let _ = fs::remove_dir(path);
        Ok(())
    }

    fn write(&self, installed: &Installed) -> Result<(), InstallError> {
        let text = serde_json::to_vec_pretty(installed).map_err(io::Error::from)?;
        Ok(write_whole(&self.path.join(INSTALLED), &text)?)
    }

    /// Deletes what is neither this version nor the one before it. What still runs waits for the next time; whether there
    /// is such a one is the result.
    fn clean(&self, installed: Option<&Installed>) -> bool {
        let previous = installed.and_then(|installed| installed.previous.as_deref());
        let kept = [installed, previous].map(|one| one.map(|one| self.path.join(&one.folder)));
        let mut left = false;
        for entry in fs::read_dir(&self.path).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|extension| extension == PART) {
                left |= fs::remove_file(&path).is_err();
            }
            // Each version has such a list beside it, so a folder without one is not ours.
            let name = entry.file_name();
            let Some(version) = name.to_str().and_then(|name| name.strip_suffix(FILES)) else { continue };
            let version = self.path.join(version);
            if !kept.iter().flatten().any(|kept| *kept == version) {
                left |= delete_placed(&version).is_err();
            }
        }
        left
    }
}

/// Deletes the files of one version and the folders that are empty then. What others put there stays.
fn delete_placed(version: &Path) -> io::Result<()> {
    let files = read_files(version)?;
    let mut folders = BTreeSet::new();
    let mut failed = None;
    for path in files.keys() {
        match fs::remove_file(version.join(path)) {
            Err(error) if error.kind() != ErrorKind::NotFound => failed = Some(error),
            _ => {}
        }
        folders.extend(path.ancestors().skip(1).map(Path::to_owned));
        // Python keeps the compiled form of our files there, and nothing else.
        if path.extension().is_some_and(|extension| extension == "py") {
            let _ = delete(&version.join(path).with_file_name("__pycache__"));
        }
    }
    // The deepest first.
    for folder in folders.iter().rev() {
        let _ = fs::remove_dir(version.join(folder));
    }
    match failed {
        Some(error) => Err(error),
        None => fs::remove_file(files_of(version)),
    }
}

/// The list stands beside the folder, so that the folder holds only what its maker put there.
fn files_of(version: &Path) -> PathBuf {
    let mut name = version.as_os_str().to_owned();
    name.push(FILES);
    name.into()
}

fn read_files(version: &Path) -> io::Result<Files> {
    let files: Files = serde_json::from_slice(&fs::read(files_of(version))?)?;
    if files.is_empty() || !files.keys().all(|path| is_inside(path)) {
        return Err(io::Error::other("the list of files is damaged"));
    }
    Ok(files)
}

/// At once as a whole: after a power cut there is the old file or the new one.
pub(crate) fn write_whole(path: &Path, text: &[u8]) -> io::Result<()> {
    let mut new = path.as_os_str().to_owned();
    new.push(".new");
    let file = File::create(&new)?;
    (&file).write_all(text)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&new, path)
}

pub(crate) fn sum_of(path: &Path) -> io::Result<String> {
    sum_with::<Sha256>(path)
}

pub(crate) fn sum_with<D: Digest>(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut sum = D::new();
    let mut part = vec![0; 1 << 20];
    loop {
        match file.read(&mut part)? {
            0 => return Ok(hex(sum)),
            read => sum.update(&part[..read]),
        }
    }
}

pub(crate) fn hex(sum: impl Digest) -> String {
    sum.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A virus scanner holds a new program open for a moment, and then its folder cannot be renamed.
fn rename_scanned(from: &Path, to: &Path) -> io::Result<()> {
    for _ in 0..20 {
        match fs::rename(from, to) {
            Err(error) if error.kind() == ErrorKind::PermissionDenied => thread::sleep(Duration::from_millis(250)),
            done => return done,
        }
    }
    fs::rename(from, to)
}

fn delete(folder: &Path) -> io::Result<()> {
    match fs::remove_dir_all(folder) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}
