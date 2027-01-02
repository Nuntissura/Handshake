//! Notes Media: the one folder with the pictures and other files of all notes. Notes name a file in it by its name alone,
//! so that the folder can be moved.
//!
//! All but [`Media::folder`] and [`Media::set_folder`] reads the disk; copying and moving belong on a thread that may wait.

mod moving;
mod uses;

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use handshake_code_editor_files::{copy_as, plain};

pub use moving::move_files;
pub use uses::{uses, USES};

/// One copy at a time, so that the same file that comes twice at once is kept once.
static COPYING: Mutex<()> = Mutex::new(());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The folder that the settings give now. Clones share it.
#[derive(Clone, Default)]
pub struct Media(Arc<Mutex<Option<PathBuf>>>);

impl Media {
    /// `None`: this computer has no folder for it.
    pub fn set_folder(&self, folder: Option<PathBuf>) {
        *lock(&self.0) = folder;
    }

    pub fn folder(&self) -> Option<PathBuf> {
        lock(&self.0).clone()
    }

    /// Copies a file into the folder, which is made when it is not there, and gives the name that it has there. The
    /// original stays. A file that is there already is kept once; another one with the same name stays beside it.
    pub fn take_in(&self, file: &Path) -> Result<String, String> {
        let folder = self.folder().ok_or("This computer has no folder for Notes Media.")?;
        let name = file.file_name().and_then(|name| name.to_str()).ok_or("The name of this file cannot be used.")?;
        let fault = |error: std::io::Error| format!("{name} was not copied to Notes Media: {error}");
        let size = match std::fs::metadata(file).map_err(fault)? {
            kind if kind.is_file() => kind.len(),
            _ => return Err(format!("{name} is no file.")),
        };
        std::fs::create_dir_all(&folder).map_err(|error| format!("{} cannot be made: {error}", plain(&folder)))?;
        let _one = lock(&COPYING);
        for entry in std::fs::read_dir(&folder).map_err(fault)?.flatten() {
            if !entry.metadata().is_ok_and(|other| other.is_file() && other.len() == size) {
                continue;
            }
            let there = entry.file_name().to_str().filter(|there| linkable(there) == **there).map(str::to_owned);
            // One that cannot be read counts as another one.
            if let Some(there) = there.filter(|_| same_content(file, &entry.path()).unwrap_or(false)) {
                return Ok(there);
            }
        }
        let (copy, _) = copy_as(file, &folder, &linkable(name))?;
        copy.file_name().and_then(|name| name.to_str()).map(str::to_owned).ok_or_else(|| format!("{name} has no usable name."))
    }

    /// The file that a note names. Of a path only the last part counts.
    pub fn find(&self, name: &str) -> Option<PathBuf> {
        let name = name.rsplit(['/', '\\']).next()?.trim();
        if name.is_empty() || name.contains(':') || name.starts_with("..") {
            return None;
        }
        Some(self.folder()?.join(name)).filter(|path| path.is_file())
    }

    /// The name of a file that lies in the folder itself.
    pub fn name_of(&self, path: &Path) -> Option<String> {
        let folder = plain(&self.folder()?).to_lowercase();
        path.parent().filter(|parent| plain(parent).to_lowercase() == folder)?;
        path.file_name()?.to_str().map(str::to_owned)
    }
}

/// Without the signs that end a name within `[[` and `]]`.
fn linkable(name: &str) -> String {
    name.replace(['[', ']', '#', '^', '|'], "-")
}

fn same_content(one: &Path, other: &Path) -> std::io::Result<bool> {
    let (mut one, mut other) = (BufReader::new(File::open(one)?), BufReader::new(File::open(other)?));
    let (mut left, mut right) = (vec![0; 1 << 16], vec![0; 1 << 16]);
    loop {
        let (had, has) = (fill(&mut one, &mut left)?, fill(&mut other, &mut right)?);
        if left[..had] != right[..has] {
            return Ok(false);
        }
        if had == 0 {
            return Ok(true);
        }
    }
}

/// As much as there is, up to the whole of `into`.
fn fill(from: &mut impl Read, into: &mut [u8]) -> std::io::Result<usize> {
    let mut at = 0;
    while at < into.len() {
        match from.read(&mut into[at..]) {
            Ok(0) => break,
            Ok(more) => at += more,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(at)
}
