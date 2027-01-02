use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};

use bzip2::read::MultiBzDecoder;
use flate2::read::MultiGzDecoder;
use lzma_rust2::XzReader;
use sha2::{Digest, Sha256};
use tar::EntryType;

use crate::folder::{hex, sum_of, Files, Placed};
use crate::{Archive, Download, InstallError, Item};

/// The most that one item may take on the disk.
const MOST_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const NOTICE: &str = "HANDSHAKE-LICENCE.txt";

fn failed(why: impl ToString) -> InstallError {
    InstallError::Unpack(why.to_string())
}

pub(crate) struct Unpacked {
    /// By name, from `target` on.
    pub programs: BTreeMap<String, PathBuf>,
    pub files: Files,
}

/// Unpacks all downloads of an item into the new folder `target`. `parts` stand in the order of its downloads.
pub(crate) fn unpack(item: &Item, parts: &[PathBuf], target: &Path) -> Result<Unpacked, InstallError> {
    fs::create_dir(target)?;
    let mut out = Out { target, left: MOST_BYTES, files: Files::new() };
    for (download, part) in item.downloads.iter().zip(parts) {
        out.part(item, download, part)?;
    }
    if let Some(notice) = &item.notice {
        out.write(Path::new(NOTICE).to_owned(), &mut notice.text(item).as_bytes())?;
    }
    let mut programs = BTreeMap::new();
    for program in &item.programs {
        // The one that lies nearest to the top.
        let named = out.files.keys().filter(|path| path.ends_with(&program.file));
        if let Some(path) = named.min_by_key(|path| path.components().count()) {
            programs.insert(program.name.clone(), path.clone());
        }
    }
    match item.programs.iter().find(|program| !programs.contains_key(&program.name)) {
        Some(missing) => Err(failed(format!("{} is not in it", missing.file))),
        None => Ok(Unpacked { programs, files: out.files }),
    }
}

struct Out<'a> {
    target: &'a Path,
    left: u64,
    files: Files,
}

impl Out<'_> {
    fn part(&mut self, item: &Item, download: &Download, part: &Path) -> Result<(), InstallError> {
        let file = BufReader::new(File::open(part)?);
        match download.archive {
            Archive::None => {
                let name = item.programs.first().ok_or_else(|| failed("the list names no file"))?.file_name();
                let placed = Placed { bytes: part.metadata()?.len(), sha256: sum_of(part)? };
                drop(file);
                fs::rename(part, self.target.join(name))?;
                self.files.insert(name.into(), placed);
                Ok(())
            }
            Archive::Zip => self.zip(file, download.strip),
            Archive::TarGz => self.tar(MultiGzDecoder::new(file), download.strip),
            Archive::TarXz => self.tar(XzReader::new(file, true), download.strip),
            Archive::TarBz2 => self.tar(MultiBzDecoder::new(file), download.strip),
        }
    }

    fn zip(&mut self, file: BufReader<File>, strip: usize) -> Result<(), InstallError> {
        let mut archive = zip::ZipArchive::new(file).map_err(failed)?;
        for at in 0..archive.len() {
            let mut entry = archive.by_index(at).map_err(failed)?;
            let name = entry.name().map_err(failed)?.into_owned();
            if let Some(path) = inside(Path::new(&name), strip)? {
                if entry.is_symlink() {
                    return Err(failed(format!("{name} is a link")));
                }
                if entry.is_dir() {
                    fs::create_dir_all(self.target.join(path))?;
                } else {
                    self.write(path, &mut entry)?;
                }
            }
        }
        Ok(())
    }

    fn tar(&mut self, contents: impl Read, strip: usize) -> Result<(), InstallError> {
        let mut archive = tar::Archive::new(contents);
        // A link may stand before its file.
        let mut links = Vec::new();
        for entry in archive.entries().map_err(failed)? {
            let mut entry = entry.map_err(failed)?;
            let kind = entry.header().entry_type();
            let name = entry.path().map_err(failed)?.into_owned();
            let Some(path) = inside(&name, strip)? else { continue };
            match kind {
                EntryType::Directory => fs::create_dir_all(self.target.join(path))?,
                EntryType::Regular | EntryType::Continuous => self.write(path, &mut entry)?,
                EntryType::Link | EntryType::Symlink => {
                    let to = entry.link_name().map_err(failed)?.ok_or_else(|| failed("a link leads nowhere"))?;
                    // Git has links such as `/dev/fd`, which its own shell answers while it runs. No file lies there.
                    if kind == EntryType::Symlink && to.has_root() {
                        continue;
                    }
                    // A symbolic link starts at its own folder, a hard one at the top of the archive.
                    let (from, strip) = match kind {
                        EntryType::Symlink => (path.parent().unwrap_or(Path::new("")).to_owned(), 0),
                        _ => (PathBuf::new(), strip),
                    };
                    links.push((path, inside(&from.join(to), strip)?));
                }
                _ => {}
            }
        }
        for (path, to) in links {
            let found = to.and_then(|to| Some((self.files.get(&to)?.clone(), to)));
            let Some((placed, to)) = found else {
                return Err(failed(format!("the link {} leads nowhere", path.display())));
            };
            self.make_room(&path)?;
            // Windows makes symbolic links only for an administrator; a second name of the file does the same here.
            fs::hard_link(self.target.join(&to), self.target.join(&path))?;
            self.files.insert(path, placed);
        }
        Ok(())
    }

    fn write(&mut self, path: PathBuf, contents: &mut impl Read) -> Result<(), InstallError> {
        self.make_room(&path)?;
        let mut out = Summed { file: File::create(self.target.join(&path))?, sum: Sha256::new() };
        let bytes = io::copy(&mut contents.take(self.left + 1), &mut out).map_err(failed)?;
        self.left = self.left.checked_sub(bytes).ok_or_else(|| failed("it is too large"))?;
        self.files.insert(path, Placed { bytes, sha256: hex(out.sum) });
        Ok(())
    }

    /// Makes the folder, and takes away an earlier file of the same name: writing into it would also change its links.
    fn make_room(&self, path: &Path) -> io::Result<()> {
        let place = self.target.join(path);
        if let Some(folder) = place.parent() {
            fs::create_dir_all(folder)?;
        }
        match fs::remove_file(&place) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

struct Summed {
    file: File,
    sum: Sha256,
}

impl Write for Summed {
    fn write(&mut self, part: &[u8]) -> io::Result<usize> {
        let written = self.file.write(part)?;
        self.sum.update(&part[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// The path of an entry without its first `strip` folders. An error when it leaves the folder; nothing when it is above
/// or not needed.
fn inside(name: &Path, strip: usize) -> Result<Option<PathBuf>, InstallError> {
    let mut path = PathBuf::new();
    for part in name.components() {
        match part {
            Component::CurDir => {}
            // A colon names a hidden stream of a file.
            Component::Normal(part) if !part.to_string_lossy().contains(':') => path.push(part),
            Component::ParentDir if path.pop() => {}
            _ => return Err(failed(format!("it has a file with the path {}", name.display()))),
        }
    }
    let path: PathBuf = path.iter().skip(strip).collect();
    // Python makes the compiled form of its files itself and writes it again at will, so it would count as damaged.
    let compiled = path.iter().any(|part| part == "__pycache__");
    Ok((!path.as_os_str().is_empty() && !compiled).then_some(path))
}
