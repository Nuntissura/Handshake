//! The folder of one helper: a folder for each version, and the file that says which one counts.

use std::fs::{self, File, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use handshake_code_editor_helper_catalogue::{Helper, Installed, INSTALLED_FILE};

use crate::InstallError;

const LOCK: &str = "lock";
const WORK: &str = "work";

pub(crate) struct HelperFolder {
    path: PathBuf,
    installed: Option<Installed>,
    /// Held as long as this lives, also against another Handshake.
    _lock: File,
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
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl HelperFolder {
    pub(crate) fn open(helpers_folder: &Path, helper: &Helper) -> Result<Self, InstallError> {
        let path = helpers_folder.join(helper.id);
        fs::create_dir_all(&path)?;
        let lock = File::create(path.join(LOCK))?;
        lock.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => InstallError::Busy,
            TryLockError::Error(error) => error.into(),
        })?;
        Ok(Self { installed: Installed::read(helpers_folder, helper), path, _lock: lock })
    }

    pub(crate) fn work(&self) -> Result<Work, InstallError> {
        let path = self.path.join(WORK);
        // What an installation left that was cut off.
        delete(&path)?;
        fs::create_dir(&path)?;
        Ok(Work(path))
    }

    /// Makes `contents` the version that counts.
    pub(crate) fn take(mut self, contents: &Path, version: &str, program: &Path) -> Result<Installed, InstallError> {
        // The folder of the same version may be in use, so a second one gets a number.
        let names = std::iter::once(version.to_owned()).chain((2..).map(|number| format!("{version}_{number}")));
        let mut free = names.filter(|name| !self.path.join(name).exists());
        let name = free.next().unwrap_or_default();
        rename_scanned(contents, &self.path.join(&name))?;
        let before = self.installed.take().and_then(|mut before| {
            let earlier = before.previous.take();
            // A repair of the same version is no version to go back from.
            if before.version == version { earlier } else { Some(Box::new(before)) }
        });
        let installed = Installed { version: version.to_owned(), file: Path::new(&name).join(program), previous: before };
        self.write(&installed)?;
        self.clean(&installed);
        Ok(installed)
    }

    pub(crate) fn roll_back(mut self) -> Result<Installed, InstallError> {
        let mut current = self.installed.take().ok_or(InstallError::NothingBefore)?;
        let mut before = *current.previous.take().ok_or(InstallError::NothingBefore)?;
        if !self.path.join(&before.file).is_file() {
            return Err(InstallError::NothingBefore);
        }
        before.previous = Some(Box::new(current));
        self.write(&before)?;
        Ok(before)
    }

    pub(crate) fn remove(self) -> Result<(), InstallError> {
        match fs::remove_file(self.path.join(INSTALLED_FILE)) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        for version in self.versions() {
            delete(&version)?;
        }
        Ok(())
    }

    /// At once as a whole: after a power cut there is the old file or the new one.
    fn write(&self, installed: &Installed) -> Result<(), InstallError> {
        let text = serde_json::to_vec_pretty(installed).map_err(std::io::Error::from)?;
        let new = self.path.join("installed.new");
        let file = File::create(&new)?;
        std::io::Write::write_all(&mut &file, &text)?;
        file.sync_all()?;
        drop(file);
        Ok(fs::rename(new, self.path.join(INSTALLED_FILE))?)
    }

    fn versions(&self) -> Vec<PathBuf> {
        let entries = fs::read_dir(&self.path).into_iter().flatten().flatten();
        entries.map(|entry| entry.path()).filter(|path| path.is_dir()).collect()
    }

    /// Deletes what is neither this version nor the one before it. What still runs cannot be deleted and waits for the
    /// next time.
    fn clean(&self, installed: &Installed) {
        let used = |one: &Installed| one.file.components().next().map(|name| self.path.join(name));
        let kept = [used(installed), installed.previous.as_deref().and_then(used), Some(self.path.join(WORK))];
        for version in self.versions() {
            if !kept.iter().flatten().any(|kept| *kept == version) {
                let _ = delete(&version);
            }
        }
    }
}

/// A virus scanner holds a new program open for a moment, and then its folder cannot be renamed.
fn rename_scanned(from: &Path, to: &Path) -> std::io::Result<()> {
    for _ in 0..20 {
        match fs::rename(from, to) {
            Err(error) if error.kind() == ErrorKind::PermissionDenied => thread::sleep(Duration::from_millis(250)),
            done => return done,
        }
    }
    fs::rename(from, to)
}

fn delete(folder: &Path) -> std::io::Result<()> {
    match fs::remove_dir_all(folder) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}
