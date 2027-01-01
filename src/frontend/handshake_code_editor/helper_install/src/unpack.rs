use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use handshake_code_editor_helper_catalogue::Archive;

use crate::InstallError;

/// The most that one helper may take on the disk.
const MOST_BYTES: u64 = 2 * 1024 * 1024 * 1024;

fn failed(why: impl ToString) -> InstallError {
    InstallError::Unpack(why.to_string())
}

/// Unpacks into the new folder `target`. The result is the path of the program in it.
pub(crate) fn unpack(file: &Path, archive: Archive, target: &Path, program: &str) -> Result<PathBuf, InstallError> {
    let name = if cfg!(windows) && !program.contains('.') { format!("{program}.exe") } else { program.to_owned() };
    fs::create_dir(target)?;
    let mut left = MOST_BYTES;
    match archive {
        Archive::None => {
            fs::rename(file, target.join(&name))?;
        }
        Archive::Zip => {
            let mut archive = zip::ZipArchive::new(File::open(file)?).map_err(failed)?;
            for at in 0..archive.len() {
                let mut entry = archive.by_index(at).map_err(failed)?;
                if entry.is_symlink() {
                    continue;
                }
                let name = entry.name().map_err(failed)?.into_owned();
                let (path, folder) = (place(target, Path::new(&name))?, entry.is_dir());
                write(&path, folder, &mut entry, &mut left)?;
            }
        }
        Archive::TarGz => {
            let mut archive = tar::Archive::new(GzDecoder::new(File::open(file)?));
            for entry in archive.entries().map_err(failed)? {
                let mut entry = entry.map_err(failed)?;
                let kind = entry.header().entry_type();
                if kind.is_file() || kind.is_dir() {
                    let path = place(target, &entry.path().map_err(failed)?)?;
                    write(&path, kind.is_dir(), &mut entry, &mut left)?;
                }
            }
        }
    }
    let found = search(target, &name)?.ok_or_else(|| failed(format!("{name} is not in it")))?;
    Ok(found.strip_prefix(target).map_err(failed)?.to_owned())
}

/// Where an entry goes: never outside `target`.
fn place(target: &Path, path: &Path) -> Result<PathBuf, InstallError> {
    let mut place = target.to_owned();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            // A colon names a hidden stream of a file.
            Component::Normal(part) if !part.to_string_lossy().contains(':') => place.push(part),
            _ => return Err(failed(format!("it has a file with the path {}", path.display()))),
        }
    }
    Ok(place)
}

fn write(path: &Path, folder: bool, contents: &mut impl Read, left: &mut u64) -> Result<(), InstallError> {
    if folder {
        return Ok(fs::create_dir_all(path)?);
    }
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    let mut out = File::create(path)?;
    let written = io::copy(&mut contents.take(*left + 1), &mut out).map_err(failed)?;
    *left = left.checked_sub(written).ok_or_else(|| failed("it is too large"))?;
    Ok(())
}

/// The file with this name that lies nearest to the top.
fn search(folder: &Path, name: &str) -> io::Result<Option<PathBuf>> {
    let mut level = vec![folder.to_owned()];
    while !level.is_empty() {
        let mut next = Vec::new();
        for folder in level {
            let file = folder.join(name);
            if file.is_file() {
                return Ok(Some(file));
            }
            for entry in fs::read_dir(folder)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    next.push(entry.path());
                }
            }
        }
        next.sort();
        level = next;
    }
    Ok(None)
}
