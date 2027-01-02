//! Notes Media at another place.

use std::path::{Path, PathBuf};

use handshake_code_editor_files::{delete_to_recycle_bin, is_inside, move_into, plain};

use crate::{lock, same_content, COPYING};

/// Moves the files of the first folder to the second one, which is made when it is not there. Folders in it stay. When it
/// fails, every file is where it was: a file of the new folder with the same name and another content is no place to go.
pub fn move_files(from: &Path, to: &Path) -> Result<(), String> {
    let _one = lock(&COPYING);
    if !from.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(to).map_err(|error| format!("{} cannot be made: {error}", plain(to)))?;
    if is_inside(from, to) && is_inside(to, from) {
        return Ok(());
    }
    let fault = |error: std::io::Error| format!("{} cannot be read: {error}", plain(from));
    let (mut going, mut twice) = (Vec::new(), Vec::new());
    for entry in std::fs::read_dir(from).map_err(fault)? {
        let entry = entry.map_err(fault)?;
        if !entry.file_type().map_err(fault)?.is_file() {
            continue;
        }
        let there = to.join(entry.file_name());
        if there.symlink_metadata().is_err() {
            going.push(entry.path());
        } else if same_content(&entry.path(), &there).unwrap_or(false) {
            twice.push(entry.path());
        } else {
            return Err(format!("{} is in both folders, with another content.", entry.file_name().to_string_lossy()));
        }
    }
    let mut moved: Vec<PathBuf> = Vec::new();
    for file in going {
        match move_into(&file, to) {
            Ok(there) => moved.push(there),
            Err(why) => {
                let stuck = moved.iter().rev().filter(|there| move_into(there, from).is_err()).count();
                return Err(match stuck {
                    0 => why,
                    _ => format!("{why} {stuck} files could not be put back and are in {}.", plain(to)),
                });
            }
        }
    }
    for file in twice {
        // The same file is in the new folder; one that stays behind does no harm.
        let _ = delete_to_recycle_bin(&file);
    }
    Ok(())
}
