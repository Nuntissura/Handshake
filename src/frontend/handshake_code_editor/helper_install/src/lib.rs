//! Installs the helper programs of the code editor in a folder of Handshake. Nothing of the computer itself changes:
//! no PATH, no registry, no rights of an administrator.
//!
//! - [`Offer::install_of`], [`Offer::update_of`]: what could be installed, to show to the person: the maker, the licence, the
//!   version and the size. Only [`Offer::agreed`] makes the [`Agreement`] that an installation needs.
//! - [`install`] downloads the one release that the catalogue names. [`install_file`] takes a file that is already on the
//!   computer, for one without internet. Both use it only when its checksum is right and the program starts.
//! - [`roll_back`] goes back to the version before, [`remove`] deletes all.

mod download;
mod folder;
mod unpack;

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use handshake_code_editor_helper_catalogue::{Helper, Installed, Release};
use handshake_code_editor_helper_process::{run_to_end, NoFolderTrusted, Program, RunLimits};

use folder::{HelperFolder, Work};

/// A release that can be installed.
#[derive(Debug, Clone, Copy)]
pub struct Offer {
    pub helper: &'static Helper,
    pub release: Release,
}

impl Offer {
    pub fn install_of(helper: &'static Helper) -> Option<Self> {
        Some(Self { helper, release: helper.release? })
    }

    /// Only when Handshake installed this helper and the catalogue now names another version.
    pub fn update_of(helper: &'static Helper, helpers_folder: &Path) -> Option<Self> {
        let installed = Installed::read(helpers_folder, helper)?;
        Self::install_of(helper).filter(|offer| offer.release.version != installed.version)
    }

    /// Call this only when a person saw this offer and agreed to it. Neither a model nor a project can do that.
    pub fn agreed(self) -> Agreement {
        Agreement(self)
    }
}

/// A person agreed to this one installation.
#[derive(Debug)]
pub struct Agreement(Offer);

#[derive(Debug)]
pub enum InstallError {
    /// Another installation of this helper runs, maybe in another window.
    Busy,
    Download(String),
    /// It is not the file that the catalogue names. It was deleted and nothing of it ran.
    WrongFile,
    Unpack(String),
    /// The program does not start here.
    DoesNotWork(String),
    /// There is no version to go back to.
    NothingBefore,
    Io(std::io::Error),
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => f.write_str("it is already being installed"),
            Self::Download(why) => write!(f, "the download failed: {why}"),
            Self::WrongFile => f.write_str("the file is not the one that its maker published, so it was not used"),
            Self::Unpack(why) => write!(f, "the file could not be unpacked: {why}"),
            Self::DoesNotWork(why) => write!(f, "it does not start on this computer: {why}"),
            Self::NothingBefore => f.write_str("there is no earlier version"),
            Self::Io(error) => write!(f, "its folder could not be changed: {error}"),
        }
    }
}

impl std::error::Error for InstallError {}

impl From<std::io::Error> for InstallError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// Downloads and installs. `progress` gets the number of bytes so far. Dropping the future stops it and leaves
/// everything as it was. Servers that run keep their old version until they start again.
pub async fn install(
    agreement: Agreement,
    helpers_folder: &Path,
    progress: impl Fn(u64),
) -> Result<Installed, InstallError> {
    let Offer { helper, release } = agreement.0;
    let folder = HelperFolder::open(helpers_folder, helper)?;
    let work = folder.work()?;
    let file = work.path().join("download");
    download::fetch(&release, &file, progress).await?;
    finish(helper, release, folder, work, file).await
}

/// Installs from a file that the person downloaded. The file stays where it is.
pub async fn install_file(
    agreement: Agreement,
    helpers_folder: &Path,
    file: &Path,
) -> Result<Installed, InstallError> {
    let Offer { helper, release } = agreement.0;
    let folder = HelperFolder::open(helpers_folder, helper)?;
    let work = folder.work()?;
    // A copy of our own: nobody can change it between the check and the use.
    let copy = work.path().join("download");
    tokio::fs::copy(file, &copy).await?;
    finish(helper, release, folder, work, copy).await
}

async fn finish(
    helper: &'static Helper,
    release: Release,
    folder: HelperFolder,
    work: Work,
    file: PathBuf,
) -> Result<Installed, InstallError> {
    let contents = work.path().join("contents");
    let target = contents.clone();
    let program = tokio::task::spawn_blocking(move || {
        download::check(&release, &file)?;
        unpack::unpack(&file, release.archive, &target, helper.file)
    })
    .await
    .map_err(|error| InstallError::Unpack(error.to_string()))??;
    if !helper.version_args.is_empty() {
        let limits = RunLimits { time: Duration::from_secs(60), ..RunLimits::default() };
        let run = Program::without_project(contents.join(&program)).args(helper.version_args);
        let output = run_to_end(&run, &[], &limits, &NoFolderTrusted).await;
        let output = output.map_err(|error| InstallError::DoesNotWork(error.to_string()))?;
        if output.code != Some(0) {
            let why = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(InstallError::DoesNotWork(why));
        }
    }
    tokio::task::spawn_blocking(move || {
        // `work` lives until the contents have left it.
        let _work = work;
        folder.take(&contents, release.version, &program)
    })
    .await
    .map_err(|error| InstallError::Io(std::io::Error::other(error)))?
}

/// Uses the version before this one again. Calling it twice ends where it began.
pub fn roll_back(helper: &'static Helper, helpers_folder: &Path) -> Result<Installed, InstallError> {
    HelperFolder::open(helpers_folder, helper)?.roll_back()
}

/// Deletes all versions that Handshake installed. One that still runs stays on the disk until the next call, but is not
/// used any more.
pub fn remove(helper: &'static Helper, helpers_folder: &Path) -> Result<(), InstallError> {
    HelperFolder::open(helpers_folder, helper)?.remove()
}
