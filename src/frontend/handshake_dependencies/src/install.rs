use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fmt, fs, io};

use handshake_code_editor_helper_process::{run_to_end, NoFolderTrusted, Program, RunLimits};
use serde::Serialize;

use crate::choices::Choices;
use crate::folder::{part, Installed, ItemFolder};
use crate::{download, item, unpack, Item};

/// Something that may be installed.
#[derive(Debug, Clone)]
pub struct Order(pub(crate) Item);

impl Order {
    /// Something of the first installation. Who installed Handshake saw the list and agreed to it.
    pub fn listed(id: &str) -> Option<Self> {
        item(id).filter(|item| item.first_install).map(|item| Self(item.clone()))
    }

    /// Something else, or another version. Call this only when a person saw exactly this item and said yes. Neither a model
    /// nor a project can do that.
    pub fn agreed(item: Item) -> Self {
        Self(item)
    }

    pub fn item(&self) -> &Item {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Progress<'a> {
    pub id: &'a str,
    /// Of all its downloads.
    pub bytes: u64,
    pub of: u64,
}

#[derive(Debug)]
pub enum InstallError {
    /// Another installation of this item runs, maybe in another window.
    Busy,
    /// The list has no checksum for it yet.
    NoChecksum,
    /// No connection, or its maker cannot be reached. What came so far is kept for the next time.
    Unreachable(String),
    /// What came so far is kept for the next time.
    Download(String),
    /// It is not the file that the list names. It was deleted and nothing of it ran.
    WrongFile,
    Unpack(String),
    /// The program does not start here.
    DoesNotWork(String),
    /// There is no version to go back to.
    NothingBefore,
    /// A part of it still runs, so not all could be deleted.
    InUse,
    Io(io::Error),
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => f.write_str("it is already being installed"),
            Self::NoChecksum => f.write_str("its checksum is not fixed yet, so it is not fetched"),
            Self::Unreachable(why) => write!(f, "there is no internet connection, or its maker cannot be reached: {why}"),
            Self::Download(why) => write!(f, "the download failed: {why}"),
            Self::WrongFile => f.write_str("the file is not the one that the list names, so it was not used"),
            Self::Unpack(why) => write!(f, "the file could not be unpacked: {why}"),
            Self::DoesNotWork(why) => write!(f, "it does not start on this computer: {why}"),
            Self::NothingBefore => f.write_str("there is no earlier version"),
            Self::InUse => f.write_str("it still runs, so not all of it could be deleted"),
            Self::Io(error) => write!(f, "its folder could not be changed: {error}"),
        }
    }
}

impl std::error::Error for InstallError {}

impl From<io::Error> for InstallError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Installs one after another. One that fails does not stop the others.
pub async fn install_all(
    orders: &[Order],
    folder: &Path,
    progress: impl Fn(Progress),
) -> Vec<(String, Result<Installed, InstallError>)> {
    let mut done = Vec::new();
    for order in orders {
        done.push((order.0.id.clone(), install(order, folder, &progress).await));
    }
    done
}

/// Downloads, checks and unpacks beside the version that is there, and only then changes over. Dropping the future stops it:
/// the old version stays, and the next call goes on with the download. What runs keeps its old version until it starts again.
pub async fn install(order: &Order, folder: &Path, progress: impl Fn(Progress)) -> Result<Installed, InstallError> {
    let item = &order.0;
    if !item.can_be_fetched() {
        return Err(InstallError::NoChecksum);
    }
    let own = ItemFolder::open(folder, &item.id)?;
    let (mut before, of) = (0, item.bytes());
    let mut parts = Vec::new();
    for download in &item.downloads {
        let part = own.part(download.part_name());
        download::fetch(download, &part, |bytes| progress(Progress { id: &item.id, bytes: before + bytes, of })).await?;
        before += download.bytes;
        parts.push(part);
    }
    finish(item.clone(), folder, own, parts).await
}

/// Installs from files that are already on this computer, in the order of the downloads, for one without internet. The files
/// stay where they are.
pub async fn install_files(order: &Order, folder: &Path, files: &[PathBuf]) -> Result<Installed, InstallError> {
    let item = &order.0;
    if !item.can_be_fetched() {
        return Err(InstallError::NoChecksum);
    }
    if files.len() != item.downloads.len() {
        return Err(InstallError::WrongFile);
    }
    let own = ItemFolder::open(folder, &item.id)?;
    let mut parts = Vec::new();
    for (download, file) in item.downloads.iter().zip(files) {
        // A copy of our own: nobody changes it between the check and the use.
        let part = own.part(download.part_name());
        tokio::fs::copy(file, &part).await?;
        if let Err(error) = download::check(download, &part).await {
            tokio::fs::remove_file(&part).await?;
            return Err(error);
        }
        parts.push(part);
    }
    finish(item.clone(), folder, own, parts).await
}

async fn finish(item: Item, folder: &Path, own: ItemFolder, parts: Vec<PathBuf>) -> Result<Installed, InstallError> {
    let first = item.programs.first().map(|program| program.name.clone()).unwrap_or_default();
    let (id, args) = (item.id.clone(), item.start_check.clone());
    let (own, work, unpacked) = tokio::task::spawn_blocking(move || {
        let work = own.work()?;
        let unpacked = unpack::unpack(&item, &parts, &work.path().join("contents"));
        // The checksums were right, so another try with the same files would end the same.
        for part in &parts {
            let _ = fs::remove_file(part);
        }
        Ok::<_, InstallError>((own, work, unpacked.map(|unpacked| (unpacked, item.version))?))
    })
    .await
    .map_err(io::Error::other)??;
    let contents = work.path().join("contents");
    let (unpacked, version) = unpacked;
    if !args.is_empty() {
        starts(&contents.join(&unpacked.programs[&first]), &args).await?;
    }
    let installed = tokio::task::spawn_blocking(move || {
        let installed = own.take(&contents, &unpacked.files, &version, unpacked.programs);
        // Only now, because the contents had to leave it first.
        drop(work);
        installed
    })
    .await
    .map_err(io::Error::other)??;
    Choices::change(folder, |choices| {
        choices.held.remove(&id);
        choices.removed.remove(&id);
    })?;
    Ok(installed)
}

async fn starts(program: &Path, args: &[String]) -> Result<(), InstallError> {
    let limits = RunLimits { time: Duration::from_secs(60), ..RunLimits::default() };
    let run = Program::without_project(program).args(args);
    let output = run_to_end(&run, &[], &limits, &NoFolderTrusted).await;
    let output = output.map_err(|error| InstallError::DoesNotWork(error.to_string()))?;
    if output.code == Some(0) {
        return Ok(());
    }
    Err(InstallError::DoesNotWork(String::from_utf8_lossy(&output.stderr).trim().to_owned()))
}

/// How many bytes of its downloads are here already, from a time when they were cut off.
pub fn fetched(item: &Item, folder: &Path) -> u64 {
    let parts = item.downloads.iter().map(|download| part(&folder.join(&item.id), download.part_name()));
    parts.filter_map(|part| part.metadata().ok()).map(|data| data.len()).sum()
}

/// Uses the version before this one again, and does not update it by itself. Calling it twice ends where it began.
pub fn roll_back(id: &str, folder: &Path) -> Result<Installed, InstallError> {
    let installed = ItemFolder::open(folder, id)?.roll_back()?;
    Choices::change(folder, |choices| {
        choices.held.insert(id.to_owned());
    })?;
    Ok(installed)
}

/// Deletes all versions of it that Handshake placed, and nothing else. It is not fetched again by itself.
pub fn remove(id: &str, folder: &Path) -> Result<(), InstallError> {
    let own = ItemFolder::open(folder, id)?;
    Choices::change(folder, |choices| {
        choices.removed.insert(id.to_owned());
    })?;
    own.remove()
}

/// For when Handshake itself goes: deletes all that it placed, also what an earlier list named. Files of others stay. The
/// result is what could not be deleted.
pub fn remove_all(folder: &Path) -> Vec<(String, InstallError)> {
    let mut left = Vec::new();
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let Ok(id) = entry.file_name().into_string() else { continue };
        // A folder of something else has no lock of ours.
        if entry.path().join("lock").is_file() {
            if let Err(error) = ItemFolder::open(folder, &id).and_then(ItemFolder::remove) {
                left.push((id, error));
            }
        }
    }
    Choices::delete(folder);
    // Can be fetched or worked out again at any time.
    for name in [crate::SCHEMAS, crate::WORKSPACES] {
        let _ = fs::remove_dir_all(folder.join(name));
    }
    let _ = fs::remove_dir(folder);
    left
}
